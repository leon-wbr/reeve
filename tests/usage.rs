//! `reeve usage` against a fake `codex app-server` on PATH and a Claude statusline snapshot.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn executable(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A `codex` that answers `app-server` like Codex 0.166 does: it reads requests on stdin and
/// answers `account/rateLimits/read` (id 2) once `initialize` came first. It logs its arguments.
fn fake_codex(dir: &Path, five: u64, week: u64) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let reset = now() + 3600;
    executable(
        &bin.join("codex"),
        &format!(
            "echo \"$*\" >> {log}\n\
             [ \"$1\" = app-server ] || exit 2\n\
             while read -r line; do\n\
               case \"$line\" in\n\
                 *'\"method\":\"initialize\"'*) echo '{{\"id\":1,\"result\":{{}}}}' ;;\n\
                 *'account/rateLimits/read'*) echo '{{\"id\":2,\"result\":{{\"rateLimits\":{{\"limitId\":\"codex\",\"primary\":{{\"usedPercent\":{five},\"windowDurationMins\":300,\"resetsAt\":{reset}}},\"secondary\":{{\"usedPercent\":{week},\"windowDurationMins\":10080,\"resetsAt\":{reset}}},\"planType\":\"plus\"}}}}}}' ;;\n\
               esac\n\
             done",
            log = dir.join("codex.log").display()
        ),
    );
}

fn reeve(dir: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    reeve_env(dir, args, stdin, &[])
}

fn reeve_env(dir: &Path, args: &[&str], stdin: Option<&str>, envs: &[(&str, &str)]) -> Output {
    // No Keychain key unless a test plants a fake `security`: the real one on /usr/bin would
    // find this machine's key and reach the network, making the other tests leave their lane.
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let security = bin.join("security");
    if !security.exists() {
        executable(&security, "exit 1");
    }
    let mut c = Command::new(env!("CARGO_BIN_EXE_reeve"));
    c.args(args)
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", dir.join("bin").display()),
        )
        .env("HOME", dir.join("home"))
        .env("XDG_STATE_HOME", dir.join("state"));
    for (k, v) in envs {
        c.env(k, v);
    }
    c.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    if let Some(s) = stdin {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Obviously fake: a key-shaped string that is no one's key, for the env/Keychain tests.
const FAKE_KEY: &str = "test-fake-openrouter-key";

/// A `curl` that saves its arguments and stdin (where the Authorization header must arrive,
/// never in the arguments), then answers `body` with the HTTP status the way `curl -w` appends
/// it after a newline.
fn fake_curl(dir: &Path, body: &str, code: u32) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(dir.join("curl-body.json"), body).unwrap();
    executable(
        &bin.join("curl"),
        &format!(
            "echo \"$@\" > {args}\n\
             cat > {stdin}\n\
             cat {body}\n\
             printf '\\n{code}'",
            args = dir.join("curl.args").display(),
            stdin = dir.join("curl.stdin").display(),
            body = dir.join("curl-body.json").display(),
        ),
    );
}

const PAID_KEY_REPLY: &str = r#"{"data":{"is_free_tier":false,"limit":50,"limit_remaining":50,"limit_reset":"monthly","usage":0,"usage_daily":0,"usage_weekly":0,"usage_monthly":0,"free_model_daily_requests":{"used":68,"limit":1000,"remaining":932}}}"#;

