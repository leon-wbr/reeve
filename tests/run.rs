use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn executable(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A `claude` and a `herdr` on PATH that log the directory they were started in and their
/// arguments to `<name>.log`, and answer the way reeve expects. `herdr pane get` (and `pane list`, for each worker in `workers.json`) answers with
/// `pane.json` when it exists, and otherwise with a pane that has no agent, either holding
/// terminal `term-PANE`; `herdr pane read`
/// with `pane-text`, `herdr workspace list` with `workspaces.json` or no workspace, and
/// `herdr workspace create` like `tab create`. `herdr agent start` waits while `hold` exists, fails if `fail` does, and fails with the error code in
/// `start-error` if that does, which `start-error-next` then replaces. `herdr agent prompt` fails as blocked while `busy` exists.
/// `claude` refuses an untrusted folder, as Claude Code does, while `untrusted` exists.
fn fakes(dir: &Path) -> String {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = |n: &str| dir.join(format!("{n}.log")).display().to_string();
    executable(
        &bin.join("claude"),
        &format!(
            "pwd -P >> {}\necho \"$*\" >> {0}\n\
             if [ -f {untrusted} ]; then echo 'Workspace not trusted. Run `claude` here once and accept the trust prompt, then retry.' >&2; exit 1; fi\n\
             echo 'backgrounded · abc123 · w'",
            log("claude"),
            untrusted = dir.join("untrusted").display()
        ),
    );
    // Prints exec's first event, then writes the report when its prompt asks for `report`. Its
    // app-server, asked for usage, has none to give.
    executable(
        &bin.join("codex"),
        &format!(
            "[ \"$1\" = app-server ] && exit 1\npwd -P >> {}\necho \"$*\" >> {0}\nenv | grep -c '^CLAUDECODE=' >> {0}\n\
             echo '{{\"type\":\"thread.started\",\"thread_id\":\"th-1\"}}'\n\
             for a; do last=$a; done\n\
             case \"$last\" in report*) f=$(echo \"$last\" | sed 's/.*Markdown to \\([^ ]*\\.md\\)\\..*/\\1/'); echo done > \"$f\" ;; esac",
            log("codex")
        ),
    );
    executable(
        &bin.join("gh"),
        &format!(
            "pwd -P >> {}\necho \"$*\" >> {0}\ncat >> {0}\necho https://github.com/o/r/pull/7",
            log("gh")
        ),
    );
    executable(
        &bin.join("herdr-list"),
        r#"body=""
[ -f "$1" ] && body=$(sed 's/^ *{"result": *{"pane": *{//; s/} *} *} *$//' "$1")
printf '{"result":{"panes":['
sep=""
for h in $(grep -o '"handle": *"[^"]*"' "$XDG_STATE_HOME/reeve/workers.json" 2>/dev/null | sed 's/.*"\([^"]*\)"$/\1/'); do
  printf '%s{"pane_id":"%s","terminal_id":"term-%s"%s%s}' "$sep" "$h" "$h" "${body:+,}" "$body"
  sep=,
done
echo ']}}'"#,
    );
    executable(
        &bin.join("herdr"),
        &format!(
            "echo \"$*\" >> {}\ncase \"$1 $2\" in\n\
             'tab create'|'workspace create') echo '{{\"result\":{{\"tab\":{{\"tab_id\":\"t1\"}},\"root_pane\":{{\"pane_id\":\"p1\",\"terminal_id\":\"term-p1\"}}}}}}' ;;\n\
             'pane get') if [ -f {pane} ]; then sed \"s/\\\"pane\\\":{{/&\\\"terminal_id\\\":\\\"term-$3\\\",/\" {pane}\n\
               else echo \"{{\\\"result\\\":{{\\\"pane\\\":{{\\\"terminal_id\\\":\\\"term-$3\\\"}}}}}}\"; fi ;;\n\
             'pane list') {bin}/herdr-list {pane} ;;\n\
             'pane process-info') if [ -f {procs} ]; then cat {procs}; else echo '{{\"result\":{{}}}}'; fi ;;\n\
             'pane read') cat {text} ;;\n\
             'workspace list') if [ -f {ws} ]; then cat {ws}; else echo '{{\"result\":{{\"workspaces\":[]}}}}'; fi ;;\n\
             'agent prompt') if [ -f {busy} ]; then echo refused >> {log}; echo '{{\"error\":{{\"code\":\"agent_blocked\",\"message\":\"m\"}}}}' >&2; exit 1; fi\n\
               echo '{{\"result\":{{}}}}' ;;\n\
             'agent start') while [ -f {hold} ]; do sleep 0.05; done\n\
               if [ -f {fail} ]; then echo '{{\"error\":{{\"code\":\"boom\",\"message\":\"no shell\"}}}}' >&2; exit 1; fi\n\
               if [ -f {err} ]; then code=$(cat {err}); if [ -f {next} ]; then mv {next} {err}; fi\n\
                 printf '{{\"error\":{{\"code\":\"%s\",\"message\":\"m\"}}}}\\n' \"$code\" >&2; exit 1; fi\n\
               echo '{{\"result\":{{}}}}' ;;\n\
             *) echo '{{\"result\":{{}}}}' ;;\nesac",
            log("herdr"),
            log = log("herdr"),
            pane = dir.join("pane.json").display(),
            bin = bin.display(),
            procs = dir.join("processes.json").display(),
            text = dir.join("pane-text").display(),
            ws = dir.join("workspaces.json").display(),
            hold = dir.join("hold").display(),
            busy = dir.join("busy").display(),
            fail = dir.join("fail").display(),
            err = dir.join("start-error").display(),
            next = dir.join("start-error-next").display()
        ),
    );
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

fn reeve(dir: &Path, from: &Path, args: &[&str]) -> Output {
    reeve_with(dir, from, args, &[])
}

fn reeve_with(dir: &Path, from: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    command(dir, from, args, env)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn command(dir: &Path, from: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    // REEVE_BENCH_BIN runs a bench below against another build, such as the installed main.
    let bin = std::env::var("REEVE_BENCH_BIN").unwrap_or(env!("CARGO_BIN_EXE_reeve").into());
    let mut c = Command::new(bin);
    c.args(args)
        .current_dir(from)
        .env("PATH", fakes(dir))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("REEVE_HOME", dir.join("reeve-home"))
        .env("REEVE_EVENTS", dir.join("events.jsonl"))
        .env("REEVE_HEAVY_DIR", dir.join("heavy"))
        .env_remove("REEVE_HEAVY")
        .env("CLAUDE_CONFIG_DIR", dir.join("claude-config"))
        .env("CODEX_HOME", dir.join("codex-home"))
        // No detached `reeve autoclose` outlives a test; a test turns it on with its own env.
        .env("REEVE_AUTO_CLOSE", "0")
        .env_remove("HERDR_ENV")
        .env_remove("HERDR_PANE_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("HERDR_WORKSPACE_ID")
        .env_remove("CLAUDECODE")
        .env_remove("CODEX_THREAD_ID")
        .envs(env.iter().copied());
    c
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Waits for the `reeve start` that `reeve run` left in the background to bring the worker up
/// or fail, and returns its record.
fn started(dir: &Path, name: &str) -> Value {
    // A deadline, not a sleep: a loaded machine can take well over 10 s to start the worker.
    for _ in 0..2400 {
        let all: Value =
            serde_json::from_str(&read(dir.join("state/reeve/workers.json"))).unwrap_or_default();
        let w = all
            .as_array()
            .and_then(|a| a.iter().find(|w| w["name"] == name))
            .cloned();
        if let Some(w) = w.filter(|w| w.get("starting").is_none()) {
            return w;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("worker {name} never finished starting");
}

fn worker_cwd(dir: &Path, name: &str) -> String {
    let v: Value = serde_json::from_str(&read(dir.join("state/reeve/workers.json"))).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .map(|w| w["cwd"].as_str().unwrap().to_string())
        .unwrap()
}

/// A project dir that is a git repository, and somewhere else to start from.
fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let project = root.join("project");
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&project)
        .status()
        .unwrap();
    assert!(git.success());
    (d, project, elsewhere)
}

#[test]
fn a_background_worker_starts_in_the_cwd_it_is_given() {
    let (d, project, elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(
        &root,
        &elsewhere,
        &[
            "run",
            "--name",
            "w",
            "--bg",
            "--cwd",
            "../project",
            "--",
            "go",
        ],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(started(&root, "w")["handle"], "abc123");
    let log = read(root.join("claude.log"));
    assert_eq!(log.lines().next(), Some(project.to_str().unwrap()));
    assert_eq!(worker_cwd(&root, "w"), project.to_str().unwrap());
    assert!(!String::from_utf8_lossy(&o.stderr).contains("git repository"));
}

#[test]
fn a_pane_worker_opens_its_tab_in_the_cwd_it_is_given() {
    let (d, project, elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(
        &root,
        &elsewhere,
        &[
            "run",
            "--name",
            "w",
            "--pane",
            "--cwd",
            project.to_str().unwrap(),
            "--",
            "go",
        ],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(started(&root, "w")["handle"], "p1");
    let create = read(root.join("herdr.log"));
    let create = create.lines().nth(1).unwrap();
    assert!(
        create.contains(&format!("--cwd {} ", project.display())),
        "{create}"
    );
    assert_eq!(worker_cwd(&root, "w"), project.to_str().unwrap());
}

#[test]
fn a_worker_outside_any_git_repository_is_started_with_a_warning() {
    let (d, _project, elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(
        &root,
        &elsewhere,
        &["run", "--name", "w", "--bg", "--", "go"],
    );
    assert!(o.status.success());
    started(&root, "w");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("not in a git repository"), "{err}");
    assert!(err.contains("--cwd"), "{err}");
    assert_eq!(worker_cwd(&root, "w"), elsewhere.to_str().unwrap());
}

#[test]
fn a_cwd_that_does_not_exist_starts_nothing() {
    let (d, _project, elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(
        &root,
        &elsewhere,
        &["run", "--name", "w", "--bg", "--cwd", "nowhere", "--", "go"],
    );
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("nowhere"));
    assert_eq!(read(root.join("claude.log")), "");
}

#[test]
fn inside_herdr_a_background_worker_is_refused_and_nothing_starts() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve_with(
        &root,
        &project,
        &["run", "--name", "w", "--bg", "--", "go"],
        &[("HERDR_ENV", "1")],
    );
    assert_eq!(o.status.code(), Some(2));
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(
        err.contains("own Herdr tab") && err.contains("drop --bg"),
        "{err}"
    );
    assert!(err.contains("--force"), "{err}");
    assert_eq!(read(root.join("claude.log")), "");
    assert_eq!(read(root.join("herdr.log")), "");
    assert_eq!(read(root.join("state/reeve/workers.json")), "");
}

#[test]
fn inside_herdr_a_worker_without_bg_gets_its_own_tab() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve_with(
        &root,
        &project,
        &["run", "--name", "w", "--", "go"],
        &[("HERDR_ENV", "1")],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "w");
    let log = read(root.join("herdr.log"));
    let opened: Vec<_> = log.lines().take(3).collect();
    let create = format!(
        "workspace create --label project --cwd {} --no-focus --env REEVE_WORKER=w",
        project.display()
    );
    assert_eq!(
        opened,
        ["workspace list", create.as_str(), "tab rename t1 w"],
        "{log}"
    );
}

#[test]
fn inside_herdr_a_worker_opens_its_tab_in_its_projects_existing_workspace() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(
        root.join("workspaces.json"),
        r#"{"result":{"workspaces":[{"label":"work","workspace_id":"w1"},{"label":"project","workspace_id":"w2"}]}}"#,
    )
    .unwrap();
    let o = reeve_with(
        &root,
        &project,
        &["run", "--name", "w", "--", "go"],
        &[("HERDR_ENV", "1"), ("HERDR_WORKSPACE_ID", "w1")],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "w");
    let log = read(root.join("herdr.log"));
    let create = format!(
        "tab create --label w --cwd {} --no-focus --workspace w2 --env REEVE_WORKER=w",
        project.display()
    );
    assert_eq!(log.lines().nth(1), Some(create.as_str()), "{log}");
    assert!(!log.contains("workspace create"), "{log}");
}

#[test]
fn inside_herdr_a_background_successor_is_refused_and_nothing_starts() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(project.join("n.md"), "Goal: ship it.").unwrap();
    let args = ["handoff", "--name", "next", "--notes", "n.md", "--bg"];
    let o = reeve_with(&root, &project, &args, &[("HERDR_ENV", "1")]);
    assert_eq!(o.status.code(), Some(2));
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("a successor gets its own Herdr tab"), "{err}");
    assert!(
        err.contains("drop --bg") && err.contains("--force"),
        "{err}"
    );
    assert_eq!(read(root.join("claude.log")), "");
    assert_eq!(read(root.join("herdr.log")), "");
    assert!(!root.join("state/reeve/handoffs/next.md").exists());

    let forced = [&args[..], &["--force"]].concat();
    let o = reeve_with(&root, &project, &forced, &[("HERDR_ENV", "1")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "next");
    assert!(read(root.join("claude.log")).contains("--bg"));
    assert_eq!(read(root.join("herdr.log")), "");
}

#[test]
fn a_started_worker_says_how_to_follow_it_in_two_lines() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(&root, &project, &["run", "--name", "w", "--bg", "--", "go"]);
    assert!(o.status.success());
    started(&root, "w");
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(err.lines().count(), 2, "{err}");
    assert!(err.contains("follow it with `reeve watch w`"), "{err}");
    assert!(err.contains("its tab closes by itself"), "{err}");
}

/// Writes a registry of pane workers, each with handle `p-NAME` and terminal `term-p-NAME`.
fn registry(root: &Path, names: &[&str]) {
    let state = root.join("state/reeve");
    std::fs::create_dir_all(state.join("reports")).unwrap();
    let all: Vec<Value> = names
        .iter()
        .map(|n| {
            serde_json::json!({
                "name": n,
                "backend": "pane",
                "cwd": root,
                "started": 1,
                "report": state.join(format!("reports/{n}.md")),
                "handle": format!("p-{n}"),
                "terminal": format!("term-p-{n}"),
            })
        })
        .collect();
    std::fs::write(state.join("workers.json"), Value::Array(all).to_string()).unwrap();
}

fn report(root: &Path, name: &str) {
    std::fs::write(root.join(format!("state/reeve/reports/{name}.md")), "done").unwrap();
}

#[test]
fn a_named_watch_reports_final_states_once_and_exits() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    // The fake herdr knows no pane, so a worker without a report is gone.
    registry(&root, &["a", "b"]);
    report(&root, "a");
    report(&root, "b");
    let o = reeve(&root, &project, &["watch", "a", "b"]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(out.lines().count(), 2, "{out}");
    assert!(out.contains("a done: report at "), "{out}");
    assert!(out.contains("b done: report at "), "{out}");

    std::fs::remove_file(root.join("state/reeve/reports/b.md")).unwrap();
    let o = reeve(&root, &project, &["watch", "a", "b"]);
    assert_eq!(o.status.code(), Some(1));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("a done: report at "), "{out}");
    assert!(out.contains("b gone without a report"), "{out}");

    let o = reeve(&root, &project, &["watch", "a", "nope"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no worker nope"));
}

#[test]
fn watch_reports_a_usage_limit_at_once_while_the_workers_heavy_job_runs() {
    use std::io::BufRead;
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["cx"]);
    let file = root.join("state/reeve/workers.json");
    let mut all: Value = serde_json::from_str(&read(file.clone())).unwrap();
    all[0]["agent"] = "codex".into();
    std::fs::write(&file, all.to_string()).unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"codex","agent_status":"done"}}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("pane-text"),
        "■ You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit\n\
         https://chatgpt.com/settings/usage to purchase more credits or try again at 6:52\n\
         PM.\n\n› Ask Codex to do anything\n",
    )
    .unwrap();
    let job = |script: &str| {
        let env = [("REEVE_WORKER", "cx"), ("HERDR_PANE_ID", "p-cx")];
        command(&root, &project, &["heavy", "--", "sh", "-c", script], &env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut heavy = job("touch up; while [ -f up ]; do sleep 0.1; done");
    wait_for(&project.join("up"));
    let mut watch = command(&root, &project, &["watch", "cx"], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = std::io::BufReader::new(watch.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in out.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let first = rx.recv_timeout(std::time::Duration::from_secs(30));
    let polls = || read(root.join("herdr.log")).matches("pane list").count();
    let seen = polls();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while first.is_ok() && polls() < seen + 4 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let more: Vec<String> = rx.try_iter().collect();
    watch.kill().unwrap();
    watch.wait().unwrap();
    std::fs::remove_file(project.join("up")).unwrap();
    heavy.wait().unwrap();
    let line = first.expect("no watch line while the worker's heavy job ran");
    assert!(
        line.starts_with("cx idle on usage limit (try again at 6:52 PM): "),
        "{line}"
    );
    assert!(line.contains("`reeve send cx \"TEXT\"`"), "{line}");
    assert!(line.contains("`reeve run --agent claude"), "{line}");
    assert!(more.is_empty(), "said again: {more:?}");
}

#[test]
fn watch_prints_the_report_being_written() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["a"]);
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"working"}}}"#,
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_reeve"))
        .args(["watch", "a"])
        .current_dir(&project)
        .env("PATH", fakes(&root))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("REEVE_EVENTS", root.join("events.jsonl"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A poll asks herdr first and looks for the report after, so the report goes in once the
    // second poll has begun: only then has the first one surely seen the worker running.
    let polls = || read(root.join("herdr.log")).matches("pane list").count();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while polls() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(polls() >= 2, "watch never polled herdr twice");
    report(&root, "a");
    let o = child.wait_with_output().unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(out.starts_with("a done: report at "), "{out}");
}

#[test]
fn inside_herdr_force_starts_a_background_worker_anyway() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve_with(
        &root,
        &project,
        &["run", "--name", "w", "--bg", "--force", "--", "go"],
        &[("HERDR_ENV", "1")],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "w");
    assert!(read(root.join("claude.log")).contains("--bg"));
    assert_eq!(read(root.join("herdr.log")), "");
}

fn ls_state(root: &Path, project: &Path, name: &str) -> String {
    let o = reeve(root, project, &["ls"]);
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no {name} in {out}"))
        .to_string()
}

#[test]
fn a_run_returns_while_its_worker_starts_and_ls_shows_it_starting_then_running() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("hold"), "").unwrap();
    let o = reeve(
        &root,
        &project,
        &["run", "--name", "w", "--pane", "--", "go"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("worker w is starting"));
    // The tab is open and labelled while claude is still on its way.
    assert!(read(root.join("herdr.log")).contains("\ntab rename t1 w\n"));
    assert_eq!(ls_state(&root, &project, "w"), "starting");
    let again = reeve(
        &root,
        &project,
        &["run", "--name", "w", "--pane", "--", "go"],
    );
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("still starting"));
    let rm = reeve(&root, &project, &["rm", "w"]);
    assert!(!rm.status.success());

    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"working"}}}"#,
    )
    .unwrap();
    std::fs::remove_file(root.join("hold")).unwrap();
    assert_eq!(started(&root, "w")["handle"], "p1");
    assert_eq!(ls_state(&root, &project, "w"), "running");
}

