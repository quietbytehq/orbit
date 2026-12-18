//! "Copy details" for sign-in problems: a plain-text report a person can paste into a bug report.
//!
//! It holds what a maintainer needs to see where a sign-in stopped (versions, system, the steps
//! reached, the error) and nothing personal: no tokens, no sign-in links, no answers, no storage
//! names and no file names. Lines from rclone's log are filtered to sign-in lines and cleaned.

use super::oauth::AttemptRecord;
use crate::rclone::RcClient;
use serde_json::json;
use std::path::Path;

/// How much of the end of rclone's log to look through.
const LOG_TAIL_BYTES: u64 = 512 * 1024;
const MAX_LOG_LINES: usize = 40;

/// Builds the report. Everything that can fail is reported as "unknown" instead.
pub async fn report(
    orbit_version: &str,
    client: Option<&RcClient>,
    attempt: Option<AttemptRecord>,
    rclone_log: &Path,
) -> String {
    let rclone_version = match client {
        Some(client) => client
            .call_value("core/version", &json!({}))
            .await
            .ok()
            .and_then(|v| v["version"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown (no answer)".to_owned()),
        None => "not running".to_owned(),
    };
    let drives = match client {
        Some(client) => crate::mounts::list(client)
            .await
            .map(|mounts| mounts.into_iter().map(|m| m.mount_point).collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let home = home_dir();
    let log_lines = read_tail(rclone_log)
        .map(|tail| sign_in_log_lines(&tail, home.as_deref()))
        .unwrap_or_default();
    format_report(&Facts {
        orbit_version: orbit_version.to_owned(),
        system: system_description(),
        rclone_version,
        attempt,
        drives: drives.iter().map(|d| redact(d, home.as_deref())).collect(),
        winfsp: format!("{:?}", crate::mounts::winfsp_status()),
        log_lines,
    })
}

struct Facts {
    orbit_version: String,
    system: String,
    rclone_version: String,
    attempt: Option<AttemptRecord>,
    drives: Vec<String>,
    winfsp: String,
    log_lines: Vec<String>,
}

fn format_report(facts: &Facts) -> String {
    let mut out = String::new();
    out.push_str("Orbit sign-in report\n");
    out.push_str(&format!("Orbit: {}\n", facts.orbit_version));
    out.push_str(&format!("System: {}\n", facts.system));
    out.push_str(&format!("rclone: {}\n", facts.rclone_version));
    match &facts.attempt {
        Some(attempt) => {
            let started: chrono::DateTime<chrono::Utc> = attempt.started.into();
            out.push_str(&format!("Service: {}\n", attempt.service));
            out.push_str(&format!(
                "Started: {} UTC\n",
                started.format("%Y-%m-%d %H:%M:%S")
            ));
            out.push_str("Steps:\n");
            if attempt.steps.is_empty() {
                out.push_str("  (none: rclone never reported the sign-in page)\n");
            }
            for (secs, step) in &attempt.steps {
                out.push_str(&format!("  {secs:>4}s  {step}\n"));
            }
            out.push_str(&format!(
                "Outcome: {}\n",
                attempt.outcome.as_deref().unwrap_or("still running")
            ));
        }
        None => out.push_str("Sign-in: none since Orbit started\n"),
    }
    out.push_str(&format!("WinFsp: {}\n", facts.winfsp));
    if facts.drives.is_empty() {
        out.push_str("Drives shown: none\n");
    } else {
        out.push_str(&format!("Drives shown: {}\n", facts.drives.join(", ")));
    }
    out.push_str("rclone log (sign-in lines only):\n");
    if facts.log_lines.is_empty() {
        out.push_str("  (none)\n");
    }
    for line in &facts.log_lines {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Lines about signing in, cleaned, newest last.
fn sign_in_log_lines(log: &str, home: Option<&str>) -> Vec<String> {
    const TOPICS: &[&str] = &[
        "oauth",
        "token",
        "authoriz",
        "53682",
        "browser",
        "redirect",
        "got code",
        "waiting for code",
        "config/create",
        "onedrive",
        "sharepoint",
        "graph.microsoft",
        "googleapis",
        "rate limit",
        "rate_limit",
    ];
    let mut lines: Vec<String> = log
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            TOPICS.iter().any(|t| lower.contains(t)) && !holds_secret(&lower)
        })
        .map(|line| redact(line, home))
        .collect();
    let skip = lines.len().saturating_sub(MAX_LOG_LINES);
    lines.drain(..skip);
    lines
}

/// Lines that might carry a token or secret are dropped whole.
fn holds_secret(lower: &str) -> bool {
    [
        "access_token",
        "refresh_token",
        "client_secret",
        "\"token\"",
        "token = {",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Cuts the query part off links (it can hold sign-in codes) and replaces the home folder with ~.
fn redact(line: &str, home: Option<&str>) -> String {
    let mut out = String::with_capacity(line.len());
    for (i, word) in line.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if let Some(q) = word.find('?').filter(|_| word.contains("://")) {
            out.push_str(&word[..q]);
            out.push_str("?…");
            continue;
        }
        out.push_str(word);
    }
    match home {
        Some(home) if home.len() > 1 => {
            let mut cleaned = out.replace(home, "~");
            let alt = home.replace('\\', "/");
            if alt != home {
                cleaned = cleaned.replace(&alt, "~");
            }
            cleaned
        }
        _ => out,
    }
}

fn read_tail(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL_BYTES)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn home_dir() -> Option<String> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .filter(|h| !h.is_empty())
}

fn system_description() -> String {
    format!("{} ({})", os_name(), std::env::consts::ARCH)
}

#[cfg(target_os = "linux")]
fn os_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_owned())
        })
        .map(|name| format!("Linux, {name}"))
        .unwrap_or_else(|| "Linux".to_owned())
}