/// Writes `$XDG_CONFIG_HOME/reeve/config.json` under `dir/config` and returns the file's path
/// plus the config home to pass as `XDG_CONFIG_HOME`.
fn write_config(dir: &Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("config/reeve/config.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    path
}

#[cfg(unix)]
fn set_config_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_config_mode(_path: &Path, _mode: u32) {}

#[test]
fn record_then_usage_prints_a_line_per_agent_and_json_for_scripts() {
    let t = tempfile::tempdir().unwrap();
    fake_codex(t.path(), 12, 40);
    let reset = now() + 7200;
    let payload = format!(
        r#"{{"model":{{"display_name":"Opus"}},"rate_limits":{{"five_hour":{{"used_percentage":34,"resets_at":{reset}}},"seven_day":{{"used_percentage":89,"resets_at":{reset}}}}}}}"#
    );
    let rec = reeve(t.path(), &["usage", "record"], Some(&payload));
    assert!(rec.status.success(), "{rec:?}");
    assert_eq!(out(&rec), "", "the statusline prints its own line");

    let o = reeve(t.path(), &["usage"], None);
    assert!(o.status.success(), "{o:?}");
    let text = out(&o);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[0].starts_with("claude") && lines[0].contains("5h 34%"),
        "{text}"
    );
    assert!(
        lines[0].contains("week 89%") && lines[0].contains("resets in"),
        "{text}"
    );
    assert!(
        lines[1].starts_with("codex") && lines[1].contains("5h 12%"),
        "{text}"
    );
    assert!(lines[1].contains("week 40%"), "{text}");
    let log = std::fs::read_to_string(t.path().join("codex.log")).unwrap();
    assert_eq!(log.trim(), "app-server");

    let j = reeve(t.path(), &["usage", "--json"], None);
    let v: Value = serde_json::from_slice(&j.stdout).unwrap();
    let percent = |agent: &Value, window: &str| {
        agent["windows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["window"] == window)
            .map(|w| w["percent"].clone())
            .unwrap_or(Value::Null)
    };
    assert_eq!(v[0]["agent"], "claude");
    assert_eq!(percent(&v[0], "session"), 34.0);
    assert_eq!(percent(&v[0], "weekly"), 89.0);
    assert_eq!(v[1]["agent"], "codex");
    assert_eq!(percent(&v[1], "weekly"), 40.0);
    assert!(v[1]["read_at"].as_str().unwrap().ends_with('Z'));
}

#[test]
fn max_exits_non_zero_only_when_a_window_is_over_it() {
    let t = tempfile::tempdir().unwrap();
    fake_codex(t.path(), 12, 40);
    let under = reeve(
        t.path(),
        &["usage", "--agent", "codex", "--max", "50"],
        None,
    );
    assert_eq!(under.status.code(), Some(0), "{under:?}");
    let over = reeve(
        t.path(),
        &["usage", "--agent", "codex", "--max", "30"],
        None,
    );
    assert_eq!(over.status.code(), Some(1), "{over:?}");
    assert!(out(&over).contains("week 40%"));
    assert!(String::from_utf8_lossy(&over.stderr).contains("codex weekly 40% is over 30%"));
}

#[test]
fn what_cannot_be_read_is_unknown_with_its_reason_and_still_exits_0() {
    let t = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(t.path().join("bin")).unwrap();
    let o = reeve(t.path(), &["usage", "--max", "10"], None);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("claude  unknown: no statusline snapshot"),
        "{text}"
    );
    assert!(text.contains("reeve usage record"), "{text}");
    assert!(
        text.contains("codex   unknown: codex is not on PATH"),
        "{text}"
    );
}

#[test]
fn no_openrouter_key_means_no_openrouter_row() {
    let t = tempfile::tempdir().unwrap();
    fake_codex(t.path(), 12, 40);
    let o = reeve(t.path(), &["usage"], None);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(!text.contains("openrouter"), "{text}");
}

