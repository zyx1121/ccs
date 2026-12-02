mod claude;
mod keychain;
mod lock;
mod usage;

use claude::Profile;
use keychain::{Keychain, Store};
use lock::Lock;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

const USAGE: &str = "\
ccs: switch Claude Code accounts

Usage:
  ccs                     list accounts, * marks the active one
  ccs add <name> [args]   log in and save the account as <name>
  ccs switch <name>       make <name> the active account
  ccs <name>              same as switch
  ccs rm <name>           forget <name> (the account stays logged in)
  ccs rename <old> <new>  rename an account
  ccs run <name> [args]   start claude as <name>, leaving the active account alone
  ccs current             print the name of the active account
  ccs usage               show how much of each plan limit is used
  ccs completions zsh     print the zsh completion script

Extra args after `add <name>` go to `claude auth login`, for example --email.";

// Claude Code's credential locks go stale after 60 s, its config lock after 10 s.
const CREDENTIAL_STALE: Duration = Duration::from_secs(60);
const CONFIG_STALE: Duration = Duration::from_secs(10);
const LOCK_TIMEOUT: Duration = Duration::from_secs(9);
// Keychain item that keeps a token of unknown owner during a repair.
const RECOVERY_SERVICE: &str = "ccs-recovery";

// Account names come from `ccs list`, so they show with their emails.
const ZSH_COMPLETION: &str = r#"#compdef ccs

_ccs_accounts() {
  local -a accounts
  local line
  local -a fields
  for line in ${(f)"$(ccs list 2>/dev/null)"}; do
    [[ $line == [*\ ]\ * ]] || continue
    fields=(${=line:2})
    accounts+=("$fields[1]:${fields[2,-1]}")
  done
  _describe -t accounts account accounts
}

_ccs() {
  local -a commands
  commands=(
    'add:log in and save an account'
    'switch:make an account active'
    'rm:forget an account'
    'rename:rename an account'
    'list:list accounts'
    'current:print the active account'
    'usage:show plan usage of each account'
    'run:start claude as an account'
    'completions:print a shell completion script'
  )
  if (( CURRENT == 2 )); then
    _ccs_accounts
    _describe -t commands command commands
  elif (( CURRENT == 3 )); then
    case $words[2] in
      switch|rm|run|rename) _ccs_accounts ;;
      completions) compadd zsh ;;
    esac
  fi
}

_ccs "$@"
"#;

/// Everything a command touches, so tests can point it at a temp dir and an
/// in-memory store.
struct Ctx<'a> {
    /// Home of the default profile: `~/.claude` and `~/.claude.json` live here.
    home: PathBuf,
    /// One profile directory per account.
    ccs_home: PathBuf,
    /// Store for calls made while we hold Claude Code's locks.
    store: &'a dyn Store,
    /// Store for calls made before we take them, which may wait for an unlock.
    patient: &'a dyn Store,
}