#[cfg(windows)]
fn os_name() -> String {
    use winreg::RegKey;
    use winreg::enums::HKEY_LOCAL_MACHINE;
    let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion")
    else {
        return "Windows".to_owned();
    };
    let product: String = key
        .get_value("ProductName")
        .unwrap_or_else(|_| "Windows".into());
    let release: String = key.get_value("DisplayVersion").unwrap_or_default();
    let build: String = key.get_value("CurrentBuild").unwrap_or_default();
    windows_name(&product, &release, &build)
}

/// Windows 11 still says "Windows 10" in ProductName; the build number tells them apart.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_name(product: &str, release: &str, build: &str) -> String {
    let is_11 = build.parse::<u32>().map(|b| b >= 22000).unwrap_or(false);
    let product = if is_11 {
        product.replace("Windows 10", "Windows 11")
    } else {
        product.to_owned()
    };
    let mut name = product;
    if !release.is_empty() {
        name.push_str(&format!(" {release}"));
    }
    if !build.is_empty() {
        name.push_str(&format!(" (build {build})"));
    }
    name
}

#[cfg(not(any(windows, target_os = "linux")))]
fn os_name() -> String {
    std::env::consts::OS.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_lose_their_query_and_home_becomes_tilde() {
        let line =
            "NOTICE: Please go to the following link: http://127.0.0.1:53682/auth?state=abc123 now";
        assert_eq!(
            redact(line, None),
            "NOTICE: Please go to the following link: http://127.0.0.1:53682/auth?… now"
        );
        assert_eq!(
            redact("mounted on /home/faisal/Orbit/Work", Some("/home/faisal")),
            "mounted on ~/Orbit/Work"
        );
        assert_eq!(
            redact(
                r"C:\Users\Faisal\AppData\x and C:/Users/Faisal/y",
                Some(r"C:\Users\Faisal")
            ),
            r"~\AppData\x and ~/y"
        );
    }

    #[test]
    fn only_sign_in_lines_are_kept_and_secrets_dropped() {
        let log = "\
2026/12/18 10:00:00 INFO  : holiday.jpg: Copied (new)
2026/12/18 10:00:01 NOTICE: If your browser doesn't open automatically go to the following link: http://127.0.0.1:53682/auth?state=s
2026/12/18 10:00:02 NOTICE: Waiting for code...
2026/12/18 10:00:30 NOTICE: Got code
2026/12/18 10:00:31 DEBUG : token = {\"access_token\":\"ya29.secret\"}
2026/12/18 10:00:40 ERROR : failed to get token: Post \"https://login.microsoftonline.com/common/oauth2/v2.0/token\": dial tcp: i/o timeout";
        let lines = sign_in_log_lines(log, None);
        assert_eq!(lines.len(), 4, "{lines:#?}");
        assert!(lines.iter().all(|l| !l.contains("holiday.jpg")));
        assert!(lines.iter().all(|l| !l.contains("ya29")));
        assert!(lines[0].ends_with("/auth?…"));
        assert!(lines[3].contains("failed to get token"));
    }

    #[test]
    fn report_lists_steps_and_outcome() {
        let sessions = super::super::oauth::SignInSessions::default();
        sessions.record_start("onedrive");
        sessions.record_step("waiting for the browser sign-in");
        sessions.record_step("browser sign-in finished; finishing setup");
        sessions.record_outcome("Signed in, but setup did not finish");
        let text = format_report(&Facts {
            orbit_version: "1.0.3".into(),
            system: "Windows 11 23H2 (build 22631) (x86_64)".into(),
            rclone_version: "v1.75.1".into(),
            attempt: sessions.last_attempt(),
            drives: vec!["O:".into()],
            winfsp: "Installed".into(),
            log_lines: vec!["NOTICE: Got code".into()],
        });
        assert!(text.contains("Orbit: 1.0.3"));
        assert!(text.contains("Service: onedrive"));
        assert!(text.contains("browser sign-in finished; finishing setup"));
        assert!(text.contains("Outcome: after"));
        assert!(text.contains("Drives shown: O:"));
        assert!(text.contains("  NOTICE: Got code"));
    }

    #[test]
    fn windows_11_is_named_from_the_build() {
        assert_eq!(
            windows_name("Windows 10 Pro", "23H2", "22631"),
            "Windows 11 Pro 23H2 (build 22631)"
        );
        assert_eq!(
            windows_name("Windows 10 Pro", "22H2", "19045"),
            "Windows 10 Pro 22H2 (build 19045)"
        );
    }
}