#[test]
fn openrouter_row_reads_the_env_key_and_never_puts_it_in_curls_argv() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(t.path(), PAID_KEY_REPLY, 200);
    let o = reeve_env(
        t.path(),
        &["usage"],
        None,
        &[("OPENROUTER_API_KEY", FAKE_KEY)],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("openrouter  plan credits  free 68/1000 today, resets in "),
        "{text}"
    );
    assert!(
        text.contains("  $0.00 of $50/month  via env  read now"),
        "{text}"
    );
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(!text.contains(FAKE_KEY), "{text}");
    assert!(!stderr.contains(FAKE_KEY), "{stderr}");
    let args = std::fs::read_to_string(t.path().join("curl.args")).unwrap();
    assert!(!args.contains(FAKE_KEY), "key in curl argv: {args}");
    assert!(args.contains("-H @-"), "header not read from stdin: {args}");
    let sent = std::fs::read_to_string(t.path().join("curl.stdin")).unwrap();
    assert!(
        sent.contains(&format!("Authorization: Bearer {FAKE_KEY}")),
        "{sent}"
    );

    let j = reeve_env(
        t.path(),
        &["usage", "--json"],
        None,
        &[("OPENROUTER_API_KEY", FAKE_KEY)],
    );
    assert_eq!(j.status.code(), Some(0), "{j:?}");
    assert!(!String::from_utf8_lossy(&j.stdout).contains(FAKE_KEY));
    let v: Value = serde_json::from_slice(&j.stdout).unwrap();
    let or = v
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["agent"] == "openrouter")
        .unwrap_or_else(|| panic!("no openrouter reading in {v}"));
    assert_eq!(or["plan"], "credits");
    assert_eq!(or["key_source"], "env");
    assert_eq!(or["free_today"]["used"], 68);
    assert_eq!(or["free_today"]["limit"], 1000);
    assert!(
        or["free_today"]["resets_at"]
            .as_str()
            .unwrap_or_default()
            .ends_with('Z'),
        "{or}"
    );
    assert_eq!(or["monthly_spend"]["usage_usd"], 0.0);
    assert_eq!(or["monthly_spend"]["limit_usd"], 50.0);
}

#[cfg(target_os = "macos")]
#[test]
fn openrouter_row_reads_the_keychain_key_when_the_env_is_unset() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(t.path(), PAID_KEY_REPLY, 200);
    // A fake `security` holding the fake key; reeve_env leaves a planted one alone.
    executable(
        &t.path().join("bin/security"),
        &format!("printf '%s\\n' '{FAKE_KEY}'"),
    );
    let o = reeve(t.path(), &["usage"], None);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("openrouter  plan credits  free 68/1000 today"),
        "{text}"
    );
    assert!(text.contains("via keychain"), "{text}");
    assert!(!text.contains(FAKE_KEY), "{text}");
    let args = std::fs::read_to_string(t.path().join("curl.args")).unwrap();
    assert!(!args.contains(FAKE_KEY), "key in curl argv: {args}");
    let sent = std::fs::read_to_string(t.path().join("curl.stdin")).unwrap();
    assert!(
        sent.contains(&format!("Authorization: Bearer {FAKE_KEY}")),
        "{sent}"
    );
}

#[test]
fn openrouter_http_error_is_unknown_and_leaks_no_key() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(
        t.path(),
        r#"{"error":{"message":"Invalid API key","code":401}}"#,
        401,
    );
    let o = reeve_env(
        t.path(),
        &["usage"],
        None,
        &[("OPENROUTER_API_KEY", FAKE_KEY)],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("openrouter  unknown: HTTP 401: Invalid API key"),
        "{text}"
    );
    assert!(!text.contains(FAKE_KEY), "{text}");
    assert!(!String::from_utf8_lossy(&o.stderr).contains(FAKE_KEY));
    let args = std::fs::read_to_string(t.path().join("curl.args")).unwrap();
    assert!(!args.contains(FAKE_KEY), "key in curl argv: {args}");
}

#[test]
fn openrouter_row_reads_a_literal_key_from_the_config_file() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(t.path(), PAID_KEY_REPLY, 200);
    let path = write_config(
        t.path(),
        &serde_json::json!({"openrouter": {"key": FAKE_KEY}}).to_string(),
    );
    set_config_mode(&path, 0o600);
    let cfg_home = t.path().join("config").display().to_string();
    let o = reeve_env(
        t.path(),
        &["usage"],
        None,
        &[("XDG_CONFIG_HOME", &cfg_home)],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("openrouter  plan credits  free 68/1000 today, resets in "),
        "{text}"
    );
    assert!(text.contains("via config"), "{text}");
    assert!(!text.contains(FAKE_KEY), "{text}");
    assert!(!String::from_utf8_lossy(&o.stderr).contains(FAKE_KEY));
    let sent = std::fs::read_to_string(t.path().join("curl.stdin")).unwrap();
    assert!(
        sent.contains(&format!("Authorization: Bearer {FAKE_KEY}")),
        "{sent}"
    );
}

