//! Named workers: agents started by `reeve run --name` in a Herdr pane, as a Claude Code
//! background session or as a detached `codex exec`, recorded so that any later session can find
//! them and their reports.

use crate::autoclose::Outcome;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Pane,
    Bg,
}

impl Backend {
    /// A pane when asked for, or by default under Herdr; otherwise a background session.
    pub fn choose(pane: bool, bg: bool, in_herdr: bool) -> Backend {
        if pane || (in_herdr && !bg) {
            Backend::Pane
        } else {
            Backend::Bg
        }
    }
}

/// Which agent CLI a worker runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Claude,
    Codex,
    #[value(name = "opencode")]
    OpenCode,
    Pi,
}

impl Kind {
    /// Every agent reeve can run, in `reeve run --agent` order.
    pub const ALL: [Kind; 4] = [Kind::Claude, Kind::Codex, Kind::OpenCode, Kind::Pi];

    /// The agent this kind runs, with its facts and launch behaviour.
    pub fn agent(self) -> &'static dyn crate::agents::Agent {
        match self {
            Kind::Claude => &crate::agents::claude::AGENT,
            Kind::Codex => &crate::agents::codex::AGENT,
            Kind::OpenCode => &crate::agents::opencode::AGENT,
            Kind::Pi => &crate::agents::pi::AGENT,
        }
    }

    /// The CLI's executable, which is also Herdr's name for the agent.
    pub fn bin(self) -> &'static str {
        self.agent().caps().bin
    }

    fn is_claude(&self) -> bool {
        *self == Kind::Claude
    }

    /// The agent of the session reeve runs in: Codex sets `CODEX_THREAD_ID` in its shell
    /// commands, Claude Code sets `CLAUDECODE`. Claude when it can't tell.
    pub fn of_session(codex_thread: Option<&str>, claudecode: Option<&str>) -> Kind {
        match (codex_thread, claudecode) {
            (Some(t), None) if !t.is_empty() => Kind::Codex,
            _ => Kind::Claude,
        }
    }

    /// The other agents' own markers, in `ALL` order, once each.
    pub(crate) fn foreign_env(self) -> Vec<&'static str> {
        let mut foreign = vec![];
        for kind in Kind::ALL.into_iter().filter(|k| *k != self) {
            for e in kind.agent().caps().own_env {
                if !foreign.contains(e) {
                    foreign.push(e);
                }
            }
        }
        foreign
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.bin())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worker {
    pub name: String,
    pub backend: Backend,
    #[serde(default, skip_serializing_if = "Kind::is_claude")]
    pub agent: Kind,
    pub cwd: PathBuf,
    /// Unix seconds.
    pub started: u64,
    pub report: PathBuf,
    /// The Herdr pane ID, the background session's short id, or the pid of a background
    /// `codex exec`; empty for a background worker that is still starting.
    pub handle: String,
    /// Set by `reeve run` until `reeve start`, in the background, has brought the agent up.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub starting: bool,
    /// Why the agent didn't come up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The inbox address of the session that started it, which its report is pushed to: a
    /// worker's name, or `session-ID` for a session that is no named worker (see `push`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Its report was pushed to `parent`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pushed: bool,
    /// The Herdr terminal in its pane. Herdr hands a closed pane's id to a later pane, but
    /// never a terminal's, so a pane holding another terminal is no longer this worker's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    /// The session it took over from with `reeve handoff`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor: Option<String>,
    /// Closed with `reeve close`, so `reeve waiting` leaves it out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dismissed: bool,
    /// The Claude session or Codex thread its agent runs as, recorded by the session-start
    /// hook. It outlasts the name in the agent's environment and its terminal: a pane Herdr
    /// restores runs `claude --resume` in a new terminal, without `REEVE_WORKER`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Fields from a newer reeve, kept so that rewriting the registry doesn't drop them.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// The variable a worker's agent is started with, holding its name: how reeve, called from the
/// worker's session, knows which worker it is.
pub const WORKER_ENV: &str = "REEVE_WORKER";

/// What a worker's pane or session is doing, as far as Herdr or `claude agents` can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Working,
    /// Finished its turn without being asked anything.
    Idle,
    /// Waiting for the user: a permission prompt, a question or another dialog.
    Blocked,
    Absent,
    /// The probe itself failed.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Starting,
    Running,
    Idle,
    Blocked,
    Done,
    Gone,
    Unknown,
}

impl State {
    pub fn of(agent: Agent, report_exists: bool) -> State {
        match (agent, report_exists) {
            (_, true) => State::Done,
            (Agent::Working, false) => State::Running,
            (Agent::Idle, false) => State::Idle,
            (Agent::Blocked, false) => State::Blocked,
            (Agent::Absent, false) => State::Gone,
            (Agent::Unknown, false) => State::Unknown,
        }
    }
}

/// Long enough for a pane start's own waits: 5s for the shell, 10s for herdr, 10s for claude.
pub const START_SECS: u64 = 30;

/// A worker still starting is `starting`, and `gone` once its start failed or ran out of time,
/// unless it wrote its report anyway; only a started one has an agent worth asking about.
pub fn state_of(w: &Worker, now: u64, agent: impl FnOnce() -> Agent) -> State {
    match (&w.error, w.starting) {
        (Some(_), _) if w.report.is_file() => State::Done,
        (Some(_), _) => State::Gone,
        (None, true) if now.saturating_sub(w.started) < START_SECS => State::Starting,
        (None, true) => State::Gone,
        (None, false) => {
            let agent = agent();
            match State::of(agent, w.report.is_file()) {
                // Its report is written and being checked.
                State::Idle | State::Gone if crate::check::pending(w) => State::Running,
                s => s,
            }
        }
    }
}

/// A worker's state after `worker NAME`, with how long a start may still take.
pub fn is_state(w: &Worker, s: State, now: u64) -> String {
    match s {
        State::Starting => format!(
            "is starting, for at most {}s more",
            START_SECS.saturating_sub(now.saturating_sub(w.started))
        ),
        s => format!("is {s}"),
    }
}

/// Why a worker without a report is gone, after `worker NAME`.
pub fn gone_why(w: &Worker) -> String {
    match &w.error {
        Some(e) => format!("failed to start: {e}"),
        None if w.starting => format!("did not start within {START_SECS}s"),
        None => format!("is gone without writing its report: {}", left_where(w)),
    }
}

/// Where a background `codex exec` worker's JSON events go: `logs/NAME.jsonl` beside `reports/`.
pub fn exec_log(w: &Worker) -> PathBuf {
    state_dir(w).join("logs").join(format!("{}.jsonl", w.name))
}

/// The state dir that holds `w`'s `reports/`.
fn state_dir(w: &Worker) -> &Path {
    w.report
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new("."))
}

/// The thread id from `codex exec --json`'s `thread.started` event.
pub fn exec_thread(log: &str) -> Option<String> {
    log.lines().find_map(|l| {
        let v: Value = serde_json::from_str(l).ok()?;
        (v["type"] == "thread.started").then(|| v["thread_id"].as_str().map(String::from))?
    })
}

/// How to send a background `codex exec` worker a message: resume its thread.
fn resume_hint(w: &Worker) -> String {
    let log = exec_log(w);
    let thread = fs::read_to_string(&log)
        .ok()
        .and_then(|l| exec_thread(&l))
        .unwrap_or_else(|| format!("THREAD (the thread_id in {})", crate::setup::tilde(&log)));
    format!("`codex exec resume {thread} \"MESSAGE\"`")
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            State::Starting => "starting",
            State::Running => "running",
            State::Idle => "idle",
            State::Blocked => "blocked",
            State::Done => "done",
            State::Gone => "gone",
            State::Unknown => "unknown",
        })
    }
}

/// `workers.json` and `reports/` under one state dir.
pub struct Registry {
    dir: PathBuf,
}

impl Registry {
    pub fn at(dir: PathBuf) -> Registry {
        Registry { dir }
    }

    /// `$XDG_STATE_HOME/reeve`, by default `~/.local/state/reeve`.
    pub fn default_dir() -> io::Result<PathBuf> {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| Some(std::env::home_dir()?.join(".local/state")))
            .map(|d| d.join("reeve"))
            .ok_or_else(|| io::Error::other("no home dir"))
    }

    pub fn report_path(&self, name: &str) -> PathBuf {
        self.dir.join("reports").join(format!("{name}.md"))
    }

    pub fn handoff_path(&self, name: &str) -> PathBuf {
        self.dir.join("handoffs").join(format!("{name}.md"))
    }

    /// Names the predecessor of a successor whose handoff reeve has not yet tidied up after.
    pub fn predecessor_path(&self, next: &str) -> PathBuf {
        self.dir.join("handoffs").join(format!("{next}.from"))
    }

    /// Marks a handoff whose predecessor's prompt hook has sent a message on to `next`.
    pub fn forwards_path(&self, next: &str) -> PathBuf {
        self.dir.join("handoffs").join(format!("{next}.forwards"))
    }

    /// Kept while a handoff is tidied, so its predecessor is closed once.
    pub fn forward_lock(&self, next: &str) -> PathBuf {
        self.dir.join("handoffs").join(format!("{next}.lock"))
    }

    /// The (successor, predecessor) pairs still waiting for the predecessor to be closed.
    pub fn predecessors(&self) -> Vec<(String, String)> {
        let Ok(dir) = fs::read_dir(self.dir.join("handoffs")) else {
            return Vec::new();
        };
        let mut pairs: Vec<_> = dir
            .filter_map(|e| {
                let path = e.ok()?.path();
                let next = path
                    .file_name()?
                    .to_str()?
                    .strip_suffix(".from")?
                    .to_string();
                Some((next, fs::read_to_string(&path).ok()?.trim().to_string()))
            })
            .collect();
        pairs.sort();
        pairs
    }

    /// The checks under way, one file per worker (see `check`).
    pub fn checks_dir(&self) -> PathBuf {
        self.dir.join("checks")
    }

    fn file(&self) -> PathBuf {
        self.dir.join("workers.json")
    }

    /// What changes when a worker is added or updated, or writes its report.
    pub fn watched(&self) -> [PathBuf; 2] {
        [self.file(), self.dir.join("reports")]
    }

    pub fn all(&self) -> io::Result<Vec<Worker>> {
        self.load().map(|(known, _)| known)
    }

    /// The workers this reeve can read, and the entries it can't, such as one of an agent a
    /// newer reeve added: those are skipped, and kept as they are when the registry is rewritten.
    fn load(&self) -> io::Result<(Vec<Worker>, Vec<Value>)> {
        let raw: Vec<Value> = match fs::read_to_string(self.file()) {
            Ok(s) => serde_json::from_str(&s).map_err(io::Error::other)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e),
        };
        let (mut known, mut other) = (vec![], vec![]);
        for v in raw {
            match Worker::deserialize(&v) {
                Ok(w) => known.push(w),
                Err(_) => other.push(v),
            }
        }
        Ok((known, other))
    }

    pub fn get(&self, name: &str) -> io::Result<Worker> {
        self.all()?
            .into_iter()
            .find(|w| w.name == name)
            .ok_or_else(|| io::Error::other(format!("no worker {name}; see `reeve ls`")))
    }

    /// Adds `w`, replacing any worker of the same name. Concurrent runs take turns on a lock
    /// file, and the registry is replaced by a rename so readers never see half of it.
    pub fn put(&self, w: Worker) -> io::Result<()> {
        self.update(|all| match all.iter_mut().find(|x| x.name == w.name) {
            Some(x) => *x = w,
            None => all.push(w),
        })
    }

    /// Drops the worker of that name; returns whether there was one.
    pub fn remove(&self, name: &str) -> io::Result<bool> {
        let mut found = false;
        self.update(|all| {
            let before = all.len();
            all.retain(|w| w.name != name);
            found = all.len() != before;
        })?;
        Ok(found)
    }

    /// Changes the worker of that name if it is still the one started at `started`.
    pub fn set(&self, name: &str, started: u64, f: impl FnOnce(&mut Worker)) -> io::Result<()> {
        self.update(|all| {
            if let Some(w) = all
                .iter_mut()
                .find(|w| w.name == name && w.started == started)
            {
                f(w);
            }
        })
    }

    /// Changes the registry under its lock.
    pub fn update(&self, f: impl FnOnce(&mut Vec<Worker>)) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let lock = File::create(self.dir.join("workers.lock"))?;
        lock.lock()?;
        let (mut all, other) = self.load()?;
        f(&mut all);
        let all: Vec<Value> = all
            .iter()
            .map(serde_json::to_value)
            .chain(other.into_iter().map(Ok))
            .collect::<Result<_, _>>()
            .map_err(io::Error::other)?;
        let tmp = self
            .dir
            .join(format!("workers.json.{}", std::process::id()));
        fs::write(
            &tmp,
            serde_json::to_string_pretty(&all).map_err(io::Error::other)?,
        )?;
        fs::rename(&tmp, self.file())
    }
}

/// Herdr's rule for agent names, which also keeps the report path inside `reports/`.
pub fn check_name(name: &str) -> Result<(), String> {
    let mut cs = name.chars();
    let ok = cs.next().is_some_and(|c| c.is_ascii_lowercase())
        && cs.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && name.len() <= 32;
    if ok {
        Ok(())
    } else {
        Err(format!(
            "worker name {name:?} must match [a-z][a-z0-9_-]{{0,31}}"
        ))
    }
}

pub fn split_prompt(args: &[String]) -> Result<(&[String], &str), String> {
    match args.split_last() {
        Some((p, rest)) if !p.starts_with('-') => Ok((rest, p)),
        _ => Err("a named worker needs its prompt as the last claude argument".into()),
    }
}

/// A flag and its value in one argument, as zsh passes an unquoted `$VAR` holding
/// `--model x`, are split into words as sh would: the agent would take the whole as an unknown
/// flag and exit at start. A value with spaces comes as its own argument, or after `=`.
pub fn split_flags(flags: &[String]) -> Vec<String> {
    let joined = |a: &str| {
        a.split_once(char::is_whitespace).is_some_and(|(f, _)| {
            f.starts_with('-') && !f.trim_start_matches('-').is_empty() && !f.contains('=')
        })
    };
    flags
        .iter()
        .flat_map(|a| match joined(a) {
            true => a.split_whitespace().map(String::from).collect(),
            false => vec![a.clone()],
        })
        .collect()
}

/// The caller's task, then where its report goes and what it says. One line, because a pane
/// types it; the heavy rule comes from the skill, not from here.
pub fn with_report(prompt: &str, report: &Path) -> String {
    format!(
        "{prompt} When the task is done, or you can't take it further without the user, write \
         your report as Markdown to {}. reeve treats that file as the end of your work, so \
         write it once, as your last step. Start it with one line, `done`, `partial` or \
         `failed`, then say what you did, how you checked it, and what is left.",
        report.display()
    )
}

/// Herdr refuses launch arguments it can't encode for the pane's shell, such as newlines, so
/// such a prompt is written to `file` and the pane is told to read it.
pub fn pane_prompt(prompt: &str, file: &Path) -> Option<String> {
    prompt.chars().any(char::is_control).then(|| pointer(file))
}

fn pointer(file: &Path) -> String {
    format!(
        "Read your task from {} and do it. Follow every instruction in it.",
        file.display()
    )
}

/// `herdr agent start` types the claude command into the new pane's shell. Typed before the
/// shell's line editor is up, it lands in the tty's line buffer, which macOS caps at 1024
/// bytes (MAX_CANON): the rest, Enter included, is dropped and claude never starts.
pub const TYPED_MAX: usize = 1000;

/// Length of the command herdr types, each argument single-quoted.
pub fn typed_len(kind: Kind, argv: &[String]) -> usize {
    argv.iter()
        .map(|a| 3 + a.len() + 3 * a.matches('\'').count())
        .sum::<usize>()
        + kind.bin().len()
}

/// The agent's argv for a pane. A prompt that can't be typed whole goes through `file`, which
/// the caller writes; flags too long to type are an error.
pub fn pane_argv(
    kind: Kind,
    flags: &[String],
    prompt: &str,
    file: &Path,
) -> Result<Vec<String>, String> {
    let with = |p: String| -> Vec<String> { flags.iter().cloned().chain([p]).collect() };
    let argv = with(prompt.into());
    if pane_prompt(prompt, file).is_none() && typed_len(kind, &argv) <= TYPED_MAX {
        return Ok(argv);
    }
    let argv = with(pointer(file));
    match typed_len(kind, &argv) {
        n if n <= TYPED_MAX => Ok(argv),
        n => Err(format!(
            "{kind}'s flags are too long to type into a pane ({n} bytes, at most {TYPED_MAX})"
        )),
    }
}

/// Claude args for a worker: it may write its report, and is shown under its name. reeve's
/// flags come last, after the user's, so a flag taking several values can't swallow the
/// prompt that follows.
pub fn claude_args(name: &str, report: &Path, flags: &[String]) -> Vec<String> {
    let reports = report.parent().unwrap_or(report).display().to_string();
    let own = [
        "--add-dir".into(),
        reports,
        "--allowedTools".into(),
        format!("Edit(/{})", report.display()),
        "-n".into(),
        name.into(),
    ];
    flags.iter().cloned().chain(own).collect()
}

/// Codex args for a worker: its sandbox may write reeve's state dir, for the report and
/// `reeve heavy`'s queue, and the inbox (`msg::home`), for `reeve send`. That takes a writable sandbox, which `codex exec` and an untrusted
/// folder don't give by default (codex then refuses `--add-dir` and exits), so it gets
/// workspace-write unless its arguments choose a sandbox. Codex has no flag to name a session.
pub fn codex_args(report: &Path, inbox: Option<&Path>, flags: &[String]) -> Vec<String> {
    let state = report.parent().and_then(Path::parent).unwrap_or(report);
    let chosen = flags.iter().any(|a| {
        CODEX_SANDBOX_FLAGS.contains(&a.as_str())
            || a.starts_with("--sandbox=")
            || a.starts_with("-s=")
    });
    let sandbox = (!chosen).then_some(["-s", "workspace-write"]);
    flags
        .iter()
        .cloned()
        .chain(sandbox.into_iter().flatten().map(String::from))
        .chain(
            [Some(state), inbox]
                .into_iter()
                .flatten()
                .flat_map(|d| ["--add-dir".into(), d.display().to_string()]),
        )
        .collect()
}

/// The interactive codex runs its turns, hooks and shell commands in a shared app-server daemon,
/// started with the environment of whichever codex came first; a later worker's hooks would see
/// that worker's `REEVE_WORKER` and pane, and take its messages. `--no-daemon` keeps each
/// worker's server its own, unless its arguments name one to connect to.
pub fn own_server(flags: &[String]) -> Vec<String> {
    let chosen = flags
        .iter()
        .any(|a| a == "--no-daemon" || a == "--remote" || a.starts_with("--remote="));
    let extra = (!chosen).then(|| "--no-daemon".to_string());
    flags.iter().cloned().chain(extra).collect()
}

pub fn agent_args(
    kind: Kind,
    name: &str,
    report: &Path,
    inbox: Option<&Path>,
    flags: &[String],
) -> Vec<String> {
    let flags = with_model(kind, flags).into_iter();
    match kind {
        Kind::Claude => claude_args(name, report, &flags.collect::<Vec<_>>()),
        Kind::Codex => codex_args(report, inbox, &flags.collect::<Vec<_>>()),
        // OpenCode's TUI takes its first message as --prompt; a positional is a project dir.
        Kind::OpenCode => flags.chain(["--prompt".into()]).collect(),
        Kind::Pi => flags
            .chain(crate::agents::pi::guard_args(report, inbox))
            .chain(["--name".into(), name.into()])
            .collect(),
    }
}

/// What an OpenCode or Pi worker runs unless its flags pick a model: one of OpenRouter's free
/// models that both agents' catalogs know. OpenRouter's `/api/v1/models`, filtered to a price
/// of 0, lists the current ones.
pub const FREE_MODEL: &str = "openrouter/nvidia/nemotron-3-ultra-550b-a55b:free";

/// The model an OpenCode or Pi worker runs: the one its flags give, else [`FREE_MODEL`]. None
/// for the agents whose own default reeve keeps.
pub fn model(kind: Kind, flags: &[String]) -> Option<&str> {
    matches!(kind, Kind::OpenCode | Kind::Pi).then(|| given_model(flags).unwrap_or(FREE_MODEL))
}

/// `flags`, with `--model` [`FREE_MODEL`] for an OpenCode or Pi worker whose flags pick none.
pub fn with_model(kind: Kind, flags: &[String]) -> Vec<String> {
    let free = (model(kind, &[]).is_some() && given_model(flags).is_none())
        .then(|| ["--model".to_string(), FREE_MODEL.into()]);
    flags
        .iter()
        .cloned()
        .chain(free.into_iter().flatten())
        .collect()
}

fn given_model(flags: &[String]) -> Option<&str> {
    flags
        .iter()
        .enumerate()
        .find_map(|(i, a)| match a.as_str() {
            "-m" | "--model" => flags.get(i + 1).map(String::as_str),
            a => a.strip_prefix("--model=").or(a.strip_prefix("-m=")),
        })
}

/// Flags by which codex's own arguments already choose a sandbox.
const CODEX_SANDBOX_FLAGS: [&str; 3] = [
    "-s",
    "--sandbox",
    "--dangerously-bypass-approvals-and-sandbox",
];

/// The whole `codex exec` command line for a background worker, with its events as JSON.
pub fn exec_argv(codex: &[String], prompt: &str) -> Vec<String> {
    ["codex", "exec", "--json", "--skip-git-repo-check"]
        .into_iter()
        .map(String::from)
        .chain(codex.iter().cloned())
        .chain([prompt.into()])
        .collect()
}