#[test]
fn a_start_that_fails_leaves_the_worker_gone_with_the_reason() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("fail"), "").unwrap();
    std::fs::write(
        root.join("pane-text"),
        "Error creating worktree: no commits yet\n",
    )
    .unwrap();
    let o = reeve(
        &root,
        &project,
        &["run", "--name", "w", "--pane", "--", "-w", "w", "go"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let w = started(&root, "w");
    assert!(w["error"].as_str().unwrap().contains("no shell"), "{w}");
    assert!(read(root.join("herdr.log")).contains("tab close t1"));
    assert_eq!(ls_state(&root, &project, "w"), "gone");

    let o = reeve(&root, &project, &["watch", "w"]);
    assert_eq!(o.status.code(), Some(1));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("w gone: failed to start: "), "{out}");
    assert!(out.contains("no shell"), "{out}");

    let o = reeve(&root, &project, &["rm", "w"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_background_worker_that_claude_refuses_fails_the_run_with_claudes_reason() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("untrusted"), "").unwrap();
    let o = reeve(&root, &project, &["run", "--name", "w", "--bg", "--", "go"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{err}");
    assert!(err.contains("Workspace not trusted"), "{err}");
    assert!(!err.contains("is starting"), "{err}");
    assert_eq!(ls_state(&root, &project, "w"), "gone");

    let o = reeve(&root, &project, &["report", "w"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success());
    assert!(err.contains("Workspace not trusted"), "{err}");
}

#[test]
fn a_background_worker_is_named_by_its_session_id_once_the_run_returns() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(&root, &project, &["run", "--name", "w", "--bg", "--", "go"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("`claude attach abc123`"), "{err}");
}

#[test]
fn a_run_without_the_agent_on_path_fails_at_once_and_says_which() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    for args in [
        &["run", "--name", "w", "--bg", "--", "go"][..],
        &["run", "--", "-p", "hi"],
        &["run", "--agent", "codex", "--name", "cx", "--", "go"],
    ] {
        let o = reeve_with(&root, &project, args, &[("PATH", "/usr/bin:/bin")]);
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{args:?}: {err}");
        assert!(err.contains("isn't on PATH"), "{args:?}: {err}");
    }
    assert_eq!(read(root.join("state/reeve/workers.json")), "");
}

#[test]
fn flags_that_turn_off_permission_checks_are_refused_on_the_host() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    for args in [
        &[
            "run",
            "--name",
            "w",
            "--bg",
            "--",
            "--dangerously-skip-permissions",
            "go",
        ][..],
        &[
            "run",
            "--name",
            "w",
            "--",
            "--permission-mode",
            "bypassPermissions",
            "go",
        ],
        &[
            "run",
            "--",
            "--permission-mode=bypassPermissions",
            "-p",
            "hi",
        ],
        &["run", "--agent", "codex", "--", "--yolo", "hi"],
        &[
            "handoff",
            "--name",
            "next",
            "--notes",
            "n.md",
            "--",
            "--allowedTools",
            "Bash",
        ],
    ] {
        std::fs::write(project.join("n.md"), "notes").unwrap();
        let o = reeve(&root, &project, args);
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{args:?}: {err}");
        assert!(err.contains("permission checks"), "{args:?}: {err}");
    }
    assert_eq!(read(root.join("claude.log")), "");
    assert_eq!(read(root.join("codex.log")), "");

    let o = reeve(
        &root,
        &project,
        &[
            "run",
            "--name",
            "w",
            "--bg",
            "--",
            "--permission-mode",
            "auto",
            "go",
        ],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

fn ls_line(root: &Path, project: &Path, name: &str) -> String {
    let o = reeve(root, project, &["ls"]);
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    out.lines()
        .find(|l| l.starts_with(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no {name} in {out}"))
        .to_string()
}

/// The fake codex's log once it holds its first three lines: a background codex is recorded as
/// started as soon as it is spawned.
fn codex_log(root: &Path) -> String {
    // A deadline, not a sleep: it returns as soon as the log is there, and a busy machine
    // (parallel test binaries, `reeve heavy` neighbours) can take well over 5 s to spawn.
    for _ in 0..2400 {
        let log = read(root.join("codex.log"));
        if log.lines().count() >= 3 {
            return log;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("codex never logged its start");
}

fn wait_for(path: &Path) {
    for _ in 0..2400 {
        if path.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("{} never appeared", path.display());
}

#[test]
fn a_background_codex_worker_runs_exec_and_is_done_once_it_reports() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let args = [
        "run",
        "--name",
        "cx",
        "--bg",
        "--agent",
        "codex",
        "--",
        "-m",
        "o9",
        "report it",
    ];
    let o = reeve_with(&root, &project, &args, &[("CLAUDECODE", "1")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let w = started(&root, "cx");
    assert_eq!(w["agent"], "codex");
    assert!(w["handle"].as_str().unwrap().parse::<u32>().is_ok(), "{w}");
    wait_for(&root.join("state/reeve/reports/cx.md"));
    let log = codex_log(&root);
    let mut lines = log.lines();
    assert_eq!(lines.next(), Some(project.to_str().unwrap()));
    let argv = lines.next().unwrap();
    assert!(
        argv.starts_with("exec --json --skip-git-repo-check -m o9 -s workspace-write --add-dir "),
        "{argv}"
    );
    let state = root.join("state/reeve");
    assert!(
        argv.contains(&format!(
            "--add-dir {} --add-dir {} report it",
            state.display(),
            root.join("reeve-home").display()
        )),
        "{argv}"
    );
    assert_eq!(lines.next(), Some("0"), "CLAUDECODE reached codex");
    assert!(read(state.join("logs/cx.jsonl")).contains("th-1"));
    let line = ls_line(&root, &project, "cx");
    assert!(
        line.contains(" done ") && line.contains(" codex ") && line.contains(" bg "),
        "{line}"
    );
    assert_eq!(read(root.join("claude.log")), "");
}

#[test]
fn a_codex_worker_that_exits_without_a_report_is_gone_with_how_to_resume_it() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let args = [
        "run", "--name", "cx", "--bg", "--agent", "codex", "--", "go",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "cx");
    let o = reeve(&root, &project, &["watch", "cx"]);
    assert_eq!(o.status.code(), Some(1));
    let err = String::from_utf8_lossy(&o.stdout);
    assert!(err.contains("cx gone without a report"), "{err}");
    assert!(
        err.contains("`codex exec resume th-1 \"MESSAGE\"`"),
        "{err}"
    );
    assert!(ls_line(&root, &project, "cx").contains(" gone "));
}

#[test]
fn codex_question_overrides_working() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"codex","agent_status":"working"}}}"#,
    )
    .unwrap();
    let o = reeve(
        &root,
        &project,
        &[
            "run", "--name", "cx", "--pane", "--agent", "codex", "--", "go",
        ],
    );
    assert!(o.status.success());
    started(&root, "cx");
    for tab in [
        "• Working (5m 15s • esc to interrupt)\n\n• Queued follow-up inputs\n  ? 1 question\n    ⇧← to answer\n\n› Ask Codex to do anything",
        "› 1. First\n  2. Second\n  3. Other\nenter submit ⌃] skip ⇧→ main prompt",
    ] {
        std::fs::write(root.join("pane-text"), tab).unwrap();
        assert_eq!(ls_state(&root, &project, "cx"), "blocked");
        let sent = reeve(&root, &project, &["send", "cx", "hello"]);
        assert!(sent.status.success());
        assert!(String::from_utf8_lossy(&sent.stderr).contains("does not answer"));
    }
    std::fs::write(root.join("pane-text"), "• Working").unwrap();
    assert_eq!(ls_state(&root, &project, "cx"), "running");
}

#[test]
fn a_codex_pane_worker_is_started_as_codex_and_followed_as_codex() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"codex","agent_status":"blocked"}}}"#,
    )
    .unwrap();
    let args = [
        "run", "--name", "cx", "--pane", "--agent", "codex", "--", "go",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(started(&root, "cx")["handle"], "p1");
    let herdr = read(root.join("herdr.log"));
    let start = herdr
        .lines()
        .find(|l| l.starts_with("agent start"))
        .unwrap();
    assert!(
        start.starts_with("agent start cx --kind codex --pane p1 "),
        "{start}"
    );
    assert!(
        start.contains(" -- -s workspace-write --add-dir "),
        "{start}"
    );
    assert!(ls_line(&root, &project, "cx").contains(" blocked "));
}

