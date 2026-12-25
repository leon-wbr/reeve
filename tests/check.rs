//! A checked worker end to end, with a fake `claude` for the worker's session, `claude agents`
//! and the checker.

mod common;

use common::{Env, err, out};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

/// Answers `-p` with the next line of `answers`, or fails like a CLI at its limit without one.
const CLAUDE: &str = r#"#!/bin/sh
d="$(dirname "$0")/../claude"
case "$1" in
  agents) cat "$d/agents" ;;
  -p) echo "$*" >> "$d/checker-args"; pwd -P >> "$d/checker-cwd"; cat >> "$d/checker-prompts"
      [ -f "$d/rewrite" ] && mv "$d/rewrite" "$(cat "$d/draft")"
      if [ -s "$d/answers" ]; then head -n 1 "$d/answers"; sed 1d "$d/answers" > "$d/a"; mv "$d/a" "$d/answers"
      else echo "You've hit your limit · resets 3pm"; exit 1; fi ;;
  *) echo "$*" >> "$d/worker-args"; echo 'backgrounded · abc123 · w' ;;
esac
"#;

struct Checked {
    env: Env,
}

impl Checked {
    /// Worker `w`, started with `args` before its task.
    fn start(args: &[&str], config: Option<Value>) -> Checked {
        let c = Checked { env: Env::new() };
        let bin = c.env.p("bin/claude");
        fs::write(&bin, CLAUDE).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(c.env.p("claude")).unwrap();
        fs::create_dir_all(c.env.p("project")).unwrap();
        fs::write(c.env.p("project/check.md"), "- Every function has a test.").unwrap();
        c.agent("working");
        if let Some(v) = config {
            fs::create_dir_all(c.env.p("config/reeve")).unwrap();
            fs::write(c.env.p("config/reeve/config.json"), v.to_string()).unwrap();
        }
        let o = c.run(&[args, &["--", "Fix the parser."]].concat());
        assert!(o.status.success(), "{}", err(&o));
        c
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.env
            .cmd(&[&["run", "--name", "w", "--bg"], args].concat())
            .current_dir(self.env.p("project"))
            .env("REEVE_AUTO_CLOSE", "0")
            .env("CLAUDE_CODE_SESSION_ID", "boss")
            .output()
            .unwrap()
    }

    fn agent(&self, state: &str) {
        let list = match state {
            "gone" => json!([]),
            s => json!([{ "id": "abc123", "name": "w", "state": s, "status": s }]),
        };
        fs::write(self.env.p("claude/agents"), list.to_string()).unwrap();
    }

    fn answers(&self, answers: &[Value]) {
        let lines: String = answers
            .iter()
            .map(|a| json!({ "is_error": false, "structured_output": a }).to_string() + "\n")
            .collect();
        fs::write(self.env.p("claude/answers"), lines).unwrap();
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.env.p("claude").join(name)).unwrap_or_default()
    }

    fn report(&self, kind: &str) -> PathBuf {
        self.env.p("state/reeve/reports").join(format!("w{kind}"))
    }

    /// The Stop hook the worker's settings hold, run as Claude Code would.
    fn stop(&self) -> Option<Value> {
        let settings = fs::read_to_string(self.report(".check-settings.json")).unwrap();
        let settings: Value = serde_json::from_str(&settings).unwrap();
        let hook = &settings["hooks"]["Stop"][0]["hooks"][0];
        let mut c = std::process::Command::new("sh");
        c.args(["-c", hook["command"].as_str().unwrap()]);
        let mut child = self
            .env
            .reeve_env(&mut c)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({ "hook_event_name": "Stop", "cwd": self.env.p("project") });
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
        drop(stdin);
        let o = child.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
        serde_json::from_str(&out(&o)).ok()
    }

    /// What the session that started the worker was sent, after a sweep that finds it settled.
    fn messages(&self) -> Vec<String> {
        let settled = SystemTime::now() - Duration::from_secs(5);
        if let Ok(f) = fs::File::options().write(true).open(self.report(".md")) {
            f.set_modified(settled).unwrap();
        }
        self.env.ok(&["ls"]);
        common::jsons(&self.env.local("inbox"))
            .iter()
            .map(|n| {
                let m = fs::read(self.env.local("inbox").join(n)).unwrap();
                let m: Value = serde_json::from_slice(&m).unwrap();
                m["body"].as_str().unwrap().to_string()
            })
            .collect()
    }
}

fn bug(earlier: Option<u32>) -> Value {
    let mut f =
        json!({ "what": "parse() has no test", "evidence": "src/a.rs:3", "fix": "Add one" });
    if let Some(n) = earlier {
        f["earlier"] = n.into();
    }
    f
}

fn found(findings: &[Value]) -> Value {
    json!({ "findings": findings, "notes": "" })
}