#[test]
fn openrouter_row_reads_the_key_from_the_config_key_command() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(t.path(), PAID_KEY_REPLY, 200);
    let command = format!("printf '%s\\n' '{FAKE_KEY}'");
    write_config(
        t.path(),
        &serde_json::json!({"openrouter": {"key_command": command}}).to_string(),
    );
    let cfg_home = t.path().join("config").display().to_string();
    let o = reeve_env(
        t.path(),
        &["usage"],
        None,
        &[("XDG_CONFIG_HOME", &cfg_home)],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("openrouter  plan credits  free 68/1000 today, resets in "),
        "{text}"
    );
    assert!(text.contains("via command"), "{text}");
    assert!(!text.contains(FAKE_KEY), "{text}");
    assert!(!String::from_utf8_lossy(&o.stderr).contains(FAKE_KEY));
    let sent = std::fs::read_to_string(t.path().join("curl.stdin")).unwrap();
    assert!(
        sent.contains(&format!("Authorization: Bearer {FAKE_KEY}")),
        "{sent}"
    );
    let args = std::fs::read_to_string(t.path().join("curl.args")).unwrap();
    assert!(!args.contains(FAKE_KEY), "key in curl argv: {args}");
}

#[test]
fn a_failing_config_key_command_is_unknown_and_never_calls_openrouter() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(t.path(), PAID_KEY_REPLY, 200);
    write_config(
        t.path(),
        &serde_json::json!({"openrouter": {"key_command": "exit 3"}}).to_string(),
    );
    let cfg_home = t.path().join("config").display().to_string();
    let o = reeve_env(
        t.path(),
        &["usage"],
        None,
        &[("XDG_CONFIG_HOME", &cfg_home)],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("openrouter  unknown: key command failed: exit 3 (via command)"),
        "{text}"
    );
    assert!(
        !t.path().join("curl.args").exists(),
        "curl ran despite the failed key command"
    );
}

#[test]
fn the_env_key_wins_over_the_config_key_and_command() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(t.path(), PAID_KEY_REPLY, 200);
    let other = "test-other-fake-key";
    let path = write_config(
        t.path(),
        &serde_json::json!({"openrouter": {"key": other, "key_command": "exit 3"}}).to_string(),
    );
    set_config_mode(&path, 0o600);
    let cfg_home = t.path().join("config").display().to_string();
    let o = reeve_env(
        t.path(),
        &["usage"],
        None,
        &[
            ("OPENROUTER_API_KEY", FAKE_KEY),
            ("XDG_CONFIG_HOME", &cfg_home),
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("openrouter  plan credits  free 68/1000 today, resets in "),
        "{text}"
    );
    assert!(text.contains("via env"), "{text}");
    let sent = std::fs::read_to_string(t.path().join("curl.stdin")).unwrap();
    assert!(
        sent.contains(&format!("Authorization: Bearer {FAKE_KEY}")),
        "{sent}"
    );
    assert!(!sent.contains(other), "{sent}");
}

#[cfg(unix)]
#[test]
fn a_group_readable_config_with_a_literal_key_warns_on_stderr_without_the_key() {
    let t = tempfile::tempdir().unwrap();
    fake_curl(t.path(), PAID_KEY_REPLY, 200);
    let path = write_config(
        t.path(),
        &serde_json::json!({"openrouter": {"key": FAKE_KEY}}).to_string(),
    );
    set_config_mode(&path, 0o644);
    let cfg_home = t.path().join("config").display().to_string();
    let o = reeve_env(
        t.path(),
        &["usage"],
        None,
        &[("XDG_CONFIG_HOME", &cfg_home)],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(text.contains("openrouter  plan credits"), "{text}");
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(stderr.contains("chmod 600"), "{stderr}");
    assert!(!stderr.contains(FAKE_KEY), "{stderr}");
    assert!(!text.contains(FAKE_KEY), "{text}");
}
