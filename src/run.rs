//! `reeve run`: the one way reeve starts an agent, in the foreground or as a Claude Code
//! background session (`--bg`), on the host or in a sandbox.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::workers::Kind;

/// Where the agent runs.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    Host,
    /// A sandbox started for this run and removed when the agent exits.
    Ephemeral(String),
    /// A named sandbox, started if it isn't running and left running afterwards.
    Named(String),
}

pub fn target(sandbox: Option<Option<String>>, bg: bool, pid: u32) -> Result<Target, String> {
    match sandbox {
        None => Ok(Target::Host),
        Some(Some(name)) => Ok(Target::Named(name)),
        Some(None) if bg => Err(
            "--bg in a sandbox needs --sandbox <NAME>, so the sandbox outlives this command".into(),
        ),
        Some(None) => Ok(Target::Ephemeral(format!("reeve-run-{pid}"))),
    }
}

/// A worker started outside any repository loads no project's .claude/ settings, skills or hooks.
pub fn cwd_warning(dir: &Path) -> Option<String> {
    let in_repo = git(dir, &["rev-parse", "--is-inside-work-tree"]).is_ok();
    (!in_repo).then(|| {
        format!(
            "{} is not in a git repository, so the worker loads no project's .claude/ settings, skills or hooks; pass --cwd <project dir> to start it in the project",
            crate::setup::tilde(dir)
        )
    })
}

/// `REPO/.claude/worktrees/NAME`, where REPO is the main checkout that owns `common`, git's
/// common dir (`REPO/.git`, or the repo itself when bare).
pub fn worktree_dir(common: &Path, name: &str) -> PathBuf {
    let repo = match common.file_name() {
        Some(n) if n == ".git" => common.parent().unwrap_or(common),
        _ => common,
    };
    repo.join(".claude/worktrees").join(name)
}

pub fn worktree_branch(name: &str) -> String {
    format!("worktree-{name}")
}