#[test]
fn a_worker_that_stops_at_a_question_on_start_keeps_its_tab_and_shows_blocked() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("start-error"), "agent_not_ready").unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"codex","agent_status":"blocked"}}}"#,
    )
    .unwrap();
    let args = [
        "run", "--name", "cx", "--pane", "--agent", "codex", "--", "go",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let w = started(&root, "cx");
    assert!(w.get("error").is_none(), "{w}");
    assert!(!read(root.join("herdr.log")).contains("tab close"));
    assert!(ls_line(&root, &project, "cx").contains(" blocked "));
}

#[test]
fn a_claude_refusing_w_in_an_untrusted_folder_asks_for_trust_then_starts_the_worker() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("start-error"), "timeout").unwrap();
    std::fs::write(root.join("start-error-next"), "agent_not_ready").unwrap();
    std::fs::write(
        root.join("pane-text"),
        "$ claude -w w go\nError creating worktree: Workspace trust not yet accepted. Run `claude` \
         once in this directory and accept the trust dialog, then retry with --worktree.\n$ \n",
    )
    .unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"blocked"}}}"#,
    )
    .unwrap();
    let args = ["run", "--name", "w", "--pane", "--", "-w", "w", "go"];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let w = started(&root, "w");
    assert!(w.get("error").is_none(), "{w}");
    let herdr = read(root.join("herdr.log"));
    assert!(
        herdr.contains("\nagent start w --kind claude --pane p1 --timeout 10000 --\n"),
        "{herdr}"
    );
    assert!(!herdr.contains("tab close"), "{herdr}");
    assert!(ls_line(&root, &project, "w").contains(" blocked "));

    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"idle"}}}"#,
    )
    .unwrap();
    let herdr = herdr_until(&root, "agent prompt p1 /exit\nagent start w ");
    let after = herdr.split("agent prompt p1 /exit\n").nth(1).unwrap();
    assert!(after.contains(" -- -w w "), "{herdr}");
    assert!(!herdr.contains("tab close"), "{herdr}");
}