pub fn tab_create_args(name: &str, cwd: &str, workspace: &str) -> Vec<String> {
    [
        "tab",
        "create",
        "--label",
        name,
        "--cwd",
        cwd,
        "--no-focus",
        "--workspace",
        workspace,
        "--env",
        &format!("{WORKER_ENV}={name}"),
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// The project a worker in `cwd` belongs to, from git's toplevel and common dir there: the
/// main checkout, also for a linked worktree of it, or `cwd` itself outside git.
pub fn project_dir(cwd: &Path, toplevel: Option<&Path>, common: Option<&Path>) -> PathBuf {
    match (toplevel, common) {
        (_, Some(c)) if c.file_name().is_some_and(|n| n == ".git") => {
            c.parent().unwrap_or(c).to_path_buf()
        }
        (Some(t), _) => t.to_path_buf(),
        (None, _) => cwd.to_path_buf(),
    }
}

/// The label of a project's Herdr workspace: its directory's name.
pub fn workspace_label(project: &Path) -> String {
    project.file_name().map_or_else(
        || project.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// From `herdr workspace list`: the ID of the first workspace labelled `label`.
pub fn workspace_named(list: &Value, label: &str) -> Option<String> {
    list["result"]["workspaces"]
        .as_array()?
        .iter()
        .find(|w| w["label"] == label)
        .and_then(|w| w["workspace_id"].as_str())
        .map(String::from)
}

pub fn workspace_create_args(label: &str, cwd: &str, name: &str) -> Vec<String> {
    [
        "workspace",
        "create",
        "--label",
        label,
        "--cwd",
        cwd,
        "--no-focus",
        "--env",
        &format!("{WORKER_ENV}={name}"),
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// The tab ID and root pane ID from `herdr tab create`.
pub fn created_tab(out: &Value) -> Option<(String, String, Option<String>)> {
    let r = &out["result"];
    Some((
        r["tab"]["tab_id"].as_str()?.to_string(),
        r["root_pane"]["pane_id"].as_str()?.to_string(),
        r["root_pane"]["terminal_id"].as_str().map(String::from),
    ))
}

pub fn pane_start_args(name: &str, pane: &str, kind: Kind, claude: &[String]) -> Vec<String> {
    [
        "agent",
        "start",
        name,
        "--kind",
        kind.bin(),
        "--pane",
        pane,
        "--timeout",
        "10000",
        "--",
    ]
    .into_iter()
    .map(String::from)
    .chain(claude.iter().cloned())
    .collect()
}

/// `herdr agent start` gave up, but the agent may well be running: a launch prompt keeps it
/// busy, so herdr times out waiting for it to become idle, and Codex's own session hook can
/// claim the pane for its session before herdr is done, so herdr's name no longer owns it.
pub fn busy_at_start(err: &str) -> bool {
    herdr_error_code(err).is_some_and(|c| c == "timeout" || c == "agent_name_not_found")
}

/// The agent started but stopped at a question for the user, such as Codex asking whether to
/// trust the folder: it is up, and shows as blocked until the user answers it in its tab.
pub fn blocked_at_start(err: &str) -> bool {
    herdr_error_code(err).is_some_and(|c| c == "agent_not_ready")
}

/// Claude refused `-w` and exited, back at the shell, because nobody has answered the folder's
/// trust dialog yet.
pub fn untrusted(tab: &str) -> bool {
    tab.lines()
        .rev()
        .take(5)
        .any(|l| l.contains("Workspace trust not yet accepted"))
}

/// While Claude's trust dialog waits for an answer: the folder it asks about, and how many
/// times to press down from the selected option to reach Yes.
pub fn trust_dialog(tab: &str) -> Option<(PathBuf, usize)> {
    let lines: Vec<&str> = tab
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let (last, options) = lines.split_last()?;
    if !last.starts_with("Enter to confirm") {
        return None;
    }
    let options = &options[options.len().saturating_sub(3)..];
    let yes = options
        .iter()
        .position(|l| l.ends_with("Yes, I trust this folder"))?;
    let selected = options.iter().position(|l| l.starts_with('❯'))?;
    let at = lines.iter().rposition(|l| *l == "Accessing workspace:")?;
    let folder = PathBuf::from(lines.get(at + 1)?);
    yes.checked_sub(selected).map(|downs| (folder, downs))
}

fn asks_trust(w: &Worker) -> Option<(PathBuf, usize)> {
    (w.backend == Backend::Pane && w.agent == Kind::Claude)
        .then(|| trust_dialog(&read_tab(&w.handle).ok()?))
        .flatten()
}

/// Claude never saves trust for the home folder, so a worker there, such as the successor a
/// main session in ~ hands off to, would wait at the dialog each time: reeve answers it, as the
/// user would. Elsewhere the answer is saved, so it stays the user's, and the worker shows as
/// blocked.
pub fn answers_trust(asked: Option<&Path>, cwd: &Path, home: Option<&Path>) -> bool {
    asked.is_some() && asked == home && asked == Some(cwd)
}

fn trust_home(w: &Worker) {
    let mut seen = asks_trust(w);
    for _ in 0..10 {
        if seen.is_some() || agent(w) != Agent::Blocked {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
        seen = asks_trust(w);
    }
    let Some((asked, downs)) = seen else {
        return;
    };
    if answers_trust(Some(&asked), &w.cwd, std::env::home_dir().as_deref()) {
        let keys = ["pane", "send-keys", &w.handle]
            .into_iter()
            .chain(std::iter::repeat_n("down", downs))
            .chain(["enter"]);
        let _ = stdout("herdr", keys);
    }
}

/// A new pane's shell isn't up yet, or the agent told to exit still holds the worker's name;
/// herdr refuses before typing anything, so retrying is safe.
pub fn pane_not_ready(err: &str) -> bool {
    herdr_error_code(err).is_some_and(|c| c == "agent_pane_busy" || c == "agent_name_taken")
}

fn herdr_error_code(err: &str) -> Option<String> {
    let v = serde_json::from_str::<Value>(err.strip_prefix("herdr: ")?).ok()?;
    v["error"]["code"].as_str().map(String::from)
}

pub fn bg_argv(claude: &[String], prompt: &str) -> Vec<String> {
    let args: Vec<String> = claude.iter().cloned().chain([prompt.into()]).collect();
    crate::run::claude_argv(true, false, &args)
}

/// From `claude --bg`'s "backgrounded · <id> · <name>" line.
pub fn bg_id(out: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("backgrounded · "))
        .and_then(|rest| rest.split(" · ").next())
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

/// From `herdr pane get`: its JSON, or the error naming a closed pane. A pane whose agent
/// isn't `kind` (any more) has none of ours.
pub fn pane_agent(probe: Result<&str, &str>, kind: Kind, terminal: Option<&str>) -> Agent {
    let out = match probe {
        Err(e) if e.contains(r#""code":"pane_not_found""#) => return Agent::Absent,
        Err(_) => return Agent::Unknown,
        Ok(o) => o,
    };
    let Ok(v) = serde_json::from_str::<Value>(out) else {
        return Agent::Unknown;
    };
    pane_status(&v["result"]["pane"], kind, terminal)
}

/// The panes `herdr pane list` shows, or `None` when the call or its output failed.
fn listed_panes(probe: Result<&str, &str>) -> Option<Vec<Value>> {
    let mut v: Value = serde_json::from_str(probe.ok()?).ok()?;
    serde_json::from_value(v["result"]["panes"].take()).ok()
}

/// [`pane_agent`] for one pane of [`listed_panes`], so many workers cost one `herdr` call.
fn pane_listed(panes: Option<&[Value]>, id: &str, kind: Kind, terminal: Option<&str>) -> Agent {
    let Some(panes) = panes else {
        return Agent::Unknown;
    };
    panes
        .iter()
        .find(|p| p["pane_id"] == id)
        .map_or(Agent::Absent, |p| pane_status(p, kind, terminal))
}

fn pane_status(pane: &Value, kind: Kind, terminal: Option<&str>) -> Agent {
    if pane["agent"] != kind.bin() || pane["terminal_id"].as_str() != terminal {
        return Agent::Absent;
    }
    match pane["agent_status"].as_str() {
        Some("blocked") => Agent::Blocked,
        Some("idle" | "done") => Agent::Idle,
        _ => Agent::Working,
    }
}

/// The sessions `claude agents --json` lists, or `None` when the call or its output failed.
fn listed(probe: Result<&str, &str>) -> Option<Vec<Value>> {
    serde_json::from_str(probe.ok()?).ok()
}

/// What one entry of `claude agents --json` is doing. Interactive sessions carry only a
/// `status`; background ones also a `state`.
fn listed_agent(a: &Value) -> Agent {
    match a {
        a if a["status"] == "busy" => Agent::Working,
        a if a["state"] == "stopped" || a["state"] == "failed" => Agent::Absent,
        // Also without a process: one idle for an hour is stopped and resumes on attach.
        a if a["state"] == "blocked" || a["status"] == "waiting" => Agent::Blocked,
        _ => Agent::Idle,
    }
}

/// From `claude agents --json`, which keeps listing a background session after its turn.
pub fn bg_agent(probe: Result<&str, &str>, id: &str) -> Agent {
    bg_in(listed(probe).as_deref(), id)
}

fn bg_in(all: Option<&[Value]>, id: &str) -> Agent {
    let Some(all) = all else {
        return Agent::Unknown;
    };
    all.iter()
        .find(|a| a["id"] == id)
        .map_or(Agent::Absent, listed_agent)
}

/// What `claude agents --json` says about the session named NAME, found by the `-n NAME`
/// reeve starts every Claude worker with, so without the registry's handle. When several carry
/// the name, such as a restart beside its stopped first try, the busiest counts.
pub fn named_agent(probe: Result<&str, &str>, name: &str) -> Agent {
    named_in(listed(probe).as_deref(), name)
}

fn named_in(all: Option<&[Value]>, name: &str) -> Agent {
    let Some(all) = all else {
        return Agent::Unknown;
    };
    let rank = |a: &Agent| match a {
        Agent::Working => 0,
        Agent::Blocked => 1,
        Agent::Idle => 2,
        _ => 3,
    };
    all.iter()
        .filter(|a| a["name"] == name)
        .map(listed_agent)
        .min_by_key(rank)
        .unwrap_or(Agent::Absent)
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Agent::Working => "working",
            Agent::Idle => "idle",
            Agent::Blocked => "blocked",
            Agent::Absent => "absent",
            Agent::Unknown => "unknown",
        })
    }
}

/// How what the registry's handle shows (a Herdr pane or a background session's id) differs
/// from what `claude agents` shows by name, as the fixed words the event log may hold; `None`
/// when they agree or either side couldn't tell.
pub fn mismatch(registry: Agent, claude: Agent) -> Option<String> {
    let unsure = registry == Agent::Unknown || claude == Agent::Unknown;
    (!unsure && registry != claude).then(|| format!("registry={registry} claude={claude}"))
}

/// Logs a `registry_mismatch` event: the data that says whether `claude agents` can replace
/// `workers.json` and the per-pane probes for Claude workers.
fn log_mismatch(name: &str, what: String) {
    let mut ev = crate::events::Event::start("registry_mismatch");
    ev.worker = Some(name.into());
    ev.mismatch = Some(what);
    ev.finish(0, None);
    crate::events::log(&ev);
}

/// From `ps -o command= -p PID`: a background `codex exec` works until its process is gone. It
/// never stops to ask, so it is never blocked, and it exits when its turn ends. A reused pid
/// runs something else.
pub fn exec_agent(probe: Result<&str, &str>) -> Agent {
    match probe {
        Ok(cmd) if cmd.contains("codex") => Agent::Working,
        _ => Agent::Absent,
    }
}

pub fn age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

pub fn stdout<S: AsRef<OsStr>>(cmd: &str, args: impl IntoIterator<Item = S>) -> io::Result<String> {
    let o = Command::new(cmd).args(args).stdin(Stdio::null()).output()?;
    if !o.status.success() {
        return Err(io::Error::other(format!(
            "{cmd}: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

fn probe<S: AsRef<OsStr>>(cmd: &str, args: impl IntoIterator<Item = S>) -> Result<String, String> {
    stdout(cmd, args).map_err(|e| e.to_string())
}

fn herdr<S: AsRef<OsStr>>(args: impl IntoIterator<Item = S>) -> io::Result<Value> {
    serde_json::from_str(&stdout("herdr", args)?).map_err(io::Error::other)
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Opens a tab labelled NAME, without focusing it, in the Herdr workspace named after the
/// worker's project. A missing workspace is created unfocused and its first tab becomes the
/// worker's, so Herdr closes the workspace with the last tab when it holds nothing else.
/// Returns the tab and pane IDs.
fn open_tab(name: &str, cwd: &Path) -> io::Result<(String, String, Option<String>)> {
    let git = |args: &[&str]| crate::run::git(cwd, args).ok().map(PathBuf::from);
    let project = project_dir(
        cwd,
        git(&["rev-parse", "--show-toplevel"]).as_deref(),
        git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]).as_deref(),
    );
    let label = workspace_label(&project);
    let cwd = cwd.display().to_string();
    let no_pane = || io::Error::other("herdr returned no pane id");
    match workspace_named(&herdr(["workspace", "list"])?, &label) {
        Some(ws) => created_tab(&herdr(tab_create_args(name, &cwd, &ws))?).ok_or_else(no_pane),
        None => {
            let (tab, pane, terminal) =
                created_tab(&herdr(workspace_create_args(&label, &cwd, name))?)
                    .ok_or_else(no_pane)?;
            let _ = herdr(["tab", "rename", &tab, name]);
            Ok((tab, pane, terminal))
        }
    }
}

/// Starts the agent in the tab's pane with the prompt as its argument; the tab is closed again
/// if it didn't start. A Claude that refused an untrusted folder makes way for a plain `claude`
/// showing the trust dialog, and the result says so.
fn start_pane(w: &Worker, tab: &str, args: &[String]) -> io::Result<bool> {
    let (name, pane, kind) = (&w.name[..], &w.handle[..], w.agent);
    if matches!(kind, Kind::OpenCode | Kind::Pi) {
        let state = w.report.parent().and_then(Path::parent);
        let inbox = crate::msg::home().ok();
        let dirs: Vec<&Path> = state.into_iter().chain(inbox.as_deref()).collect();
        let line = crate::run::launch_line(kind, &dirs, args);
        if let Err(e) = stdout("herdr", ["pane", "run", pane, &line]) {
            let _ = herdr(["tab", "close", tab]);
            return Err(e);
        }
    }
    let start = |args: &[String]| {
        let once = || herdr(pane_start_args(name, pane, kind, args));
        let mut started = once();
        for _ in 0..20 {
            match &started {
                Err(e) if pane_not_ready(&e.to_string()) => {
                    std::thread::sleep(Duration::from_millis(250));
                    started = once();
                }
                _ => break,
            }
        }
        started
    };
    let mut started = start(args);
    let trusting =
        started.is_err() && kind == Kind::Claude && read_tab(pane).is_ok_and(|t| untrusted(&t));
    if trusting {
        started = start(&[]);
    }
    let started = match started {
        Err(e) if busy_at_start(&e.to_string()) => wait_for_agent(w)
            .and_then(|_| herdr(["agent", "rename", pane, name]))
            .map_err(|_| e),
        Err(e) if blocked_at_start(&e.to_string()) => Ok(Value::Null),
        r => r,
    };
    if let Err(e) = started {
        let _ = herdr(["tab", "close", tab]);
        return Err(e);
    }
    trust_home(w);
    Ok(trusting)
}

/// Once the trust dialog is answered and Claude idles, it exits and the worker starts again,
/// now in a trusted folder. A tab closed, or the dialog answered no, leaves the worker gone.
fn after_trust(r: &Registry, w: &Worker, tab: &str, argv: &[String]) -> io::Result<()> {
    for _ in 0..(60 * 60 * 24) {
        match agent(w) {
            Agent::Idle => {
                herdr(["agent", "prompt", &w.handle, "/exit"])?;
                let again = now();
                r.set(&w.name, w.started, |w| {
                    w.starting = true;
                    w.started = again;
                    w.session = None;
                })?;
                return start(r, &w.name, Some(tab), argv);
            }
            Agent::Absent => return Ok(()),
            _ => std::thread::sleep(Duration::from_secs(1)),
        }
    }
    Ok(())
}

fn wait_for_agent(w: &Worker) -> io::Result<()> {
    for _ in 0..20 {
        if matches!(agent(w), Agent::Working | Agent::Idle | Agent::Blocked) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(io::Error::other(format!(
        "no {} in pane {}",
        w.agent, w.handle
    )))
}

/// `bin` for worker `name`, under its name and without the variables by which it would take
/// itself for its starter's session: the other agent's, and the starter's Herdr pane.
pub fn worker_command(bin: &str, kind: Kind, name: &str) -> Command {
    let mut cmd = Command::new(bin);
    let foreign = kind.foreign_env();
    let session = (!kind.is_claude()).then_some("CLAUDE_CODE_SESSION_ID");
    for k in foreign.into_iter().chain(session).chain(["HERDR_PANE_ID"]) {
        cmd.env_remove(k);
    }
    cmd.env(WORKER_ENV, name);
    cmd
}

/// Returns the short id that `claude --bg` prints and `claude agents` lists.
fn start_bg(name: &str, argv: &[String]) -> io::Result<String> {
    let mut cmd = worker_command(&argv[0], Kind::Claude, name);
    let o = cmd.args(&argv[1..]).stdin(Stdio::null()).output()?;
    if !o.status.success() {
        return Err(io::Error::other(format!(
            "claude --bg failed ({}): {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        )));
    }
    bg_id(&String::from_utf8_lossy(&[o.stdout, o.stderr].concat()))
        .ok_or_else(|| io::Error::other("claude --bg printed no session id"))
}

/// Starts `codex exec` in its own process group with its events in `log`, and returns its pid.
/// Nothing waits for it: once `reeve start` exits, init reaps it.
fn start_exec(name: &str, argv: &[String], log: &Path) -> io::Result<String> {
    use std::os::unix::process::CommandExt;
    fs::create_dir_all(log.parent().expect("logs dir"))?;
    let out = File::create(log)?;
    let mut cmd = worker_command(&argv[0], Kind::Codex, name);
    let child = cmd
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .process_group(0)
        .spawn()
        .map_err(|e| io::Error::other(format!("codex exec failed to start: {e}")))?;
    Ok(child.id().to_string())
}

/// What a session knows about itself: the worker name reeve started it under, its Herdr pane
/// and the terminal in it, its Claude Code session id, its Codex thread.
#[derive(Debug, Default, Clone)]
pub struct Caller {
    pub worker: Option<String>,
    pub pane: Option<String>,
    pub terminal: Option<String>,
    pub claude_session: Option<String>,
    pub codex_thread: Option<String>,
    pub cwd: Option<PathBuf>,
}

impl Caller {
    pub fn from_env() -> Caller {
        let var = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
        let pane = var("HERDR_PANE_ID");
        Caller {
            worker: var(WORKER_ENV),
            terminal: pane.as_deref().and_then(terminal_in),
            pane,
            claude_session: var("CLAUDE_CODE_SESSION_ID"),
            codex_thread: var("CODEX_THREAD_ID"),
            cwd: std::env::current_dir().ok(),
        }
    }

    /// The session or thread it runs as if it is a `kind` agent.
    fn session(&self, kind: Kind) -> Option<&str> {
        match kind {
            Kind::Claude => self.claude_session.as_deref(),
            Kind::Codex => self.codex_thread.as_deref(),
            _ => None,
        }
    }
}

/// Records on worker `w` what its session `c` knows about itself, at session start: its session
/// id, and the pane and terminal it runs in, which are new after Herdr restored it. A `claude -p`
/// run in the worker's shell starts under the worker's name too, so an id is replaced only when
/// the session was cleared, which gives it a new one, or compacted (`source` in the hook's
/// payload). A worker that finished keeps its old pane: the user who resumes its conversation
/// elsewhere would lose that tab to autoclose.
pub fn record_session(r: &Registry, w: &Worker, c: &Caller, source: &str) -> io::Result<()> {
    let mut new = w.clone();
    let id = c.session(w.agent);
    if w.session.is_none() || matches!(source, "clear" | "compact") {
        new.session = id.map(String::from).or(new.session);
    }
    if w.backend == Backend::Pane
        && !w.dismissed
        && !w.report.exists()
        && id.is_some()
        && new.session.as_deref() == id
        && let (Some(pane), Some(terminal)) = (&c.pane, &c.terminal)
    {
        (new.handle, new.terminal) = (pane.clone(), Some(terminal.clone()));
    }
    if new == *w {
        return Ok(());
    }
    r.set(&w.name, w.started, |w| {
        (w.session, w.handle, w.terminal) = (new.session, new.handle, new.terminal);
    })
}

fn terminal_in(pane: &str) -> Option<String> {
    let out = herdr(["pane", "get", pane]).ok()?;
    Some(out["result"]["pane"]["terminal_id"].as_str()?.to_string())
}

/// The pane worker whose terminal is in Herdr pane `pane`. Herdr hands the id of a closed pane
/// to a later one and the closed pane's worker stays registered, so the pane id alone can name
/// a long-gone worker in a session the user started there.
pub fn pane_worker<'a>(all: &'a [Worker], pane: &str, terminal: &str) -> Option<&'a Worker> {
    all.iter().find(|w| {
        w.backend == Backend::Pane && w.handle == pane && w.terminal.as_deref() == Some(terminal)
    })
}

/// The worker a session was started as: by the name reeve gave it, else by the session the
/// worker recorded, else the pane worker in its Herdr pane. A pane worker's name counts only in
/// its own pane: elsewhere it is a session started from the worker's shell, which inherited it.
pub fn own_worker<'a>(all: &'a [Worker], c: &Caller) -> Option<&'a Worker> {
    // Claude's daemon hosts every background session with the environment of the first, so
    // that one's REEVE_WORKER; the handle is the start of the session's id.
    let hosted =
        |w: &Worker| w.backend == Backend::Bg && w.agent == Kind::Claude && !w.handle.is_empty();
    if let Some(sid) = &c.claude_session
        && let Some(w) = all.iter().find(|w| hosted(w) && sid.starts_with(&w.handle))
    {
        return Some(w);
    }
    let named = c.worker.as_ref().and_then(|n| {
        all.iter().find(|w| {
            &w.name == n
                && (w.backend != Backend::Pane || c.pane.as_ref() == Some(&w.handle))
                && !(hosted(w) && c.claude_session.is_some())
        })
    });
    named
        .or_else(|| {
            all.iter()
                .filter(|w| w.session.is_some() && w.session.as_deref() == c.session(w.agent))
                .max_by_key(|w| w.started)
        })
        .or_else(|| pane_worker(all, c.pane.as_deref()?, c.terminal.as_deref()?))
}

/// A guess for a resumed session that `caller` doesn't know: the latest open pane worker of its
/// agent in its pane whose cwd holds the session's, and which recorded no session and no report.
/// That is a pane Herdr restored, for a worker from before reeve recorded sessions, or a session
/// the user resumed in a reused pane, so nothing is saved on the strength of it.
pub fn restored_worker<'a>(all: &'a [Worker], c: &Caller) -> Option<&'a Worker> {
    let (pane, cwd) = (c.pane.as_ref()?, c.cwd.as_ref()?);
    all.iter()
        .filter(|w| w.backend == Backend::Pane && &w.handle == pane && cwd.starts_with(&w.cwd))
        .filter(|w| c.session(w.agent).is_some() && w.session.is_none())
        .filter(|w| !w.dismissed && !w.report.exists())
        .max_by_key(|w| w.started)
}

/// The named worker a session is: the one it was started as (`own_worker`); else the background
/// Claude worker whose session `claude agents` (`agents`, asked only then) lists under the
/// session's id; else the background Codex worker whose log (`thread_of`) has its thread.
pub fn caller_of<'a>(
    all: &'a [Worker],
    c: &Caller,
    agents: impl FnOnce() -> Option<String>,
    thread_of: impl Fn(&Worker) -> Option<String>,
) -> Option<&'a Worker> {
    let bg = |kind| {
        all.iter()
            .filter(move |w: &&Worker| w.backend == Backend::Bg && w.agent == kind)
    };
    let bg_claude = || {
        let sid = c.claude_session.as_deref()?;
        bg(Kind::Claude).next()?;
        let listed: Vec<Value> = serde_json::from_str(&agents()?).ok()?;
        let me = listed.iter().find(|a| a["sessionId"] == sid)?;
        bg(Kind::Claude).find(|w| {
            (!w.handle.is_empty() && me["id"] == w.handle.as_str()) || me["name"] == w.name.as_str()
        })
    };
    let bg_codex = || {
        let thread = c.codex_thread.as_deref()?;
        bg(Kind::Codex).find(|w| thread_of(w).as_deref() == Some(thread))
    };
    own_worker(all, c).or_else(bg_claude).or_else(bg_codex)
}

/// The named worker the calling session is, if any.
pub fn caller(r: &Registry, c: &Caller) -> Option<Worker> {
    let all = r.all().ok()?;
    caller_of(
        &all,
        c,
        || probe("claude", ["agents", "--json"]).ok(),
        |w| exec_thread(&fs::read_to_string(exec_log(w)).ok()?),
    )
    .cloned()
}

/// A pane's recent terminal text, as Herdr reads it.
pub fn read_tab(pane: &str) -> Result<String, String> {
    probe(
        "herdr",
        [
            "pane", "read", pane, "--source", "recent", "--lines", "2000",
        ],
    )
}

/// Why an idle agent stopped, from the end of its tab: a usage limit or an API error, which a
/// nudge won't fix until it clears. `None` for an agent that just finished its turn.
pub fn idle_why(tab: &str) -> Option<String> {
    const LIMITS: [&str; 3] = ["hit your usage limit", "hit your limit", "limit reached"];
    const ERRORS: [&str; 3] = ["API Error", "stream disconnected", "stream error"];
    let lines: Vec<&str> = tab.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.iter().enumerate().rev().take(12).find_map(|(i, l)| {
        let l = l
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .trim_end();
        let cut = |s: &str| s.chars().take(120).collect::<String>();
        if LIMITS.iter().any(|k| l.contains(k)) {
            Some(match reset_in(&lines[i..]) {
                Some(when) => format!("usage limit ({when}): {}", cut(l)),
                None => format!("usage limit: {}", cut(l)),
            })
        } else {
            ERRORS.iter().find_map(|k| l.find(k)).map(|i| cut(&l[i..]))
        }
    })
}

/// When a usage limit message, which starts on the first of `lines`, says the limit lifts:
/// Codex's "try again at 6:52 PM", which its tab may wrap, or Claude's "resets 3pm".
fn reset_in(lines: &[&str]) -> Option<String> {
    let text = lines[..lines.len().min(4)].join(" ");
    let lower = text.to_ascii_lowercase();
    if let Some(i) = lower.find("try again at").or(lower.find("try again in")) {
        let (when, _) = text[i..].split_once('.')?;
        return Some(format!("t{}", &when[1..]));
    }
    Some(lines[0][lines[0].find("resets ")?..].trim_end().to_string())
}

/// Whether Claude's footer, at the end of its tab, counts a background shell, or a monitor
/// besides the `reeve inbox --follow` one every worker runs: "1 shell, 2 monitors".
pub fn waits_on_own_task(tab: &str) -> bool {
    let count = |item: &str| {
        let (n, what) = item.trim().split_once(' ')?;
        let n: u32 = n.parse().ok()?;
        match what {
            "shell" | "shells" => Some((n, 0)),
            "monitor" | "monitors" => Some((0, n)),
            _ => None,
        }
    };
    let footer = tab
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    footer.split(" · ").any(|part| {
        let items: Option<Vec<_>> = part.split(',').map(count).collect();
        items.is_some_and(|i| {
            let (shells, monitors) = i.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
            shells > 0 || monitors > 1
        })
    })
}

/// A pane worker's last lines; other workers have no tab to read.
fn tab_end(w: &Worker) -> Option<String> {
    (w.backend == Backend::Pane)
        .then(|| {
            probe(
                "herdr",
                [
                    "pane", "read", &w.handle, "--source", "recent", "--lines", "40",
                ],
            )
        })
        .and_then(Result::ok)
}

/// [`idle_why`] for a pane worker.
pub fn why_idle(w: &Worker) -> Option<String> {
    idle_why(&tab_end(w)?)
}

// A collapsed queue exposes only the count. In the picker, ignore cursor movement.
fn codex_question(tab: &str) -> Option<String> {
    let mut lines = tab.lines().rev().map(str::trim);
    while let Some(line) = lines.next() {
        if line == "⇧← to answer" {
            let count = lines.next()?.strip_prefix("? ")?;
            let (n, label) = count.split_once(' ')?;
            return (matches!(label, "question" | "questions") && n.parse::<usize>().ok()? > 0)
                .then(|| count.to_owned());
        }
        if line.starts_with("enter submit") && line.contains("⌃] skip") {
            return Some(
                lines
                    .skip_while(|l| l.is_empty())
                    .take_while(|l| !l.is_empty())
                    .map(|l| l.trim_start_matches('›').trim())
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
    }
    None
}

fn pane_activity(w: &Worker, status: Agent, question: &mut Option<String>) -> Agent {
    if w.agent == Kind::Codex && matches!(status, Agent::Working | Agent::Idle | Agent::Blocked) {
        *question = tab_end(w).as_deref().and_then(codex_question);
        if question.is_some() {
            return Agent::Blocked;
        }
    }
    status
}

pub fn agent(w: &Worker) -> Agent {
    activity(w, &mut None)
}

fn activity(w: &Worker, question: &mut Option<String>) -> Agent {
    match (w.backend, w.agent) {
        (Backend::Pane, kind) => {
            let p = probe("herdr", ["pane", "get", &w.handle]);
            let status = pane_agent(
                p.as_deref().map_err(|e| e.as_str()),
                kind,
                w.terminal.as_deref(),
            );
            pane_activity(w, status, question)
        }
        (Backend::Bg, Kind::Claude) => {
            let p = probe("claude", ["agents", "--json"]);
            bg_agent(p.as_deref().map_err(|e| e.as_str()), &w.handle)
        }
        (Backend::Bg, _) => {
            let p = probe("ps", ["-o", "command=", "-p", &w.handle]);
            exec_agent(p.as_deref().map_err(|e| e.as_str()))
        }
    }
}

/// What `reeve send` types into an idle Codex pane, whose prompt hook then shows the message.
pub const WAKE_PROMPT: &str =
    "reeve: a message arrived for you; act on it (`reeve inbox` lists it if it isn't shown)";

/// Whether a message to `w` needs a prompt typed in: a Codex, OpenCode or Pi pane at its prompt
/// runs no hook, and has no Monitor, until something is typed there. Claude's Monitor wakes it
/// by itself.
pub fn needs_wake(w: &Worker, a: Agent) -> bool {
    w.agent != Kind::Claude && w.backend == Backend::Pane && a == Agent::Idle
}

/// Whether to wake a worker for `newest`, its newest unread message: once per message, and only
/// when `needs` (the probe, so it runs last) says the pane waits at its prompt.
pub fn wake_due(woken: Option<&str>, newest: &str, needs: impl FnOnce() -> bool) -> bool {
    woken != Some(newest) && needs()
}

/// Types the agent's wake text into `w`'s pane when [`wake_due`], for `reeve send` and the
/// follower; says whether it did. Messages typed in whole are read.
pub fn wake(w: &Worker, newest: &str) -> bool {
    wake_with(w, newest, &mut None)
}

pub(crate) fn wake_with(w: &Worker, newest: &str, question: &mut Option<String>) -> bool {
    let marker = w.report.with_extension("woken");
    let woken = fs::read_to_string(&marker).ok();
    if !wake_due(woken.as_deref(), newest, || {
        needs_wake(w, Agent::Idle) && needs_wake(w, activity(w, question))
    }) {
        return false;
    }
    let Ok(store) = crate::msg::Store::open() else {
        return false;
    };
    let msgs = crate::inbox::for_worker(&store, &w.name, now());
    let Some(text) = w.agent.agent().wake_text(&msgs) else {
        return false;
    };
    if !type_in(w, &text) {
        return false;
    }
    let _ = fs::write(marker, newest);
    // Herdr may still show it idle: auto-close must not take the read messages for a done worker.
    crate::autoclose::note_agent(w, Agent::Working, now());
    if text != WAKE_PROMPT {
        for m in &msgs {
            let _ = store.mark_read(crate::msg::field(m, "id"));
        }
    }
    true
}

/// Types `text` and Enter into a pane worker's tab; says whether Herdr took it.
pub fn type_in(w: &Worker, text: &str) -> bool {
    w.backend == Backend::Pane && stdout("herdr", ["pane", "run", &w.handle, text]).is_ok()
}

/// How to stop a worker's agent by hand.
fn stop_hint(w: &Worker) -> String {
    match (w.backend, w.agent) {
        (Backend::Pane, _) => format!("close pane {}", w.handle),
        (Backend::Bg, Kind::Claude) => format!("`claude rm {}`", w.handle),
        (Backend::Bg, _) => format!("`kill {}`", w.handle),
    }
}

/// The agent is checked before the report, so one that writes its report and exits in
/// between still counts as done.
pub fn state(w: &Worker) -> State {
    state_of(w, now(), || agent(w))
}

pub fn run(
    r: &Registry,
    name: &str,
    kind: Kind,
    backend: Backend,
    args: &[String],
    parent: Option<String>,
    check: Option<crate::check::Check>,
) -> io::Result<()> {
    check_name(name).map_err(io::Error::other)?;
    let (flags, prompt) = split_prompt(args).map_err(io::Error::other)?;
    let flags = &split_flags(flags);
    if let Some(f) = crate::run::unchecked_flag(kind, flags) {
        return Err(io::Error::other(crate::run::unchecked_refusal(&f)));
    }
    if let Some(f) = crate::run::own_flag(kind, flags) {
        return Err(io::Error::other(crate::run::own_refusal(&f)));
    }
    if backend == Backend::Bg && matches!(kind, Kind::OpenCode | Kind::Pi) {
        return Err(io::Error::other(format!(
            "a {kind} worker runs in a Herdr pane; start it from inside Herdr"
        )));
    }
    if let Some(why) = crate::run::missing_key(kind, flags) {
        return Err(io::Error::other(why));
    }
    // A pane's shell finds the agent itself, and Herdr says so when it can't.
    if let Some(why) = (backend == Backend::Bg)
        .then(|| crate::run::missing_agent(kind))
        .flatten()
    {
        return Err(io::Error::other(why));
    }
    if let Ok(old) = r.get(name) {
        let a = agent(&old);
        if state_of(&old, now(), || a) == State::Starting {
            return Err(io::Error::other(format!(
                "worker {name} is still starting; wait for it or use another name"
            )));
        }
        if a != Agent::Absent {
            return Err(io::Error::other(format!(
                "worker {name} still has an agent; {} or use another name",
                stop_hint(&old)
            )));
        }
    }
    let report = r.report_path(name);
    let reports = report.parent().expect("reports dir");
    fs::create_dir_all(reports)?;
    // A rerun starts without the last run's --keep-open.
    let _ = fs::remove_file(r.report_path(name).with_extension("keep-open"));
    let old = report.with_extension("md.old");
    match fs::rename(&report, &old) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let inbox = crate::msg::home()
        .ok()
        .filter(|h| fs::create_dir_all(h).is_ok());
    if let Some(why) = crate::run::unguarded(kind, &report) {
        let _ = fs::rename(&old, &report);
        return Err(io::Error::other(why));
    }
    let settings = crate::check::prepare(r, name, prompt, check)?;
    let (writes, flags) = match &settings {
        Some(s) => {
            let hook = ["--settings".into(), s.display().to_string()];
            let flags = flags.iter().cloned().chain(hook).collect();
            (crate::check::draft_path(&report), flags)
        }
        None => (report.clone(), flags.clone()),
    };
    let own = agent_args(kind, name, &writes, inbox.as_deref(), &flags);
    let prompt = with_report(prompt, &writes);
    let cwd = std::env::current_dir()?;
    // The tab opens now, so the user sees the worker starting; the agent starts in the background.
    let opened = match backend {
        Backend::Pane => {
            let file = reports.join(format!("{name}.prompt.md"));
            let own = match kind {
                Kind::Codex => own_server(&own),
                _ => own,
            };
            pane_argv(kind, &own, &prompt, &file)
                .map_err(io::Error::other)
                .and_then(|argv| {
                    if argv.last() != Some(&prompt) {
                        fs::write(&file, &prompt)?;
                    }
                    let (tab, pane, terminal) = open_tab(name, &cwd)?;
                    Ok((pane, terminal, Some(tab), argv))
                })
        }
        Backend::Bg if kind == Kind::Codex => {
            Ok((String::new(), None, None, exec_argv(&own, &prompt)))
        }
        Backend::Bg => Ok((String::new(), None, None, bg_argv(&own, &prompt))),
    };
    let (handle, terminal, tab, argv) = match opened {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::rename(&old, &report);
            return Err(e);
        }
    };
    let _ = fs::remove_file(&old);
    let started = now();
    r.put(Worker {
        name: name.into(),
        backend,
        agent: kind,
        cwd,
        started,
        report,
        handle,
        starting: true,
        error: None,
        parent,
        pushed: false,
        terminal,
        predecessor: None,
        dismissed: false,
        session: None,
        extra: Default::default(),
    })?;
    if let Err(e) = spawn_start(name, tab.as_deref(), &argv) {
        if let Some(tab) = &tab {
            let _ = herdr(["tab", "close", tab]);
        }
        let why = format!("could not run `reeve start`: {e}");
        r.set(name, started, |w| {
            w.starting = false;
            w.error = Some(why.clone());
        })?;
        return Err(io::Error::other(why));
    }
    match backend {
        Backend::Bg => started_bg(r, name, started),
        Backend::Pane => Ok(()),
    }
}

/// A background start has no tab to show how it went, and is quick, so `reeve run` waits for
/// it: a refusal such as an untrusted folder then fails the run, and the session id is known.
/// One still starting after START_SECS is left to `reeve ls` and `reeve watch`.
fn started_bg(r: &Registry, name: &str, started: u64) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(START_SECS);
    while Instant::now() < deadline {
        match r.get(name) {
            Ok(w) if w.started != started => return Ok(()),
            Ok(w) if w.starting => {}
            Ok(w) => {
                return w.error.map_or(Ok(()), |e| {
                    Err(io::Error::other(format!(
                        "worker {name} failed to start: {e}"
                    )))
                });
            }
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Runs `reeve start` in its own process group, so it outlives `reeve run` and the shell that
/// called it.
fn spawn_start(name: &str, tab: Option<&str>, argv: &[String]) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    let tab = tab.into_iter().flat_map(|t| ["--tab", t]);
    Command::new(std::env::current_exe()?)
        .args(["start", name])
        .args(tab)
        .arg("--")
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// The slow half of `reeve run`: brings the registered worker's agent up, with `argv` as the
/// agent's arguments in a pane or its whole background command line, and records its handle
/// or why it failed.
pub fn start(r: &Registry, name: &str, tab: Option<&str>, argv: &[String]) -> io::Result<()> {
    let w = r.get(name)?;
    let mut trusting = false;
    let up = match (w.backend, w.agent, tab) {
        (Backend::Pane, _, Some(tab)) => start_pane(&w, tab, argv).map(|t| {
            trusting = t;
            w.handle.clone()
        }),
        (Backend::Pane, _, None) => Err(io::Error::other("a pane worker needs --tab")),
        (Backend::Bg, Kind::Claude, _) => start_bg(name, argv),
        (Backend::Bg, _, _) => start_exec(name, argv, &exec_log(&w)),
    };
    r.set(name, w.started, |w| {
        w.starting = false;
        match &up {
            Ok(handle) => w.handle = handle.clone(),
            Err(e) => w.error = Some(e.to_string()),
        }
    })?;
    match (up, tab) {
        (Ok(_), Some(tab)) if trusting => after_trust(r, &w, tab, argv),
        (up, _) => up.map(|_| ()),
    }
}

/// What `reeve run` prints once a worker is registered: where its report goes and how the
/// starting agent hears about it.
pub fn started(w: &Worker) -> String {
    let name = &w.name;
    let push = if w.parent.is_some() {
        "its report comes to you as one line from `reeve inbox --follow` (keep it in a Monitor) \
         or at your next prompt or tool call; for idle and blocked, "
    } else {
        ""
    };
    format!(
        "reeve: worker {name} is starting; its report goes to {}\n\
         reeve: {push}follow it with `reeve watch {name}` (Claude Code: the Monitor tool, timeout_ms \
         1800000, re-armed when it expires; elsewhere a background shell). It prints a line only \
         when something needs you, saying what to do: done, read the report (its tab \
         closes by itself); idle for a while, read {}: nothing if it waits on its own job, else nudge it \
         with `reeve send {name} \"TEXT\"`, \
         let it carry on, or ask the user; blocked, answer it {} if you can, else ask the user.",
        crate::setup::tilde(&w.report),
        look_where(w),
        answer_where(w)
    )
}

/// How long a finished worker whose agent is gone stays in `reeve ls` and the brief.
pub const RECENT_SECS: u64 = 12 * 3600;

/// A worker is finished history once it is done or gone, its agent is absent and it finished
/// over [`RECENT_SECS`] ago. Only `reeve ls --all` lists it; a live pane or session never is.
pub fn history(s: State, a: Agent, finished_ago: u64) -> bool {
    matches!(s, State::Done | State::Gone) && a == Agent::Absent && finished_ago > RECENT_SECS
}

/// Seconds since the worker wrote its report, or since it started when it wrote none.
pub fn finished_ago(w: &Worker, now: u64) -> u64 {
    let wrote = fs::metadata(&w.report)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    now.saturating_sub(w.started.max(wrote))
}

const BRIEF_NAMES: usize = 8;
/// Far below the 10,000 characters Claude Code takes from a hook.
pub const BRIEF_MAX: usize = 1000;

/// The brief shows only when other workers share the machine, which is when the queue matters.
const HEAVY_REMINDER: &str = " Heavy commands go through `reeve heavy`, in the background.";

/// One line for a session-start hook, e.g. `reeve: 2 workers: a running, b done (report
/// ready).`, or nothing when there is nothing worth telling. `older` counts the finished history
/// left out of `shown`.
pub fn brief(shown: &[(&str, State)], older: usize) -> String {
    if shown.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = shown
        .iter()
        .take(BRIEF_NAMES)
        .map(|(name, s)| {
            let what = match s {
                State::Starting => "starting",
                State::Running => "running",
                State::Idle => "idle without a report",
                State::Blocked => "blocked (waiting for the user)",
                State::Done => "done (report ready)",
                State::Gone => "gone without a report",
                State::Unknown => "state unknown",
            };
            format!("{name} {what}")
        })
        .collect();
    if shown.len() > BRIEF_NAMES {
        parts.push(format!("{} more", shown.len() - BRIEF_NAMES));
    }
    let n = shown.len();
    let older = match older {
        0 => String::new(),
        k => format!(" ({k} older finished: `reeve ls --all`)"),
    };
    let mut out = format!(
        "reeve: {n} worker{}: {}{older}. `reeve ls` shows details",
        if n == 1 { "" } else { "s" },
        parts.join(", ")
    );
    if shown.iter().any(|(_, s)| *s == State::Done) {
        out += "; `reeve report NAME` prints a report; a done worker's tab closes by itself";
    }
    if shown.iter().any(|(_, s)| *s == State::Idle) {
        out += "; look at an idle one and nudge it";
    }
    out.push('.');
    let max = BRIEF_MAX - HEAVY_REMINDER.len();
    if out.len() > max {
        let cut = out.floor_char_boundary(max - 1);
        out.truncate(cut);
        out.push('…');
    }
    out + HEAVY_REMINDER
}

/// States for many workers, asking `claude agents` and `herdr pane list` at most once, each with
/// whether it is finished [`history`]. A worker whose agent was never asked about (it failed to
/// start, or is still starting) counts as having none.
pub(crate) fn states(all: &[Worker]) -> Vec<(State, bool)> {
    states_with_questions(all, &mut HashMap::new(), false)
}

/// [`states`], with the questions pending in Codex panes. `compare` also looks each Claude worker
/// up in `claude agents` by name, and logs a `registry_mismatch` event when that starts to
/// disagree with its pane or registered session, as `mismatches.json` remembers. That starts a
/// whole Claude process, so only a plain `reeve ls` does it: the session-start hook holds up a
/// session's first turn, and a watch polls every few seconds. Codex has no such list (`codex
/// agents` is a TUI), so its workers log none.
fn states_with_questions(
    all: &[Worker],
    questions: &mut HashMap<String, String>,
    compare: bool,
) -> Vec<(State, bool)> {
    let started = |w: &&Worker| w.agent == Kind::Claude && w.error.is_none() && !w.starting;
    let bg: Vec<&str> = all
        .iter()
        .filter(started)
        .filter(|w| w.backend == Backend::Bg)
        .map(|w| w.handle.as_str())
        .collect();
    let claude = if !bg.is_empty() || (compare && all.iter().any(|w| started(&w))) {
        claude_list(&bg)
    } else {
        None
    };
    let mut panes = None;
    let file = all.first().map(|w| state_dir(w).join("mismatches.json"));
    let logged: HashMap<String, String> = file
        .as_ref()
        .and_then(|f| serde_json::from_slice(&fs::read(f).ok()?).ok())
        .unwrap_or_default();
    let mut last = logged.clone();
    let now = now();
    let out = all
        .iter()
        .map(|w| {
            let mut a = Agent::Absent;
            let s = state_of(w, now, || {
                a = match (w.backend, w.agent) {
                    (Backend::Pane, kind) => {
                        let p = panes.get_or_insert_with(|| {
                            let p = probe("herdr", ["pane", "list"]);
                            listed_panes(p.as_deref().map_err(|e| e.as_str()))
                        });
                        let status =
                            pane_listed(p.as_deref(), &w.handle, kind, w.terminal.as_deref());
                        let mut question = None;
                        let status = pane_activity(w, status, &mut question);
                        if let Some(q) = question {
                            questions.insert(w.name.clone(), q);
                        }
                        status
                    }
                    (Backend::Bg, Kind::Claude) => {
                        bg_in(claude.as_deref().map(Vec::as_slice), &w.handle)
                    }
                    (Backend::Bg, _) => agent(w),
                };
                if compare && w.agent == Kind::Claude {
                    let sessions = claude.as_deref().map(Vec::as_slice);
                    let m = mismatch(a, named_in(sessions, &w.name));
                    if note_mismatch(&mut last, &w.name, m.clone()) {
                        log_mismatch(&w.name, m.unwrap_or_default());
                    }
                }
                a
            });
            if w.error.is_none() && !w.starting {
                seen(|m| m.insert(w.name.clone(), a));
                crate::autoclose::note_agent(w, a, now);
            }
            (s, history(s, a, finished_ago(w, now)))
        })
        .collect();
    if let Some(f) = file.filter(|_| last != logged) {
        let tmp = f.with_extension(format!("json.{}", std::process::id()));
        let _ = serde_json::to_vec(&last)
            .map_err(io::Error::other)
            .and_then(|b| fs::write(&tmp, b))
            .and_then(|_| fs::rename(&tmp, &f));
    }
    out
}

/// What `claude agents --json` said when it was last asked about the background sessions `ids`.
struct Listing {
    ids: Vec<String>,
    at: Instant,
    sessions: Option<Arc<Vec<Value>>>,
    /// It and the one before it both say that all of `ids` have ended. One alone may have come
    /// too early to show a session that just started.
    settled: bool,
}

/// How often a watch asks again about background sessions that have all ended: one can come
/// back only when someone attaches to it.
const ENDED_RECHECK: Duration = Duration::from_secs(60);

impl Listing {
    fn new(ids: &[&str], sessions: Option<Arc<Vec<Value>>>, before: Option<&Listing>) -> Listing {
        let mut l = Listing {
            ids: ids.iter().map(|s| s.to_string()).collect(),
            at: Instant::now(),
            sessions,
            settled: false,
        };
        l.settled = l.all_ended() && before.is_some_and(|b| b.ids == l.ids && b.all_ended());
        l
    }

    fn all_ended(&self) -> bool {
        let sessions = self.sessions.as_deref().map(Vec::as_slice);
        let ended = |id: &String| bg_in(sessions, id) == Agent::Absent;
        self.ids.iter().all(ended)
    }

    /// Whether it still answers for `ids`, `age` after it was asked. Until it is settled, only
    /// for the rest of a command that asks twice, and never for a watch's next poll.
    fn answers(&self, ids: &[&str], age: Duration) -> bool {
        let good_for = if self.settled {
            ENDED_RECHECK
        } else {
            POLL / 2
        };
        self.ids == ids && age < good_for
    }
}

/// `claude agents --json`, asked again only once the last [`Listing`] no longer answers.
fn claude_list(ids: &[&str]) -> Option<Arc<Vec<Value>>> {
    static LAST: std::sync::Mutex<Option<Listing>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = last.as_ref().filter(|l| l.answers(ids, l.at.elapsed())) {
        return l.sessions.clone();
    }
    let p = probe("claude", ["agents", "--json"]);
    let sessions = listed(p.as_deref().map_err(|e| e.as_str())).map(Arc::new);
    *last = Some(Listing::new(ids, sessions.clone(), last.as_ref()));
    sessions
}

/// Records `m` as `name`'s mismatch in `last`, and says whether it is new and so worth logging.
fn note_mismatch(last: &mut HashMap<String, String>, name: &str, m: Option<String>) -> bool {
    match m {
        None => {
            last.remove(name);
            false
        }
        Some(m) => last.insert(name.into(), m.clone()) != Some(m),
    }
}

/// The agents [`states`] found in this process, so a later pass doesn't probe them again.
fn seen<T>(f: impl FnOnce(&mut HashMap<String, Agent>) -> T) -> T {
    static SEEN: std::sync::Mutex<Option<HashMap<String, Agent>>> = std::sync::Mutex::new(None);
    let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

/// `w`'s agent as [`states`] last found it in this process, else probed now.
pub(crate) fn seen_agent(w: &Worker) -> Agent {
    let known = seen(|m| m.get(&w.name).copied());
    known.unwrap_or_else(|| {
        let a = agent(w);
        crate::autoclose::note_agent(w, a, now());
        a
    })
}

pub fn ls_brief(r: &Registry) -> io::Result<String> {
    let all = r.all()?;
    let states = states(&all);
    let older = states.iter().filter(|(_, h)| *h).count();
    let mut rows: Vec<_> = all
        .iter()
        .zip(states)
        .filter(|(_, (_, h))| !h)
        .map(|(w, (s, _))| (w.name.as_str(), s, w.started))
        .collect();
    brief_order(&mut rows);
    let rows: Vec<_> = rows.into_iter().map(|(n, s, _)| (n, s)).collect();
    Ok(brief(&rows, older))
}

/// The brief names only a few workers, so those waiting on someone come first (blocked, then
/// idle), then the rest of the live ones, then finished ones; the newest first within each.
pub fn brief_order(rows: &mut [(&str, State, u64)]) {
    let rank = |s: &State| match s {
        State::Blocked => 0,
        State::Idle => 1,
        State::Running | State::Starting | State::Unknown => 2,
        State::Done | State::Gone => 3,
    };
    rows.sort_by_key(|(_, s, started)| (rank(s), std::cmp::Reverse(*started)));
}

/// Named workers that are gone without having written a report.
pub fn gone(r: &Registry) -> io::Result<Vec<String>> {
    let all = r.all()?;
    Ok(all
        .iter()
        .zip(states(&all))
        .filter(|(_, (s, _))| *s == State::Gone)
        .map(|(w, _)| w.name.clone())
        .collect())
}

/// A line of `reeve ls` for something that is not a worker, such as a remote.
pub struct Row {
    pub name: String,
    pub state: String,
    pub agent: String,
    pub backend: String,
    pub age: String,
    pub detail: String,
}

/// The table `reeve ls` prints: every worker with `all`, else all but finished [`history`],
/// which a last line counts. An UNREAD column, the messages each worker hasn't been shown,
/// appears only while some worker has one.
pub fn ls(
    r: &Registry,
    extra: &[Row],
    unread: &std::collections::HashMap<String, usize>,
    all: bool,
) -> io::Result<String> {
    let everyone = r.all()?;
    let states = states_with_questions(&everyone, &mut HashMap::new(), true);
    let older = if all {
        0
    } else {
        states.iter().filter(|(_, h)| *h).count()
    };
    let (all, states): (Vec<Worker>, Vec<State>) = everyone
        .into_iter()
        .zip(states)
        .filter(|(_, (_, h))| all || !h)
        .map(|(w, (s, _))| (w, s))
        .unzip();
    let count = |name: &str| unread.get(name).copied().unwrap_or(0);
    let any = all.iter().any(|w| count(&w.name) > 0);
    let col = |n: usize| match (any, n) {
        (false, _) => String::new(),
        (true, 0) => format!("{:6}  ", ""),
        (true, n) => format!("{n:>6}  "),
    };
    let width = all
        .iter()
        .map(|w| w.name.len())
        .chain(extra.iter().map(|x| x.name.len()))
        .max()
        .unwrap_or(0)
        .max(4);
    let state_w = extra
        .iter()
        .map(|x| x.state.len())
        .max()
        .unwrap_or(0)
        .max(8);
    let agent_w = all
        .iter()
        .map(|w| w.agent.bin().len())
        .chain(extra.iter().map(|x| x.agent.len()))
        .max()
        .unwrap_or(0)
        .max(6);
    let mut out = format!(
        "{:width$}  {:state_w$}  {:agent_w$}  BACKEND  AGE  {}CWD",
        "NAME",
        "STATE",
        "AGENT",
        if any { "UNREAD  " } else { "" }
    );
    for (w, state) in all.iter().zip(states) {
        let backend = match w.backend {
            Backend::Pane => "pane",
            Backend::Bg => "bg",
        };
        out += &format!(
            "\n{:width$}  {:state_w$}  {:agent_w$}  {backend:7}  {:>3}  {}{}",
            w.name,
            state.to_string(),
            w.agent.bin(),
            age(now().saturating_sub(w.started)),
            col(count(&w.name)),
            crate::setup::tilde(&w.cwd)
        );
        if let Some(why) = (state == State::Idle).then(|| why_idle(w)).flatten() {
            out += &format!("  (idle on {why})");
        }
    }
    for x in extra {
        out += &format!(
            "\n{:width$}  {:state_w$}  {:agent_w$}  {:7}  {:>3}  {}{}",
            x.name,
            x.state,
            x.agent,
            x.backend,
            x.age,
            col(0),
            x.detail
        );
    }
    if older > 0 {
        out += &format!(
            "\n{older} older finished worker{} (agent gone, finished over {}h ago): `reeve ls --all`",
            if older == 1 { "" } else { "s" },
            RECENT_SECS / 3600
        );
    }
    Ok(out)
}

/// Idle between turns is normal; idle for this many polls in a row means it stopped early.
const IDLE_POLLS: u32 = 3;
const POLL: Duration = Duration::from_secs(2);

pub(crate) fn answer_where(w: &Worker) -> String {
    match (w.backend, w.agent) {
        (Backend::Pane, _) => format!(
            "in its tab (read it with `herdr pane read {0}`, answer with \
             `herdr pane send-keys {0} enter` or a number key)",
            w.handle
        ),
        // Still starting: its session id isn't known yet.
        (Backend::Bg, Kind::Claude) if w.handle.is_empty() => {
            format!("from `claude agents`, where it is named {}", w.name)
        }
        (Backend::Bg, Kind::Claude) => format!("with `claude attach {}`", w.handle),
        (Backend::Bg, _) => format!("with {}", resume_hint(w)),
    }
}

/// Where to see what a gone worker left.
fn left_where(w: &Worker) -> String {
    match (w.backend, w.agent) {
        (_, Kind::Claude) => format!(
            "see `claude logs {}`, or its transcript under ~/.claude/projects/",
            w.name
        ),
        (Backend::Pane, Kind::Codex) => "`codex resume --all` finds its session".into(),
        (Backend::Pane, Kind::OpenCode) => "`opencode session list` finds its session".into(),
        (Backend::Pane, Kind::Pi) => "`pi --resume` in its folder finds its session".into(),
        (Backend::Bg, _) => format!(
            "see {}; {} continues it",
            crate::setup::tilde(&exec_log(w)),
            resume_hint(w)
        ),
    }
}

fn look_where(w: &Worker) -> String {
    match (w.backend, w.agent) {
        (Backend::Pane, _) => format!("its tab (`herdr pane read {}`)", w.handle),
        (Backend::Bg, Kind::Claude) => format!("`claude logs {}`", w.name),
        (Backend::Bg, _) => crate::setup::tilde(&exec_log(w)),
    }
}

/// The last state `reeve watch` reported for each worker, and how long each has been idle.
#[derive(Default)]
pub struct Watch {
    /// Following workers by name: one already done or gone when first seen is news too, so a
    /// watch re-armed after Monitor's timeout still reports what ended meanwhile.
    named: bool,
    /// Quiet: only what needs the follower (done, blocked, gone), and idle once it has lasted
    /// this many ms with no job of its own. Each line wakes an agent that follows the watch,
    /// and starts, progress and short idles ask nothing of it.
    stall_ms: Option<u64>,
    last: std::collections::HashMap<String, State>,
    questions: HashMap<String, (String, u64)>,
    idle: std::collections::HashMap<String, u32>,
    /// Quiet: since when each worker has sat idle with no job of its own, in ms.
    idle_since: std::collections::HashMap<String, u64>,
}

/// How long a quiet watch lets a worker sit idle without a report before it says so.
pub const STALL: Duration = Duration::from_secs(10 * 60);

impl Watch {
    pub fn named() -> Watch {
        Watch {
            named: true,
            ..Watch::default()
        }
    }

    /// The quiet form, which reports an idle worker once it has sat idle for `stall`.
    pub fn quiet(self, stall: Duration) -> Watch {
        Watch {
            stall_ms: Some(stall.as_millis() as u64),
            ..self
        }
    }

    /// `step_at` for workers with no job of their own, at no particular time.
    pub fn step(&mut self, polled: &[(Worker, State)]) -> Vec<String> {
        let polled: Vec<_> = polled.iter().map(|(w, s)| (w.clone(), *s, false)).collect();
        self.step_at(0, &polled, &HashMap::new(), &HashMap::new())
    }

    /// One line per worker whose state changed since the last poll, at `now` ms. Each worker
    /// comes with whether a `reeve heavy` job or background task of its own runs or waits. A
    /// worker seen for the first time is reported only if it needs someone, so a restart doesn't
    /// replay old news. A done worker that automatic closing will close is held back until it
    /// is, so its line can say so. For blocked workers `why` identifies a pending Codex question.
    /// An idle worker with a reason in `why` (see [`idle_why`]) is news at once.
    pub fn step_at(
        &mut self,
        now: u64,
        polled: &[(Worker, State, bool)],
        closing: &HashMap<String, Outcome>,
        why: &HashMap<String, String>,
    ) -> Vec<String> {
        let mut lines = vec![];
        for (w, s, busy) in polled {
            let mut s = *s;
            let why = why.get(&w.name);
            let idle = self.idle.entry(w.name.clone()).or_default();
            *idle = if s == State::Idle { *idle + 1 } else { 0 };
            if s == State::Unknown
                || (self.stall_ms.is_none()
                    && s == State::Idle
                    && *idle < IDLE_POLLS
                    && why.is_none())
            {
                continue;
            }
            if s == State::Done && closing.get(&w.name) == Some(&Outcome::Waiting) {
                continue;
            }
            let mut stalled = None;
            if let Some(stall) = self.stall_ms {
                let limited = why.is_some_and(|y| y.starts_with("usage limit"));
                if s == State::Idle && *busy && !limited {
                    // Waiting on its own job is working, as far as its follower is concerned.
                    s = State::Running;
                }
                if s == State::Idle && why.is_none() {
                    let since = *self.idle_since.entry(w.name.clone()).or_insert(now);
                    if now.saturating_sub(since) < stall {
                        continue;
                    }
                    stalled = Some((now - since) / 60_000);
                } else if s != State::Idle {
                    self.idle_since.remove(&w.name);
                }
            }
            let before = self.last.insert(w.name.clone(), s);
            if s == State::Blocked
                && let Some(q) = why
            {
                let interval = self.stall_ms.unwrap_or(STALL.as_millis() as u64);
                if self
                    .questions
                    .get(&w.name)
                    .is_none_or(|(last, at)| last != q || now.saturating_sub(*at) >= interval)
                {
                    self.questions.insert(w.name.clone(), (q.clone(), now));
                    lines.push(format!("{} blocked: Codex question pending. Open the queue with `herdr pane send-keys {} shift+left` if collapsed, then type the option number and press Enter", w.name, w.handle));
                }
                continue;
            }
            self.questions.remove(&w.name);
            let progress = matches!(s, State::Starting | State::Running);
            let news = match before {
                _ if progress && self.stall_ms.is_some() => false,
                None => {
                    matches!(s, State::Blocked | State::Idle)
                        || (self.named && matches!(s, State::Done | State::Gone))
                }
                Some(b) => b != s,
            };
            if news {
                lines.push(match (stalled, s, why) {
                    (_, State::Idle, Some(why)) => stopped_on(w, why),
                    (Some(min), _, _) => idle_for(w, min),
                    (None, State::Done, _) => {
                        crate::autoclose::done_line(&w.name, &w.report, closing.get(&w.name))
                    }
                    _ => change(w, before, s),
                });
            }
        }
        lines
    }

    /// Whether the last line about `name` said it was idle, so its tab needn't be read again.
    pub fn reported_idle(&self, name: &str) -> bool {
        self.last.get(name) == Some(&State::Idle)
    }

    /// With names: `Some(true)` once all are done, `Some(false)` once all are done or gone with
    /// at least one gone, else `None`. Without names it never ends.
    pub fn end(&self, names: &[String]) -> Option<bool> {
        let states: Vec<_> = names.iter().map(|n| self.last.get(n)).collect();
        let fin = |s: &Option<&State>| matches!(s, Some(State::Done | State::Gone));
        (!names.is_empty() && states.iter().all(fin))
            .then(|| states.iter().all(|s| *s == Some(&State::Done)))
    }
}

/// A quiet watch's idle line: it has lasted, with no job of its own running.
fn idle_for(w: &Worker, min: u64) -> String {
    let name = &w.name;
    format!(
        "{name} idle without a report for {min} min and no `reeve heavy` job or background task \
         of its own: read \
         {}; nudge it with `reeve send {name} \"TEXT\"`, let it carry on, or ask the user",
        look_where(w)
    )
}

fn stopped_on(w: &Worker, why: &str) -> String {
    let name = &w.name;
    if why.starts_with("usage limit") {
        let other = if w.agent == Kind::Claude {
            "codex"
        } else {
            "claude"
        };
        return format!(
            "{name} idle on {why}: read {}; wait until the limit resets and nudge it then with \
             `reeve send {name} \"TEXT\"`, or restart it on another agent with a resume brief: \
             `reeve run --agent {other} --name NEW -- \"BRIEF\"`",
            look_where(w)
        );
    }
    format!(
        "{name} idle on {why}: read {}; once that clears, nudge it with `reeve send {name} \"TEXT\"`, \
         restart it, or ask the user",
        look_where(w)
    )
}

fn change(w: &Worker, before: Option<State>, s: State) -> String {
    let name = &w.name;
    match s {
        State::Starting => format!("{name} starting"),
        State::Running if before == Some(State::Starting) => format!("{name} running"),
        State::Running => format!("{name} running again"),
        State::Idle => format!(
            "{name} idle without a report: read {}; if it waits on its own job do nothing, else \
             nudge it with `reeve send {name} \"TEXT\"`, let it carry on, or ask the user",
            look_where(w)
        ),
        State::Blocked => match asks_trust(w) {
            Some((dir, downs)) => format!(
                "{name} blocked: Claude asks whether to trust {}, which it then remembers; if the \
                 user trusts it, `herdr pane send-keys {} {}enter`, else ask the user",
                dir.display(),
                w.handle,
                "down ".repeat(downs)
            ),
            None => format!(
                "{name} blocked (waiting for the user): answer it {} if you can, else ask the user",
                answer_where(w)
            ),
        },
        State::Done => format!(
            "{name} done: report at {}; read it, then `reeve close {name}`",
            crate::setup::tilde(&w.report)
        ),
        State::Gone if w.error.is_some() || w.starting => format!("{name} gone: {}", gone_why(w)),
        State::Gone => format!("{name} gone without a report: {}", left_where(w)),
        State::Unknown => format!("{name} state unknown"),
    }
}

/// Prints a line on stdout for each change in the named workers, or in all of them. With names
/// it returns once each is done or gone: true if all are done. `stall` makes it quiet (see
/// `Watch`); `None` prints every change.
pub fn watch(r: &Registry, names: &[String], stall: Option<Duration>) -> io::Result<bool> {
    for n in names {
        r.get(n)?;
    }
    let mut w = if names.is_empty() {
        Watch::default()
    } else {
        Watch::named()
    };
    if let Some(stall) = stall {
        w = w.quiet(stall);
    }
    let jobs = crate::heavy::Queue::at(crate::heavy::Queue::default_root());
    loop {
        let all: Vec<Worker> = r
            .all()?
            .into_iter()
            .filter(|w| names.is_empty() || names.contains(&w.name))
            .collect();
        crate::push::quietly();
        let busy = if stall.is_some() {
            jobs.busy_workers()
        } else {
            Default::default()
        };
        let mut why = HashMap::new();
        let polled: Vec<_> = all
            .iter()
            .cloned()
            .zip(states_with_questions(&all, &mut why, false))
            .map(|(x, (s, _))| {
                // A job of its own doesn't hide a usage limit, so it is read for on every poll.
                let read = !w.reported_idle(&x.name) || busy.contains(&x.name);
                let tab = (s == State::Idle && read).then(|| tab_end(&x)).flatten();
                if let Some(y) = tab.as_deref().and_then(idle_why) {
                    why.insert(x.name.clone(), y);
                }
                let own = x.agent == Kind::Claude && tab.as_deref().is_some_and(waits_on_own_task);
                let b = busy.contains(&x.name) || own;
                (x, s, b)
            })
            .collect();
        let done: Vec<Worker> = polled
            .iter()
            .filter(|(_, s, _)| *s == State::Done)
            .map(|(w, _, _)| w.clone())
            .collect();
        let closing = crate::autoclose::sweep(r, &done);
        for line in w.step_at(crate::events::now_ms(), &polled, &closing, &why) {
            println!("{line}");
        }
        if let Some(all_done) = w.end(names) {
            return Ok(all_done);
        }
        std::thread::sleep(POLL);
    }
}

/// Drops a worker whose agent has gone from the registry; its report and prompt files stay.
pub fn rm(r: &Registry, name: &str) -> io::Result<()> {
    let w = r.get(name)?;
    let a = agent(&w);
    let t = now();
    let s = state_of(&w, t, || a);
    if a != Agent::Absent || s == State::Starting {
        return Err(io::Error::other(format!(
            "worker {name} {}; reeve drops only workers whose agent has gone",
            is_state(&w, s, t)
        )));
    }
    r.remove(name)?;
    crate::check::forget(r, name);
    eprintln!("reeve: dropped worker {name}");
    Ok(())
}

/// The command that ends a worker's agent: closes its Herdr pane, which takes the tab with it,
/// stops its Claude background session, or kills the pid of its `codex exec`.
pub fn close_cmd(w: &Worker) -> (&'static str, Vec<String>) {
    let (cmd, args): (_, &[&str]) = match (w.backend, w.agent) {
        (Backend::Pane, _) => ("herdr", &["pane", "close"]),
        (Backend::Bg, Kind::Claude) => ("claude", &["stop"]),
        (Backend::Bg, _) => ("kill", &[]),
    };
    let args = args.iter().map(|a| a.to_string());
    (cmd, args.chain([w.handle.clone()]).collect())
}

/// From `git worktree list --porcelain`: the worktree of the worker, made by `claude -w NAME`
/// or `reeve run --worktree`, which lives under the main repo's `.claude/worktrees/` whatever
/// checkout the worker ran in, and its lock reason if it is locked.
pub fn worktree_named(list: &str, name: &str) -> Option<(PathBuf, Option<String>)> {
    let tail = format!("/.claude/worktrees/{name}");
    list.split("\n\n").find_map(|b| {
        let dir = b.lines().next()?.strip_prefix("worktree ")?;
        let lock = b
            .lines()
            .find_map(|l| l.strip_prefix("locked").map(|r| r.trim().to_string()));
        dir.ends_with(&tail).then(|| (PathBuf::from(dir), lock))
    })
}

/// The pid in Claude Code's lock reason, "claude agent … (pid 123)".
pub fn lock_pid(reason: &str) -> Option<u32> {
    let rest = reason.split("(pid ").nth(1)?;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// From `git status --porcelain` and `git rev-list HEAD --not --remotes`: why a worktree must
/// stay, if it must.
pub fn removable(status: &str, unpushed: &str) -> Result<(), String> {
    let n = unpushed.lines().filter(|l| !l.is_empty()).count();
    if !status.trim().is_empty() {
        Err("it has uncommitted changes".into())
    } else if n > 0 {
        let s = if n == 1 { "" } else { "s" };
        Err(format!("it has {n} commit{s} not pushed"))
    } else {
        Ok(())
    }
}

fn git(dir: &Path, args: &[&OsStr]) -> io::Result<String> {
    let all = [OsStr::new("-C"), dir.as_os_str()]
        .into_iter()
        .chain(args.iter().copied());
    stdout("git", all)
}

/// Whether a git-ignored path is output a build, a test run or an install brings back.
pub fn regenerable(rel: &str) -> bool {
    rel.split('/').any(|c| {
        matches!(
            c,
            "node_modules"
                | "target"
                | ".venv"
                | "venv"
                | "__pycache__"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
                | ".next"
                | ".turbo"
                | ".svelte-kit"
                | "dist"
                | "build"
                | "coverage"
                | ".gradle"
                | ".DS_Store"
                | ".cache"
                | ".nuxt"
                | ".output"
                | ".parcel-cache"
                | "test-results"
                | "playwright-report"
        )
    }) || rel.contains(".moon/cache")
}

/// Whether a git-ignored file under `.claude/` is one a worker made on purpose: not other
/// worktrees, local settings or build output.
pub fn savable(rel: &str) -> bool {
    let Some(rest) = rel.strip_prefix(".claude/") else {
        return false;
    };
    !rest.starts_with("worktrees/") && rest != "settings.local.json" && !regenerable(rest)
}

/// The other workers whose cwd is in `dir` and that `live` says still run, such as a successor
/// that continues in the worktree.
pub fn occupants(
    all: &[Worker],
    me: &str,
    dir: &Path,
    live: impl Fn(&Worker) -> bool,
) -> Vec<String> {
    all.iter()
        .filter(|w| w.name != me && w.cwd.starts_with(dir) && live(w))
        .map(|w| w.name.clone())
        .collect()
}

pub fn human(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < 3 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", ["KB", "MB", "GB", "TB"][unit])
}

fn size(p: &Path) -> u64 {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| size(&e.path()))
            .sum(),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) if x.is_file() && y.is_file() && x.len() == y.len() => fs::read(a)
            .ok()
            .is_some_and(|x| fs::read(b).ok() == Some(x)),
        _ => false,
    }
}

/// The worktrees git lists strictly inside `dir`, with their lock reasons.
pub fn nested_in(list: &str, dir: &Path) -> Vec<(PathBuf, Option<String>)> {
    list.split("\n\n")
        .filter_map(|b| {
            let path = PathBuf::from(b.lines().next()?.strip_prefix("worktree ")?);
            let lock = b
                .lines()
                .find_map(|l| l.strip_prefix("locked").map(|r| r.trim().to_string()));
            (path.starts_with(dir) && path != dir).then_some((path, lock))
        })
        .collect()
}

/// From `git branch -r --points-at HEAD`: whether some remote branch is at HEAD.
pub fn pushed_at_head(remote_branches: &str) -> bool {
    remote_branches
        .lines()
        .any(|l| !l.trim().is_empty() && !l.contains(" -> "))
}

/// Why a worktree nested in the worker's must stay: it has changes, or no remote branch is at
/// its HEAD.
fn nested_stays(dir: &Path) -> io::Result<Option<String>> {
    let o = |s: &'static str| OsStr::new(s);
    let status = git(dir, &[o("status"), o("--porcelain")])?;
    let unpushed = git(dir, &[o("rev-list"), o("HEAD"), o("--not"), o("--remotes")])?;
    if let Err(why) = removable(&status, &unpushed) {
        return Ok(Some(why));
    }
    let at = git(dir, &[o("branch"), o("-r"), o("--points-at"), o("HEAD")])?;
    Ok((!pushed_at_head(&at)).then(|| "no remote branch at its commit".to_string()))
}

/// Unlocks a worktree whose lock names a process that has died, such as the "claude session
/// NAME (pid N …)" lock of `claude -w`; says why it stays if the process lives.
fn unlock_dead(main: &Path, dir: &Path, lock: Option<&str>) -> io::Result<Option<String>> {
    let Some(reason) = lock else {
        return Ok(None);
    };
    // The agent was only just closed, so give its process a moment to exit.
    let alive = lock_pid(reason).is_none_or(|p| {
        (0..10).all(|_| {
            let up = Command::new("kill")
                .args(["-0", &p.to_string()])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if up {
                std::thread::sleep(Duration::from_millis(300));
            }
            up
        })
    });
    if alive {
        return Ok(Some(format!("locked ({reason})")));
    }
    let o = |s: &'static str| OsStr::new(s);
    git(main, &[o("worktree"), o("unlock"), dir.as_os_str()])?;
    Ok(None)
}

/// The worktree's git-ignored files and directories, with their sizes, that would be lost with
/// it: data, local databases, a PR body or notes, which `git status` doesn't show. Leaves out
/// build output and copies of the main checkout's files.
fn ignored_files(dir: &Path, main: &Path) -> io::Result<Vec<String>> {
    let o = |s: &'static str| OsStr::new(s);
    let ls = |more: &[&OsStr]| {
        let base = [
            o("ls-files"),
            o("-z"),
            o("--others"),
            o("--ignored"),
            o("--exclude-standard"),
        ];
        git(dir, &[&base[..], more].concat())
    };
    let claude = ls(&[o("--"), o(".claude")])?;
    let rest = ls(&[o("--directory"), o("--"), o(":(exclude).claude")])?;
    let all: Vec<&str> = rest.split('\0').filter(|f| !f.is_empty()).collect();
    // git lists an untracked directory as well as the ignored ones in it.
    let rest = all.iter().copied().filter(|f| {
        !(f.ends_with('/') && all.iter().any(|g| g != f && g.starts_with(f)))
            && !regenerable(f)
            && !same_file(&dir.join(f), &main.join(f))
    });
    Ok(claude
        .split('\0')
        .filter(|f| savable(f))
        .chain(rest)
        .map(|f| format!("{f} ({})", human(size(&dir.join(f)))))
        .collect())
}

/// The files for a message, the first few of them.
fn some_files(files: &[String]) -> String {
    const SHOWN: usize = 8;
    let mut out = files[..files.len().min(SHOWN)].join(", ");
    if files.len() > SHOWN {
        out.push_str(&format!(", and {} more", files.len() - SHOWN));
    }
    out
}

/// Removes the worker's own worktree when it is clean and pushed, holds no git-ignored data and
/// no other live worker, as `live_in` names them, works in it: first the worktrees nested in it
/// that are pushed at their HEAD. With `preserve` it stays whatever its state. Unlocks a lock
/// whose process has died; says why it stays otherwise. Never forces.
fn remove_worktree(
    w: &Worker,
    preserve: bool,
    live_in: &dyn Fn(&Path) -> Vec<String>,
) -> io::Result<String> {
    let o = |s: &'static str| OsStr::new(s);
    let none = || Ok("no worktree of its own".to_string());
    if git(&w.cwd, &[o("rev-parse"), o("--is-inside-work-tree")]).is_err() {
        return none();
    }
    let list = git(&w.cwd, &[o("worktree"), o("list"), o("--porcelain")])?;
    let Some((dir, lock)) = worktree_named(&list, &w.name) else {
        return none();
    };
    // Not from the worktree itself, which `git worktree remove` is about to delete.
    let main = list
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("worktree "))
        .map_or_else(|| w.cwd.clone(), PathBuf::from);
    let shown = crate::setup::tilde(&dir);
    let keep = |why: String| Ok(format!("kept worktree {shown}: {why}"));
    if preserve {
        return keep("--preserve".into());
    }
    let live = live_in(&dir);
    if !live.is_empty() {
        return keep(format!("{} still works in it", live.join(", ")));
    }
    let nested = nested_in(&list, &dir);
    for (n, _) in &nested {
        if let Some(why) = nested_stays(n)? {
            return keep(format!("its worktree {} has {why}", crate::setup::tilde(n)));
        }
    }
    let status = git(&dir, &[o("status"), o("--porcelain")])?;
    let unpushed = git(
        &dir,
        &[o("rev-list"), o("HEAD"), o("--not"), o("--remotes")],
    )?;
    // A nested worktree shows up as untracked, and is about to go.
    let status = status
        .lines()
        .filter(|l| {
            let Some(path) = l.strip_prefix("?? ") else {
                return true;
            };
            let path = dir.join(path.trim_end_matches('/'));
            !nested.iter().any(|(n, _)| n.starts_with(&path))
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Err(why) = removable(&status, &unpushed) {
        return keep(why);
    }
    let ignored = match ignored_files(&dir, &main) {
        Ok(files) => files,
        Err(e) => return keep(format!("could not list its ignored files: {e}")),
    };
    if !ignored.is_empty() {
        return keep(format!(
            "it holds git-ignored files git status doesn't show: {}; rerun with --preserve to \
             keep it, or remove them",
            some_files(&ignored)
        ));
    }
    if let Some(why) = unlock_dead(&main, &dir, lock.as_deref())? {
        return keep(why);
    }
    for (n, lock) in &nested {
        if let Some(why) = unlock_dead(&main, n, lock.as_deref())? {
            return keep(format!("its worktree {} is {why}", crate::setup::tilde(n)));
        }
        git(&main, &[o("worktree"), o("remove"), n.as_os_str()])?;
    }
    match git(&main, &[o("worktree"), o("remove"), dir.as_os_str()]) {
        Ok(_) => Ok(format!("removed worktree {shown}")),
        Err(e) => keep(e.to_string()),
    }
}

/// Ends a finished worker's agent (its tab, or its background session) and removes its
/// worktree when that loses nothing (never with `preserve`). The registry entry and the report
/// stay, but `reeve waiting` no longer lists it. A worker that is still running or waiting for
/// the user is refused.
pub fn close(r: &Registry, name: &str, preserve: bool) -> io::Result<()> {
    let started = r.get(name)?.started;
    eprintln!("reeve: {}", close_quiet(r, name, preserve)?);
    r.set(name, started, |w| w.dismissed = true)
}

/// `close`, returning what became of the worktree instead of printing it.
pub fn close_quiet(r: &Registry, name: &str, preserve: bool) -> io::Result<String> {
    let w = r.get(name)?;
    let a = agent(&w);
    let t = now();
    let s = state_of(&w, t, || a);
    if matches!(
        s,
        State::Starting | State::Running | State::Blocked | State::Unknown
    ) {
        return Err(io::Error::other(format!(
            "worker {name} {}; close it once it is done, idle or gone",
            is_state(&w, s, t)
        )));
    }
    if a != Agent::Absent {
        let (cmd, args) = close_cmd(&w);
        stdout(cmd, &args)?;
        eprintln!("reeve: closed {name}'s agent");
    }
    // `close` prints the worktree line after the agent's, so callers get it back.
    remove_worktree(&w, preserve, &|dir| match r.all() {
        Ok(all) => occupants(&all, name, dir, |o| agent(o) != Agent::Absent),
        Err(e) => vec![format!("a worker reeve can't tell ({e})")],
    })
}

pub fn report(r: &Registry, name: &str) -> io::Result<String> {
    let w = r.get(name)?;
    match fs::read_to_string(&w.report) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::other(match state(&w) {
            State::Gone => format!("worker {name} has no report yet: it {}", gone_why(&w)),
            s => format!("worker {name} has no report yet ({s})"),
        })),
        r => r.map(|text| crate::agents::pi::with_guard_note(text, &w.report)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("reeve-wk-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn worker(r: &Registry, name: &str, handle: &str) -> Worker {
        Worker {
            name: name.into(),
            backend: Backend::Pane,
            agent: Kind::Claude,
            cwd: "/work/x".into(),
            started: 100,
            report: r.report_path(name),
            handle: handle.into(),
            starting: false,
            error: None,
            parent: None,
            pushed: false,
            terminal: None,
            predecessor: None,
            dismissed: false,
            session: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn a_codex_pane_runs_its_own_app_server_unless_told_where_to_connect() {
        assert_eq!(
            own_server(&s(&["-m", "o9"])),
            s(&["-m", "o9", "--no-daemon"])
        );
        assert_eq!(own_server(&s(&["--no-daemon"])), s(&["--no-daemon"]));
        assert_eq!(
            own_server(&s(&["--remote", "ws://h"])),
            s(&["--remote", "ws://h"])
        );
        assert_eq!(
            own_server(&s(&["--remote=ws://h"])),
            s(&["--remote=ws://h"])
        );
    }

    #[test]
    fn only_an_idle_codex_pane_needs_a_prompt_typed_in_for_a_message() {
        let r = Registry::at(temp("wake"));
        let mut w = worker(&r, "cx", "w1:p2");
        assert!(!needs_wake(&w, Agent::Idle));
        w.agent = Kind::Codex;
        assert!(needs_wake(&w, Agent::Idle));
        for busy in [
            Agent::Working,
            Agent::Blocked,
            Agent::Absent,
            Agent::Unknown,
        ] {
            assert!(!needs_wake(&w, busy), "{busy:?}");
        }
        w.backend = Backend::Bg;
        assert!(!needs_wake(&w, Agent::Idle));
    }

    #[test]
    fn each_message_wakes_an_idle_pane_once_and_a_repeat_costs_no_probe() {
        assert!(wake_due(None, "m1", || true));
        assert!(wake_due(Some("m1"), "m2", || true));
        assert!(!wake_due(Some("m2"), "m2", || panic!("probed")));
        assert!(!wake_due(None, "m1", || false));
    }

    #[test]
    fn an_agent_states_found_is_not_probed_again() {
        let r = Registry::at(temp("seen"));
        let w = worker(&r, "seen-by-states", "no-such-pane");
        seen(|m| m.insert(w.name.clone(), Agent::Idle));
        assert_eq!(seen_agent(&w), Agent::Idle);
    }

    #[test]
    fn registry_keeps_one_record_per_name_across_loads() {
        let dir = temp("reg");
        let r = Registry::at(dir.clone());
        assert_eq!(r.all().unwrap(), []);
        r.put(worker(&r, "a", "w1:p1")).unwrap();
        r.put(worker(&r, "b", "w1:p2")).unwrap();
        r.put(worker(&r, "a", "w1:p3")).unwrap();
        let again = Registry::at(dir.clone());
        let names: Vec<_> = again.all().unwrap().into_iter().map(|w| w.name).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(again.get("a").unwrap().handle, "w1:p3");
        assert!(
            again
                .get("c")
                .unwrap_err()
                .to_string()
                .contains("no worker c")
        );
        assert_eq!(r.report_path("a"), dir.join("reports/a.md"));
        assert!(again.remove("a").unwrap());
        assert!(!again.remove("a").unwrap());
        let names: Vec<_> = r.all().unwrap().into_iter().map(|w| w.name).collect();
        assert_eq!(names, ["b"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn registry_round_trips_as_json() {
        let dir = temp("json");
        let r = Registry::at(dir.clone());
        let mut w = worker(&r, "a", "abc");
        w.backend = Backend::Bg;
        r.put(w.clone()).unwrap();
        let raw = fs::read_to_string(dir.join("workers.json")).unwrap();
        assert!(raw.contains(r#""backend": "bg""#), "{raw}");
        assert!(
            !raw.contains("agent"),
            "a claude worker reads as before: {raw}"
        );
        assert_eq!(r.all().unwrap(), [w.clone()]);
        w.agent = Kind::Codex;
        r.put(w.clone()).unwrap();
        let raw = fs::read_to_string(dir.join("workers.json")).unwrap();
        assert!(raw.contains(r#""agent": "codex""#), "{raw}");
        assert_eq!(r.all().unwrap(), [w.clone()]);
        w.agent = Kind::OpenCode;
        r.put(w.clone()).unwrap();
        let raw = fs::read_to_string(dir.join("workers.json")).unwrap();
        assert!(raw.contains(r#""agent": "opencode""#), "{raw}");
        assert_eq!(r.all().unwrap(), [w]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_worker_of_an_agent_this_reeve_doesnt_know_is_skipped_and_kept() {
        let dir = temp("unknown-agent");
        let r = Registry::at(dir.clone());
        fs::create_dir_all(&dir).unwrap();
        let future = r#"{"name":"g","backend":"pane","agent":"gemini","cwd":"/w","started":1,"report":"/r.md","handle":"p"}"#;
        fs::write(dir.join("workers.json"), format!("[{future}]")).unwrap();
        assert_eq!(r.all().unwrap(), []);
        let w = worker(&r, "x", "w1:p1");
        r.put(w.clone()).unwrap();
        assert_eq!(r.all().unwrap(), [w]);
        let raw = fs::read_to_string(dir.join("workers.json")).unwrap();
        assert!(raw.contains(r#""agent": "gemini""#), "{raw}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_report_means_done_whatever_the_agent_does() {
        for a in [
            Agent::Working,
            Agent::Idle,
            Agent::Blocked,
            Agent::Absent,
            Agent::Unknown,
        ] {
            assert_eq!(State::of(a, true), State::Done, "{a:?}");
        }
        assert_eq!(State::of(Agent::Working, false), State::Running);
        assert_eq!(State::of(Agent::Idle, false), State::Idle);
        assert_eq!(State::of(Agent::Blocked, false), State::Blocked);
        assert_eq!(State::of(Agent::Absent, false), State::Gone);
        assert_eq!(State::of(Agent::Unknown, false), State::Unknown);
    }

    #[test]
    fn a_starting_worker_is_starting_until_up_and_gone_if_it_never_comes_up() {
        let r = Registry::at(temp("starting"));
        let mut w = worker(&r, "a", "");
        w.starting = true;
        let unasked = || -> Agent { panic!("a starting worker has no agent to ask") };
        assert_eq!(state_of(&w, 100, unasked), State::Starting);
        assert_eq!(state_of(&w, 100 + START_SECS - 1, unasked), State::Starting);
        assert_eq!(state_of(&w, 100 + START_SECS, unasked), State::Gone);
        assert_eq!(gone_why(&w), format!("did not start within {START_SECS}s"));
        assert_eq!(
            is_state(&w, State::Starting, 110),
            format!("is starting, for at most {}s more", START_SECS - 10)
        );
        assert_eq!(is_state(&w, State::Idle, 110), "is idle");

        w.starting = false;
        assert_eq!(state_of(&w, 100, || Agent::Working), State::Running);

        w.error = Some("herdr: boom".into());
        assert_eq!(state_of(&w, 100, unasked), State::Gone);
        assert_eq!(gone_why(&w), "failed to start: herdr: boom");
        // An agent reeve took for failed may still have done its work.
        fs::create_dir_all(w.report.parent().unwrap()).unwrap();
        fs::write(&w.report, "done").unwrap();
        assert_eq!(state_of(&w, 100, unasked), State::Done);
        fs::remove_file(&w.report).unwrap();
        w.error = None;
        assert_eq!(
            gone_why(&w),
            "is gone without writing its report: see `claude logs a`, or its transcript under \
             ~/.claude/projects/"
        );
    }

    #[test]
    fn a_registry_from_before_starting_reads_as_started() {
        let w: Worker = serde_json::from_str(
            r#"{"name":"a","backend":"pane","cwd":"/w","started":1,"report":"/r/a.md","handle":"p1"}"#,
        )
        .unwrap();
        assert!(!w.starting);
        assert_eq!(w.error, None);
        let raw = serde_json::to_string(&w).unwrap();
        assert!(!raw.contains("starting") && !raw.contains("error"), "{raw}");
    }

    #[test]
    fn set_changes_only_the_worker_it_was_started_for() {
        let dir = temp("set");
        let r = Registry::at(dir.clone());
        r.put(worker(&r, "a", "")).unwrap();
        r.set("a", 100, |w| w.handle = "p1".into()).unwrap();
        assert_eq!(r.get("a").unwrap().handle, "p1");
        r.set("a", 99, |w| w.handle = "old".into()).unwrap();
        assert_eq!(r.get("a").unwrap().handle, "p1");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn herdr_panes_are_the_default_inside_herdr() {
        assert_eq!(Backend::choose(false, false, true), Backend::Pane);
        assert_eq!(Backend::choose(false, false, false), Backend::Bg);
        assert_eq!(Backend::choose(false, true, true), Backend::Bg);
        assert_eq!(Backend::choose(true, false, false), Backend::Pane);
    }

    #[test]
    fn names_follow_herdrs_agent_name_rule() {
        for ok in ["a", "fix-x", "w_2", &"a".repeat(32)] {
            assert_eq!(check_name(ok), Ok(()), "{ok}");
        }
        for bad in ["", "Fix", "1a", "a/b", "../x", "a.md", &"a".repeat(33)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_last_argument_is_the_prompt() {
        let a = s(&["-w", "fix-x", "fix it"]);
        assert_eq!(split_prompt(&a), Ok((&a[..2], "fix it")));
        assert!(split_prompt(&[]).is_err());
        assert!(split_prompt(&s(&["fix it", "--model"])).is_err());
    }

    #[test]
    fn a_flag_and_its_value_in_one_argument_are_split_as_sh_would() {
        // zsh passes an unquoted `M="--model x"` as one word; the agent would exit at start.
        assert_eq!(
            split_flags(&s(&["--model openrouter/a:free", "-c", "x y"])),
            s(&["--model", "openrouter/a:free", "-c", "x y"])
        );
        assert_eq!(
            split_flags(&s(&["--model  a  --agent b"])),
            s(&["--model", "a", "--agent", "b"])
        );
        for kept in [
            &["--append-system-prompt=be brief please"][..],
            &["--append-system-prompt", "- be brief"],
            &["-- x"],
        ] {
            assert_eq!(split_flags(&s(kept)), s(kept), "{kept:?}");
        }
    }

    #[test]
    fn the_prompt_asks_for_the_report_file() {
        let p = with_report("fix it", Path::new("/st/reports/x.md"));
        assert!(p.starts_with("fix it "));
        assert!(!p.contains('\n'));
        assert!(p.contains("/st/reports/x.md"));
        assert!(p.contains("`done`, `partial` or `failed`"));
        assert!(p.contains("can't take it further"));
        assert!(!p.contains("reeve heavy"));
    }

    #[test]
    fn claudes_own_flags_come_last_so_none_swallows_the_prompt() {
        assert_eq!(
            claude_args(
                "x",
                Path::new("/st/reports/x.md"),
                &s(&["--add-dir", "../other"])
            ),
            s(&[
                "--add-dir",
                "../other",
                "--add-dir",
                "/st/reports",
                "--allowedTools",
                "Edit(//st/reports/x.md)",
                "-n",
                "x"
            ])
        );
    }

    #[test]
    fn a_worker_gets_a_labelled_tab_without_focus() {
        assert_eq!(
            tab_create_args("x", "/w", "w1"),
            s(&[
                "tab",
                "create",
                "--label",
                "x",
                "--cwd",
                "/w",
                "--no-focus",
                "--workspace",
                "w1",
                "--env",
                "REEVE_WORKER=x"
            ])
        );
    }

    #[test]
    fn a_workers_project_is_its_main_checkout_or_its_dir_outside_git() {
        let p = |top: Option<&str>, common: Option<&str>| {
            project_dir(
                Path::new("/w/app/sub"),
                top.map(Path::new),
                common.map(Path::new),
            )
        };
        assert_eq!(
            p(Some("/w/app"), Some("/w/app/.git")),
            PathBuf::from("/w/app")
        );
        // A worktree of app, under app/.claude/worktrees/, belongs to app.
        assert_eq!(
            p(Some("/w/app/.claude/worktrees/fix"), Some("/w/app/.git")),
            PathBuf::from("/w/app")
        );
        // A submodule's or a bare repo's git dir is no checkout: its toplevel is.
        assert_eq!(
            p(Some("/w/app/lib"), Some("/w/app/.git/modules/lib")),
            PathBuf::from("/w/app/lib")
        );
        assert_eq!(p(None, None), PathBuf::from("/w/app/sub"));
    }

    #[test]
    fn a_projects_workspace_is_labelled_by_its_dirs_name() {
        assert_eq!(workspace_label(Path::new("/w/acme-web")), "acme-web");
        assert_eq!(workspace_label(Path::new("/")), "/");
    }

    #[test]
    fn an_existing_workspace_is_found_by_its_label() {
        let list: Value = serde_json::from_str(
            r#"{"result":{"type":"workspace_list","workspaces":[
                {"label":"work","workspace_id":"wGR"},
                {"label":"reeve","workspace_id":"wGS"},
                {"label":"reeve","workspace_id":"wGT"}]}}"#,
        )
        .unwrap();
        assert_eq!(workspace_named(&list, "reeve"), Some("wGS".to_string()));
        assert_eq!(workspace_named(&list, "reev"), None);
        assert_eq!(workspace_named(&serde_json::json!({}), "reeve"), None);
    }

    #[test]
    fn a_new_workspace_is_labelled_and_opens_without_focus() {
        assert_eq!(
            workspace_create_args("reeve", "/w/reeve", "fix-a"),
            s(&[
                "workspace",
                "create",
                "--label",
                "reeve",
                "--cwd",
                "/w/reeve",
                "--no-focus",
                "--env",
                "REEVE_WORKER=fix-a"
            ])
        );
    }

    #[test]
    fn a_created_workspace_names_its_root_tab_and_pane() {
        let out: Value = serde_json::from_str(
            r#"{"result":{"root_pane":{"pane_id":"wGS:p1","tab_id":"wGS:t1"},
                "tab":{"tab_id":"wGS:t1"},"type":"workspace_created",
                "workspace":{"label":"reeve","workspace_id":"wGS"}}}"#,
        )
        .unwrap();
        assert_eq!(
            created_tab(&out),
            Some(("wGS:t1".into(), "wGS:p1".into(), None))
        );
    }

    #[test]
    fn a_created_tab_names_its_root_pane() {
        let out: Value = serde_json::from_str(
            r#"{"result":{"root_pane":{"pane_id":"w1:p2","terminal_id":"term_7"},"tab":{"tab_id":"w1:t3"}}}"#,
        )
        .unwrap();
        assert_eq!(
            created_tab(&out),
            Some(("w1:t3".into(), "w1:p2".into(), Some("term_7".into())))
        );
        assert_eq!(created_tab(&serde_json::json!({"result":{}})), None);
    }

    #[test]
    fn pane_worker_gets_its_prompt_as_a_launch_argument() {
        assert_eq!(
            pane_start_args("x", "p", Kind::Codex, &s(&["go"]))[4],
            "codex"
        );
        assert_eq!(
            pane_start_args("x", "w1:p2", Kind::Claude, &s(&["-n", "x", "fix it"])),
            s(&[
                "agent",
                "start",
                "x",
                "--kind",
                "claude",
                "--pane",
                "w1:p2",
                "--timeout",
                "10000",
                "--",
                "-n",
                "x",
                "fix it"
            ])
        );
    }

    #[test]
    fn a_busy_start_is_herdrs_timeout_or_a_pane_codex_claimed_and_nothing_else() {
        let timeout = r#"herdr: {"error":{"code":"timeout","message":"timed out waiting for agent startup"},"id":"cli:agent:start"}"#;
        let claimed = r#"herdr: {"error":{"code":"agent_name_not_found","message":"named agent x no longer owns the target terminal"},"id":"cli:agent:start"}"#;
        let bad = r#"herdr: {"error":{"code":"invalid_agent_argument","message":"timeout"},"id":"cli:agent:start"}"#;
        assert!(busy_at_start(timeout));
        assert!(busy_at_start(claimed));
        assert!(!busy_at_start(bad));
        assert!(!busy_at_start("herdr: not json"));
    }

    #[test]
    fn an_agent_that_waits_for_the_user_at_start_is_up() {
        let blocked = r#"herdr: {"error":{"code":"agent_not_ready","message":"agent x is blocked during startup and is not ready for prompts"},"id":"cli:agent:start"}"#;
        let timeout = r#"herdr: {"error":{"code":"timeout","message":"timed out waiting for agent startup"},"id":"cli:agent:start"}"#;
        assert!(blocked_at_start(blocked));
        assert!(!blocked_at_start(timeout));
    }

    #[test]
    fn a_folder_is_untrusted_while_claudes_refusal_ends_the_tab() {
        let refused = "$ claude -w w go\nError creating worktree: Workspace trust not yet \
                       accepted. Run `claude` once in this directory and accept the trust \
                       dialog,\nthen retry with --worktree.\n$ \n";
        assert!(untrusted(refused));
        assert!(!untrusted(&format!(
            "{refused}$ claude -w w go\n{}",
            "│ working\n".repeat(30)
        )));
        assert!(!untrusted("Error creating worktree: no commits yet\n$ \n"));
    }

    #[test]
    fn claudes_trust_dialog_names_the_folder_and_how_far_down_yes_is() {
        let dialog = |options: &str| {
            format!(
                "$ claude 'go'\n Accessing workspace:\n\n /Users/u\n\n Quick safety check: Is \
                 this a project you created or one you trust? (Like your own code)\n\n This is \
                 your home folder, so Yes lasts for this session only.\n\n{options}\n\n Enter to \
                 confirm · Esc to cancel\n"
            )
        };
        let home = || Some((PathBuf::from("/Users/u"), 1));
        let no_first = dialog(" ❯ No, exit\n   Yes, I trust this folder");
        assert_eq!(trust_dialog(&no_first), home());
        let three = dialog(
            " ❯ No, exit\n   Yes, I trust this folder\n   No, continue without these permissions",
        );
        assert_eq!(trust_dialog(&three), home());
        let yes_first = dialog(" ❯ Yes, I trust this folder\n   No, exit");
        assert_eq!(
            trust_dialog(&yes_first),
            Some((PathBuf::from("/Users/u"), 0))
        );
        let yes_above = dialog("   Yes, I trust this folder\n ❯ No, exit");
        assert_eq!(trust_dialog(&yes_above), None);
        let answered = format!("{no_first}\n╭───╮\n│ > go │\n");
        assert_eq!(trust_dialog(&answered), None);
        assert_eq!(trust_dialog("Do you want to proceed?\n❯ 1. Yes\n"), None);
    }

    #[test]
    fn reeve_answers_the_trust_dialog_only_for_a_worker_in_the_home_folder() {
        let home = Some(Path::new("/Users/u"));
        // A handoff successor of a main session in ~ starts in ~.
        assert!(answers_trust(home, Path::new("/Users/u"), home));
        let project = Some(Path::new("/Users/u/app"));
        assert!(!answers_trust(project, Path::new("/Users/u/app"), home));
        assert!(!answers_trust(None, Path::new("/Users/u"), home));
        assert!(!answers_trust(home, Path::new("/Users/u/app"), home));
        assert!(!answers_trust(home, Path::new("/Users/u"), None));
    }

    #[test]
    fn a_pane_is_not_ready_while_herdr_says_its_shell_is_busy() {
        let busy = r#"herdr: {"error":{"code":"agent_pane_busy","message":"pane w1-2 is not an available shell"},"id":"cli:agent:start"}"#;
        let timeout = r#"herdr: {"error":{"code":"timeout","message":"timed out waiting for agent startup"},"id":"cli:agent:start"}"#;
        let exiting = r#"herdr: {"error":{"code":"agent_name_taken","message":"agent name w is already used"},"id":"cli:agent:start"}"#;
        assert!(pane_not_ready(busy));
        assert!(pane_not_ready(exiting));
        assert!(!pane_not_ready(timeout));
        assert!(!pane_not_ready("herdr: agent_pane_busy"));
    }

    #[test]
    fn a_multi_line_prompt_reaches_a_pane_through_a_file() {
        let f = Path::new("/st/reports/x.prompt.md");
        assert_eq!(pane_prompt("fix it", f), None);
        let p = pane_prompt("fix it\nthen test", f).unwrap();
        assert!(p.contains("/st/reports/x.prompt.md"));
        assert!(!p.chars().any(char::is_control));
        assert!(pane_prompt("a\tb", f).is_some());
    }

    #[test]
    fn a_long_prompt_reaches_a_pane_through_a_file_so_the_typed_command_fits_the_tty() {
        let f = Path::new("/st/reports/x.prompt.md");
        let flags = claude_args("x", Path::new("/st/reports/x.md"), &s(&["--model", "opus"]));
        let long = "it's \"quoted\" (and) https://example.com/?a=1&b=2 ".repeat(40);
        let argv = pane_argv(Kind::Claude, &flags, &long, f).unwrap();
        assert!(typed_len(Kind::Claude, &argv) <= TYPED_MAX);
        assert!(argv.last().unwrap().contains("/st/reports/x.prompt.md"));
        let short = pane_argv(Kind::Claude, &flags, "fix it", f).unwrap();
        assert_eq!(short.last().unwrap(), "fix it");
    }

    #[test]
    fn typed_len_counts_the_quoting_herdr_types() {
        let n = |kind, a: &[&str]| typed_len(kind, &s(a));
        assert_eq!(n(Kind::Claude, &["-n", "x"]), "claude '-n' 'x'".len());
        assert_eq!(n(Kind::Claude, &["it's"]), r"claude 'it'\''s'".len());
        assert_eq!(n(Kind::Codex, &["go"]), "codex 'go'".len());
    }

    #[test]
    fn flags_too_long_to_type_fail_before_any_pane_opens() {
        let f = Path::new("/st/reports/x.prompt.md");
        let flags = s(&["--append-system-prompt", &"x".repeat(TYPED_MAX)]);
        let e = pane_argv(Kind::Codex, &flags, "fix it", f).unwrap_err();
        assert!(e.starts_with("codex's flags"), "{e}");
    }

    #[test]
    fn a_codex_worker_may_write_reeves_state_dir_and_inbox_in_a_writable_sandbox_unless_one_is_chosen()
     {
        let report = Path::new("/st/reports/x.md");
        let inbox = Some(Path::new("/h/.reeve"));
        let dirs = s(&["--add-dir", "/st", "--add-dir", "/h/.reeve"]);
        assert_eq!(
            agent_args(Kind::Codex, "x", report, inbox, &s(&["-m", "o9"])),
            [s(&["-m", "o9", "-s", "workspace-write"]), dirs.clone()].concat()
        );
        for chosen in [
            &["-s", "read-only"][..],
            &["--sandbox", "danger-full-access"],
            &["--sandbox=danger-full-access"],
            &["--dangerously-bypass-approvals-and-sandbox"],
        ] {
            let args = codex_args(report, inbox, &s(chosen));
            assert!(!args.contains(&"workspace-write".into()), "{args:?}");
            assert_eq!(args[args.len() - 4..], dirs);
        }
        assert_eq!(
            agent_args(Kind::Claude, "x", report, inbox, &[]),
            claude_args("x", report, &[])
        );
    }

    #[test]
    fn opencode_and_pi_run_a_free_openrouter_model_unless_given_one() {
        let report = Path::new("/st/reports/x.md");
        let m = FREE_MODEL;
        let args = |k, f: &[&str]| agent_args(k, "x", report, None, &s(f));
        assert_eq!(args(Kind::OpenCode, &[]), s(&["--model", m, "--prompt"]));
        assert_eq!(
            args(Kind::OpenCode, &["-m", "openrouter/a:free"]),
            s(&["-m", "openrouter/a:free", "--prompt"])
        );
        let guard = crate::agents::pi::guard_args(report, None);
        let pi = |f: &[&str]| [s(f), guard.clone(), s(&["--name", "x"])].concat();
        assert_eq!(args(Kind::Pi, &[]), pi(&["--model", m]));
        assert_eq!(args(Kind::Pi, &["--model=o/b"]), pi(&["--model=o/b"]));
        assert_eq!(model(Kind::Pi, &s(&["--model", "o/b"])), Some("o/b"));
        assert_eq!(model(Kind::OpenCode, &[]), Some(m));
        assert_eq!(model(Kind::Claude, &[]), None);
        let argv = pane_argv(Kind::OpenCode, &args(Kind::OpenCode, &[]), "go", report).unwrap();
        assert_eq!(argv[argv.len() - 2..], s(&["--prompt", "go"]));
    }

    #[test]
    fn opencode_and_pi_panes_follow_herdrs_status_under_their_own_names() {
        let pane = |agent: &str, status: &str| {
            format!(
                r#"{{"result":{{"pane":{{"agent":"{agent}","agent_status":"{status}","terminal_id":"t"}}}}}}"#
            )
        };
        let a = |out: String, k| pane_agent(Ok(&out), k, Some("t"));
        assert_eq!(
            a(pane("opencode", "working"), Kind::OpenCode),
            Agent::Working
        );
        assert_eq!(a(pane("opencode", "done"), Kind::OpenCode), Agent::Idle);
        assert_eq!(a(pane("pi", "blocked"), Kind::Pi), Agent::Blocked);
        assert_eq!(a(pane("pi", "idle"), Kind::OpenCode), Agent::Absent);
        assert_eq!(
            pane_start_args("x", "p", Kind::OpenCode, &s(&["go"]))[4],
            "opencode"
        );
        assert_eq!(pane_start_args("x", "p", Kind::Pi, &s(&["go"]))[4], "pi");
    }

    #[test]
    fn an_idle_opencode_or_pi_pane_needs_a_prompt_typed_in_for_a_message() {
        let r = Registry::at(temp("wake-oc"));
        let mut w = worker(&r, "x", "w1:p1");
        for k in [Kind::OpenCode, Kind::Pi] {
            w.agent = k;
            assert!(needs_wake(&w, Agent::Idle));
            assert!(!needs_wake(&w, Agent::Working));
        }
    }

    #[test]
    fn a_background_codex_runs_exec_with_json() {
        assert_eq!(
            exec_argv(&s(&["--add-dir", "/st"]), "go"),
            s(&[
                "codex",
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--add-dir",
                "/st",
                "go"
            ])
        );
    }

    #[test]
    fn a_background_codex_is_working_while_its_process_runs_codex() {
        assert_eq!(
            exec_agent(Ok("/opt/homebrew/bin/codex exec --json go\n")),
            Agent::Working
        );
        assert_eq!(exec_agent(Ok("")), Agent::Absent);
        assert_eq!(exec_agent(Ok("/usr/bin/vim notes\n")), Agent::Absent);
        assert_eq!(exec_agent(Err("ps: ")), Agent::Absent);
    }

    #[test]
    fn the_thread_comes_from_execs_first_event() {
        let log = "Reading prompt\n{\"type\":\"thread.started\",\"thread_id\":\"th-1\"}\n{\"type\":\"turn.started\"}";
        assert_eq!(exec_thread(log).as_deref(), Some("th-1"));
        assert_eq!(exec_thread("{\"type\":\"turn.started\"}"), None);
    }

    #[test]
    fn the_session_is_codex_only_when_codex_says_so_and_claude_doesnt() {
        assert_eq!(Kind::of_session(Some("th"), None), Kind::Codex);
        assert_eq!(Kind::of_session(Some("th"), Some("1")), Kind::Claude);
        assert_eq!(Kind::of_session(None, None), Kind::Claude);
        assert_eq!(Kind::of_session(Some(""), None), Kind::Claude);
    }

    #[test]
    fn a_codex_worker_says_where_to_answer_and_what_it_left() {
        let dir = temp("codex-hints");
        let r = Registry::at(dir.clone());
        let w = Worker {
            agent: Kind::Codex,
            backend: Backend::Bg,
            handle: "4242".into(),
            ..worker(&r, "cx", "")
        };
        assert_eq!(exec_log(&w), dir.join("logs/cx.jsonl"));
        assert!(
            gone_why(&w).contains("THREAD (the thread_id in "),
            "{}",
            gone_why(&w)
        );
        fs::create_dir_all(dir.join("logs")).unwrap();
        fs::write(
            exec_log(&w),
            "{\"type\":\"thread.started\",\"thread_id\":\"th-9\"}\n",
        )
        .unwrap();
        assert!(gone_why(&w).contains("`codex exec resume th-9 \"MESSAGE\"`"));
        assert!(started(&w).contains("codex exec resume th-9"));
        assert_eq!(stop_hint(&w), "`kill 4242`");
        let pane = Worker {
            backend: Backend::Pane,
            ..w.clone()
        };
        assert!(answer_where(&pane).contains("in its tab"));
        assert!(change(&pane, Some(State::Running), State::Gone).contains("codex resume --all"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bg_worker_is_known_by_the_id_claude_prints() {
        assert_eq!(
            bg_argv(&s(&["-n", "x"]), "go"),
            s(&["claude", "--bg", "-n", "x", "go"])
        );
        let out = "Starting background service…\nbackgrounded · 0b7cb42f · e2e-bg\n  claude agents             list sessions\n";
        assert_eq!(bg_id(out).as_deref(), Some("0b7cb42f"));
        assert_eq!(bg_id("something else"), None);
    }

    #[test]
    fn pane_agent_follows_herdrs_status() {
        let pane = |agent: &str| {
            format!(r#"{{"result":{{"pane":{{{agent}"pane_id":"w1:p2","terminal_id":"t1"}}}}}}"#)
        };
        let with = |status: &str| pane(&format!(r#""agent":"claude","agent_status":"{status}","#));
        let claude = |p: Result<&str, &str>| pane_agent(p, Kind::Claude, Some("t1"));
        assert_eq!(claude(Ok(&with("working"))), Agent::Working);
        assert_eq!(claude(Ok(&with("unknown"))), Agent::Working);
        for idle in ["idle", "done"] {
            assert_eq!(claude(Ok(&with(idle))), Agent::Idle, "{idle}");
        }
        assert_eq!(claude(Ok(&with("blocked"))), Agent::Blocked);
        assert_eq!(claude(Ok(&pane(""))), Agent::Absent);
        let closed =
            r#"herdr: {"error":{"code":"pane_not_found","message":"pane w1:p2 not found"}}"#;
        assert_eq!(claude(Err(closed)), Agent::Absent);
        assert_eq!(claude(Err("herdr: connection refused")), Agent::Unknown);
        assert_eq!(claude(Ok("garbage")), Agent::Unknown);
        let codex = pane(r#""agent":"codex","agent_status":"blocked","#);
        assert_eq!(
            pane_agent(Ok(&codex), Kind::Codex, Some("t1")),
            Agent::Blocked
        );
        assert_eq!(claude(Ok(&codex)), Agent::Absent);
        assert_eq!(
            pane_agent(Ok(&with("working")), Kind::Codex, Some("t1")),
            Agent::Absent
        );
    }

    #[test]
    fn bg_agent_follows_claude_agents() {
        let json = r#"[{"id":"a1","kind":"background","status":"busy","state":"working"},
            {"id":"a2","kind":"background","status":"idle","state":"done"},
            {"id":"a3","kind":"background","state":"blocked"},
            {"id":"a4","kind":"background","state":"stopped"},
            {"id":"a5","kind":"background","pid":7,"status":"waiting","state":"blocked","waitingFor":"permission prompt"},
            {"pid":1,"kind":"interactive","status":"busy"}]"#;
        assert_eq!(bg_agent(Ok(json), "a1"), Agent::Working);
        assert_eq!(bg_agent(Ok(json), "a2"), Agent::Idle);
        assert_eq!(bg_agent(Ok(json), "a3"), Agent::Blocked);
        assert_eq!(bg_agent(Ok(json), "a5"), Agent::Blocked);
        assert_eq!(bg_agent(Ok(json), "a4"), Agent::Absent);
        assert_eq!(bg_agent(Ok(json), "nope"), Agent::Absent);
        assert_eq!(bg_agent(Ok("not json"), "a1"), Agent::Unknown);
        assert_eq!(bg_agent(Err("claude: boom"), "a1"), Agent::Unknown);
    }

    #[test]
    fn claude_agents_knows_a_worker_by_the_name_reeve_gave_it() {
        let json = r#"[{"pid":1,"kind":"interactive","name":"fix","status":"busy"},
            {"pid":2,"kind":"interactive","name":"ask","status":"waiting","waitingFor":"permission prompt"},
            {"pid":3,"kind":"interactive","name":"rest","status":"idle"},
            {"id":"a4","kind":"background","name":"bg","status":"idle","state":"done"},
            {"id":"a5","kind":"background","name":"old","state":"stopped"},
            {"pid":6,"kind":"interactive","name":"again","status":"idle"},
            {"pid":7,"kind":"interactive","name":"again","status":"busy"}]"#;
        assert_eq!(named_agent(Ok(json), "fix"), Agent::Working);
        assert_eq!(named_agent(Ok(json), "ask"), Agent::Blocked);
        assert_eq!(named_agent(Ok(json), "rest"), Agent::Idle);
        assert_eq!(named_agent(Ok(json), "bg"), Agent::Idle);
        assert_eq!(named_agent(Ok(json), "old"), Agent::Absent);
        assert_eq!(named_agent(Ok(json), "nope"), Agent::Absent);
        assert_eq!(
            named_agent(Ok(json), "again"),
            Agent::Working,
            "the busiest"
        );
        assert_eq!(named_agent(Ok("not json"), "fix"), Agent::Unknown);
        assert_eq!(named_agent(Err("claude: boom"), "fix"), Agent::Unknown);
    }

    #[test]
    fn a_mismatch_is_any_difference_both_sides_could_tell() {
        assert_eq!(mismatch(Agent::Working, Agent::Working), None);
        assert_eq!(mismatch(Agent::Unknown, Agent::Idle), None);
        assert_eq!(mismatch(Agent::Idle, Agent::Unknown), None);
        assert_eq!(
            mismatch(Agent::Idle, Agent::Blocked).as_deref(),
            Some("registry=idle claude=blocked")
        );
        assert_eq!(
            mismatch(Agent::Working, Agent::Absent).as_deref(),
            Some("registry=working claude=absent")
        );
    }

    #[test]
    fn brief_names_each_worker_with_what_it_is_doing() {
        assert_eq!(brief(&[], 0), "");
        assert_eq!(
            brief(&[("fix-x", State::Running)], 0),
            "reeve: 1 worker: fix-x running. `reeve ls` shows details. Heavy commands go \
             through `reeve heavy`, in the background."
        );
        assert_eq!(
            brief(&[("a", State::Running), ("b", State::Done)], 0),
            "reeve: 2 workers: a running, b done (report ready). `reeve ls` shows details; \
             `reeve report NAME` prints a report; a done worker's tab closes by itself. Heavy commands go through `reeve heavy`, in the background."
        );
        let idle = brief(&[("c", State::Idle)], 0);
        assert!(
            idle.contains("; look at an idle one and nudge it."),
            "{idle}"
        );
    }

    #[test]
    fn brief_counts_finished_history_in_a_few_words_and_is_empty_with_nothing_else() {
        assert_eq!(brief(&[], 241), "");
        let b = brief(&[("a", State::Running)], 241);
        assert!(
            b.starts_with("reeve: 1 worker: a running (241 older finished: `reeve ls --all`)."),
            "{b}"
        );
    }

    #[test]
    fn the_brief_names_workers_waiting_on_someone_first_then_the_newest() {
        let mut rows = vec![
            ("old-done", State::Done, 1),
            ("old-run", State::Running, 2),
            ("new-done", State::Done, 9),
            ("stuck", State::Blocked, 3),
            ("gone", State::Gone, 5),
            ("idle", State::Idle, 4),
            ("new-run", State::Running, 8),
        ];
        brief_order(&mut rows);
        let names: Vec<_> = rows.iter().map(|(n, ..)| *n).collect();
        assert_eq!(
            names,
            [
                "stuck", "idle", "new-run", "old-run", "new-done", "gone", "old-done"
            ]
        );
    }

    const H: u64 = 3600;
    const AGENTS: [Agent; 5] = [
        Agent::Working,
        Agent::Idle,
        Agent::Blocked,
        Agent::Absent,
        Agent::Unknown,
    ];
    const STATES: [State; 7] = [
        State::Starting,
        State::Running,
        State::Idle,
        State::Blocked,
        State::Done,
        State::Gone,
        State::Unknown,
    ];

    #[test]
    fn a_worker_with_a_live_pane_or_session_is_never_hidden() {
        for a in AGENTS.into_iter().filter(|a| *a != Agent::Absent) {
            for s in STATES {
                for ago in [0, H, 13 * H, 30 * 24 * H, u64::MAX] {
                    assert!(!history(s, a, ago), "{s} {a:?} {ago}");
                }
            }
        }
    }

    #[test]
    fn a_finished_worker_whose_agent_is_gone_is_history_after_twelve_hours() {
        for s in [State::Done, State::Gone] {
            assert!(!history(s, Agent::Absent, 11 * H), "{s}");
            assert!(history(s, Agent::Absent, 13 * H), "{s}");
        }
        for s in STATES
            .into_iter()
            .filter(|s| !matches!(s, State::Done | State::Gone))
        {
            assert!(!history(s, Agent::Absent, 30 * 24 * H), "{s}");
        }
    }

    #[test]
    fn a_worker_finished_when_it_wrote_its_report_or_else_when_it_started() {
        let r = Registry::at(temp("finished"));
        let w = worker(&r, "a", "w1:p1");
        let now = w.started + 20 * H;
        assert_eq!(finished_ago(&w, now), 20 * H);
        fs::create_dir_all(w.report.parent().unwrap()).unwrap();
        fs::write(&w.report, "done").unwrap();
        assert!(finished_ago(&w, now) < 20 * H);
    }

    #[test]
    fn a_blocked_worker_says_where_to_answer_it() {
        let r = Registry::at(temp("blocked"));
        let pane = worker(&r, "fix-a", "w1:p2");
        assert!(answer_where(&pane).contains("in its tab"));
        // A coordinator reads and answers a pane by its id, which `reeve ls` doesn't show.
        assert!(
            answer_where(&pane).contains(
                "(read it with `herdr pane read w1:p2`, answer with \
                 `herdr pane send-keys w1:p2 enter` or a number key)"
            ),
            "{}",
            answer_where(&pane)
        );
        assert!(
            look_where(&pane).contains("`herdr pane read w1:p2`"),
            "{}",
            look_where(&pane)
        );
        let bg = Worker {
            backend: Backend::Bg,
            handle: "ab12".into(),
            ..pane
        };
        assert!(answer_where(&bg).contains("`claude attach ab12`"));
        let b = brief(&[("fix-a", State::Blocked)], 0);
        assert!(b.contains("fix-a blocked (waiting for the user)"), "{b}");
    }

    #[test]
    fn a_started_worker_comes_with_how_to_follow_it() {
        let r = Registry::at(temp("started"));
        let pane = worker(&r, "fix-a", "w1:p2");
        let out = started(&pane);
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(out.contains("worker fix-a is starting"), "{out}");
        assert!(out.contains("fix-a.md"), "{out}");
        assert!(out.contains("follow it with `reeve watch fix-a`"), "{out}");
        assert!(out.contains("Monitor tool"), "{out}");
        assert!(out.contains("re-armed when it expires"), "{out}");
        assert!(out.contains("its tab closes by itself"), "{out}");
        assert!(out.contains("own job"), "{out}");
        assert!(out.contains("in its tab"), "{out}");
        assert!(!out.contains("inbox"), "no parent, no push: {out}");
        let kid = Worker {
            parent: Some("boss".into()),
            ..pane.clone()
        };
        let out = started(&kid);
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(
            out.contains("its report comes to you as one line from `reeve inbox --follow`"),
            "{out}"
        );
        assert!(out.contains("`reeve watch fix-a`"), "{out}");
        let bg = Worker {
            backend: Backend::Bg,
            handle: "ab12".into(),
            ..pane
        };
        assert!(started(&bg).contains("`claude attach ab12`"));
        // Before claude has given it an id, there is none to attach to.
        let early = Worker {
            handle: String::new(),
            ..bg
        };
        let out = started(&early);
        assert!(!out.contains("claude attach"), "{out}");
        assert!(out.contains("from `claude agents`"), "{out}");
    }

    fn polled(ws: &[(&Worker, State)]) -> Vec<(Worker, State)> {
        ws.iter().map(|(w, s)| ((*w).clone(), *s)).collect()
    }

    #[test]
    fn watch_prints_a_line_per_change_but_no_old_news() {
        let r = Registry::at(temp("watch"));
        let a = worker(&r, "a", "w1:p1");
        let b = worker(&r, "b", "w1:p2");
        let c = worker(&r, "c", "w1:p3");
        let mut w = Watch::default();
        let first = w.step(&polled(&[
            (&a, State::Running),
            (&b, State::Done),
            (&c, State::Gone),
        ]));
        assert_eq!(first, Vec::<String>::new());
        let next = w.step(&polled(&[
            (&a, State::Blocked),
            (&b, State::Done),
            (&c, State::Gone),
        ]));
        assert_eq!(next.len(), 1, "{next:?}");
        assert!(next[0].starts_with("a blocked"), "{next:?}");
        assert!(next[0].contains("in its tab"), "{next:?}");
        assert_eq!(
            w.step(&polled(&[(&a, State::Blocked)])),
            Vec::<String>::new()
        );
        assert_eq!(
            w.step(&polled(&[(&a, State::Unknown)])),
            Vec::<String>::new()
        );
        assert_eq!(
            w.step(&polled(&[(&a, State::Running)])),
            ["a running again"]
        );
        let done = w.step(&polled(&[(&a, State::Done)]));
        assert_eq!(done.len(), 1);
        assert!(done[0].starts_with("a done: report at "), "{done:?}");
        assert!(done[0].contains("a.md; read it, then"), "{done:?}");
    }

    #[test]
    fn watch_reports_idle_only_once_it_lasts() {
        let r = Registry::at(temp("watch-idle"));
        let a = worker(&r, "a", "w1:p1");
        let b = worker(&r, "b", "w1:p2");
        let mut w = Watch::default();
        assert!(
            w.step(&polled(&[(&a, State::Running), (&b, State::Blocked)]))[0]
                .starts_with("b blocked")
        );
        for _ in 1..IDLE_POLLS {
            assert_eq!(w.step(&polled(&[(&a, State::Idle)])), Vec::<String>::new());
        }
        let idle = w.step(&polled(&[(&a, State::Idle)]));
        assert_eq!(idle.len(), 1);
        assert!(idle[0].starts_with("a idle without a report"), "{idle:?}");
        let gone = w.step(&polled(&[(&a, State::Gone)]));
        assert!(gone[0].starts_with("a gone without a report"), "{gone:?}");
    }

    const MIN: u64 = 60_000;

    fn quiet() -> Watch {
        Watch::default().quiet(STALL)
    }

    fn at(w: &mut Watch, t: u64, ws: &[(&Worker, State, bool)]) -> Vec<String> {
        let ws: Vec<_> = ws.iter().map(|(w, s, b)| ((*w).clone(), *s, *b)).collect();
        w.step_at(t, &ws, &HashMap::new(), &HashMap::new())
    }

    #[test]
    fn a_quiet_watch_says_nothing_about_starts_or_progress() {
        let r = Registry::at(temp("quiet"));
        let a = worker(&r, "a", "w1:p1");
        let mut w = quiet();
        for s in [State::Starting, State::Running, State::Unknown] {
            assert!(at(&mut w, 0, &[(&a, s, false)]).is_empty(), "{s}");
        }
        let blocked = at(&mut w, 0, &[(&a, State::Blocked, false)]);
        assert!(blocked[0].starts_with("a blocked"), "{blocked:?}");
        assert!(at(&mut w, 0, &[(&a, State::Running, false)]).is_empty());
        // Blocked again after running is news again.
        assert_eq!(at(&mut w, 0, &[(&a, State::Blocked, false)]).len(), 1);
        let done = at(&mut w, 0, &[(&a, State::Done, false)]);
        assert!(done[0].starts_with("a done: report at "), "{done:?}");
        let gone = at(&mut quiet(), 0, &[(&a, State::Gone, false)]);
        assert!(gone.is_empty(), "no old news: {gone:?}");
    }

    #[test]
    fn codex_questions_repeat_on_change_and_at_the_stall_interval() {
        let r = Registry::at(temp("questions"));
        let mut a = worker(&r, "a", "w1:p1");
        a.agent = Kind::Codex;
        let ws = [(a, State::Blocked, true)];
        for (mut watch, stall) in [
            (Watch::default(), STALL),
            (
                Watch::default().quiet(Duration::from_secs(3)),
                Duration::from_secs(3),
            ),
        ] {
            let mut poll = |now, count| {
                let q = codex_question(&format!("? {count} questions\n  ⇧← to answer")).unwrap();
                watch.step_at(now, &ws, &HashMap::new(), &HashMap::from([("a".into(), q)]))
            };
            let first = poll(0, 1);
            assert!(first[0].contains("herdr pane send-keys w1:p1 shift+left"));
            assert!(first[0].contains("option number"));
            assert_eq!(poll(1, 2).len(), 1);
            let ms = stall.as_millis() as u64;
            assert!(poll(ms, 2).is_empty());
            assert_eq!(poll(ms + 1, 2).len(), 1);
            assert!(poll(ms + 2, 2).is_empty());
            assert_eq!(poll(2 * ms + 1, 2).len(), 1);
        }
    }

    #[test]
    fn a_quiet_watch_reports_idle_once_it_has_stalled() {
        let r = Registry::at(temp("quiet-idle"));
        let a = worker(&r, "a", "w1:p1");
        let mut w = quiet();
        let stall = STALL.as_millis() as u64;
        for t in [0, MIN, 2 * MIN, stall - 1] {
            assert!(at(&mut w, t, &[(&a, State::Idle, false)]).is_empty(), "{t}");
        }
        let idle = at(&mut w, stall + MIN, &[(&a, State::Idle, false)]);
        assert_eq!(idle.len(), 1, "{idle:?}");
        assert!(
            idle[0].starts_with("a idle without a report for 11 min"),
            "{idle:?}"
        );
        assert!(idle[0].contains("reeve send a"), "{idle:?}");
        assert!(at(&mut w, 3 * stall, &[(&a, State::Idle, false)]).is_empty());
        // A turn between idles starts the clock again.
        assert!(at(&mut w, 3 * stall, &[(&a, State::Running, false)]).is_empty());
        let t0 = 4 * stall;
        assert!(at(&mut w, t0, &[(&a, State::Idle, false)]).is_empty());
        assert!(at(&mut w, t0 + stall - 1, &[(&a, State::Idle, false)]).is_empty());
        assert_eq!(at(&mut w, t0 + stall, &[(&a, State::Idle, false)]).len(), 1);
    }

    #[test]
    fn a_quiet_watch_never_reports_a_worker_waiting_on_its_own_job() {
        let r = Registry::at(temp("quiet-busy"));
        let a = worker(&r, "a", "w1:p1");
        let mut w = quiet();
        let stall = STALL.as_millis() as u64;
        for t in (0..=3 * stall).step_by(MIN as usize) {
            assert!(at(&mut w, t, &[(&a, State::Idle, true)]).is_empty(), "{t}");
        }
        // Its job ended and it still sits idle: the clock starts now.
        let t0 = 3 * stall + MIN;
        assert!(at(&mut w, t0, &[(&a, State::Idle, false)]).is_empty());
        assert_eq!(at(&mut w, t0 + stall, &[(&a, State::Idle, false)]).len(), 1);
    }

    #[test]
    fn a_quiet_named_watch_still_ends_once_each_is_done_or_gone() {
        let r = Registry::at(temp("quiet-end"));
        let a = worker(&r, "a", "w1:p1");
        let b = worker(&r, "b", "w1:p2");
        let names = s(&["a", "b"]);
        let mut w = Watch::named().quiet(STALL);
        let first = at(
            &mut w,
            0,
            &[(&a, State::Done, false), (&b, State::Running, false)],
        );
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(w.end(&names), None);
        at(
            &mut w,
            0,
            &[(&a, State::Done, false), (&b, State::Gone, false)],
        );
        assert_eq!(w.end(&names), Some(false));
    }

    #[test]
    fn watch_follows_a_start_through_to_running_or_its_failure() {
        let r = Registry::at(temp("watch-start"));
        let mut a = worker(&r, "a", "w1:p1");
        a.starting = true;
        let mut w = Watch::default();
        assert_eq!(
            w.step(&polled(&[(&a, State::Starting)])),
            Vec::<String>::new()
        );
        assert_eq!(w.end(&s(&["a"])), None);
        a.starting = false;
        assert_eq!(w.step(&polled(&[(&a, State::Running)])), ["a running"]);

        let mut b = worker(&r, "b", "w1:p2");
        b.starting = true;
        w.step(&polled(&[(&b, State::Starting)]));
        b.starting = false;
        b.error = Some("herdr: boom".into());
        assert_eq!(
            w.step(&polled(&[(&b, State::Gone)])),
            ["b gone: failed to start: herdr: boom"]
        );
        assert_eq!(w.end(&s(&["b"])), Some(false));
    }

    #[test]
    fn watch_ends_once_every_named_worker_is_done_or_gone() {
        let r = Registry::at(temp("watch-end"));
        let a = worker(&r, "a", "w1:p1");
        let b = worker(&r, "b", "w1:p2");
        let names = s(&["a", "b"]);
        let mut w = Watch::default();
        w.step(&polled(&[(&a, State::Done), (&b, State::Running)]));
        assert_eq!(w.end(&names), None);
        assert_eq!(w.end(&[]), None);
        w.step(&polled(&[(&a, State::Done), (&b, State::Done)]));
        assert_eq!(w.end(&names), Some(true));
        w.step(&polled(&[(&a, State::Done), (&b, State::Gone)]));
        assert_eq!(w.end(&names), Some(false));
    }

    #[test]
    fn each_watch_line_carries_the_next_step_on_one_line() {
        let r = Registry::at(temp("watch-next"));
        let pane = worker(&r, "a", "w1:p1");
        let bg = Worker {
            backend: Backend::Bg,
            handle: "ab12".into(),
            ..worker(&r, "b", "")
        };
        let done = change(&pane, Some(State::Running), State::Done);
        assert!(done.ends_with("; read it, then `reeve close a`"), "{done}");
        let idle = change(&pane, Some(State::Running), State::Idle);
        assert!(idle.contains("read its tab"), "{idle}");
        assert!(idle.contains("own job"), "{idle}");
        assert!(idle.contains("ask the user"), "{idle}");
        assert!(change(&bg, None, State::Idle).contains("`claude logs b`"));
        let blocked = change(&bg, None, State::Blocked);
        assert!(blocked.contains("`claude attach ab12`"), "{blocked}");
        assert!(blocked.contains("ask the user"), "{blocked}");
        for l in [done, idle, blocked] {
            assert!(!l.contains('\n'), "{l}");
        }
    }

    #[test]
    fn a_named_watch_reports_a_worker_already_done_when_it_starts() {
        let r = Registry::at(temp("watch-named"));
        let a = worker(&r, "a", "w1:p1");
        let first = Watch::named().step(&polled(&[(&a, State::Done)]));
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(first[0].starts_with("a done: report at "), "{first:?}");
        assert!(
            Watch::default()
                .step(&polled(&[(&a, State::Done)]))
                .is_empty()
        );
    }

    #[test]
    fn a_worker_is_closed_in_its_tab_or_as_a_background_session() {
        let r = Registry::at(temp("close"));
        let pane = worker(&r, "a", "w1:p1");
        assert_eq!(close_cmd(&pane), ("herdr", s(&["pane", "close", "w1:p1"])));
        let bg = Worker {
            backend: Backend::Bg,
            handle: "ab12".into(),
            ..pane
        };
        assert_eq!(close_cmd(&bg), ("claude", s(&["stop", "ab12"])));
        let exec = Worker {
            agent: Kind::Codex,
            handle: "4242".into(),
            ..bg
        };
        assert_eq!(close_cmd(&exec), ("kill", s(&["4242"])));
        let tab = Worker {
            backend: Backend::Pane,
            handle: "w1:p2".into(),
            ..exec
        };
        assert_eq!(close_cmd(&tab), ("herdr", s(&["pane", "close", "w1:p2"])));
    }

    #[test]
    fn next_steps_point_a_codex_worker_to_its_tab_or_its_log() {
        let r = Registry::at(temp("codex-next"));
        let tab = Worker {
            agent: Kind::Codex,
            ..worker(&r, "c", "w1:p1")
        };
        let exec = Worker {
            backend: Backend::Bg,
            handle: "4242".into(),
            ..tab.clone()
        };
        assert!(change(&tab, None, State::Idle).contains("read its tab"));
        let idle = change(&exec, None, State::Idle);
        assert!(idle.contains("c.jsonl"), "{idle}");
        assert!(!idle.contains("claude logs"), "{idle}");
        let started = started(&exec);
        assert!(
            started.contains("idle for a while, read ") && started.contains("c.jsonl"),
            "{started}"
        );
        assert!(!started.contains("claude attach"), "{started}");
        assert!(started.contains("codex exec resume"), "{started}");
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// A repo with a pushed main, and a worker whose worktree `reeve run --worktree` made.
    fn repo_with_worktree(tag: &str, name: &str) -> (PathBuf, Worker) {
        let root = temp(tag);
        let (origin, repo) = (root.join("origin.git"), root.join("repo"));
        fs::create_dir_all(&repo).unwrap();
        git_ok(&root, &["init", "--bare", "-q", "-b", "main", "origin.git"]);
        git_ok(&repo, &["init", "-q", "-b", "main"]);
        git_ok(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        );
        git_ok(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_ok(&repo, &["push", "-q", "origin", "main"]);
        let dir = crate::run::worktree(&repo, name).unwrap();
        let r = Registry::at(root.join("state/workers"));
        let w = Worker {
            agent: Kind::Codex,
            cwd: dir,
            ..worker(&r, name, "w1:p1")
        };
        (repo, w)
    }

    #[test]
    fn a_worktree_made_by_run_goes_when_clean_and_pushed() {
        let (repo, w) = repo_with_worktree("wt-clean", "w");
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("removed worktree "), "{msg}");
        assert!(!repo.join(".claude/worktrees/w").exists());
    }

    #[test]
    fn a_worktree_made_by_run_stays_with_unpushed_work() {
        let (repo, w) = repo_with_worktree("wt-dirty", "w");
        git_ok(
            &w.cwd,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "y",
            ],
        );
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.contains("1 commit not pushed"), "{msg}");
        assert!(repo.join(".claude/worktrees/w").exists());
    }

    fn commit(dir: &Path) {
        git_ok(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "y",
            ],
        );
    }

    /// A worktree of the worker's worktree, the way Claude makes one for screenshots.
    fn nested_worktree(w: &Worker, branch: &str) -> PathBuf {
        let nested = w.cwd.join(".claude/worktrees").join(branch);
        let path = nested.to_str().unwrap();
        git_ok(&w.cwd, &["worktree", "add", "-q", "-b", branch, path]);
        nested
    }

    #[test]
    fn a_worktree_with_ignored_files_under_claude_stays_and_lists_them() {
        let (repo, w) = repo_with_worktree("wt-ignored", "w");
        let ignore = ".claude/pr-body.md\n.claude/notes\nsettings.local.json\nnode_modules\n";
        fs::write(repo.join(".git/info/exclude"), ignore).unwrap();
        let notes = w.cwd.join(".claude/notes");
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join("guide.md"), "the guide").unwrap();
        fs::write(w.cwd.join(".claude/pr-body.md"), "body").unwrap();
        fs::write(w.cwd.join(".claude/settings.local.json"), "{}").unwrap();
        fs::create_dir_all(w.cwd.join(".claude/node_modules/x")).unwrap();
        fs::write(w.cwd.join(".claude/node_modules/x/a.js"), "").unwrap();
        // Ignored, but not under .claude/.
        fs::write(w.cwd.join("node_modules"), "").unwrap();
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("kept worktree "), "{msg}");
        assert!(msg.contains(".claude/pr-body.md"), "{msg}");
        assert!(msg.contains(".claude/notes/guide.md"), "{msg}");
        assert!(msg.contains("--preserve"), "{msg}");
        assert!(!msg.contains("settings.local.json"), "{msg}");
        assert!(!msg.contains("node_modules"), "{msg}");
        assert_eq!(
            fs::read_to_string(w.cwd.join(".claude/pr-body.md")).unwrap(),
            "body"
        );
        // Once the files are gone, the worktree goes too.
        fs::remove_file(w.cwd.join(".claude/pr-body.md")).unwrap();
        fs::remove_dir_all(&notes).unwrap();
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("removed worktree "), "{msg}");
        assert!(!w.cwd.exists());
    }

    fn none_live(_: &Path) -> Vec<String> {
        vec![]
    }

    #[test]
    fn a_worktree_with_ignored_data_outside_claude_stays_and_names_it_with_its_size() {
        let (repo, w) = repo_with_worktree("wt-data", "w");
        fs::write(
            repo.join(".git/info/exclude"),
            "data/\nnode_modules/\n.env\n",
        )
        .unwrap();
        fs::create_dir_all(w.cwd.join("data/runs")).unwrap();
        fs::write(w.cwd.join("data/runs/model.bin"), vec![0u8; 3 << 20]).unwrap();
        fs::create_dir_all(w.cwd.join("web/node_modules/x")).unwrap();
        fs::write(w.cwd.join("web/node_modules/x/a.js"), "").unwrap();
        // A copy of the main checkout's file loses nothing.
        fs::write(repo.join(".env"), "K=1").unwrap();
        fs::write(w.cwd.join(".env"), "K=1").unwrap();
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("kept worktree "), "{msg}");
        assert!(msg.contains("data/ (3.0 MB)"), "{msg}");
        assert!(
            !msg.contains("node_modules") && !msg.contains(".env"),
            "{msg}"
        );
        assert!(w.cwd.join("data/runs/model.bin").exists());
        fs::write(w.cwd.join(".env"), "K=2").unwrap();
        fs::remove_dir_all(w.cwd.join("data")).unwrap();
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.contains(".env (3 B)"), "{msg}");
        fs::remove_file(w.cwd.join(".env")).unwrap();
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("removed worktree "), "{msg}");
    }

    #[test]
    fn a_worktree_a_live_worker_works_in_stays_and_names_it() {
        let (repo, w) = repo_with_worktree("wt-live", "w");
        let msg = remove_worktree(&w, false, &|_| vec!["w-2".into()]).unwrap();
        assert!(msg.starts_with("kept worktree "), "{msg}");
        assert!(msg.contains("w-2"), "{msg}");
        assert!(repo.join(".claude/worktrees/w").exists());
    }

    #[test]
    fn the_live_workers_in_a_worktree_are_the_others_whose_cwd_is_in_it() {
        let r = Registry::at(PathBuf::from("/st"));
        let at = |name: &str, cwd: &str| Worker {
            cwd: cwd.into(),
            ..worker(&r, name, "h")
        };
        let all = [
            at("w", "/r/.claude/worktrees/w"),
            at("next", "/r/.claude/worktrees/w"),
            at("deep", "/r/.claude/worktrees/w/sub"),
            at("dead", "/r/.claude/worktrees/w"),
            at("main", "/r"),
            at("sibling", "/r/.claude/worktrees/w2"),
        ];
        let dir = Path::new("/r/.claude/worktrees/w");
        let live = occupants(&all, "w", dir, |w| w.name != "dead");
        assert_eq!(live, ["next", "deep"]);
    }

    #[test]
    fn sizes_read_in_binary_units() {
        assert_eq!(human(3), "3 B");
        assert_eq!(human(2048), "2.0 KB");
        assert_eq!(human(14 << 30), "14.0 GB");
    }

    #[test]
    fn preserve_keeps_a_clean_pushed_worktree() {
        let (repo, w) = repo_with_worktree("wt-preserve", "w");
        let msg = remove_worktree(&w, true, &none_live).unwrap();
        assert!(msg.starts_with("kept worktree "), "{msg}");
        assert!(msg.contains("--preserve"), "{msg}");
        assert!(repo.join(".claude/worktrees/w").exists());
    }

    #[test]
    fn preserve_on_a_worker_without_a_worktree_says_so() {
        let dir = temp("wt-preserve-plain");
        fs::create_dir_all(&dir).unwrap();
        let r = Registry::at(dir.join("state"));
        let w = Worker {
            cwd: dir.clone(),
            ..worker(&r, "w", "w1:p1")
        };
        assert_eq!(
            remove_worktree(&w, true, &none_live).unwrap(),
            "no worktree of its own"
        );
    }

    #[test]
    fn a_worker_outside_any_git_repo_has_no_worktree_of_its_own() {
        let dir = temp("wt-plain");
        fs::create_dir_all(&dir).unwrap();
        let r = Registry::at(dir.join("state"));
        let w = Worker {
            cwd: dir.clone(),
            ..worker(&r, "w", "w1:p1")
        };
        assert_eq!(
            remove_worktree(&w, false, &none_live).unwrap(),
            "no worktree of its own"
        );
    }

    #[test]
    fn a_nested_worktree_pushed_at_its_head_goes_before_the_outer_one() {
        let (repo, w) = repo_with_worktree("wt-nested", "w");
        let nested = nested_worktree(&w, "pr-assets-x");
        commit(&nested);
        git_ok(&nested, &["push", "-q", "origin", "pr-assets-x"]);
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("removed worktree "), "{msg}");
        assert!(!nested.exists());
        assert!(!repo.join(".claude/worktrees/w").exists());
    }

    #[test]
    fn a_nested_worktree_with_unpushed_work_keeps_both_and_is_named() {
        let (repo, w) = repo_with_worktree("wt-nested-keep", "w");
        let nested = nested_worktree(&w, "pr-assets-x");
        commit(&nested);
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("kept worktree "), "{msg}");
        assert!(
            msg.contains("pr-assets-x") && msg.contains("not pushed"),
            "{msg}"
        );
        assert!(nested.exists());
        assert!(repo.join(".claude/worktrees/w").exists());
    }

    #[test]
    fn a_nested_worktree_with_changes_keeps_both_and_is_named() {
        let (_, w) = repo_with_worktree("wt-nested-dirty", "w");
        let nested = nested_worktree(&w, "pr-assets-x");
        fs::write(nested.join("shot.png"), "").unwrap();
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(
            msg.contains("pr-assets-x") && msg.contains("uncommitted"),
            "{msg}"
        );
        assert!(nested.exists() && w.cwd.exists());
    }

    /// A pid that was alive a moment ago and is gone now.
    fn dead_pid() -> u32 {
        let mut c = Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    }

    #[test]
    fn a_lock_left_by_claudes_w_for_a_dead_pid_is_undone() {
        let (repo, w) = repo_with_worktree("wt-lock", "w");
        let reason = format!(
            "claude session w (pid {} start Thu Oct 29 07:00:56 2026)",
            dead_pid()
        );
        git_ok(&w.cwd, &["worktree", "lock", "--reason", &reason, "."]);
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("removed worktree "), "{msg}");
        assert!(!repo.join(".claude/worktrees/w").exists());
    }

    #[test]
    fn a_locked_worktree_holding_only_caches_goes() {
        let (repo, w) = repo_with_worktree("wt-caches", "w");
        let ignore = ".moon/cache/\n.cache/\n.nuxt/\ntest-results/\n";
        fs::write(repo.join(".git/info/exclude"), ignore).unwrap();
        for d in [".moon/cache", "layers/api/.cache", ".nuxt", "test-results"] {
            fs::create_dir_all(w.cwd.join(d)).unwrap();
            fs::write(w.cwd.join(d).join("x"), "x").unwrap();
        }
        let reason = format!("claude session w (pid {})", dead_pid());
        git_ok(&w.cwd, &["worktree", "lock", "--reason", &reason, "."]);
        let msg = remove_worktree(&w, false, &none_live).unwrap();
        assert!(msg.starts_with("removed worktree "), "{msg}");
        assert!(!repo.join(".claude/worktrees/w").exists());
        assert!(!regenerable(".moon/data/x") && !regenerable("cache/x"));
    }

    #[test]
    fn only_a_workers_own_ignored_files_under_claude_are_saved() {
        assert!(savable(".claude/pr-body.md"));
        assert!(savable(".claude/notes/guide.html"));
        assert!(!savable("pr-body.md"));
        assert!(!savable(".claude/settings.local.json"));
        assert!(!savable(".claude/worktrees/x/a.md"));
        assert!(!savable(".claude/tools/node_modules/a/b.js"));
        assert!(!savable(".claude/target/debug/x"));
        assert!(!savable(""));
    }

    #[test]
    fn nested_worktrees_are_those_git_lists_inside_the_workers() {
        let list = "worktree /repo\nHEAD a\n\n\
                    worktree /repo/.claude/worktrees/w\nHEAD b\n\n\
                    worktree /repo/.claude/worktrees/w/.claude/worktrees/s\nHEAD c\n\
                    locked claude session s (pid 7)\n\n\
                    worktree /repo/.claude/worktrees/w2\nHEAD d\n";
        let at = nested_in(list, Path::new("/repo/.claude/worktrees/w"));
        let dir = "/repo/.claude/worktrees/w/.claude/worktrees/s";
        assert_eq!(at, [(dir.into(), Some("claude session s (pid 7)".into()))]);
    }

    #[test]
    fn a_remote_branch_at_head_ignores_the_remote_s_own_pointer() {
        assert!(pushed_at_head("  origin/pr-assets-x\n"));
        assert!(!pushed_at_head(""));
        assert!(!pushed_at_head("  origin/HEAD -> origin/main\n"));
    }

    #[test]
    fn a_worktree_goes_only_when_clean_and_pushed() {
        assert_eq!(removable("", ""), Ok(()));
        let dirty = removable(" M src/a.rs\n?? b\n", "").unwrap_err();
        assert!(dirty.contains("uncommitted changes"), "{dirty}");
        let unpushed = removable("", "abc123\ndef456\n").unwrap_err();
        assert!(unpushed.contains("2 commits not pushed"), "{unpushed}");
    }

    #[test]
    fn a_workers_worktree_is_found_in_git_s_list_with_its_lock() {
        let list = "worktree /repo\nHEAD aaa\nbranch refs/heads/main\n\n\
                    worktree /repo/.claude/worktrees/a\nHEAD bbb\nbranch refs/heads/worktree-a\n\
                    locked claude agent agent-1 (pid 4242)\n\n\
                    worktree /repo/.claude/worktrees/b\nHEAD ccc\nlocked\n\n\
                    worktree /repo/.claude/worktrees/c\nHEAD ddd\n";
        let at = |n: &str| worktree_named(list, n);
        assert_eq!(at("zz"), None);
        assert_eq!(at("c"), Some(("/repo/.claude/worktrees/c".into(), None)));
        assert_eq!(at("b").unwrap().1, Some(String::new()));
        let (dir, reason) = at("a").unwrap();
        assert_eq!(dir, PathBuf::from("/repo/.claude/worktrees/a"));
        assert_eq!(lock_pid(&reason.unwrap()), Some(4242));
        assert_eq!(
            lock_pid("claude session x (pid 69786 start Thu Oct 29 07:00:56 2026)"),
            Some(69786)
        );
        assert_eq!(lock_pid(""), None);
    }

    #[test]
    fn brief_is_capped_however_many_workers_there_are() {
        let names: Vec<String> = (0..500).map(|i| format!("{i:0>32}")).collect();
        let rows: Vec<_> = names.iter().map(|n| (n.as_str(), State::Running)).collect();
        let b = brief(&rows, 0);
        assert!(b.len() <= BRIEF_MAX + 3, "{}", b.len());
        assert!(b.contains("492 more"), "{b}");
        assert!(b.ends_with(HEAVY_REMINDER), "{b}");
    }

    #[test]
    fn a_session_is_the_worker_in_its_pane_or_its_listed_session_or_its_thread() {
        let mk = |name: &str, backend, agent, handle: &str| Worker {
            name: name.into(),
            backend,
            agent,
            cwd: "/w".into(),
            started: 1,
            report: format!("/st/reports/{name}.md").into(),
            handle: handle.into(),
            starting: false,
            error: None,
            parent: None,
            pushed: false,
            terminal: Some("t1".into()),
            predecessor: None,
            dismissed: false,
            session: None,
            extra: Default::default(),
        };
        let all = [
            mk("pane", Backend::Pane, Kind::Claude, "w1:p2"),
            mk("bg", Backend::Bg, Kind::Claude, "ab12"),
            mk("fresh", Backend::Bg, Kind::Claude, ""),
            mk("cx", Backend::Bg, Kind::Codex, "77"),
        ];
        let agents = r#"[{"id":"ab12","sessionId":"s-1","name":"bg"},
            {"id":"cd34","sessionId":"s-2","name":"fresh"},
            {"sessionId":"s-3","name":"mine"}]"#;
        let who = |c: Caller| {
            caller_of(
                &all,
                &c,
                || Some(agents.into()),
                |w| (w.name == "cx").then(|| "th-9".to_string()),
            )
            .map(|w| w.name.clone())
        };
        let pane = |p: &str| Caller {
            pane: Some(p.into()),
            terminal: Some("t1".into()),
            ..Caller::default()
        };
        let session = |s: &str| Caller {
            claude_session: Some(s.into()),
            ..Caller::default()
        };
        assert_eq!(who(pane("w1:p2")).as_deref(), Some("pane"));
        assert_eq!(who(pane("w1:p9")), None);
        assert_eq!(who(session("s-1")).as_deref(), Some("bg"));
        // Still starting, it has no handle yet, but its session carries its name.
        assert_eq!(who(session("s-2")).as_deref(), Some("fresh"));
        assert_eq!(who(session("s-3")), None);
        let thread = Caller {
            codex_thread: Some("th-9".into()),
            ..Caller::default()
        };
        assert_eq!(who(thread).as_deref(), Some("cx"));
        // No background Claude worker: `claude agents` is never asked.
        let only_pane = [all[0].clone()];
        let asked = caller_of(&only_pane, &session("s-1"), || panic!("asked"), |_| None);
        assert!(asked.is_none());
    }

    #[test]
    fn a_reused_pane_id_belongs_only_to_the_worker_whose_terminal_is_in_it() {
        let mk = |name: &str, terminal: Option<&str>| Worker {
            name: name.into(),
            backend: Backend::Pane,
            agent: Kind::Claude,
            cwd: "/w".into(),
            started: 100,
            report: format!("/st/reports/{name}.md").into(),
            handle: "wH4:p3".into(),
            starting: false,
            error: None,
            parent: None,
            pushed: false,
            terminal: terminal.map(String::from),
            predecessor: None,
            dismissed: false,
            session: None,
            extra: Default::default(),
        };
        // Herdr hands the id of a closed pane to a later one; the old entries stay registered.
        let all = [
            mk("stale", Some("term_1")),
            mk("now", Some("term_2")),
            mk("legacy", None),
        ];
        let who = |terminal: Option<&str>| {
            let c = Caller {
                pane: Some("wH4:p3".into()),
                terminal: terminal.map(String::from),
                ..Caller::default()
            };
            caller_of(&all, &c, || None, |_| None).map(|w| w.name.clone())
        };
        assert_eq!(who(Some("term_2")).as_deref(), Some("now"));
        // A session the user started in the reused pane is no worker.
        assert_eq!(who(Some("term_9")), None);
        assert_eq!(who(None), None);
    }

    #[test]
    fn a_pane_herdr_restored_still_knows_its_worker_by_session_or_is_guessed_by_cwd() {
        let r = Registry::at(temp("restored"));
        let pane = |name: &str, session: Option<&str>| Worker {
            backend: Backend::Pane,
            handle: "wH4:p3".into(),
            terminal: Some("term_1".into()),
            cwd: format!("/work/{name}").into(),
            session: session.map(String::from),
            ..worker(&r, name, "")
        };
        let all = [pane("main", Some("s-main")), pane("legacy", None)];
        // Restored: a new terminal, no REEVE_WORKER.
        let caller = |session: &str, pane: &str, cwd: &str| Caller {
            pane: Some(pane.into()),
            terminal: Some("term_7".into()),
            claude_session: Some(session.into()),
            cwd: Some(cwd.into()),
            ..Caller::default()
        };
        let known = |c: Caller| caller_of(&all, &c, || None, |_| None).map(|w| w.name.clone());
        let main = known(caller("s-main", "wX:p9", "/elsewhere"));
        assert_eq!(main.as_deref(), Some("main"));
        assert_eq!(known(caller("s-other", "wH4:p3", "/work/legacy")), None);
        let named = Caller {
            worker: Some("legacy".into()),
            ..caller("s-main", "wH4:p3", "/work/main")
        };
        assert_eq!(known(named).as_deref(), Some("legacy"));

        let guess = |pane: &str, cwd: &str| {
            restored_worker(&all, &caller("s-other", pane, cwd)).map(|w| w.name.clone())
        };
        assert_eq!(
            guess("wH4:p3", "/work/legacy/sub").as_deref(),
            Some("legacy")
        );
        assert_eq!(guess("wX:p9", "/work/legacy"), None);
        assert_eq!(guess("wH4:p3", "/work/legacyx"), None);
        assert_eq!(guess("wH4:p3", "/work/main"), None);
        // A worker that has reported is done; its pane id may be another session's now.
        fs::create_dir_all(r.report_path("legacy").parent().unwrap()).unwrap();
        fs::write(r.report_path("legacy"), "done").unwrap();
        assert_eq!(guess("wH4:p3", "/work/legacy"), None);
    }

    #[test]
    fn a_background_claude_is_told_by_its_session_not_the_name_its_daemon_passes_on() {
        let bg = |name: &str, handle: &str| Worker {
            backend: Backend::Bg,
            handle: handle.into(),
            ..worker(&Registry::at(temp("hosted")), name, "")
        };
        let all = [
            bg("first", "6ac86d70"),
            bg("second", "9884f784"),
            bg("new", ""),
        ];
        let who = |session: &str| {
            let c = Caller {
                worker: Some("first".into()),
                claude_session: Some(session.into()),
                ..Caller::default()
            };
            let agents = r#"[{"id": "77", "sessionId": "77-c", "name": "new"}]"#;
            caller_of(&all, &c, || Some(agents.into()), |_| None).map(|w| w.name.clone())
        };
        assert_eq!(who("6ac86d70-a").as_deref(), Some("first"));
        assert_eq!(who("9884f784-b").as_deref(), Some("second"));
        assert_eq!(
            who("77-c").as_deref(),
            Some("new"),
            "its handle not yet known"
        );
    }

    #[test]
    fn a_session_reeve_started_knows_itself_by_the_name_reeve_gave_it() {
        let pane = |name: &str, terminal: Option<&str>| Worker {
            backend: Backend::Pane,
            handle: "wH4:p3".into(),
            terminal: terminal.map(String::from),
            ..worker(&Registry::at(temp("me")), name, "")
        };
        let bg = Worker {
            backend: Backend::Bg,
            agent: Kind::Codex,
            handle: "77".into(),
            ..pane("next", None)
        };
        let all = [pane("old", Some("term_1")), pane("legacy", None), bg];
        let who = |worker: &str, pane: Option<&str>| {
            let c = Caller {
                worker: Some(worker.into()),
                pane: pane.map(String::from),
                terminal: Some("term_9".into()),
                ..Caller::default()
            };
            caller_of(&all, &c, || None, |_| None).map(|w| w.name.clone())
        };
        // A row an older reeve wrote without its terminal.
        assert_eq!(who("legacy", Some("wH4:p3")).as_deref(), Some("legacy"));
        // A background successor that still carried its starter's pane.
        assert_eq!(who("next", Some("wH4:p3")).as_deref(), Some("next"));
        assert_eq!(who("next", None).as_deref(), Some("next"));
        // A pane worker's name in another pane is a shell it started, not the worker.
        assert_eq!(who("old", Some("wX:p1")), None);
        assert_eq!(who("nobody", None), None);
    }

    #[test]
    fn a_rewrite_keeps_the_fields_a_newer_reeve_wrote() {
        let r = Registry::at(temp("extra"));
        fs::create_dir_all(r.file().parent().unwrap()).unwrap();
        fs::write(
            r.file(),
            r#"[{"name":"a","backend":"pane","cwd":"/w","started":1,"report":"/r/a.md","handle":"p1","later":{"x":1}}]"#,
        )
        .unwrap();
        r.set("a", 1, |w| w.pushed = true).unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(r.file()).unwrap()).unwrap();
        assert_eq!(raw[0]["later"]["x"], 1);
        assert_eq!(raw[0]["pushed"], true);
    }

    #[test]
    fn a_background_worker_is_started_under_its_name_and_never_in_its_starters_pane() {
        let cmd = worker_command("codex", Kind::Codex, "fix-a");
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&(OsStr::new(WORKER_ENV), Some(OsStr::new("fix-a")))));
        assert!(envs.contains(&(OsStr::new("HERDR_PANE_ID"), None)));
        assert!(envs.contains(&(OsStr::new("CLAUDECODE"), None)));
        assert!(envs.contains(&(OsStr::new("CLAUDE_CODE_SESSION_ID"), None)));
    }

    #[test]
    fn a_pane_holding_another_terminal_has_lost_its_worker() {
        let out = r#"{"result":{"pane":{"agent":"claude","agent_status":"idle","terminal_id":"term_2"}}}"#;
        let a = |t| pane_agent(Ok(out), Kind::Claude, t);
        assert_eq!(a(Some("term_2")), Agent::Idle);
        assert_eq!(a(Some("term_1")), Agent::Absent);
        assert_eq!(a(None), Agent::Absent);
    }

    #[test]
    fn one_pane_list_answers_for_every_pane_worker() {
        let list = r#"{"result":{"panes":[
            {"pane_id":"w1:p1","agent":"claude","agent_status":"working","terminal_id":"t1"},
            {"pane_id":"w1:p2","agent":"codex","agent_status":"done","terminal_id":"t2"}]}}"#;
        let panes = listed_panes(Ok(list));
        let a = |pane, kind, t| pane_listed(panes.as_deref(), pane, kind, Some(t));
        assert_eq!(a("w1:p1", Kind::Claude, "t1"), Agent::Working);
        assert_eq!(a("w1:p2", Kind::Codex, "t2"), Agent::Idle);
        assert_eq!(a("w1:p2", Kind::Codex, "t9"), Agent::Absent);
        assert_eq!(a("w9:p1", Kind::Claude, "t1"), Agent::Absent);
        let down = listed_panes(Err("herdr: connection refused"));
        assert_eq!(
            pane_listed(down.as_deref(), "w1:p1", Kind::Claude, Some("t1")),
            Agent::Unknown
        );
    }

    #[test]
    fn a_session_list_answers_for_a_minute_once_two_in_a_row_say_all_ended() {
        let list = |state: &str, before: Option<&Listing>| {
            let sessions = vec![serde_json::json!({"id": "a1", "state": state})];
            Listing::new(&["a1"], Some(Arc::new(sessions)), before)
        };
        let live = list("working", None);
        assert!(live.answers(&["a1"], Duration::ZERO));
        assert!(!live.answers(&["a1"], POLL), "a watch's next poll asks");
        let first = list("stopped", Some(&live));
        assert!(!first.answers(&["a1"], POLL), "it may have come too early");
        let second = list("stopped", Some(&first));
        assert!(second.answers(&["a1"], POLL));
        assert!(!second.answers(&["a1"], ENDED_RECHECK));
        assert!(!second.answers(&["a1", "b2"], POLL), "a new worker");
        let failed = Listing::new(&["a1"], None, Some(&second));
        assert!(!failed.answers(&["a1"], POLL), "a failed call says nothing");
        assert!(!list("stopped", Some(&failed)).answers(&["a1"], POLL));
        assert!(!list("working", Some(&second)).answers(&["a1"], POLL));
    }

    #[test]
    fn a_mismatch_is_logged_once_until_it_changes() {
        let mut last = HashMap::new();
        let m = |s: &str| Some(s.to_string());
        assert!(note_mismatch(
            &mut last,
            "a",
            m("registry=idle claude=working")
        ));
        assert!(!note_mismatch(
            &mut last,
            "a",
            m("registry=idle claude=working")
        ));
        assert!(note_mismatch(
            &mut last,
            "a",
            m("registry=idle claude=absent")
        ));
        assert!(!note_mismatch(&mut last, "a", None));
        assert!(note_mismatch(
            &mut last,
            "a",
            m("registry=idle claude=absent")
        ));
    }

    #[test]
    fn an_idle_tab_says_why_it_stopped() {
        let tab =
            |l: &str| format!("● Done step 3.\n\n  ⎿  {l}\n\n╭──\n│ > \n╰──\n  ? for shortcuts\n");
        assert_eq!(
            idle_why(&tab(
                "API Error: Connection lost mid-response. The response above may be incomplete."
            ))
            .as_deref(),
            Some("API Error: Connection lost mid-response. The response above may be incomplete.")
        );
        assert_eq!(
            idle_why(&tab("■ You've hit your usage limit. Try again in 3 hours.")).as_deref(),
            Some(
                "usage limit (try again in 3 hours): You've hit your usage limit. Try again in 3 hours."
            )
        );
        assert_eq!(
            idle_why(&tab("5-hour limit reached ∙ resets 3pm")).as_deref(),
            Some("usage limit (resets 3pm): 5-hour limit reached ∙ resets 3pm")
        );
        assert_eq!(
            idle_why(&tab("You've hit your limit")).as_deref(),
            Some("usage limit: You've hit your limit")
        );
        let wrapped = idle_why(&tab(
            "■ You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to\n\
             purchase more credits or try again at Dec 18th, 2026 6:52\nPM.",
        ))
        .unwrap();
        assert!(
            wrapped.starts_with("usage limit (try again at Dec 18th, 2026 6:52 PM): You’ve hit"),
            "{wrapped}"
        );
        assert_eq!(
            idle_why(&tab(
                "■ stream disconnected before completion: error sending request"
            ))
            .as_deref(),
            Some("stream disconnected before completion: error sending request")
        );
        assert_eq!(idle_why(&tab("All tests pass; writing the report.")), None);
        let long = idle_why(&tab(&format!("API Error: 500 {}", "x".repeat(300)))).unwrap();
        assert!(long.chars().count() <= 120, "{long}");
        let old = format!("API Error: Connection error.\n{}", "line\n".repeat(60));
        assert_eq!(idle_why(&old), None, "only the end of the tab counts");
    }

    #[test]
    fn a_claude_tab_waits_on_its_own_shell_or_a_monitor_besides_the_inbox() {
        let tab = |done: &str, footer: &str| {
            format!(
                "✻ Worked for 59s · done 3:37 PM{done}\n\n{bar} a ─\n❯\n{bar}\n  \
                 a git:(fix/x) [Opus 5.5] ctx:16%\n  ⏵⏵ auto mode on{footer} · ↓ to manage\n",
                bar = "─".repeat(40)
            )
        };
        let waits = |d: &str, f: &str| waits_on_own_task(&tab(d, f));
        assert!(waits(
            " · 1 shell, 1 monitor still running",
            " · PR #5 · 1 shell, 1 monitor"
        ));
        assert!(waits(" · 2 monitors still running", " · 2 monitors"));
        assert!(waits(
            " · 1 shell, 2 monitors still running",
            " · 1 shell, 2 monitors"
        ));
        assert!(waits("", " · 3 shells"));
        assert!(!waits(" · 1 monitor still running", " · 1 monitor"));
        assert!(!waits(" · 2 shells still running", ""));
        assert!(!waits("", ""));
    }

    #[test]
    fn a_worker_idle_on_an_error_is_reported_at_once_and_once() {
        let r = Registry::at(temp("quiet-why"));
        let a = worker(&r, "a", "w1:p1");
        let why = HashMap::from([("a".to_string(), "usage limit: try again at 7am".to_string())]);
        let ws = vec![(a.clone(), State::Idle, false)];
        let mut w = quiet();
        let lines = w.step_at(0, &ws, &HashMap::new(), &why);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("a idle on usage limit: try again at 7am"),
            "{lines:?}"
        );
        assert!(lines[0].contains("reeve send a"), "{lines:?}");
        let stall = STALL.as_millis() as u64;
        assert!(
            w.step_at(stall + MIN, &ws, &HashMap::new(), &why)
                .is_empty()
        );
        assert!(w.reported_idle("a"));
        let mut plain = Watch::default();
        assert_eq!(plain.step_at(0, &ws, &HashMap::new(), &why).len(), 1);
    }

    #[test]
    fn age_is_short() {
        assert_eq!(age(5), "5s");
        assert_eq!(age(125), "2m");
        assert_eq!(age(3 * 3600 + 5), "3h");
        assert_eq!(age(2 * 86400), "2d");
    }
}