fn main() -> ExitCode {
    let short = Keychain {
        timeout: keychain::SHORT,
    };
    let long = Keychain {
        timeout: keychain::LONG,
    };
    let ctx = Ctx {
        home: claude::home_dir(),
        ccs_home: ccs_home(),
        store: &short,
        patient: &long,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["list"] | ["ls"] => list(&ctx),
        ["-h"] | ["--help"] | ["help"] => Ok(USAGE.to_string()),
        ["-V"] | ["--version"] => Ok(format!("ccs {}", env!("CARGO_PKG_VERSION"))),
        ["add", name, ..] => add(&ctx, name, &args[2..]),
        ["switch", name] => switch(&ctx, name),
        ["rm", name] => remove(&ctx, name),
        ["rename", old, new] => rename(&ctx, old, new),
        ["current"] => current(&ctx),
        ["usage"] => usage_report(&ctx),
        ["run", name, ..] => run(&ctx, name, &args[2..]),
        ["completions", "zsh"] => Ok(ZSH_COMPLETION.trim_end().to_string()),
        [name] if !name.starts_with('-') => switch(&ctx, name),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(msg) => {
            if !msg.is_empty() {
                println!("{msg}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("ccs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn ccs_home() -> PathBuf {
    // The Keychain item is named after this path, so it must not depend on cwd.
    match std::env::var_os("CCS_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        Some(p) => std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p),
        None => claude::home_dir().join(".ccs"),
    }
}

// Command words, which an account cannot be named.
const COMMANDS: &[&str] = &[
    "add",
    "switch",
    "rm",
    "rename",
    "list",
    "ls",
    "help",
    "completions",
    "current",
    "run",
    "usage",
];

fn valid_chars(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A name for a new account. Older versions allowed today's command words,
/// so lookups of saved accounts check only the characters.
fn check_name(name: &str) -> Result<(), String> {
    if valid_chars(name) && !COMMANDS.contains(&name) {
        Ok(())
    } else {
        Err(format!(
            "bad account name {name:?}: use letters, digits, - or _"
        ))
    }
}

/// Saved accounts, sorted by name.
fn accounts(ctx: &Ctx) -> Vec<(String, Profile)> {
    let mut out: Vec<_> = std::fs::read_dir(&ctx.ccs_home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            valid_chars(&name).then_some(())?;
            Some((name, Profile::config_dir(&e.path())))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The saved account spelled exactly `name`. APFS ignores case, so a probe
/// of the path would also match `Name`, whose Keychain item is another one.
fn find(ctx: &Ctx, name: &str) -> Result<Profile, String> {
    accounts(ctx)
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, p)| p)
        .ok_or(format!("no account {name:?}, add it with `ccs add {name}`"))
}

fn list(ctx: &Ctx) -> Result<String, String> {
    let accounts = accounts(ctx);
    if accounts.is_empty() {
        return Ok("no accounts yet, add one with `ccs add <name>`".into());
    }
    let active = Profile::default_profile(&ctx.home).account();
    let active_id = active.as_ref().and_then(claude::identity);
    let width = accounts.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    let lines: Vec<String> = accounts
        .iter()
        .map(|(name, profile)| {
            let account = profile.account();
            let mark = match account.as_ref().and_then(claude::identity) {
                Some(id) if Some(id) == active_id => '*',
                _ => ' ',
            };
            let email = account.as_ref().map_or("(not logged in)", claude::email);
            format!("{mark} {name:width$}  {email}")
        })
        .collect();
    Ok(lines.join("\n"))
}

// Files and folders of ~/.claude that `run` links into a profile, so a session
// there has the same instructions, settings, plugins, memory and history.
const SHARED: &[&str] = &[
    "CLAUDE.md",
    "settings.json",
    "settings.local.json",
    "agents",
    "commands",
    "hooks",
    "plugins",
    "rules",
    "skills",
    "projects",
];

/// Link what the profile lacks from the default config home. Existing files
/// in the profile win, so a profile can keep its own settings.
fn link_shared(default_home: &Path, profile_home: &Path) -> Result<(), String> {
    for item in SHARED {
        let from = default_home.join(item);
        let to = profile_home.join(item);
        if from.exists() && std::fs::symlink_metadata(&to).is_err() {
            std::os::unix::fs::symlink(&from, &to)
                .map_err(|e| format!("link {}: {e}", to.display()))?;
        }
    }
    Ok(())
}

/// The command that starts Claude Code as `name`. The active account runs in
/// the default profile: a second copy of its token in the profile item would
/// rotate apart from the first, and the first refresh logs the other out.
fn run_command(ctx: &Ctx, name: &str, args: &[String]) -> Result<Command, String> {
    let target = find(ctx, name)?;
    let account = target
        .account()
        .ok_or(format!("{name:?} is not logged in, run `ccs add {name}`"))?;
    let default = Profile::default_profile(&ctx.home);
    let mut cmd = Command::new("claude");
    cmd.args(args).env_remove("CLAUDE_SECURESTORAGE_CONFIG_DIR");
    let active_id = default.account();
    if active_id.as_ref().and_then(claude::identity).is_some()
        && active_id.as_ref().and_then(claude::identity) == claude::identity(&account)
    {
        cmd.env_remove("CLAUDE_CONFIG_DIR");
    } else {
        link_shared(&default.home, &target.home)?;
        cmd.env("CLAUDE_CONFIG_DIR", &target.home);
    }
    Ok(cmd)
}

// A file in a profile that marks a `ccs run` session by its process id.
const RUN_MARKER: &str = ".ccs-run-";

fn run(ctx: &Ctx, name: &str, args: &[String]) -> Result<String, String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = {
        // Under the config lock, so a rename sees either no session or this one.
        let _lock = Lock::acquire(
            &lock_path(&Profile::default_profile(&ctx.home), ".json.lock"),
            CONFIG_STALE,
            LOCK_TIMEOUT,
        )?;
        let cmd = run_command(ctx, name, args)?;
        if let Some(dir) = cmd
            .get_envs()
            .find(|(k, _)| *k == "CLAUDE_CONFIG_DIR")
            .and_then(|(_, v)| v)
        {
            // exec keeps the process id, so the marker names the session.
            let marker = Path::new(dir).join(format!("{RUN_MARKER}{}", std::process::id()));
            std::fs::write(&marker, "").map_err(|e| format!("write {}: {e}", marker.display()))?;
        }
        cmd
    };
    let err = cmd.exec();
    Err(format!("run claude: {err}"))
}

/// Process ids of this user's processes started with `CLAUDE_CONFIG_DIR` set
/// to exactly `profile_home`: sessions started by hand or before ccs wrote
/// markers. `ps -E` shows the environment of non-system binaries such as claude.
fn config_dir_sessions(profile_home: &Path) -> Vec<i32> {
    let want = format!("CLAUDE_CONFIG_DIR={}", profile_home.display());
    let Ok(out) = Command::new("/bin/ps")
        .args(["-E", "-ww", "-o", "pid=,command=", "-U"])
        .arg(keychain::user())
        .output()
    else {
        return Vec::new();
    };
    let me = std::process::id() as i32;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.split_whitespace().any(|w| w == want))
        .filter_map(|l| l.split_whitespace().next()?.parse().ok())
        .filter(|&pid| pid != me)
        .collect()
}

/// Process ids of `ccs run` sessions that still run in a profile. Markers of
/// ended sessions are removed.
fn live_sessions(profile_home: &Path) -> Vec<i32> {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(profile_home)
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name
            .strip_prefix(RUN_MARKER)
            .and_then(|p| p.parse::<i32>().ok())
        else {
            continue;
        };
        let alive = pid > 0
            && (unsafe { kill(pid, 0) } == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(1));
        if alive {
            out.push(pid);
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    out
}

/// Whether the account is active, its name, and its access token.
type LiveToken = (bool, String, Result<String, String>);

/// The stored credential that holds each account's live token: the default
/// item for the active account, the profile item for the others.
fn live_tokens(ctx: &Ctx) -> Vec<LiveToken> {
    let default = Profile::default_profile(&ctx.home);
    // After a switch that could not roll back, the default token may belong
    // to another account than ~/.claude.json names.
    let unsure = default.home.join(".ccs-switching").exists();
    let active = default.account();
    let active_id = active.as_ref().and_then(claude::identity);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let mut out = Vec::new();
    for (name, profile) in accounts(ctx) {
        let is_active = active_id.is_some()
            && profile.account().as_ref().and_then(claude::identity) == active_id;
        let service = if is_active {
            claude::DEFAULT_SERVICE
        } else {
            &profile.service
        };
        let token = if is_active && unsure {
            Err(format!("unfinished switch, run `ccs {name}` to repair"))
        } else {
            match ctx.patient.read(service) {
                Ok(Some(c)) => usage::access_token(&c, now).map_err(str::to_string),
                Ok(None) => Err("no token".into()),
                Err(e) => Err(e),
            }
        };
        out.push((is_active, name, token));
    }
    out
}

/// Plan usage of every account, asked in parallel. It never refreshes a
/// token: a refresh rotates it, and the session that holds it logs out.
fn usage_report(ctx: &Ctx) -> Result<String, String> {
    let rows = live_tokens(ctx);
    if rows.is_empty() {
        return Ok("no accounts yet, add one with `ccs add <name>`".into());
    }
    // A locked Keychain fails every row the same way: say it once.
    if rows
        .iter()
        .any(|(_, _, t)| t.as_ref().err().is_some_and(|e| e == keychain::LOCKED))
    {
        return Err(keychain::LOCKED.into());
    }
    let width = rows.iter().map(|(_, n, _)| n.len()).max().unwrap_or(0);
    let handles: Vec<_> = rows
        .into_iter()
        .map(|(active, name, token)| {
            std::thread::spawn(move || {
                let cells = match token.and_then(|t| usage::fetch(&t)) {
                    Ok(u) => format!(
                        "5h {:<24}  7d {}",
                        usage::show(&u.five_hour),
                        usage::show(&u.seven_day)
                    ),
                    Err(e) => e,
                };
                let mark = if active { '*' } else { ' ' };
                format!("{mark} {name:width$}  {cells}")
            })
        })
        .collect();
    let lines: Vec<String> = handles
        .into_iter()
        .map(|h| h.join().unwrap_or_else(|_| "?".into()))
        .collect();
    Ok(lines.join("\n"))
}

/// Name of the saved account that is active, for a status line. Reads only
/// files, never the Keychain, so it stays fast and never prompts.
fn current(ctx: &Ctx) -> Result<String, String> {
    let active = Profile::default_profile(&ctx.home).account();
    let active_id = active.as_ref().and_then(claude::identity);
    accounts(ctx)
        .into_iter()
        .find(|(_, p)| {
            active_id.is_some() && p.account().as_ref().and_then(claude::identity) == active_id
        })
        .map(|(name, _)| name)
        .ok_or_else(|| match active {
            Some(a) => format!(
                "the active login ({}) is not saved in ccs",
                claude::email(&a)
            ),
            None => "no account is logged in".into(),
        })
}

fn add(ctx: &Ctx, name: &str, login_args: &[String]) -> Result<String, String> {
    check_name(name)?;
    let dir = ctx.ccs_home.join(name);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let status = Command::new("claude")
        .args(["auth", "login"])
        .args(login_args)
        .env("CLAUDE_CONFIG_DIR", &dir)
        .env_remove("CLAUDE_SECURESTORAGE_CONFIG_DIR")
        .status()
        .map_err(|e| format!("run `claude auth login`: {e}"))?;
    if !status.success() {
        return Err("`claude auth login` did not finish".into());
    }
    let profile = Profile::config_dir(&dir);
    let account = profile
        .account()
        .ok_or("login finished but no account was saved")?;
    if ctx.patient.read(&profile.service)?.is_none() {
        return Err(format!("login finished but {} is empty", profile.service));
    }
    let id = claude::identity(&account);
    for (other, p) in accounts(ctx) {
        if other != name && p.account().as_ref().and_then(claude::identity) == id {
            eprintln!("note: {other:?} is the same account");
        }
    }
    Ok(format!("added {name} ({})", claude::email(&account)))
}

fn lock_path(p: &Profile, suffix: &str) -> PathBuf {
    let mut s = p.home.clone().into_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Claude Code's locks on the default profile, in the order its token refresh
/// takes them: new lock, legacy lock, config lock. Every ccs command that
/// changes tokens or profiles holds them, so ccs commands never interleave.
fn default_locks(default: &Profile) -> Result<[Lock; 3], String> {
    std::fs::create_dir_all(&default.home)
        .map_err(|e| format!("create {}: {e}", default.home.display()))?;
    Ok([
        Lock::acquire(
            &default.home.join(".oauth_refresh.lock"),
            CREDENTIAL_STALE,
            LOCK_TIMEOUT,
        )?,
        Lock::acquire(&lock_path(default, ".lock"), CREDENTIAL_STALE, LOCK_TIMEOUT)?,
        Lock::acquire(
            &lock_path(default, ".json.lock"),
            CONFIG_STALE,
            LOCK_TIMEOUT,
        )?,
    ])
}

fn switch(ctx: &Ctx, name: &str) -> Result<String, String> {
    let target = find(ctx, name)?;
    let account = target
        .account()
        .ok_or(format!("{name:?} is not logged in, run `ccs add {name}`"))?;
    let default = Profile::default_profile(&ctx.home);

    // A locked Keychain shows an unlock dialog on the first read. Let that
    // happen now, before we hold locks that Claude Code waits on.
    ctx.patient.read(&default.service)?;

    let _locks = default_locks(&default)?;

    // Read the active state only under the locks, so a concurrent switch or
    // refresh cannot pair one account's identity with another's token.
    let active = default.account();
    let active_id = active.as_ref().and_then(claude::identity);
    // A switch that failed and could not roll back leaves this marker. The
    // default token may then belong to another account than ~/.claude.json
    // names, so it is neither saved back nor trusted as "already on". It sits
    // next to the default profile, so every CCS_HOME sees it.
    let marker = default.home.join(".ccs-switching");
    let unsure = marker.exists();
    if unsure {
        eprintln!("repairing an unfinished switch");
    } else if active_id.is_some() && active_id == claude::identity(&account) {
        return Ok(format!("already on {name} ({})", claude::email(&account)));
    }
    let target_credential = ctx
        .store
        .read(&target.service)?
        .ok_or(format!("{name:?} has no saved token, run `ccs add {name}`"))?;
    let current = ctx.store.read(&default.service)?;

    // The token's owner is unknown, but it may be the only valid copy of one,
    // so keep it before it is overwritten.
    if let Some(current) = current
        .as_deref()
        .filter(|c| unsure && claude::has_oauth(c))
    {
        ctx.store.write(RECOVERY_SERVICE, current)?;
        eprintln!("kept the previous token in the Keychain item {RECOVERY_SERVICE:?}");
    }

    // The active session rotates its refresh token, which voids the copy we
    // saved. Store the rotated token back before we overwrite it. An item with
    // only MCP logins holds no Claude login to lose.
    if let Some(current) = current
        .as_deref()
        .filter(|c| !unsure && claude::has_oauth(c))
    {
        let owners: Vec<_> = accounts(ctx)
            .into_iter()
            .filter(|(_, p)| {
                active_id.is_some() && p.account().as_ref().and_then(claude::identity) == active_id
            })
            .collect();
        if owners.is_empty() {
            let email = active.as_ref().map_or("an unknown account", claude::email);
            return Err(format!(
                "the active login ({email}) is not saved in ccs, \
                 switching would log it out; add it first with `ccs add <name>`"
            ));
        }
        for (other, p) in owners {
            let saved = ctx.store.read(&p.service)?;
            if saved.as_deref().map_or(0, claude::expires_at) < claude::expires_at(current) {
                ctx.store.write(
                    &p.service,
                    &claude::splice_oauth(saved.as_deref(), current)?,
                )?;
                eprintln!("saved the latest token of {other}");
            }
        }
    }

    let body = std::fs::read_to_string(&default.config)
        .map_err(|e| format!("read {}: {e}", default.config.display()))?;
    let new_body = claude::splice_account(&body, &account)?;
    let new_credential = claude::splice_oauth(current.as_deref(), &target_credential)?;

    std::fs::write(&marker, format!("to {name}\n"))
        .map_err(|e| format!("write {}: {e}", marker.display()))?;

    // Token and identity must name the same account. If either write fails,
    // put the old token back; the config is replaced last and atomically.
    let applied = ctx
        .store
        .write(&default.service, &new_credential)
        .and_then(|()| claude::write_atomic(&default.config, &new_body));
    if let Err(e) = applied {
        let restored = match current.as_deref() {
            Some(c) => ctx.store.write(&default.service, c),
            None => ctx.store.delete(&default.service),
        }
        // A rollback write that failed may still have left the old value,
        // for example when neither write reached the Keychain.
        .or_else(|r| match ctx.store.read(&default.service) {
            Ok(now) if now == current => Ok(()),
            _ => Err(r),
        });
        return Err(match restored {
            Ok(()) => {
                // Back to the state before this switch, which was sure unless
                // the marker was already there.
                if !unsure {
                    let _ = std::fs::remove_file(&marker);
                }
                format!("{e}; the previous login is restored")
            }
            Err(r) => format!(
                "{e}; restoring the previous login also failed: {r}; \
                 run `ccs <name>` again to repair"
            ),
        });
    }
    std::fs::remove_file(&marker).map_err(|e| {
        format!(
            "switched to {name}, but could not remove {}: {e}",
            marker.display()
        )
    })?;

    Ok(format!(
        "switched to {name} ({})\nrestart running Claude Code sessions to use it",
        claude::email(&account)
    ))
}

/// The Keychain item is named after the profile path, so it moves with the
/// directory. The new item is written first and the old one deleted last, so a
/// failure in between leaves the old name working. A session still running
/// in the old path would write its next token to the old item, so rename
/// refuses while one runs.
fn rename(ctx: &Ctx, old: &str, new: &str) -> Result<String, String> {
    check_name(new)?;
    // Let a Keychain unlock dialog happen before we hold locks.
    ctx.patient.read(&find(ctx, old)?.service)?;
    let _locks = default_locks(&Profile::default_profile(&ctx.home))?;

    let from = find(ctx, old)?;
    let dir = ctx.ccs_home.join(new);
    if std::fs::symlink_metadata(&dir).is_ok() {
        return Err(format!("{new:?} already exists"));
    }
    if let Some(pid) = live_sessions(&from.home)
        .first()
        .or(config_dir_sessions(&from.home).first())
    {
        return Err(format!(
            "a `ccs run {old}` session (pid {pid}) still runs, close it first"
        ));
    }
    let to = Profile::config_dir(&dir);
    // The item name holds only 32 bits of the path hash.
    let taken = to.service == from.service
        || accounts(ctx).iter().any(|(_, p)| p.service == to.service)
        || ctx.store.read(&to.service)?.is_some();
    if taken {
        return Err(format!(
            "the Keychain item for {new:?} is in use, pick another name"
        ));
    }
    let credential = ctx.store.read(&from.service)?;
    if let Some(c) = &credential {
        ctx.store.write(&to.service, c)?;
    }
    if let Err(e) = std::fs::rename(&from.home, &dir) {
        if credential.is_some() {
            let _ = ctx.store.delete(&to.service);
        }
        return Err(format!("rename {}: {e}", from.home.display()));
    }
    // The rename is done. A leftover old item holds a copy, never the only one.
    if let Err(e) = ctx.store.delete(&from.service) {
        return Ok(format!(
            "renamed {old} to {new}\nnote: could not delete the old Keychain item {}: {e}",
            from.service
        ));
    }
    Ok(format!("renamed {old} to {new}"))
}

fn remove(ctx: &Ctx, name: &str) -> Result<String, String> {
    ctx.patient.read(&find(ctx, name)?.service)?;
    // Under the same locks as rename, so a rename never moves a token into a
    // name whose pending delete would then remove it.
    let _locks = default_locks(&Profile::default_profile(&ctx.home))?;
    let profile = find(ctx, name)?;
    // Delete the directory first: a directory without a token would still
    // list as an account, a leftover Keychain item is invisible.
    std::fs::remove_dir_all(&profile.home)
        .map_err(|e| format!("remove {}: {e}", profile.home.display()))?;
    ctx.store.delete(&profile.service)?;
    Ok(format!("removed {name}"))
}

#[cfg(test)]
mod tests;