#[test]
fn a_codex_that_claims_its_pane_before_herdr_is_done_is_found_there_and_named() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(root.join("start-error"), "agent_name_not_found").unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"codex","agent_status":"working"}}}"#,
    )
    .unwrap();
    let args = [
        "run", "--name", "cx", "--pane", "--agent", "codex", "--", "go",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let w = started(&root, "cx");
    assert!(w.get("error").is_none(), "{w}");
    let herdr = read(root.join("herdr.log"));
    assert!(herdr.contains("agent rename p1 cx"), "{herdr}");
    assert!(!herdr.contains("tab close"), "{herdr}");
    assert!(ls_line(&root, &project, "cx").contains(" running "));
}

#[test]
fn codex_without_a_name_runs_in_the_foreground_but_never_in_the_background_or_a_sandbox() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(&root, &project, &["run", "--agent", "codex", "--", "hi"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(read(root.join("codex.log")).lines().nth(1), Some("hi"));
    let bg = reeve(
        &root,
        &project,
        &["run", "--agent", "codex", "--bg", "--", "hi"],
    );
    assert!(!bg.status.success());
    assert!(String::from_utf8_lossy(&bg.stderr).contains("pass --name"));
    let sb = ["run", "--agent", "codex", "--sandbox", "--", "hi"];
    assert!(!reeve(&root, &project, &sb).status.success());
}

fn commit(project: &Path) {
    let args = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ];
    let ok = Command::new("git")
        .args(args)
        .current_dir(project)
        .status()
        .unwrap();
    assert!(ok.success());
}

#[test]
fn a_worktree_worker_starts_in_its_own_worktree_under_the_main_checkout() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    commit(&project);
    let args = [
        "run",
        "--name",
        "wt",
        "--bg",
        "--worktree",
        "--agent",
        "codex",
        "--",
        "go",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "wt");
    let tree = project.join(".claude/worktrees/wt");
    assert_eq!(worker_cwd(&root, "wt"), tree.to_str().unwrap());
    assert_eq!(codex_log(&root).lines().next(), tree.to_str());
    let branch = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(&tree)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&branch.stdout).trim(),
        "worktree-wt"
    );

    // Once that worker is gone, a restart under the same name, even from inside the worktree,
    // uses it again.
    let o = reeve(&root, &project, &["watch", "wt"]);
    assert_eq!(o.status.code(), Some(1));
    let o = reeve(&root, &tree, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "wt");
    assert_eq!(worker_cwd(&root, "wt"), tree.to_str().unwrap());
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A checkout with one pushed commit on `main` and a bare `origin` it pushes to; returns
/// the checkout's HEAD.
fn origin_project() -> (tempfile::TempDir, PathBuf, PathBuf, String) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let origin = root.join("origin.git");
    git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    let project = root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["commit", "-q", "--allow-empty", "-m", "a"]);
    let local = git(&project, &["rev-parse", "HEAD"]);
    git(&project, &["push", "-q", "origin", "main"]);
    (d, root, project, local)
}

#[test]
fn a_worktree_worker_starts_at_the_fetched_default_branch_not_the_local_head() {
    let (_d, root, project, local) = origin_project();
    // The origin moves on while this checkout stays where it was.
    let other = root.join("other");
    git(
        &root,
        &[
            "clone",
            "-q",
            root.join("origin.git").to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    git(&other, &["commit", "-q", "--allow-empty", "-m", "b"]);
    let remote = git(&other, &["rev-parse", "HEAD"]);
    git(&other, &["push", "-q", "origin", "main"]);

    let args = [
        "run",
        "--name",
        "wt",
        "--bg",
        "--worktree",
        "--agent",
        "codex",
        "--",
        "go",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!String::from_utf8_lossy(&o.stderr).contains("couldn't fetch"));
    started(&root, "wt");
    let tree = project.join(".claude/worktrees/wt");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), remote);
    // The main checkout's own HEAD and working tree are untouched.
    assert_eq!(git(&project, &["rev-parse", "HEAD"]), local);
    assert_eq!(git(&project, &["branch", "--show-current"]), "main");
}

#[test]
fn a_failed_fetch_starts_the_worktree_from_the_local_head_with_a_warning() {
    let (_d, root, project, local) = origin_project();
    // The origin is gone, so the fetch before creating the worktree fails.
    std::fs::remove_dir_all(root.join("origin.git")).unwrap();
    let args = [
        "run",
        "--name",
        "wt",
        "--bg",
        "--worktree",
        "--agent",
        "codex",
        "--",
        "go",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        stderr.matches("couldn't fetch from origin").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("local HEAD"), "{stderr}");
    started(&root, "wt");
    let tree = project.join(".claude/worktrees/wt");
    assert_eq!(git(&tree, &["rev-parse", "HEAD"]), local);
}

#[test]
fn a_handoff_from_a_codex_session_starts_a_codex_successor() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(project.join("n.md"), "Goal: ship it.").unwrap();
    let args = ["handoff", "--name", "next", "--notes", "n.md", "--bg"];
    let o = reeve_with(&root, &project, &args, &[("CODEX_THREAD_ID", "th-0")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(started(&root, "next")["agent"], "codex");
    assert!(codex_log(&root).contains("exec --json"));
    assert_eq!(read(root.join("claude.log")), "");

    let to_claude = [&args[..], &["--agent", "claude"]].concat();
    let to_claude: Vec<&str> = to_claude
        .iter()
        .map(|a| if *a == "next" { "next2" } else { a })
        .collect();
    let o = reeve_with(&root, &project, &to_claude, &[("CODEX_THREAD_ID", "th-0")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(started(&root, "next2").get("agent").is_none());
    assert!(read(root.join("claude.log")).contains("--bg"));
}

#[test]
fn a_handoff_successor_is_kept_open_like_run_keep_open() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(project.join("n.md"), "Goal.").unwrap();
    let args = ["handoff", "--name", "next", "--notes", "n.md", "--bg"];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(root.join("state/reeve/reports/next.keep-open").exists());
}

fn idle_pane(root: &Path, input: &str) {
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"idle"}}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("pane-text"),
        format!(
            "⏺ Bash(reeve handoff --name next --notes n.md)\n⏺ Handed off.\n\
             ──────────── old ─\n❯ {input}\n────────────\n  footer\n"
        ),
    )
    .unwrap();
}

#[test]
fn a_handoff_from_a_reeve_pane_remembers_it_as_the_predecessor() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["old"]);
    // Still working, so the follow that the handoff starts leaves it open.
    working_pane(&root);
    std::fs::write(project.join("n.md"), "Goal.").unwrap();
    let args = ["handoff", "--name", "next", "--notes", "n.md", "--bg"];
    let o = reeve_with(&root, &project, &args, &[("HERDR_PANE_ID", "p-old")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(read(root.join("state/reeve/handoffs/next.from")), "old");

    // A session reeve did not start has no worker to close.
    let args = ["handoff", "--name", "next2", "--notes", "n.md", "--bg"];
    let o = reeve_with(&root, &project, &args, &[("HERDR_PANE_ID", "p-user")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!root.join("state/reeve/handoffs/next2.from").exists());
}

#[test]
fn ls_closes_the_predecessor_once_it_is_quiet_and_says_why_until_then() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["old"]);
    std::fs::create_dir_all(root.join("state/reeve/handoffs")).unwrap();
    let from = root.join("state/reeve/handoffs/next.from");
    std::fs::write(&from, "old").unwrap();
    let ls = |args: &[&str]| {
        let o = reeve(&root, &project, args);
        String::from_utf8_lossy(&o.stdout).to_string()
    };

    // No report yet: the successor is told what to do about it.
    idle_pane(&root, "");
    let out = ls(&["ls"]);
    assert!(
        out.contains(
            "reeve: old has no report yet; read its tab and `reeve close old` if nothing new is there"
        ),
        "{out}"
    );
    assert!(from.exists());

    // Without reeve's prompt hook, a tab where Claude Code folded the handoff into "Ran 1 shell
    // command" can't rule out a new message.
    report(&root, "old");
    std::fs::write(root.join("pane-text"), FOLDED).unwrap();
    let out = ls(&["ls"]);
    assert!(
        out.contains("reeve: old has a tab that no longer shows the handoff to next")
            && out.contains("`reeve close old` if nothing new is there"),
        "{out}"
    );
    assert!(from.exists());

    // A report, but something typed in its box.
    report(&root, "old");
    idle_pane(&root, "start a worker on the reeve close fix");
    let out = ls(&["ls"]);
    assert!(
        out.contains("reeve: old has unsent input: \"start a worker on the reeve close fix\""),
        "{out}"
    );
    assert!(!read(root.join("herdr.log")).contains("pane close"));
    assert!(from.exists());

    // Box emptied: the next ls, here the brief one the hook runs, closes it.
    idle_pane(&root, "");
    let out = ls(&["ls", "--brief"]);
    assert!(
        out.contains("reeve: closed old, which handed off to next"),
        "{out}"
    );
    assert!(read(root.join("herdr.log")).contains("pane close p-old"));
    assert!(!from.exists());
}