#[test]
fn findings_go_back_to_the_worker_and_the_person_hears_once_at_the_end() {
    let c = Checked::start(&["--check", "check.md"], None);
    let args = c.log("worker-args");
    assert!(
        args.contains("w.draft.md") && !args.contains("reports/w.md"),
        "{args}"
    );
    assert_eq!(
        c.stop(),
        None,
        "a turn that ends without a report is no finish"
    );

    fs::write(c.report(".draft.md"), "done\nFixed the parser.").unwrap();
    c.answers(&[found(&[bug(None)]), found(&[])]);
    let block = c.stop().unwrap();
    assert_eq!(block["decision"], "block");
    let reason = block["reason"].as_str().unwrap();
    assert!(reason.contains("1. parse() has no test"), "{reason}");
    assert!(!c.report(".md").exists() && !c.report(".draft.md").exists());
    assert!(c.messages().is_empty());

    fs::write(
        c.report(".draft.md"),
        "done\nFixed the parser, with a test.",
    )
    .unwrap();
    assert_eq!(c.stop(), None);
    assert_eq!(
        c.messages(),
        [
            "done: Check: 1 found, none still open · Fixed the parser, with a test. (`reeve report w`)"
        ]
    );
    let prompts = c.log("checker-prompts");
    assert!(prompts.contains("Fix the parser.") && prompts.contains("Every function has a test."));
    assert_eq!(prompts.matches("# Earlier findings").count(), 1);
    let project = c.env.p("project").canonicalize().unwrap();
    assert!(c.log("checker-cwd").contains(project.to_str().unwrap()));
    assert_eq!(c.stop(), None, "it is over");
    assert_eq!(c.messages().len(), 1);
}

#[test]
fn a_finding_the_two_disagree_on_goes_to_the_person_after_the_last_round() {
    let c = Checked::start(&["--check", "check.md"], None);
    c.answers(&[found(&[bug(None)]), found(&[bug(Some(1))])]);
    fs::write(c.report(".draft.md"), "done\nFixed.").unwrap();
    assert!(c.stop().is_some());
    fs::write(
        c.report(".draft.md"),
        "done\nFixed.\n\n## Answers to the check\n1. It is trivial.",
    )
    .unwrap();
    assert_eq!(c.stop(), None, "no third round");
    let report = c.env.ok(&["report", "w"]);
    assert!(report.contains("1. It is trivial."), "{report}");
    assert!(
        report.contains("1. parse() has no test (still open)"),
        "{report}"
    );
    assert!(c.messages()[0].contains("1 found, 1 still open"));
    let waiting = c.env.ok(&["waiting"]);
    assert!(waiting.contains("Waiting on you (1)"), "{waiting}");
}

#[test]
fn a_checker_that_fails_is_reported_as_not_checked() {
    let c = Checked::start(&["--check", "check.md"], None);
    fs::write(c.report(".draft.md"), "done\nFixed.").unwrap();
    assert_eq!(c.stop(), None);
    let m = c.messages();
    assert!(
        m[0].starts_with("done: Check: not checked (the checker failed: You've hit your limit"),
        "{m:?}"
    );
    assert!(c.env.ok(&["waiting"]).contains("not checked"));
}

#[test]
fn work_that_is_not_done_goes_straight_to_the_person() {
    let c = Checked::start(&["--check", "check.md"], None);
    fs::write(c.report(".draft.md"), "partial\nNeeds a key.").unwrap();
    assert_eq!(c.stop(), None);
    assert_eq!(c.log("checker-args"), "");
    assert_eq!(c.messages(), ["partial: Needs a key. (`reeve report w`)"]);
}

#[test]
fn a_worker_being_checked_is_running_and_a_lost_check_is_not_a_pass() {
    let c = Checked::start(&["--check", "check.md"], None);
    fs::write(c.report(".draft.md"), "done\nFixed.").unwrap();
    c.agent("idle");
    let ls = c.env.ok(&["ls"]);
    assert!(ls.contains("running"), "{ls}");
    assert!(!c.report(".md").exists());

    let old = SystemTime::now() - Duration::from_secs(120);
    let draft = fs::File::options().write(true).open(c.report(".draft.md"));
    draft.unwrap().set_modified(old).unwrap();
    c.env.ok(&["ls"]);
    let report = c.env.ok(&["report", "w"]);
    assert!(
        report.contains("Check: not checked (the check didn't run"),
        "{report}"
    );
}

#[test]
fn a_worker_that_ends_before_it_answers_leaves_its_report_and_the_findings() {
    let c = Checked::start(&["--check", "check.md"], None);
    c.answers(&[found(&[bug(None)])]);
    fs::write(c.report(".draft.md"), "done\nFixed.").unwrap();
    assert!(c.stop().is_some());
    c.env.ok(&["ls"]);
    assert!(!c.report(".md").exists(), "it is still at work");
    c.agent("gone");
    c.env.ok(&["ls"]);
    let report = c.env.ok(&["report", "w"]);
    assert!(
        report.contains("1 found, the fixes not checked"),
        "{report}"
    );
    assert!(report.contains("parse() has no test"), "{report}");
}

