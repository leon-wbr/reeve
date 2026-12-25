//! `reeve schedule` against a fake `launchctl` and `claude`, in a home of its own.
#![cfg(target_os = "macos")]

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

struct Env(tempfile::TempDir);

impl Env {
    /// `launchctl print` finds what was bootstrapped; `claude` is signed in unless `out` exists,
    /// and its background session is busy while `busy` exists.
    fn new() -> Env {
        let e = Env(tempfile::tempdir().unwrap());
        fs::create_dir_all(e.p("bin")).unwrap();
        fs::create_dir_all(e.p("project")).unwrap();
        fs::write(e.p("prompt.md"), "say hi").unwrap();
        let dir = e.p("").display().to_string();
        e.bin(
            "launchctl",
            &format!(
                "echo \"$*\" >> {dir}/launchctl.log\n\
                 case $1 in bootstrap) touch {dir}/loaded ;; bootout) rm {dir}/loaded ;;\n\
                 print) [ -f {dir}/loaded ] ;; esac"
            ),
        );
        e.bin(
            "claude",
            &format!(
                "case $1 in auth) [ ! -f {dir}/out ]; exit ;;\n\
                 agents) if [ -f {dir}/busy ]; then echo '[{{\"id\":\"abc123\",\"status\":\"busy\"}}]'; else echo '[]'; fi; exit ;;\n\
                 --bg) echo \"$REEVE_ACTOR $*\" >> {dir}/claude.log; echo 'backgrounded · abc123 · w' ;; esac"
            ),
        );
        e
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.0.path().join(rel)
    }