/// A predecessor's tab after the handoff, as Claude Code shows it with the Bash call folded.
const FOLDED: &str = "⏺ Ran 1 shell command\n⏺ Handed off.\n──── old ─\n❯ \n────\n  footer\n";

fn working_pane(root: &Path) {
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"working"}}}"#,
    )
    .unwrap();
}

/// `old` hands off to a pane successor `next` from its pane while it is still working.
fn hand_off_from_pane(root: &Path, project: &Path) {
    registry(root, &["old"]);
    working_pane(root);
    std::fs::write(project.join("n.md"), "Goal.").unwrap();
    let args = ["handoff", "--name", "next", "--notes", "n.md", "--pane"];
    let o = reeve_with(root, project, &args, &[("HERDR_PANE_ID", "p-old")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(root, "next");
}

#[test]
fn a_handoff_closes_its_predecessor_once_it_is_idle_with_a_report_without_another_ls() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    hand_off_from_pane(&root, &project);
    // Without reeve's prompt hook, no message is forwarded, so the tab is searched.
    assert!(!root.join("state/reeve/handoffs/next.forwards").exists());
    // It finishes its reply, writes its report and goes idle; nobody runs `reeve ls`.
    report(&root, "old");
    idle_pane(&root, "");
    herdr_until(&root, "pane close p-old");
}

#[test]
fn with_reeves_prompt_hook_a_predecessor_closes_once_idle_though_its_tab_hides_the_handoff() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve(&root, &project, &["setup", "claude"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    hand_off_from_pane(&root, &project);
    assert!(root.join("state/reeve/handoffs/next.forwards").exists());
    // The hook sends every later prompt on, so only the input box counts from the start, and
    // no report is needed: the hook keeps the predecessor from ever writing one.
    idle_pane(&root, "");
    std::fs::write(root.join("pane-text"), FOLDED).unwrap();
    herdr_until(&root, "pane close p-old");
}

/// `reeve hook context` in the pane `pane`, for the user's prompt `prompt`.
fn prompt_hook(dir: &Path, from: &Path, pane: &str, prompt: &str) -> Output {
    let payload = serde_json::json!({
        "hook_event_name": "UserPromptSubmit",
        "prompt": prompt,
        "transcript_path": dir.join("no-transcript.jsonl"),
    });
    hook(dir, from, pane, &payload)
}

/// `reeve hook context` in the pane `pane`, with `payload` on stdin.
fn hook(dir: &Path, from: &Path, pane: &str, payload: &Value) -> Output {
    use std::io::Write;
    let mut c = Command::new(env!("CARGO_BIN_EXE_reeve"))
        .args(["hook", "context"])
        .current_dir(from)
        .env("PATH", fakes(dir))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("REEVE_HOME", dir.join("reeve-home"))
        .env("REEVE_EVENTS", dir.join("events.jsonl"))
        .env("CLAUDE_CONFIG_DIR", dir.join("claude-config"))
        .env("CODEX_HOME", dir.join("codex-home"))
        .env("HERDR_ENV", "1")
        .env("HERDR_PANE_ID", pane)
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    c.wait_with_output().unwrap()
}

/// Waits until herdr's log contains `what`, and returns the log.
fn herdr_until(root: &Path, what: &str) -> String {
    for _ in 0..800 {
        let log = read(root.join("herdr.log"));
        if log.contains(what) {
            return log;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!(
        "herdr never got {what:?}:\n{}",
        read(root.join("herdr.log"))
    );
}

/// A predecessor `old` that handed off to `next` and wrote its report, both idle in their panes.
/// Its tab no longer shows the handoff: its history moved on since.
fn handed_off(root: &Path) {
    registry(root, &["old", "next"]);
    report(root, "old");
    std::fs::create_dir_all(root.join("state/reeve/handoffs")).unwrap();
    std::fs::write(root.join("state/reeve/handoffs/next.from"), "old").unwrap();
    idle_pane(root, "");
    std::fs::write(
        root.join("pane-text"),
        "⏺ Compacted.\n❯ also check the docs\n──── old ─\n❯ \n────\n  footer\n",
    )
    .unwrap();
}

/// The unread messages in the local inbox, oldest first.
fn unread(root: &Path) -> Vec<Value> {
    let dir = root.join("reeve-home/inbox");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
        .collect();
    names.sort();
    names
        .iter()
        .map(|n| serde_json::from_str(&read(dir.join(n))).unwrap())
        .collect()
}

#[test]
fn a_message_to_the_predecessor_after_the_handoff_goes_to_the_successors_inbox_then_it_closes() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    handed_off(&root);

    let o = prompt_hook(
        &root,
        &project,
        "p-old",
        "also check the docs\nand the README",
    );
    assert!(o.status.success());
    // The predecessor doesn't act on it: the prompt is blocked there, saying where it went.
    let out: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(out["decision"], "block", "{out}");
    assert!(out["reason"].as_str().unwrap().contains("next"), "{out}");

    // It waits in the successor's inbox, whole; nothing is typed into any tab.
    let msgs = unread(&root);
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0]["to"], "next");
    assert_eq!(msgs[0]["from"], "old");
    let body = msgs[0]["body"].as_str().unwrap();
    assert!(
        body.ends_with("also check the docs\nand the README"),
        "{body}"
    );

    herdr_until(&root, "pane close p-old");
    assert!(!read(root.join("herdr.log")).contains("agent prompt"));
    let from = root.join("state/reeve/handoffs/next.from");
    for _ in 0..800 {
        if !from.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(!from.exists());
    assert!(!root.join("state/reeve/handoffs/next.forwards").exists());
}

#[test]
fn send_refuses_an_unknown_local_name_and_queues_for_a_worker() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["a"]);
    let o = reeve(&root, &project, &["send", "nobody", "hi"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("no worker nobody"), "{err}");
    assert!(err.contains("NAME@REMOTE"), "{err}");
    assert!(unread(&root).is_empty());

    let o = reeve(&root, &project, &["send", "a", "please rebase"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.starts_with("queued ") && out.contains("for a"), "{out}");
    let msgs = unread(&root);
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["to"], "a");
    assert_eq!(msgs[0]["body"], "please rebase");
}

#[test]
fn follow_prints_each_message_for_the_calling_worker_once() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["a", "b"]);
    let send = |to: &str, text: &str| {
        let o = reeve(&root, &project, &["send", to, text, "--from", "boss"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    send("a", "first\nsecond line");
    send("b", "not for a");
    let follow = || {
        let o = reeve_with(
            &root,
            &project,
            &["inbox", "--follow", "--rounds", "2"],
            &[("HERDR_PANE_ID", "p-a")],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let out = follow();
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(out.contains("from boss"), "{out}");
    assert!(
        out.contains("first") && out.contains("second line"),
        "{out}"
    );
    assert!(!out.contains("not for a"), "{out}");
    // Re-armed, it shows nothing it showed before; b's message is still b's.
    assert_eq!(follow(), "");
    let left = unread(&root);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["to"], "b");

    // A session that is no named worker is told how to name one.
    let o = reeve_with(
        &root,
        &project,
        &["inbox", "--follow", "--rounds", "1"],
        &[("HERDR_PANE_ID", "p-user")],
    );
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("--to NAME"));
    let o = reeve(
        &root,
        &project,
        &["inbox", "--follow", "--to", "b", "--rounds", "1"],
    );
    assert!(String::from_utf8_lossy(&o.stdout).contains("not for a"));
}

#[test]
fn a_busy_worker_sees_its_messages_at_its_next_tool_call_once() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["a"]);
    let o = reeve(
        &root,
        &project,
        &["send", "a", "stop and push", "--from", "boss"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let payload = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "transcript_path": root.join("no-transcript.jsonl"),
    });
    let o = hook(&root, &project, "p-a", &payload);
    let out: Value = serde_json::from_slice(&o.stdout).unwrap();
    let ctx = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert!(
        ctx.contains("stop and push") && ctx.contains("boss"),
        "{ctx}"
    );
    // Shown once: neither the next hook nor a follow shows it again.
    assert_eq!(
        String::from_utf8_lossy(&hook(&root, &project, "p-a", &payload).stdout),
        ""
    );
    let o = reeve_with(
        &root,
        &project,
        &["inbox", "--follow", "--rounds", "1"],
        &[("HERDR_PANE_ID", "p-a")],
    );
    assert_eq!(String::from_utf8_lossy(&o.stdout), "");
    // Another worker's hook doesn't see it.
    reeve(&root, &project, &["send", "a", "again"]);
    assert_eq!(
        String::from_utf8_lossy(&hook(&root, &project, "p-b", &payload).stdout),
        ""
    );
}

