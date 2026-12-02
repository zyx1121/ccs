//! Plan usage of an account, from the endpoint Claude Code's `/usage` reads.
//! The endpoint is not documented, so every field is optional.

use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

const URL: &str = "https://api.anthropic.com/api/oauth/usage";
const BETA: &str = "oauth-2025-04-20";

/// One limit window: percent used and when it resets.
#[derive(Debug, PartialEq)]
pub struct Window {
    pub percent: f64,
    pub resets_at: Option<String>,
}

#[derive(Debug, PartialEq)]
pub struct Usage {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

/// The access token of a stored credential, if it has not expired.
pub fn access_token(credential: &str, now_ms: i64) -> Result<String, &'static str> {
    let v: Value = serde_json::from_str(credential).map_err(|_| "bad token")?;
    let oauth = v.get("claudeAiOauth").ok_or("no token")?;
    let expires = oauth.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
    if expires <= now_ms {
        return Err("token expired");
    }
    let token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .ok_or("no token")?;
    // The token goes into a curl config line. Allow only token characters,
    // so a quote or newline cannot add a curl option.
    let ok = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b));
    if ok {
        Ok(token.to_string())
    } else {
        Err("bad token")
    }
}

/// Ask the endpoint. The token goes to curl on stdin, never in argv.
pub fn fetch(token: &str) -> Result<Usage, String> {
    let mut child = Command::new("/usr/bin/curl")
        // -q must come first: it keeps ~/.curlrc, which may turn on tracing,
        // from touching a request that carries a token.
        .args([
            "-q",
            "-sS",
            "--fail-with-body",
            "--max-time",
            "10",
            "-K",
            "-",
            URL,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("run curl: {e}"))?;
    let config = format!(
        "header = \"Authorization: Bearer {token}\"\nheader = \"anthropic-beta: {BETA}\"\n"
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(config.as_bytes())
        .map_err(|e| format!("write to curl: {e}"))?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let body = String::from_utf8_lossy(&out.stdout);
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "usage request failed: {} {}",
            err.trim(),
            body.trim()
        ));
    }
    parse(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse(body: &str) -> Result<Usage, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("parse usage: {e}"))?;
    let window = |key: &str| {
        let w = v.get(key)?;
        Some(Window {
            percent: w.get("utilization")?.as_f64()?,
            resets_at: w
                .get("resets_at")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    };
    Ok(Usage {
        five_hour: window("five_hour"),
        seven_day: window("seven_day"),
    })
}

/// `42%` with the reset time in local time, or `-` when there is no window.
pub fn show(w: &Option<Window>) -> String {
    match w {
        None => "-".into(),
        Some(w) => match w.resets_at.as_deref().and_then(local_time) {
            Some(t) => format!("{:.0}% (resets {t})", w.percent),
            None => format!("{:.0}%", w.percent),
        },
    }
}

/// `12-03 14:00` in local time. The epoch is computed here, then /bin/date
/// formats it, so we need no time crate.
fn local_time(rfc3339: &str) -> Option<String> {
    let epoch = epoch_seconds(rfc3339)?;
    let out = Command::new("/bin/date")
        .args(["-r", &epoch.to_string(), "+%m-%d %H:%M"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Seconds since 1970 of `YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`.
fn epoch_seconds(s: &str) -> Option<i64> {
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, min, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let offset = if s.ends_with('Z') {
        0
    } else {
        let z = s.len().checked_sub(6)?;
        let sign = match s.get(z..z + 1)? {
            "+" => 1,
            "-" => -1,
            _ => return None,
        };
        sign * (num(z + 1..z + 3)? * 3600 + num(z + 4..z + 6)? * 60)
    };
    // Days from civil, after Howard Hinnant.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + min * 60 + sec - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reads_both_windows() {
        let body = r#"{"five_hour":{"utilization":8.0,"resets_at":"2026-12-02T15:00:00.123+00:00"},
            "seven_day":{"utilization":77,"resets_at":null},"extra":{}}"#;
        let u = parse(body).unwrap();
        assert_eq!(u.five_hour.as_ref().unwrap().percent, 8.0);
        assert_eq!(u.seven_day.as_ref().unwrap().resets_at, None);
        assert_eq!(show(&u.seven_day), "77%");
        assert!(
            show(&u.five_hour).starts_with("8% (resets 12-0"),
            "{}",
            show(&u.five_hour)
        );
        assert_eq!(
            parse("{}").unwrap(),
            Usage {
                five_hour: None,
                seven_day: None
            }
        );
    }

    #[test]
    fn epoch_handles_zones_and_fractions() {
        assert_eq!(epoch_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            epoch_seconds("2026-12-02T15:00:00.123+00:00"),
            Some(1796223600)
        );
        assert_eq!(epoch_seconds("2026-12-02T23:00:00+08:00"), Some(1796223600));
        assert_eq!(epoch_seconds("nope"), None);
    }

    #[test]
    fn access_token_skips_expired_ones() {
        let c = r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":100}}"#;
        assert_eq!(access_token(c, 50).unwrap(), "t");
        assert_eq!(access_token(c, 100), Err("token expired"));
        assert_eq!(access_token("{}", 0), Err("no token"));
        let evil = r#"{"claudeAiOauth":{"accessToken":"t\"\nverbose","expiresAt":100}}"#;
        assert_eq!(access_token(evil, 50), Err("bad token"));
    }
}