pub fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let o = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !o.status.success() {
        return Err(io::Error::other(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// `git fetch --quiet REMOTE BRANCH` in `dir`, killed after 10 s so a slow or unreachable
/// remote can't stall starting a worker.
fn fetch(dir: &Path, remote: &str, branch: &str) -> Result<(), String> {
    let mut child = Command::new("git")
        .args(["fetch", "--quiet", remote, branch])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err("git fetch failed".into()),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("git fetch timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// The remote a new worktree branch is fetched from: the one the current branch tracks,
/// else `origin`, else none.
fn fetch_remote(from: &Path) -> Option<String> {
    let remotes = git(from, &["remote"]).ok()?;
    let has = |r: &str| remotes.lines().any(|x| x == r);
    if let Ok(up) = git(
        from,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    ) && let Some((remote, _)) = up.split_once('/')
        && has(remote)
    {
        return Some(remote.to_string());
    }
    has("origin").then(|| "origin".to_string())
}

/// The default branch of `remote`, as known from the last fetch: what `<remote>/HEAD`
/// points at, else `main` or `master` when they are known.
fn known_default(from: &Path, remote: &str) -> Option<String> {
    let head = format!("refs/remotes/{remote}/HEAD");
    if let Ok(short) = git(from, &["symbolic-ref", "--short", &head])
        && let Some(branch) = short.strip_prefix(&format!("{remote}/"))
    {
        return Some(branch.to_string());
    }
    ["main", "master"]
        .into_iter()
        .find(|b| {
            git(
                from,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/remotes/{remote}/{b}^{{commit}}"),
                ],
            )
            .is_ok()
        })
        .map(|b| b.to_string())
}

/// Where a new worktree branch starts: `<remote>/<default branch>`, fetched first so a
/// main checkout that hasn't been pulled doesn't hand a worker stale code. `None` (start
/// from the local HEAD, as before) when there is no remote to fetch from, or when fetching
/// fails, which warns once.
fn remote_base(from: &Path) -> Option<String> {
    let remote = fetch_remote(from)?;
    let candidates = match known_default(from, &remote) {
        Some(branch) => vec![branch],
        None => vec!["main".to_string(), "master".to_string()],
    };
    let mut why = String::new();
    for branch in &candidates {
        match fetch(from, &remote, branch) {
            Ok(()) => {
                let base = format!("{remote}/{branch}");
                if git(
                    from,
                    &["rev-parse", "--verify", "-q", &format!("{base}^{{commit}}")],
                )
                .is_ok()
                {
                    return Some(base);
                }
                why = format!("{base} is missing after fetching it");
            }
            Err(e) => why = e,
        }
    }
    eprintln!(
        "reeve: couldn't fetch from {remote} ({why}); the worktree starts from the local HEAD instead"
    );
    None
}

/// The worker's own worktree: made on branch `worktree-NAME` the first time, from the
/// remote's default branch (fetched first) when there is one to fetch from, else from
/// HEAD, and used again by a worker restarted under the same name.
pub fn worktree(from: &Path, name: &str) -> io::Result<PathBuf> {
    let common = git(
        from,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(|e| io::Error::other(format!("--worktree needs a git repository: {e}")))?;
    let dir = worktree_dir(Path::new(&common), name);
    if dir.exists() {
        git(&dir, &["rev-parse", "--is-inside-work-tree"]).map_err(|_| {
            io::Error::other(format!(
                "{} exists but isn't a git worktree",
                crate::setup::tilde(&dir)
            ))
        })?;
        return Ok(dir);
    }
    let branch = worktree_branch(name);
    let path = dir.to_string_lossy();
    let exists = git(
        from,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    );
    let base = if exists.is_ok() {
        None
    } else {
        remote_base(from)
    };
    let args: Vec<&str> = match (&exists, &base) {
        (Ok(_), _) => vec!["worktree", "add", "--quiet", &path, &branch],
        (Err(_), Some(base)) => {
            vec![
                "worktree",
                "add",
                "--quiet",
                "-b",
                &branch,
                &path,
                base.as_str(),
            ]
        }
        (Err(_), None) => vec!["worktree", "add", "--quiet", "-b", &branch, &path],
    };
    git(from, &args)?;
    Ok(dir)
}

/// Where `bin` is on PATH, if anywhere.
pub fn on_path(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

/// Why reeve can't start `kind` on the host, if it can't.
pub fn missing_agent(kind: Kind) -> Option<String> {
    let bin = kind.agent().caps().bin;
    on_path(bin).is_none().then(|| {
        format!(
            "{bin} isn't on PATH, so reeve can't start it; install it, and `reeve doctor` checks the install"
        )
    })
}

/// Run by the worker's own shell before the agent, so reeve never holds the key: the shell
/// fills `OPENROUTER_API_KEY` from the same sources `reeve usage` resolves (see
/// [`crate::openrouter_key`]), and a literal config key is re-read by the shell from its file,
/// never typed into the pane. OpenCode asks before it touches a file outside its folder, so it
/// is also allowed `dirs` (reeve's state dir and inbox), through the `OPENCODE_PERMISSION` it
/// merges into its config; its helper agents are kept off a paid model through
/// `OPENCODE_CONFIG_CONTENT`, pinned to the worker's model.
pub fn launch_line(kind: Kind, dirs: &[&Path], flags: &[String]) -> String {
    let key = crate::openrouter_key::shell_line();
    match kind
        .agent()
        .launch_extra(dirs, crate::workers::model(kind, flags))
    {
        Some(extra) => format!("{key}; {extra}"),
        None => key,
    }
}

/// The agent's own check that it has an OpenRouter key, when it is to run an OpenRouter model.
pub fn key_probe(kind: Kind, flags: &[String]) -> Option<&'static [&'static str]> {
    kind.agent().key_probe(flags)
}

pub fn no_key(kind: Kind) -> String {
    format!(
        "{kind} has no OpenRouter key, so its worker would stop at its first turn: set OPENROUTER_API_KEY, add a literal `key` or a `key_command` under `openrouter` in reeve's config file, or add the key to the Keychain as `{}` (README, \"OpenCode and Pi workers\")",
        crate::openrouter_key::KEYCHAIN_SERVICE
    )
}

/// Why an OpenCode or Pi worker on an OpenRouter model can't start: no key from any source
/// [`crate::openrouter_key::configured`] knows (environment, config file, Keychain item —
/// checked without reading it) and none the agent stored itself.
pub fn missing_key(kind: Kind, flags: &[String]) -> Option<String> {
    let probe = key_probe(kind, flags)?;
    let ok = |argv: &[&str]| {
        Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    (!crate::openrouter_key::configured() && !ok(probe)).then(|| no_key(kind))
}

/// The first of `args` by which the agent would act on the host without asking first. The
/// allow rules `reeve setup` writes let an agent run `reeve run` and `reeve handoff` without a
/// prompt, so these would let it start one that never asks; in a sandbox that is the point.
pub fn unchecked_flag(kind: Kind, args: &[String]) -> Option<String> {
    let agent = kind.agent();
    let mut prev = "";
    for a in args {
        let (flag, value) = match a.split_once('=') {
            Some((f, v)) if f.starts_with('-') => (f, Some(v)),
            _ => (a.as_str(), None),
        };
        if agent.refuses_flag(flag, value, prev, a) {
            return Some(match prev {
                p if !a.starts_with('-') => format!("{p} {a}"),
                _ => a.clone(),
            });
        }
        prev = a;
    }
    None
}

/// Why reeve won't start `kind` with the report at `report`: it is guarded and its guard can't
/// be installed, so it would run on the host and never ask.
pub fn unguarded(kind: Kind, report: &Path) -> Option<String> {
    if !kind.agent().caps().guarded {
        return None;
    }
    crate::agents::pi::install_guard(report).err().map(|e| {
        format!("{kind} has no permission prompts and reeve can't install its guard ({e}), so it won't start one that never asks")
    })
}

/// Why reeve won't pass `flag` to an agent on the host.
pub fn unchecked_refusal(flag: &str) -> String {
    format!(
        "`{flag}` skips the agent's permission checks, so reeve won't pass it on the host: an agent allowed to run reeve could start one that never asks. Use `reeve run --sandbox`, or start the agent yourself"
    )
}

/// The first of `args` that is reeve's own flag the agent doesn't take itself: put after
/// `--`, it would reach the agent and stop it at start.
pub fn own_flag(kind: Kind, args: &[String]) -> Option<String> {
    let caps = kind.agent().caps();
    args.iter()
        .map(|a| a.split_once('=').map_or(a.as_str(), |(f, _)| f))
        .find(|f| caps.refuses_own_flag(f))
        .map(String::from)
}

pub fn own_refusal(flag: &str) -> String {
    format!("`{flag}` is reeve's flag, not the agent's: put it before `--`")
}

/// The claude command line; in a sandbox it skips permission prompts.
pub fn claude_argv(bg: bool, sandboxed: bool, args: &[String]) -> Vec<String> {
    let flags = [(sandboxed, "--dangerously-skip-permissions"), (bg, "--bg")];
    let flags = flags
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, f)| f.to_string());
    std::iter::once(Kind::Claude.agent().caps().bin.to_string())
        .chain(flags)
        .chain(args.iter().cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_worktree_goes_under_the_main_checkout_even_from_another_worktree() {
        assert_eq!(
            worktree_dir(Path::new("/r/app/.git"), "fix"),
            PathBuf::from("/r/app/.claude/worktrees/fix")
        );
        assert_eq!(
            worktree_dir(Path::new("/r/app.git"), "fix"),
            PathBuf::from("/r/app.git/.claude/worktrees/fix")
        );
        assert_eq!(worktree_branch("fix"), "worktree-fix");
    }

    #[test]
    fn host_unless_a_sandbox_is_asked_for() {
        assert_eq!(target(None, false, 7), Ok(Target::Host));
        assert_eq!(target(None, true, 7), Ok(Target::Host));
    }

    #[test]
    fn unnamed_sandbox_is_ephemeral_and_named_one_is_kept() {
        assert_eq!(
            target(Some(None), false, 7),
            Ok(Target::Ephemeral("reeve-run-7".into()))
        );
        assert_eq!(
            target(Some(Some("bench".into())), false, 7),
            Ok(Target::Named("bench".into()))
        );
        assert_eq!(
            target(Some(Some("bench".into())), true, 7),
            Ok(Target::Named("bench".into()))
        );
    }

    #[test]
    fn background_sandbox_needs_a_name_to_outlive_the_command() {
        assert!(
            target(Some(None), true, 7)
                .unwrap_err()
                .contains("--sandbox <NAME>")
        );
    }

    #[test]
    fn flags_that_skip_permission_checks_are_found_in_every_form() {
        for (kind, args) in [
            (Kind::Claude, &["--dangerously-skip-permissions", "go"][..]),
            (
                Kind::Claude,
                &["--allow-dangerously-skip-permissions", "go"],
            ),
            (
                Kind::Claude,
                &["--permission-mode", "bypassPermissions", "go"],
            ),
            (Kind::Claude, &["--permission-mode=bypassPermissions", "go"]),
            (Kind::Claude, &["--allowedTools", "Bash", "go"]),
            (Kind::Claude, &["--allowed-tools=Bash", "go"]),
            (Kind::Claude, &["--settings", "s.json", "go"]),
            (
                Kind::Codex,
                &["--dangerously-bypass-approvals-and-sandbox", "go"],
            ),
            (Kind::Codex, &["--yolo", "go"]),
            (Kind::Codex, &["-s", "danger-full-access", "go"]),
            (Kind::Codex, &["--sandbox=danger-full-access", "go"]),
            (
                Kind::Codex,
                &["-c", "sandbox_mode=\"danger-full-access\"", "go"],
            ),
            (Kind::OpenCode, &["--auto", "go"]),
        ] {
            assert!(unchecked_flag(kind, &s(args)).is_some(), "{kind} {args:?}");
        }
    }

    #[test]
    fn flags_that_keep_permission_checks_pass() {
        for (kind, args) in [
            (Kind::Claude, &["--permission-mode", "auto", "go"][..]),
            (Kind::Claude, &["--model", "sonnet", "-n", "w", "go"]),
            (Kind::Claude, &["--disallowedTools", "Bash", "go"]),
            (Kind::Codex, &["-s", "workspace-write", "go"]),
            (Kind::Codex, &["--model", "o3", "go"]),
            (Kind::OpenCode, &["--agent", "build", "go"]),
            (Kind::Pi, &["--tools", "read,bash", "go"]),
        ] {
            assert_eq!(unchecked_flag(kind, &s(args)), None, "{kind} {args:?}");
        }
        // The prompt is the user's text, not a flag.
        assert_eq!(
            unchecked_flag(
                Kind::Claude,
                &s(&["-p", "why --dangerously-skip-permissions?"])
            ),
            None
        );
    }

    #[test]
    fn reeves_own_flags_after_the_double_dash_are_refused_unless_the_agent_takes_them_too() {
        for (kind, args) in [
            (Kind::Claude, &["--cwd", "/w"][..]),
            (Kind::Claude, &["--model", "opus", "--cwd=/w"]),
            (Kind::Claude, &["--name", "x"]),
            (Kind::Codex, &["--keep-open"]),
            (Kind::Codex, &["--agent", "claude"]),
            (Kind::OpenCode, &["--bg"]),
            (Kind::Pi, &["--agent", "claude"]),
        ] {
            let f = own_flag(kind, &s(args)).expect("refused");
            assert!(own_refusal(&f).contains("before `--`"), "{f}");
        }
        for (kind, args) in [
            (Kind::Claude, &["-w", "x", "--model", "opus"][..]),
            (Kind::Claude, &["--worktree", "x", "--agent", "rev"]),
            (Kind::Codex, &["--sandbox", "workspace-write"]),
            (Kind::OpenCode, &["--agent", "plan"]),
            (Kind::Pi, &["--name", "x"]),
        ] {
            assert_eq!(own_flag(kind, &s(args)), None, "{kind} {args:?}");
        }
    }

    #[test]
    fn an_openrouter_model_is_checked_for_a_key_with_the_agents_own_command() {
        assert_eq!(
            key_probe(Kind::OpenCode, &[]),
            Some(&["opencode", "models", "openrouter"][..])
        );
        assert_eq!(
            key_probe(Kind::Pi, &s(&["--model", "openrouter/a:free"])),
            Some(&["pi", "auth", "check", "--provider", "openrouter"][..])
        );
        assert_eq!(key_probe(Kind::Pi, &s(&["--model", "anthropic/x"])), None);
        assert_eq!(key_probe(Kind::Claude, &[]), None);
        assert!(no_key(Kind::OpenCode).contains("OPENROUTER_API_KEY"));
    }

    #[test]
    fn a_workers_shell_reads_the_key_itself_and_lets_opencode_reach_reeves_dirs() {
        let dirs = [Path::new("/st/reeve"), Path::new("/h/it's")];
        let pi = launch_line(Kind::Pi, &dirs, &[]);
        assert!(pi.contains("find-generic-password -s openrouter-api-key -w"));
        assert!(!pi.contains("OPENCODE_PERMISSION"));
        assert!(!pi.contains("OPENCODE_CONFIG_CONTENT"));
        let m = crate::workers::FREE_MODEL;
        let config = serde_json::json!({
            "agent": {"title": {"disable": true}, "summary": {"model": m}, "compaction": {"model": m}},
            "agents": {"title": {"disabled": true}, "summary": {"model": m}, "compaction": {"model": m}},
            "small_model": m,
        })
        .to_string();
        assert_eq!(
            launch_line(Kind::OpenCode, &[], &[]),
            format!("{pi}; export OPENCODE_CONFIG_CONTENT='{config}'")
        );
        assert_eq!(
            launch_line(Kind::OpenCode, &dirs, &[]),
            format!(
                r#"{pi}; export OPENCODE_PERMISSION='{{"external_directory":{{"/st/reeve/*":"allow","/h/it'\''s/*":"allow"}}}}'; export OPENCODE_CONFIG_CONTENT='{config}'"#
            )
        );
        // A model the flags give replaces the free default everywhere.
        let given = launch_line(Kind::OpenCode, &dirs, &s(&["--model", "openrouter/a:free"]));
        assert!(
            given.contains(r#""small_model":"openrouter/a:free""#),
            "{given}"
        );
        assert!(!given.contains(m), "{given}");
    }

    #[test]
    fn claude_argv_combines_bg_and_sandbox() {
        let a = s(&["-n", "w1", "fix it"]);
        assert_eq!(
            claude_argv(false, false, &a),
            s(&["claude", "-n", "w1", "fix it"])
        );
        assert_eq!(
            claude_argv(true, false, &a),
            s(&["claude", "--bg", "-n", "w1", "fix it"])
        );
        assert_eq!(
            claude_argv(false, true, &a),
            s(&[
                "claude",
                "--dangerously-skip-permissions",
                "-n",
                "w1",
                "fix it"
            ])
        );
        assert_eq!(
            claude_argv(true, true, &a),
            s(&[
                "claude",
                "--dangerously-skip-permissions",
                "--bg",
                "-n",
                "w1",
                "fix it"
            ])
        );
    }
}