#[test]
fn ls_shows_unread_messages_and_a_worker_is_told_to_follow_its_inbox_at_start() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["a", "b"]);
    let plain =
        String::from_utf8_lossy(&reeve(&root, &project, &["ls", "--all"]).stdout).into_owned();
    assert!(!plain.contains("UNREAD"), "{plain}");
    reeve(&root, &project, &["send", "a", "one"]);
    reeve(&root, &project, &["send", "a", "two"]);
    let ls = String::from_utf8_lossy(&reeve(&root, &project, &["ls", "--all"]).stdout).into_owned();
    assert!(ls.lines().next().unwrap().contains("UNREAD"), "{ls}");
    let cols = |name: &str| -> Vec<String> {
        ls.lines()
            .find(|l| l.starts_with(&format!("{name} ")))
            .unwrap()
            .split_whitespace()
            .map(String::from)
            .collect()
    };
    assert_eq!(cols("a")[5], "2", "{ls}");
    assert_ne!(cols("b")[5], "2", "{ls}");

    let brief = |pane: &str| {
        let o = reeve_with(
            &root,
            &project,
            &["ls", "--brief"],
            &[("HERDR_PANE_ID", pane)],
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let me = brief("p-a");
    assert!(me.contains("You are worker a"), "{me}");
    assert!(me.contains("`reeve inbox --follow`"), "{me}");
    assert!(me.contains("Monitor") && me.contains("1800000"), "{me}");
    assert!(!brief("p-user").contains("You are worker"));
}

#[test]
fn ls_leaves_out_old_finished_workers_whose_pane_is_gone_but_never_a_live_one() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    // Both started long ago and the fake herdr knows no pane: b, gone, is finished history;
    // a wrote its report just now, so it stays until 12 hours after that.
    registry(&root, &["a", "b"]);
    report(&root, "a");
    let ls =
        |args: &[&str]| String::from_utf8_lossy(&reeve(&root, &project, args).stdout).into_owned();
    let out = ls(&["ls"]);
    assert!(out.contains("\na ") && !out.contains("\nb "), "{out}");
    assert!(
        out.trim_end().ends_with(
            "\n1 older finished worker (agent gone, finished over 12h ago): `reeve ls --all`"
        ),
        "{out}"
    );
    let brief = ls(&["ls", "--brief"]);
    assert!(
        brief.starts_with(
            "reeve: 1 worker: a done (report ready) (1 older finished: `reeve ls --all`)."
        ),
        "{brief}"
    );
    let all = ls(&["ls", "--all"]);
    assert!(all.contains("\na ") && all.contains("\nb "), "{all}");
    assert!(!all.contains("older finished"), "{all}");
    // An old worker whose pane is still there stays, done or not.
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"idle"}}}"#,
    )
    .unwrap();
    let out = ls(&["ls"]);
    assert!(out.contains("\na ") && out.contains("\nb "), "{out}");
    assert!(!out.contains("older finished"), "{out}");
    let brief = ls(&["ls", "--brief"]);
    assert!(
        brief.starts_with("reeve: 2 workers: b idle without a report, a done"),
        "{brief}"
    );
}

#[test]
fn the_users_sessions_start_with_what_waits_on_them_and_plain_workers_dont() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["a", "b"]);
    let b = root.join("state/reeve/reports/b.md");
    std::fs::write(&b, "partial\n\nThe PR needs opening.\n").unwrap();

    let brief = |pane: &str| {
        let o = reeve_with(
            &root,
            &project,
            &["ls", "--brief"],
            &[("HERDR_PANE_ID", pane)],
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let user = brief("p-user");
    assert!(user.contains("Waiting on you (1):"), "{user}");
    assert!(user.contains("- b partial, "), "{user}");
    assert!(user.contains("s: The PR needs opening."), "{user}");
    assert!(!brief("p-a").contains("Waiting on you"));
    std::fs::create_dir_all(root.join("state/reeve/handoffs")).unwrap();
    std::fs::write(root.join("state/reeve/handoffs/a.md"), "notes").unwrap();
    assert!(brief("p-a").contains("Waiting on you (1):"));

    let o = reeve(&root, &project, &["waiting"]);
    assert!(o.status.success());
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(out.starts_with("Waiting on you (1):"), "{out}");
    std::fs::write(&b, "done\n\nOpened the PR.\n").unwrap();
    let out = String::from_utf8_lossy(&reeve(&root, &project, &["waiting"]).stdout).into_owned();
    assert!(!out.contains("Waiting on you"), "{out}");
    assert!(out.contains("Done in the last 2 days (1): b."), "{out}");
}

#[test]
fn reeve_waiting_writes_a_page_and_prints_json() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["b"]);
    std::fs::write(
        root.join("state/reeve/reports/b.md"),
        "partial\n\nThe PR needs opening.\n",
    )
    .unwrap();
    let page = root.join("page/waiting.html");
    let args = [
        "waiting",
        "--html",
        page.to_str().unwrap(),
        "--follow",
        "--rounds",
        "1",
    ];
    let o = reeve(&root, &project, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(read(page).contains("<b>b</b> partial, "));
    let o = reeve(&root, &project, &["waiting", "--json"]);
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["waiting"][0]["name"], "b");
}

#[test]
fn a_closed_worker_stops_waiting_and_keeps_its_report() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["b"]);
    let b = root.join("state/reeve/reports/b.md");
    std::fs::write(&b, "partial\n\nThe PR needs opening.\n").unwrap();
    let o = reeve(&root, &project, &["close", "b"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&reeve(&root, &project, &["waiting"]).stdout).into_owned();
    assert!(!out.contains("Waiting on you"), "{out}");
    assert!(out.contains("Done in the last 2 days (1): b."), "{out}");
    assert!(read(b).starts_with("partial"));
}

#[test]
fn a_session_that_wrote_its_own_report_and_handed_off_stops_waiting() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["old"]);
    let old = root.join("state/reeve/reports/old.md");
    std::fs::write(&old, "partial\n\nI ran past the threshold.\n").unwrap();
    std::fs::write(project.join("n.md"), "Goal.").unwrap();
    let args = ["handoff", "--name", "next", "--notes", "n.md", "--bg"];
    let o = reeve_with(&root, &project, &args, &[("HERDR_PANE_ID", "p-old")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "next");
    assert_eq!(worker_field(&root, "next", "predecessor"), "old");
    let out = String::from_utf8_lossy(&reeve(&root, &project, &["waiting"]).stdout).into_owned();
    assert!(!out.contains("old partial"), "{out}");
}

#[test]
fn a_prompt_in_a_session_that_has_not_handed_off_is_left_alone() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    handed_off(&root);
    let o = prompt_hook(&root, &project, "p-next", "hello");
    assert!(o.status.success());
    assert_eq!(String::from_utf8_lossy(&o.stdout), "");
    assert!(!read(root.join("herdr.log")).contains("agent prompt"));
}

/// Writes `name`'s report and dates it `secs` back, past the time a push waits for it to settle.
fn settled_report(root: &Path, name: &str, text: &str, secs: u64) {
    let path = root.join(format!("state/reeve/reports/{name}.md"));
    std::fs::write(&path, text).unwrap();
    let f = std::fs::File::options().write(true).open(&path).unwrap();
    f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
        .unwrap();
}

fn worker_field(root: &Path, name: &str, field: &str) -> Value {
    let v: Value = serde_json::from_str(&read(root.join("state/reeve/workers.json"))).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .map(|w| w[field].clone())
        .unwrap()
}

#[test]
fn a_report_reaches_the_session_that_started_the_worker_once_whenever_it_looks() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let boss = [("CLAUDE_CODE_SESSION_ID", "s-boss")];
    let o = reeve_with(
        &root,
        &project,
        &["run", "--name", "kid", "--", "do it"],
        &boss,
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "kid");
    assert_eq!(worker_field(&root, "kid", "parent"), "session-s-boss");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("reeve inbox --follow"), "{err}");

    let follow = || {
        let o = reeve_with(
            &root,
            &project,
            &["inbox", "--follow", "--rounds", "2"],
            &boss,
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    // Busy: the parent isn't following while the worker finishes; nothing is lost meanwhile.
    assert_eq!(follow(), "");
    settled_report(&root, "kid", "done\nAll 20 runs green.\n\nDetails…", 5);
    assert!(reeve(&root, &project, &["ls"]).status.success());
    let out = follow();
    assert_eq!(out.lines().count(), 1, "{out}");
    assert!(
        out.contains("from kid: done: All 20 runs green. (`reeve report kid`)"),
        "{out}"
    );
    // Re-armed after a restart or compaction, it shows nothing twice; polling still says done.
    assert_eq!(follow(), "");
    assert_eq!(worker_field(&root, "kid", "pushed"), true);
    let ls = String::from_utf8_lossy(&reeve(&root, &project, &["ls"]).stdout).into_owned();
    assert!(ls.contains("done"), "{ls}");
}

#[test]
fn a_worker_started_by_a_worker_pushes_to_it_and_its_tool_hook_shows_it() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["boss"]);
    let o = reeve_with(
        &root,
        &project,
        &["run", "--name", "kid", "--bg", "--", "do it"],
        &[("HERDR_PANE_ID", "p-boss")],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "kid");
    assert_eq!(worker_field(&root, "kid", "parent"), "boss");
    settled_report(&root, "kid", "partial\nPR pushed; gh pr create blocked", 5);
    // The parent is busy in one long turn: its next tool call carries the push.
    let payload = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "transcript_path": root.join("no-transcript.jsonl"),
    });
    let o = hook(&root, &project, "p-boss", &payload);
    let out: Value = serde_json::from_slice(&o.stdout).unwrap();
    let ctx = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        ctx.contains("from kid") && ctx.contains("partial: PR pushed; gh pr create blocked"),
        "{ctx}"
    );
    assert_eq!(
        String::from_utf8_lossy(&hook(&root, &project, "p-boss", &payload).stdout),
        ""
    );
}