    fn bin(&self, name: &str, script: &str) {
        let f = self.p("bin").join(name);
        fs::write(&f, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(f, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn cmd(&self, bin: &str) -> Command {
        let mut c = Command::new(bin);
        c.env_clear()
            .env("HOME", self.p(""))
            .env("REEVE_AUTO_CLOSE", "0")
            .env("PATH", format!("{}:/usr/bin:/bin", self.p("bin").display()))
            .current_dir(self.p("project"))
            .stdin(Stdio::null());
        c
    }

    fn reeve(&self, args: &[&str]) -> Output {
        self.cmd(env!("CARGO_BIN_EXE_reeve"))
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.reeve(args);
        assert!(o.status.success(), "{args:?}: {}", err(&o));
        String::from_utf8(o.stdout).unwrap()
    }

    /// Every day at 00:00, which has always passed by now.
    fn add(&self) {
        self.ok(&[
            "schedule",
            "add",
            "prep",
            "--at",
            "00:00",
            "--prompt-file",
            "../prompt.md",
            "--",
            "--model",
            "haiku",
        ]);
    }

    fn agent(&self) -> PathBuf {
        self.p("Library/LaunchAgents/local.reeve.schedule.prep.plist")
    }

    fn plist(&self) -> Value {
        let o = Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(self.agent())
            .output()
            .unwrap();
        serde_json::from_slice(&o.stdout).unwrap()
    }

    /// Runs the LaunchAgent's command with its environment, as launchd does.
    fn launchd(&self) -> Output {
        let v = self.plist();
        let argv: Vec<&str> = v["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        let env = v["EnvironmentVariables"].as_object().unwrap();
        self.cmd(argv[0])
            .args(&argv[1..])
            .envs(env.iter().map(|(k, v)| (k, v.as_str().unwrap())))
            .current_dir("/")
            .output()
            .unwrap()
    }

    fn workers(&self) -> Vec<Value> {
        fs::read(self.p(".local/state/reeve/workers.json"))
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap_or_default()
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.p(rel)).unwrap_or_default()
    }
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn a_schedule_is_added_started_once_a_day_and_removed() {
    let e = Env::new();
    e.add();
    let v = e.plist();
    assert_eq!(v["StartCalendarInterval"].as_array().unwrap().len(), 7);
    assert!(e.read("launchctl.log").starts_with("bootstrap gui/"));

    let o = e.launchd();
    assert!(o.status.success(), "{}", err(&o));
    let name = e.workers()[0]["name"].as_str().unwrap().to_string();
    assert!(name.starts_with("prep-") && name.len() == 9, "{name}");
    assert!(
        e.workers()[0]["cwd"]
            .as_str()
            .unwrap()
            .ends_with("/project")
    );
    let log = e.read("claude.log");
    assert!(log.starts_with("schedule --bg --model haiku"), "{log}");
    assert!(log.contains("say hi"), "{log}");

    let o = e.launchd();
    let why = format!("{name} was already started today");
    assert!(err(&o).contains(&why), "{}", err(&o));
    assert_eq!(e.workers().len(), 1);

    // `run` only asks launchd; the start it makes isn't the day's own.
    e.ok(&["schedule", "run", "prep"]);
    assert!(e.read("launchctl.log").contains("kickstart gui/"));
    fs::write(e.p("busy"), "").unwrap();
    assert!(err(&e.launchd()).contains(&format!("{name} is still working")));
    fs::remove_file(e.p("busy")).unwrap();
    e.ok(&["schedule", "run", "prep"]);
    assert!(e.launchd().status.success());
    assert_eq!(e.workers().len(), 2);

    let ls = e.ok(&["schedule", "ls"]);
    assert!(ls.contains("00:00  next: ") && ls.contains(&name), "{ls}");

    e.ok(&["schedule", "rm", "prep"]);
    assert!(!e.agent().exists() && !e.p("loaded").exists());
    assert!(e.ok(&["schedule", "ls"]).contains("no schedules"));
}

#[test]
fn a_start_that_fails_waits_on_the_user_with_its_reason() {
    type Break = fn(&Env);
    let cases: [(Break, &str); 4] = [
        (
            |e| fs::write(e.p("out"), "").unwrap(),
            "claude is not signed in",
        ),
        (
            |e| fs::remove_file(e.p("bin/claude")).unwrap(),
            "claude isn't on PATH",
        ),
        (
            |e| fs::remove_file(e.p("prompt.md")).unwrap(),
            "No such file",
        ),
        (
            |e| e.bin("claude", "[ $1 = auth ] || { echo no room >&2; exit 1; }"),
            "no room",
        ),
    ];
    for (break_it, why) in cases {
        let e = Env::new();
        e.add();
        break_it(&e);
        assert!(!e.launchd().status.success(), "{why}");
        let waiting = e.ok(&["waiting"]);
        assert!(
            waiting.contains(" failed, ") && waiting.contains(why),
            "{waiting}"
        );
        assert!(e.ok(&["schedule", "ls"]).contains(" failed, started "));
    }
}

#[test]
fn a_run_that_cannot_be_asked_about_fails_the_next_start_visibly() {
    let e = Env::new();
    e.add();
    assert!(e.launchd().status.success());
    e.bin("claude", "[ $1 = auth ]");
    e.ok(&["schedule", "run", "prep"]);
    assert!(!e.launchd().status.success());
    let waiting = e.ok(&["waiting"]);
    assert!(waiting.contains("can't tell whether prep-"), "{waiting}");
}

#[test]
fn add_refuses_what_could_never_start() {
    let e = Env::new();
    let refused = |args: &[&str], why: &str| {
        let base = ["schedule", "add", "prep", "--at", "12:30"];
        let o = e.reeve(&[&base, args].concat());
        assert!(!o.status.success() && err(&o).contains(why), "{}", err(&o));
        assert!(!e.agent().exists());
    };
    let p = ["--prompt-file", "../prompt.md"];
    refused(&["--prompt-file", "nope.md"], "--prompt-file nope.md");
    refused(&[&p[..], &["--cwd", "nope"]].concat(), "--cwd nope");
    refused(&[&p[..], &["--agent", "pi"]].concat(), "needs Herdr");
    refused(
        &[&p[..], &["--", "--dangerously-skip-permissions"]].concat(),
        "skips the agent's permission checks",
    );
}

#[test]
fn a_launch_agent_reeve_did_not_write_is_left_alone() {
    let e = Env::new();
    fs::create_dir_all(e.agent().parent().unwrap()).unwrap();
    fs::write(
        e.agent(),
        r#"<plist version="1.0"><dict><key>ProgramArguments</key><array><string>/bin/ls</string></array></dict></plist>"#,
    )
    .unwrap();
    let o = e.reeve(&["schedule", "rm", "prep"]);
    assert!(
        err(&o).contains("not a schedule this reeve wrote"),
        "{}",
        err(&o)
    );
    assert!(e.agent().exists());
}
