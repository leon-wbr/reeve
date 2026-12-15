//! `reeve allowance` and the allowance row of `reeve usage`, against fixture ledgers, seed
//! files and CSV spend logs under a temp state dir — no live state, config or keys (the keys
//! here are obviously fake strings, as in tests/usage.rs).

use serde_json::{Value, json};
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

/// `YYYY-MM-DDTHH:MM:SSZ` for an epoch time (Howard Hinnant's civil_from_days).
fn fmt_ts(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let t = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

fn reeve(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    // No Keychain key unless a test plants a fake `security`: the real one would find this
    // machine's key and reach the network (see tests/usage.rs).
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let security = bin.join("security");
    if !security.exists() {
        executable(&security, "exit 1");
    }
    let mut c = Command::new(env!("CARGO_BIN_EXE_reeve"));
    c.args(args)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", dir.join("home"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// A fixture spend log under the temp home: $999 before the anchor (ignored), then $30.00 at
/// anchor+1d and $10.50 an hour ago — $40.50 logged since an anchor two days ago.
fn write_log(dir: &Path) {
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let at = now();
    std::fs::write(
        home.join("learn.csv"),
        format!(
            "time,cost_usd,note\n\
             {},999.00,before the anchor\n\
             {},30.00,day after the anchor\n\
             {},10.50,recent\n",
            fmt_ts(at - 3 * 86_400),
            fmt_ts(at - 86_400),
            fmt_ts(at - 3600),
        ),
    )
    .unwrap();
}

fn allowance_value() -> Value {
    json!({
        "name": "anthropic-api",
        "label": "anthropic api",
        "provider": "anthropic",
        "amount_usd": 200,
        "period": "monthly",
        "next_reset": fmt_ts(now() + 11 * 86_400)[..10].to_string(),
        "anchors": [{"at": fmt_ts(now() - 2 * 86_400), "remaining_usd": 120.0, "source": "Fixture, Console"}],
        "spend_logs": [{"path": "~/learn.csv", "cost_column": "cost_usd", "time_column": "time"}],
        "planned": [{"what": "fixture-shader-learn", "budget_usd": 8.5}, {"what": "fixture-benchmark", "budget_usd": 1.5}],
        "drifts": []
    })
}

fn usage_dir(dir: &Path) -> std::path::PathBuf {
    let p = dir.join("state/reeve/usage");
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_ledger(dir: &Path) {
    write_log(dir);
    let v = json!({"v": 1, "allowances": [allowance_value()]});
    std::fs::write(
        usage_dir(dir).join("allowances.json"),
        serde_json::to_string_pretty(&v).unwrap(),
    )
    .unwrap();
}

fn write_seed(dir: &Path) {
    write_log(dir);
    let a = allowance_value();
    let seed = json!({
        "_doc": "Fixture seed with the live seed file's shape (fake values).",
        "allowance_usd": 200,
        "next_reset": fmt_ts(now() + 11 * 86_400)[..10].to_string(),
        "anchors": a["anchors"],
        "spend_logs": a["spend_logs"],
        "planned": a["planned"]
    });
    std::fs::write(
        usage_dir(dir).join("anthropic-allowance.json"),
        serde_json::to_string_pretty(&seed).unwrap(),
    )
    .unwrap();
}

/// A `curl` that records argv/stdin and answers the cost report (amounts are cents strings:
/// "4500" is $45.00) or, for anything else, an OpenRouter-shaped body.
fn fake_curl(dir: &Path) {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let anthropic = json!({"data": [{"results": [{"amount": "4500", "currency": "USD", "description": "fixture-model"}]}]});
    std::fs::write(dir.join("anthropic-body.json"), anthropic.to_string()).unwrap();
    executable(
        &bin.join("curl"),
        &format!(
            "echo \"$@\" > {args}\n\
             cat > {stdin}\n\
             case \"$*\" in\n\
               *cost_report*) cat {body} ;;\n\
               *) printf '%s' '{{\"data\":{{\"is_free_tier\":true,\"limit\":null,\"usage_monthly\":0,\"free_model_daily_requests\":{{\"used\":1,\"limit\":1000}}}}}}' ;;\n\
             esac\n\
             printf '\\n200'",
            args = dir.join("curl.args").display(),
            stdin = dir.join("curl.stdin").display(),
            body = dir.join("anthropic-body.json").display(),
        ),
    );
}

#[test]
fn usage_shows_one_row_per_allowance_from_the_migrated_seed() {
    let t = tempfile::tempdir().unwrap();
    write_seed(t.path());
    let o = reeve(t.path(), &["usage"], &[]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    let line = text
        .lines()
        .find(|l| l.starts_with("anthropic api"))
        .unwrap_or_else(|| panic!("no allowance row in {text}"));
    assert!(
        line.contains("~$79.50 left of $200 (est., anchored "),
        "{line}"
    );
    assert!(line.contains("planned $10"), "{line}");
    assert!(line.contains("pace $"), "{line}");
    // The seed migrated to the ledger on this first read.
    let ledger: Value = serde_json::from_str(
        &std::fs::read_to_string(usage_dir(t.path()).join("allowances.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(ledger["allowances"][0]["name"], "anthropic-api");
    assert_eq!(ledger["allowances"][0]["provider"], "anthropic");

    let j = reeve(t.path(), &["usage", "--json"], &[]);
    let v: Value = serde_json::from_slice(&j.stdout).unwrap();
    let a = v
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["allowance"].is_object())
        .unwrap_or_else(|| panic!("no allowance reading in {v}"));
    assert_eq!(a["agent"], "allowance");
    assert_eq!(a["allowance"]["name"], "anthropic-api");
    assert_eq!(a["allowance"]["label"], "anthropic api");
    assert_eq!(a["allowance"]["amount_usd"], 200.0);
    assert_eq!(a["allowance"]["remaining_usd"], 79.5);
    assert_eq!(a["allowance"]["planned_usd"], 10.0);
    assert_eq!(a["allowance"]["source"], "est");

    // An --agent filter is for harnesses: the allowance row does not ride along.
    let one = reeve(t.path(), &["usage", "--agent", "claude"], &[]);
    assert!(!out(&one).contains("anthropic api"), "{}", out(&one));
}

#[test]
fn anchor_plan_and_list_record_drift_and_planned_spends() {
    let t = tempfile::tempdir().unwrap();
    write_ledger(t.path());
    // The logs count $40.50 since the $120 anchor (estimate $79.50); the dashboard says $62.
    let a = reeve(
        t.path(),
        &["allowance", "anchor", "anthropic-api", "62"],
        &[],
    );
    assert_eq!(a.status.code(), Some(0), "{a:?}");
    assert_eq!(
        out(&a).trim(),
        "anthropic-api anchored at $62.00 (est. was ~$79.50; drift -$17.50)"
    );
    let p = reeve(
        t.path(),
        &["allowance", "plan", "anthropic-api", "fixture extra", "2"],
        &[],
    );
    assert_eq!(p.status.code(), Some(0), "{p:?}");
    assert!(out(&p).contains("planned total $12"), "{}", out(&p));

    let list = reeve(t.path(), &["allowance"], &[]);
    assert_eq!(list.status.code(), Some(0), "{list:?}");
    let text = out(&list);
    assert!(text.contains("~$62.00 left of $200"), "{text}");
    assert!(text.contains("fixture extra $2.00"), "{text}");
    assert!(text.contains("last drifts:"), "{text}");
    assert!(text.contains("-$17.50"), "{text}");
    assert!(text.contains("cost report: no admin key"), "{text}");

    let clear = reeve(t.path(), &["allowance", "clear", "anthropic-api"], &[]);
    assert!(clear.status.success(), "{clear:?}");
    let after = out(&reeve(t.path(), &["allowance"], &[]));
    assert!(after.contains("planned $0"), "{after}");
    assert!(!after.contains("fixture extra"), "{after}");
    assert!(after.contains("~$62.00 left of $200"), "{after}");
    assert!(after.contains("-$17.50"), "{after}");

    let bad = reeve(t.path(), &["allowance", "anchor", "nope", "1"], &[]);
    assert_ne!(bad.status.code(), Some(0), "{bad:?}");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("known allowances: anthropic-api"),
        "{bad:?}"
    );
}

const FAKE_ADMIN_KEY: &str = "test-fake-admin-key";

#[test]
fn the_cost_report_spend_replaces_the_logs_and_the_key_never_leaves_stdin() {
    let t = tempfile::tempdir().unwrap();
    write_ledger(t.path());
    fake_curl(t.path());
    let o = reeve(
        t.path(),
        &["usage"],
        &[("ANTHROPIC_ADMIN_KEY", FAKE_ADMIN_KEY)],
    );
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    // $200 - $45.00 (the cost report's cents-string amount), not the $79.50 log estimate.
    assert!(
        text.contains("anthropic api  $155.00 left of $200 (cost report)"),
        "{text}"
    );
    assert!(!text.contains(FAKE_ADMIN_KEY), "{text}");
    assert!(!String::from_utf8_lossy(&o.stderr).contains(FAKE_ADMIN_KEY));
    let args = std::fs::read_to_string(t.path().join("curl.args")).unwrap();
    assert!(!args.contains(FAKE_ADMIN_KEY), "key in curl argv: {args}");
    assert!(args.contains("/v1/organizations/cost_report"), "{args}");
    assert!(args.contains("starting_at="), "{args}");
    let sent = std::fs::read_to_string(t.path().join("curl.stdin")).unwrap();
    assert!(
        sent.contains(&format!("x-api-key: {FAKE_ADMIN_KEY}")),
        "{sent}"
    );
    assert!(sent.contains("anthropic-version: 2023-06-01"), "{sent}");

    let j = reeve(
        t.path(),
        &["usage", "--json"],
        &[("ANTHROPIC_ADMIN_KEY", FAKE_ADMIN_KEY)],
    );
    let v: Value = serde_json::from_slice(&j.stdout).unwrap();
    let a = v
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["allowance"].is_object())
        .unwrap();
    assert_eq!(a["allowance"]["remaining_usd"], 155.0);
    assert_eq!(a["allowance"]["source"], "cost report");
    assert!(!String::from_utf8_lossy(&j.stdout).contains(FAKE_ADMIN_KEY));
}

fn write_admin_command_config(dir: &Path, command: &str) {
    let p = dir.join("config/reeve/config.json");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(
        &p,
        json!({"anthropic": {"admin_key_command": command}}).to_string(),
    )
    .unwrap();
}

#[test]
fn the_admin_key_command_from_the_config_is_used_and_its_output_never_printed() {
    let t = tempfile::tempdir().unwrap();
    write_ledger(t.path());
    fake_curl(t.path());
    write_admin_command_config(t.path(), &format!("printf '%s\\n' '{FAKE_ADMIN_KEY}'"));
    let cfg_home = t.path().join("config").display().to_string();
    let o = reeve(t.path(), &["usage"], &[("XDG_CONFIG_HOME", &cfg_home)]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(text.contains("(cost report)"), "{text}");
    assert!(!text.contains(FAKE_ADMIN_KEY), "{text}");
    let sent = std::fs::read_to_string(t.path().join("curl.stdin")).unwrap();
    assert!(sent.contains(FAKE_ADMIN_KEY), "{sent}");
}

#[test]
fn a_failing_admin_key_command_falls_back_to_the_log_estimate() {
    let t = tempfile::tempdir().unwrap();
    write_ledger(t.path());
    fake_curl(t.path());
    write_admin_command_config(t.path(), "exit 3");
    let cfg_home = t.path().join("config").display().to_string();
    let envs = [("XDG_CONFIG_HOME", cfg_home.as_str())];
    let o = reeve(t.path(), &["usage"], &envs);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let text = out(&o);
    assert!(
        text.contains("~$79.50 left of $200 (est., anchored "),
        "{text}"
    );
    assert!(!text.contains("(cost report)"), "{text}");
    assert!(
        !std::fs::read_to_string(t.path().join("curl.args"))
            .unwrap_or_default()
            .contains("cost_report"),
        "curl ran despite the failed key command"
    );
    let list = reeve(t.path(), &["allowance"], &envs);
    let text = out(&list);
    assert!(
        text.contains(
            "cost report unavailable: admin key command failed: exit 3; using local logs"
        ),
        "{text}"
    );
}

#[test]
fn no_ledger_and_no_seed_means_no_allowance_row() {
    let t = tempfile::tempdir().unwrap();
    let o = reeve(t.path(), &["usage"], &[]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(!out(&o).contains("anthropic api"), "{}", out(&o));
    let list = reeve(t.path(), &["allowance"], &[]);
    assert_eq!(list.status.code(), Some(0), "{list:?}");
    assert!(
        out(&list).contains("no allowances tracked"),
        "{}",
        out(&list)
    );
}