#[test]
fn a_push_whose_parent_never_looks_stays_in_the_inbox_and_the_worker_reads_done() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let o = reeve_with(
        &root,
        &project,
        &["run", "--name", "kid", "--", "do it"],
        &[("CLAUDE_CODE_SESSION_ID", "s-gone")],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "kid");
    settled_report(&root, "kid", "failed\nno disk", 5);
    let ls = String::from_utf8_lossy(&reeve(&root, &project, &["ls"]).stdout).into_owned();
    assert!(ls.contains("done"), "{ls}");
    let left = unread(&root);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0]["to"], "session-s-gone");
    assert_eq!(left[0]["from"], "kid");
    let listed = String::from_utf8_lossy(&reeve(&root, &project, &["inbox"]).stdout).into_owned();
    assert!(listed.contains("failed: no disk"), "{listed}");
}

#[test]
fn a_handoff_passes_the_parent_on_takes_over_the_workers_and_reports_the_predecessor() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    registry(&root, &["old", "kid"]);
    let path = root.join("state/reeve/workers.json");
    let mut all: Value = serde_json::from_str(&read(path.clone())).unwrap();
    all[0]["parent"] = "session-s-boss".into();
    all[1]["parent"] = "old".into();
    std::fs::write(&path, all.to_string()).unwrap();
    std::fs::write(project.join("n.md"), "Goal.").unwrap();
    let args = ["handoff", "--name", "next", "--notes", "n.md", "--bg"];
    let o = reeve_with(&root, &project, &args, &[("HERDR_PANE_ID", "p-old")]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "next");
    assert_eq!(worker_field(&root, "next", "parent"), "session-s-boss");
    assert_eq!(worker_field(&root, "kid", "parent"), "next");
    let report = read(root.join("state/reeve/reports/old.md"));
    assert!(
        report.starts_with("partial\n") && report.contains("next"),
        "{report}"
    );
    // Once settled, the predecessor's parent hears where the work went, once.
    settled_report(&root, "old", &report, 5);
    let follow = || {
        let o = reeve_with(
            &root,
            &project,
            &["inbox", "--follow", "--rounds", "1"],
            &[("CLAUDE_CODE_SESSION_ID", "s-boss")],
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let out = follow();
    assert!(
        out.contains("from old: partial: Handed off to next"),
        "{out}"
    );
    assert_eq!(follow(), "");
}

#[test]
fn a_prompt_file_reaches_the_worker_verbatim_past_any_shell() {
    let (d, project, elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let prompt = "run `reeve ls`, $(gh pr create) and $HOME with \"quotes\" and 'more'";
    std::fs::write(elsewhere.join("p.md"), format!("{prompt}\n")).unwrap();
    let cwd = project.display().to_string();
    let args = [
        "run",
        "--name",
        "w",
        "--bg",
        "--cwd",
        &cwd,
        "--prompt-file",
        "p.md",
        "--",
        "--model",
        "opus",
    ];
    let o = reeve(&root, &elsewhere, &args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "w");
    let log = read(root.join("claude.log"));
    assert!(log.contains("--model opus"), "{log}");
    assert!(log.contains(&format!("-n w {prompt} When")), "{log}");
}

#[test]
fn a_prompt_file_of_dash_is_read_from_stdin() {
    use std::io::Write;
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let args = ["run", "--name", "w", "--bg", "--prompt-file", "-"];
    let mut child = command(&root, &project, &args, &[])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"fix `this`")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "w");
    assert!(read(root.join("claude.log")).contains("fix `this` When"));
}

#[test]
fn a_prompt_file_that_cannot_be_read_starts_nothing() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    let args = ["run", "--name", "w", "--bg", "--prompt-file", "nope.md"];
    let o = reeve(&root, &project, &args);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("--prompt-file nope.md"), "{err}");
    assert!(read(root.join("claude.log")).is_empty());
}