#[test]
fn a_project_in_the_config_is_checked_and_a_run_can_opt_out() {
    let c = Checked::start(&["--check", "check.md"], None);
    c.agent("gone");
    let project = c.env.p("project").canonicalize().unwrap();
    let config =
        |file: &str| json!({ "check": { "projects": { project.to_str().unwrap(): file } } });
    let path = c.env.p("config/reeve/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let last = |c: &Checked| c.log("worker-args").lines().last().unwrap().to_string();

    assert!(c.run(&["--", "go"]).status.success());
    assert!(!last(&c).contains("draft") && !last(&c).contains("--settings"));
    fs::write(&path, config("check.md").to_string()).unwrap();
    assert!(c.run(&["--", "go"]).status.success());
    assert!(last(&c).contains("w.draft.md"));
    assert!(c.run(&["--check", "off", "--", "go"]).status.success());
    assert!(!last(&c).contains("draft"));
    fs::write(&path, config("gone.md").to_string()).unwrap();
    let o = c.run(&["--", "go"]);
    assert!(
        !o.status.success() && err(&o).contains("gone.md"),
        "{}",
        err(&o)
    );
}

#[test]
fn a_sweep_before_the_worker_is_registered_leaves_its_check_alone() {
    let c = Checked::start(&["--check", "check.md"], None);
    let registry = c.env.p("state/reeve/workers.json");
    let workers = fs::read(&registry).unwrap();
    fs::write(&registry, "[]").unwrap();
    c.env.ok(&["ls"]);
    fs::write(&registry, workers).unwrap();
    c.answers(&[found(&[bug(None)])]);
    fs::write(c.report(".draft.md"), "done\nFixed.").unwrap();
    assert!(c.stop().is_some());
}

#[test]
fn a_report_whose_check_is_lost_still_arrives_as_not_checked() {
    let c = Checked::start(&["--check", "check.md"], None);
    fs::remove_file(c.env.p("state/reeve/checks/w.json")).unwrap();
    fs::write(c.report(".draft.md"), "done\nFixed.").unwrap();
    assert_eq!(c.stop(), None);
    let m = c.messages();
    assert!(m[0].starts_with("done: Check: not checked ("), "{m:?}");
}

#[test]
fn a_report_written_again_after_the_check_keeps_what_it_found() {
    let c = Checked::start(&["--check", "check.md"], None);
    c.answers(&[found(&[bug(None)]), found(&[bug(Some(1))])]);
    for _ in 0..2 {
        fs::write(c.report(".draft.md"), "done\nFixed.").unwrap();
        c.stop();
    }
    for text in ["Fixed, and more.", "And more again."] {
        fs::write(c.report(".draft.md"), format!("done\n{text}")).unwrap();
        assert_eq!(c.stop(), None);
        let report = c.env.ok(&["report", "w"]);
        assert!(report.contains(text), "{report}");
        assert!(
            report.contains("Check: 1 found, the fixes not checked"),
            "{report}"
        );
        assert!(report.contains("1. parse() has no test"), "{report}");
        let waiting = c.env.ok(&["waiting"]);
        assert!(waiting.contains("Waiting on you (1)"), "{waiting}");
    }
}

#[test]
fn a_report_without_a_status_is_not_taken_for_checked() {
    let c = Checked::start(&["--check", "check.md"], None);
    fs::write(c.report(".draft.md"), "All finished.\nFixed.").unwrap();
    assert_eq!(c.stop(), None);
    assert!(
        c.messages()[0].contains("not checked"),
        "{:?}",
        c.messages()
    );
    let waiting = c.env.ok(&["waiting"]);
    assert!(waiting.contains("Waiting on you (1)"), "{waiting}");
}

#[test]
fn a_config_that_cannot_be_read_starts_nothing_and_a_linked_path_counts() {
    let c = Checked::start(&["--check", "check.md"], None);
    c.agent("gone");
    let path = c.env.p("config/reeve/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for bad in [
        r#"{ "check": {}, }"#,
        r#"{ "check": { "projects": ["x"] } }"#,
    ] {
        fs::write(&path, bad).unwrap();
        let o = c.run(&["--", "go"]);
        assert!(
            !o.status.success() && err(&o).contains("config.json"),
            "{}",
            err(&o)
        );
    }

    let link = c.env.p("link");
    std::os::unix::fs::symlink(c.env.p("project"), &link).unwrap();
    let config = json!({ "check": { "projects": { link.to_str().unwrap(): "check.md" } } });
    fs::write(&path, config.to_string()).unwrap();
    assert!(c.run(&["--", "go"]).status.success());
    assert!(
        c.log("worker-args")
            .lines()
            .last()
            .unwrap()
            .contains("w.draft.md")
    );
}

#[test]
fn a_report_that_changes_during_the_check_is_kept_and_not_checked() {
    let c = Checked::start(&["--check", "check.md"], None);
    let draft = c.report(".draft.md");
    fs::write(&draft, "done\nFirst.").unwrap();
    fs::write(c.env.p("claude/draft"), draft.to_str().unwrap()).unwrap();
    fs::write(c.env.p("claude/rewrite"), "done\nSecond.").unwrap();
    c.answers(&[found(&[])]);
    assert_eq!(c.stop(), None);
    let report = c.env.ok(&["report", "w"]);
    assert!(report.contains("Second."), "{report}");
    assert!(
        report.contains("Check: not checked (the report changed"),
        "{report}"
    );
}