#[test]
fn the_follower_nudges_a_worker_stopped_on_an_api_error_once_the_api_answers() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"idle"}}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("pane-text"),
        "⏺ Bash(cargo test)\n  ⎿  API Error: Can't reach the API server\n\n> \n",
    )
    .unwrap();
    let o = reeve(
        &root,
        &project,
        &["run", "--name", "w", "--pane", "--", "go"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "w");
    let api = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = api.local_addr().unwrap().to_string();
    let env = [
        ("REEVE_NET_CHECK", addr.as_str()),
        ("REEVE_AUTO_CLOSE", "1"),
    ];
    let mut follower = command(&root, &project, &["autoclose", "w"], &env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let nudge = "pane run p1 reeve: the API answers again.";
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !read(root.join("herdr.log")).contains(nudge) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // A second pass inside the gap types nothing more.
    std::thread::sleep(std::time::Duration::from_secs(11));
    let _ = follower.kill();
    let _ = follower.wait();
    let herdr = read(root.join("herdr.log"));
    assert_eq!(herdr.matches(nudge).count(), 1, "{herdr}");
}

/// The outage replay for the nudge's benchmark: a worker stopped on an API error, its follower
/// running, and the API back after a pass that found it down. Prints when a line was typed into
/// its tab, or that nothing was within a minute, which leaves the nudge to the person or the
/// orchestrator. `REEVE_BENCH_BIN=$(command -v reeve) cargo test --test run -- --ignored
/// bench_nudge --nocapture` runs it against the installed build.
#[test]
#[ignore]
fn bench_nudge_after_an_outage() {
    let (d, project, _elsewhere) = dirs();
    let root = d.path().canonicalize().unwrap();
    std::fs::write(
        root.join("pane.json"),
        r#"{"result":{"pane":{"agent":"claude","agent_status":"idle"}}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("pane-text"),
        "⏺ Bash(cargo test)\n  ⎿  API Error: Can't reach the API server\n\n> \n",
    )
    .unwrap();
    let o = reeve(
        &root,
        &project,
        &["run", "--name", "w", "--pane", "--", "go"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    started(&root, "w");
    let down = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = down.local_addr().unwrap().to_string();
    drop(down);
    let env = [
        ("REEVE_NET_CHECK", addr.as_str()),
        ("REEVE_AUTO_CLOSE", "1"),
    ];
    let mut follower = command(&root, &project, &["autoclose", "w"], &env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(13));
    let _api = std::net::TcpListener::bind(&addr).unwrap();
    let back = std::time::Instant::now();
    let typed = || read(root.join("herdr.log")).contains("pane run p1 ");
    while !typed() && back.elapsed() < std::time::Duration::from_secs(60) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = follower.kill();
    let _ = follower.wait();
    match typed() {
        true => println!(
            "bench nudge: typed {} ms after the API came back",
            back.elapsed().as_millis()
        ),
        false => println!("bench nudge: nothing typed within 60 s; 1 intervention needed"),
    }
}

/// How often reeve asked `claude agents --json` so far.
fn asked_claude(root: &Path) -> usize {
    read(root.join("claude.log"))
        .lines()
        .filter(|l| *l == "agents --json")
        .count()
}

#[test]
fn only_a_plain_ls_lists_claudes_sessions_for_pane_workers() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let args = ["run", "--name", "w", "--pane", "--", "go"];
    assert!(reeve(&root, &project, &args).status.success());
    started(&root, "w");
    for args in [&["ls", "--brief"][..], &["waiting"]] {
        let before = asked_claude(&root);
        assert!(reeve(&root, &project, args).status.success());
        assert_eq!(asked_claude(&root), before, "{args:?}");
    }
    assert!(reeve(&root, &project, &["ls"]).status.success());
    assert_eq!(asked_claude(&root), 1);
}

#[test]
fn the_brief_lists_claudes_sessions_once_for_background_workers() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let args = ["run", "--name", "w", "--bg", "--", "go"];
    assert!(reeve(&root, &project, &args).status.success());
    started(&root, "w");
    let before = asked_claude(&root);
    let o = reeve(&root, &project, &["ls", "--brief"]);
    assert!(o.status.success());
    assert_eq!(asked_claude(&root), before + 1);
}

/// Worker `w` in pane p1 with a session that `sleep` stands in for, at its prompt, and a heavy job
/// of its own that runs until `go` exists and then exits 3.
struct Session {
    dir: PathBuf,
    project: PathBuf,
    claude: std::process::Child,
    job: std::process::Child,
}

const IN_PANE: [(&str, &str); 3] = [
    ("HERDR_ENV", "1"),
    ("HERDR_PANE_ID", "p1"),
    ("CLAUDE_CODE_SESSION_ID", "sid-1"),
];

/// Takes three seconds to exit once told to, as Claude does on a busy machine.
const SLOW: &str = "trap 'sleep 3; exit' TERM; while :; do sleep 0.05; done";

impl Session {
    fn start(dir: &Path, project: &Path) -> Session {
        Session::of(dir, project, "exec sleep 600")
    }

    fn of(dir: &Path, project: &Path, claude: &str) -> Session {
        let run = [
            "run", "--name", "w", "--pane", "--", "--model", "haiku", "go",
        ];
        assert!(reeve(dir, project, &run).status.success());
        started(dir, "w");
        let claude = Command::new("sh").args(["-c", claude]).spawn().unwrap();
        let pane = r#"{"result":{"pane":{"agent":"claude","agent_status":"idle","agent_session":{"kind":"id","value":"sid-1"}}}}"#;
        std::fs::write(dir.join("pane.json"), pane).unwrap();
        std::fs::write(dir.join("pane-text"), "● Waiting.\n❯ \n").unwrap();
        let procs = serde_json::json!({"result": {"process_info": {"foreground_processes": [
            {"argv": ["caffeinate"], "pid": 1},
            {"argv": ["claude", "--model", "haiku", "-n", "w", "go"], "pid": claude.id()},
        ]}}});
        std::fs::write(dir.join("processes.json"), procs.to_string()).unwrap();
        std::fs::create_dir_all(dir.join("claude-config/projects/p")).unwrap();
        let s = Session {
            dir: dir.into(),
            project: project.into(),
            claude,
            job: heavy_job(dir, project, "gate", "go"),
        };
        s.mode("plan");
        s
    }

    fn mode(&self, mode: &str) {
        let line = format!(r#"{{"type":"user","permissionMode":"{mode}"}}"#);
        let at = self.dir.join("claude-config/projects/p/sid-1.jsonl");
        std::fs::write(at, line).unwrap();
    }

    fn marker(&self) -> PathBuf {
        self.dir.join("state/reeve/parked/w.json")
    }

    fn reeve(&self, args: &[&str]) -> Output {
        reeve_with(&self.dir, &self.project, args, &IN_PANE)
    }

    /// `reeve park`, once the job's runner has queued it.
    fn park(&self) {
        until("the worker to park", || {
            let o = self.reeve(&["park"]);
            o.status.success() && String::from_utf8_lossy(&o.stdout).contains("end your turn now")
        });
    }

    /// Waits for the session to be ended; its tab then holds a shell, and its background tasks,
    /// the job's caller among them, are gone.
    fn left(&mut self) {
        until("the session to be ended", || {
            self.claude.try_wait().unwrap().is_some()
        });
        std::fs::remove_file(self.dir.join("pane.json")).unwrap();
        std::fs::remove_file(self.dir.join("processes.json")).unwrap();
        unsafe { libc::kill(self.job.id() as i32, libc::SIGTERM) };
        self.job.wait().unwrap();
    }

    fn resumed(&self) -> Vec<String> {
        read(self.dir.join("herdr.log"))
            .lines()
            .filter(|l| l.starts_with("agent start") && l.contains("--resume"))
            .map(String::from)
            .collect()
    }

    fn state(&self) -> String {
        let out = self.reeve(&["ls"]).stdout;
        let out = String::from_utf8(out).unwrap();
        let line = out.lines().find(|l| l.starts_with("w ")).unwrap();
        line.split_whitespace().nth(1).unwrap().into()
    }
}

/// A heavy job of worker `w` that runs until `go` exists in `dir`, and then exits 3.
fn heavy_job(dir: &Path, project: &Path, label: &str, go: &str) -> std::process::Child {
    let script = format!(
        "while [ ! -e {} ]; do sleep 0.05; done; exit 3",
        dir.join(go).display()
    );
    let heavy = [
        "heavy", "--slots", "2", "--label", label, "--", "sh", "-c", &script,
    ];
    command(dir, project, &heavy, &IN_PANE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::write(self.dir.join("go"), "");
        for c in [&mut self.claude, &mut self.job] {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..1200 {
        if ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn a_parked_worker_leaves_and_its_jobs_end_resumes_it_in_its_tab_once() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let mut s = Session::start(&root, &project);
    s.park();
    assert_ne!(s.state(), "parked", "its session is still there");
    s.left();
    assert_eq!(s.state(), "parked");
    // A gone worker is told of at once, a parked one isn't news.
    let mut watch = command(&root, &project, &["watch", "w"], &IN_PANE)
        .stdout(std::fs::File::create(root.join("watch")).unwrap())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(4));
    watch.kill().unwrap();
    watch.wait().unwrap();
    assert_eq!(read(root.join("watch")), "");
    assert_eq!(s.resumed(), Vec::<String>::new());

    std::fs::write(root.join("go"), "").unwrap();
    let marker = s.marker();
    until("the session to come back", || !marker.exists());
    // Other sweeps find nothing left to do.
    s.reeve(&["ls"]);
    let resumed = s.resumed();
    assert_eq!(resumed.len(), 1, "{resumed:?}");
    let want = "agent start w --kind claude --pane p1 --timeout 10000 -- --model haiku -n w \
                --permission-mode plan --resume sid-1 reeve: you are back from `reeve park`: \
                heavy job gate ended with exit 3 (";
    assert!(resumed[0].starts_with(want), "{resumed:?}");
    assert!(resumed[0].contains("start the Monitor on `reeve inbox --follow` again"));
}

#[test]
fn a_message_brings_a_parked_worker_back_while_its_job_still_runs() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let mut s = Session::start(&root, &project);
    s.park();
    s.left();
    assert!(s.reeve(&["send", "w", "stop that"]).status.success());
    until("the session to come back", || !s.resumed().is_empty());
    assert!(
        s.resumed()[0].contains("a message arrived"),
        "{:?}",
        s.resumed()
    );
}

#[test]
fn a_session_with_unsent_input_stays_and_unpark_calls_the_parking_off() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let mut s = Session::start(&root, &project);
    std::fs::write(root.join("pane-text"), "● Waiting.\n❯ and then\n").unwrap();
    s.park();
    std::thread::sleep(std::time::Duration::from_secs(4));
    assert!(s.claude.try_wait().unwrap().is_none());
    let o = s.reeve(&["unpark", "w"]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("hadn't left yet"));
    std::fs::write(root.join("pane-text"), "● Waiting.\n❯ \n").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert!(s.claude.try_wait().unwrap().is_none());
    assert!(
        !s.reeve(&["unpark", "w"]).status.success(),
        "nothing to undo"
    );
}

#[test]
fn a_worker_whose_job_ends_before_it_left_stays_and_one_without_a_job_cannot_park() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let mut s = Session::start(&root, &project);
    std::fs::write(root.join("pane-text"), "● Working.\n❯ typing\n").unwrap();
    s.park();
    std::fs::write(root.join("go"), "").unwrap();
    let marker = s.marker();
    until("the parking to be dropped", || !marker.exists());
    assert!(s.claude.try_wait().unwrap().is_none());
    assert_eq!(s.resumed(), Vec::<String>::new());
    let o = s.reeve(&["park"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no heavy job of yours"));
}

#[test]
fn a_worker_parked_for_two_jobs_comes_back_when_both_have_ended() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let mut s = Session::start(&root, &project);
    let mut other = heavy_job(&root, &project, "e2e", "go-2");
    until("both jobs to run", || {
        let o = s.reeve(&["heavy", "ls"]);
        String::from_utf8_lossy(&o.stdout)
            .matches("running")
            .count()
            >= 2
    });
    s.park();
    s.left();
    unsafe { libc::kill(other.id() as i32, libc::SIGTERM) };
    other.wait().unwrap();
    std::fs::write(root.join("go-2"), "").unwrap();
    until("the first job to end", || {
        let o = s.reeve(&["heavy", "ls"]);
        String::from_utf8_lossy(&o.stdout).contains("ended")
    });
    std::thread::sleep(std::time::Duration::from_secs(1));
    s.reeve(&["ls"]);
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(s.resumed(), Vec::<String>::new());
    std::fs::write(root.join("go"), "").unwrap();
    until("the session to come back", || !s.marker().exists());
    let resumed = s.resumed().join("\n");
    for job in ["heavy job gate ended", "heavy job e2e ended"] {
        assert!(resumed.contains(job), "{resumed}");
    }
}

#[test]
fn a_session_slow_to_exit_is_resumed_in_the_mode_it_left_in_even_if_unparked_meanwhile() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let mut s = Session::of(&root, &project, SLOW);
    s.park();
    // The user changes it after `reeve park`.
    s.mode("default");
    until("the session to be told", || {
        read(s.marker()).contains(r#""told":true"#)
    });
    assert!(s.claude.try_wait().unwrap().is_none(), "still exiting");
    let unpark = command(&root, &project, &["unpark", "w"], &IN_PANE)
        .stdout(Stdio::null())
        .spawn();
    s.left();
    assert!(unpark.unwrap().wait().unwrap().success());
    let resumed = s.resumed();
    assert_eq!(resumed.len(), 1, "{resumed:?}");
    assert!(resumed[0].contains("--permission-mode default --resume sid-1"));
}

#[test]
fn a_parked_worker_whose_tab_was_closed_is_gone_and_says_how_to_resume_it() {
    let (d, project, _) = dirs();
    let root = d.path().canonicalize().unwrap();
    let mut s = Session::start(&root, &project);
    s.park();
    s.left();
    // Herdr gave the pane's id to a later tab.
    let other = r#"{"result":{"pane":{"terminal_id":"term-other"}}}"#;
    executable(&root.join("bin/herdr-other"), &format!("echo '{other}'"));
    let real = root.join("bin/herdr");
    std::fs::rename(&real, root.join("bin/herdr-real")).unwrap();
    std::fs::rename(root.join("bin/herdr-other"), &real).unwrap();
    // `command` writes the fakes again, so these run without it.
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_reeve"))
            .args(args)
            .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("REEVE_HOME", root.join("reeve-home"))
            .env("REEVE_EVENTS", root.join("events.jsonl"))
            .env("REEVE_HEAVY_DIR", root.join("heavy"))
            .env("CLAUDE_CONFIG_DIR", root.join("claude-config"))
            .output()
            .unwrap()
    };
    let ls = String::from_utf8(run(&["ls"]).stdout).unwrap();
    assert!(!ls.contains("parked"), "that tab is not its own: {ls}");
    let o = run(&["unpark", "w"]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("tab is closed; `claude --resume sid-1`"),
        "{err}"
    );
    assert!(!root.join("state/reeve/parked/w.json").exists());
    // One dropped from the registry leaves nothing that every hook would try to bring back.
    std::fs::write(root.join("state/reeve/parked/other.json"), "{}").unwrap();
    assert!(!run(&["unpark", "other"]).status.success());
    assert!(!root.join("state/reeve/parked/other.json").exists());
}
