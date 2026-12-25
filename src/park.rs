//! `reeve park`: a worker that only waits for its heavy jobs ends its Claude session, which holds
//! some 300 MB with its helpers, and comes back in the same tab once they have ended or a message
//! arrives, with `claude --resume`. While it is parked only `parked/NAME.json` is left of it: the
//! job's own runner brings it back, and should that be killed, any reeve process that sweeps
//! (see `push`) does.

use crate::events::now_ms;
use crate::heavy::{self, Queue};
use crate::workers::{self, Agent, Backend, Caller, Kind, Registry, Worker};
use crate::{handoff, inbox, msg, setup};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long the session may take to end its turn, and then to exit, in seconds.
const LEAVE_SECS: u32 = 600;
/// How long a failed resume rests before the next try, and how often it is tried, in ms.
const RETRY_MS: u64 = 30_000;
const TRIES: u32 = 10;

/// `parked/NAME.json`: a worker that has parked, or will once its turn ends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Parked {
    /// When it parked, which tells this parking from a later one.
    since: u64,
    session: String,
    /// The session's process, until it is seen to be gone.
    pid: Option<u32>,
    /// Whether the session has been told to exit; from then on it is owed a resume.
    told: bool,
    /// What it is started with again, before `--permission-mode` and `--resume`.
    flags: Vec<String>,
    /// The permission mode it was in when it left.
    mode: String,
    /// The heavy jobs it waits for, and their queue.
    jobs: Vec<String>,
    queue: PathBuf,
    /// When resuming it last failed, and how often it has.
    failed: u64,
    failures: u32,
}

impl Parked {
    fn read(at: &Path) -> Option<Parked> {
        serde_json::from_slice(&fs::read(at).ok()?).ok()
    }

    fn write(&self, at: &Path) -> io::Result<()> {
        let tmp = at.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(self)?)?;
        fs::rename(tmp, at)
    }

    fn away(&self) -> bool {
        self.told
            && self
                .pid
                .is_none_or(|p| unsafe { libc::kill(p as i32, 0) != 0 })
    }

    /// Why it is brought back now, if anything it waits for has happened.
    fn due(&self, unread: bool) -> Option<String> {
        let q = Queue::at(self.queue.clone());
        let ended: Option<Vec<String>> = self.jobs.iter().map(|id| q.ended(id)).collect();
        ended
            .map(|how| how.join("; "))
            .or_else(|| unread.then(|| "a message arrived".into()))
    }

    /// The arguments that resume it.
    fn argv(&self, w: &Worker, text: &str) -> io::Result<Vec<String>> {
        let own = ["--permission-mode", &self.mode, "--resume", &self.session];
        let flags = [&self.flags[..], &own.map(String::from)].concat();
        workers::pane_argv(Kind::Claude, &flags, text, &back_file(w)).map_err(io::Error::other)
    }
}

fn unread(name: &str) -> bool {
    msg::Store::open().is_ok_and(|s| !inbox::for_worker(&s, name, msg::now_secs()).is_empty())
}

/// Held by whoever ends the session or brings it back.
fn lock(at: &Path) -> io::Result<File> {
    File::create(at.with_extension("lock"))
}

/// Whether `w`'s session was told to exit because it parked, and hasn't been resumed.
pub fn told(w: &Worker) -> bool {
    Parked::read(&w.parked_path()).is_some_and(|p| p.told)
}

/// Whether the resume of parked worker `name` will report how job `id` of `q` ended.
pub fn reports(r: &Registry, name: &str, q: &Path, id: &str) -> bool {
    Parked::read(&r.parked_dir().join(format!("{name}.json")))
        .is_some_and(|p| p.told && p.queue == q && p.jobs.iter().any(|j| j == id))
}

/// The `claude` flags among `argv` that a worker NAME was started with, up to reeve's own last
/// one, `-n NAME` (what follows is the prompt, or an earlier resume), without the permission mode.
fn flags(argv: &[String], name: &str) -> Option<Vec<String>> {
    let end = argv.windows(2).position(|w| w == ["-n", name])? + 2;
    let mut args = argv[1..end].iter();
    let mut out = vec![];
    while let Some(a) = args.next() {
        if a == "--permission-mode" {
            args.next();
        } else if !a.starts_with("--permission-mode=") {
            out.push(a.clone());
        }
    }
    Some(out)
}

/// The permission mode a transcript last recorded.
fn mode(transcript: impl BufRead) -> Option<String> {
    transcript
        .lines()
        .map_while(Result::ok)
        .filter(|l| l.contains("\"permissionMode\""))
        .filter_map(|l| {
            let v: Value = serde_json::from_str(&l).ok()?;
            v["permissionMode"].as_str().map(String::from)
        })
        .last()
}

/// The permission mode `session` is in now, unless it runs without permission checks: reeve
/// starts no such session.
fn mode_of(session: &str) -> io::Result<String> {
    let projects = setup::Paths::default_dir()?.join("projects");
    let file = format!("{session}.jsonl");
    let transcript = fs::read_dir(&projects)?
        .flatten()
        .find_map(|d| File::open(d.path().join(&file)).ok());
    let why = match transcript.map(|t| mode(BufReader::new(t))) {
        None => "it has no transcript to be resumed from",
        Some(None) => "its permission mode isn't in its transcript",
        Some(Some(m)) if m == "bypassPermissions" => "it runs without permission checks",
        Some(Some(m)) => return Ok(m),
    };
    Err(io::Error::other(format!(
        "session {session} can't park: {why}"
    )))
}

/// What a session that comes back is told.
fn prompt(why: &str) -> String {
    let words: Vec<&str> = why.split_whitespace().collect();
    let why: String = msg::clean(&words.join(" ")).chars().take(600).collect();
    format!(
        "reeve: you are back from `reeve park`: {why}. Background tasks and monitors you had are \
         gone: first start the Monitor on `reeve inbox --follow` again, or messages reach you late, \
         then carry on with your task. `reeve inbox --all` also lists one that came while you left."
    )
}

/// Holds that prompt when it is too long to type; the worker may read its report's folder.
fn back_file(w: &Worker) -> PathBuf {
    w.report.with_extension("back.md")
}

/// `reeve park`, run by the worker itself: it leaves once its turn has ended.
pub fn park(r: &Registry) -> io::Result<i32> {
    let no = |why: &str| Err(io::Error::other(why));
    let me = Caller::from_env();
    let Some(w) = workers::caller(r, &me) else {
        return no("only a named worker can park, from its own session");
    };
    if (w.backend, w.agent) != (Backend::Pane, Kind::Claude) {
        return no("only a Claude worker in a Herdr tab can park: it comes back in its tab");
    }
    let queue = Queue::default_root();
    let jobs = Queue::at(queue.clone()).jobs_of(&w.name);
    if jobs.is_empty() {
        return no("no heavy job of yours is queued or running, so nothing would wake you");
    }
    let Some((pid, argv)) = workers::claude_in(&w.handle)? else {
        return no("no claude runs in your tab");
    };
    let (Some(flags), Some(session)) = (flags(&argv, &w.name), me.claude_session) else {
        return no("this session wasn't started by `reeve run`");
    };
    let n = jobs.len();
    let p = Parked {
        since: now_ms(),
        mode: mode_of(&session)?,
        session,
        pid: Some(pid),
        told: false,
        flags,
        jobs,
        queue,
        failed: 0,
        failures: 0,
    };
    // Fails now, not when it should come back, if even a pointer to the prompt is too long.
    p.argv(&w, &" ".repeat(workers::TYPED_MAX))?;
    let at = w.parked_path();
    fs::create_dir_all(r.parked_dir())?;
    p.write(&at)?;
    if let Err(e) = detached(&["leave", &w.name]) {
        let _ = fs::remove_file(&at);
        return Err(e);
    }
    println!(
        "parking: end your turn now. This session then exits and comes back in this tab when its \
         {n} heavy job{} ended or a message arrives; other background tasks end with it. \
         `reeve unpark {}` calls it off",
        if n == 1 { " has" } else { "s have" },
        w.name
    );
    Ok(0)
}

/// Runs `reeve ARGS` out of reach of whatever ends the caller's session.
fn detached(args: &[&str]) -> io::Result<()> {
    let mut c = Command::new(std::env::current_exe()?);
    c.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    heavy::detach(&mut c)
}

/// `reeve leave NAME`, which `park` leaves behind: once the worker's turn has ended and nothing is
/// typed in its tab, ends its session. One still busy after ten minutes stays, and so does one
/// whose jobs end, or that gets a message, before it leaves.
pub fn leave(r: &Registry, name: &str) -> io::Result<()> {
    let w = r.get(name)?;
    let at = w.parked_path();
    let Some(since) = Parked::read(&at).map(|p| p.since) else {
        return Ok(());
    };
    let mut quiet = 0;
    for _ in 0..LEAVE_SECS {
        std::thread::sleep(Duration::from_secs(1));
        // Twice in a row: between two steps of a turn it can look idle for a moment.
        quiet = if can_leave(&w) { quiet + 1 } else { 0 };
        let _lock = lock(&at)?;
        _lock.lock()?;
        // Called off, or parked again since, which has a `leave` of its own.
        let Some(mut p) = Parked::read(&at).filter(|p| p.since == since) else {
            return Ok(());
        };
        if p.due(unread(name)).is_some() {
            return fs::remove_file(at);
        }
        if quiet < 2 {
            continue;
        }
        let there =
            matches!(workers::claude_in(&w.handle), Ok(Some((pid, _))) if Some(pid) == p.pid);
        // As it is now: the user may have changed it since.
        let (true, Ok(mode), Some(pid)) = (there, mode_of(&p.session), p.pid) else {
            return fs::remove_file(at);
        };
        p.mode = mode;
        p.told = true;
        p.write(&at)?;
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        for _ in 0..LEAVE_SECS * 10 {
            if p.away() {
                p.pid = None;
                p.write(&at)?;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(_lock);
        // For what happened while it left.
        sweep(r);
        return Ok(());
    }
    let _lock = lock(&at)?;
    _lock.lock()?;
    match Parked::read(&at) {
        Some(p) if p.since == since => fs::remove_file(at),
        _ => Ok(()),
    }
}

fn can_leave(w: &Worker) -> bool {
    workers::agent(w) == Agent::Idle
        && workers::read_tab(&w.handle)
            .is_ok_and(|t| handoff::tab_verdict(&t, "", true) == handoff::Verdict::Close)
}

/// Brings back every parked worker whose jobs have ended or that has a message, each in a process
/// of its own, since that takes seconds and this runs in hooks. Cheap when nobody is parked.
pub fn sweep(r: &Registry) {
    let Ok(dir) = fs::read_dir(r.parked_dir()) else {
        return;
    };
    let mut messages = None;
    for at in dir.flatten().map(|e| e.path()) {
        if at.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let (Some(name), Some(p)) = (at.file_stem().and_then(|n| n.to_str()), Parked::read(&at))
        else {
            continue;
        };
        let rests = now_ms().saturating_sub(p.failed) < RETRY_MS;
        if !p.away() || rests || lock(&at).is_ok_and(|l| l.try_lock().is_err()) {
            continue;
        }
        let messages = messages.get_or_insert_with(|| {
            msg::Store::open()
                .map(|s| inbox::unread_counts(&s, msg::now_secs()))
                .unwrap_or_default()
        });
        if p.due(messages.contains_key(name)).is_some() {
            let _ = detached(&["unpark", name]);
        }
    }
}

/// `reeve unpark NAME`: resumes a parked worker's session in its tab, or calls off its parking if
/// it hasn't left yet.
pub fn unpark(r: &Registry, name: &str) -> io::Result<()> {
    let Some(w) = r.all()?.into_iter().find(|w| w.name == name) else {
        // Dropped while it was parked; a marker left behind would be swept again and again.
        let _ = workers::check_name(name)
            .map(|_| fs::remove_file(r.parked_dir().join(format!("{name}.json"))));
        return r.get(name).map(|_| ());
    };
    let at = w.parked_path();
    if !at.exists() {
        return Err(io::Error::other(format!("worker {name} isn't parked")));
    }
    // Waits while its session exits, or someone else brings it back.
    let _lock = lock(&at)?;
    _lock.lock()?;
    let Some(mut p) = Parked::read(&at) else {
        println!("{name} is back already");
        return Ok(());
    };
    if !p.told {
        fs::remove_file(&at)?;
        println!("{name} hadn't left yet, and stays");
        return Ok(());
    }
    let text = prompt(
        &p.due(unread(name))
            .unwrap_or_else(|| "someone ran `reeve unpark`, your jobs still go".into()),
    );
    if !workers::has_tab(&w)? {
        fs::remove_file(&at)?;
        return Err(io::Error::other(format!(
            "{name}'s tab is closed; `claude --resume {}` in {} continues it",
            p.session,
            w.cwd.display()
        )));
    }
    if workers::claude_in(&w.handle)?.is_some() {
        // The user resumed it by hand, or an earlier try did come up.
        inbox::note(name, &text)?;
        return fs::remove_file(&at);
    }
    let argv = p.argv(&w, &text)?;
    if argv.last() != Some(&text) {
        fs::write(back_file(&w), &text)?;
    }
    let started = workers::start_again(&w, &argv);
    p.failures += 1;
    if started.is_ok() || p.failures >= TRIES {
        // Given up on, it is gone, which `reeve watch` says.
        fs::remove_file(&at)?;
    } else {
        p.failed = now_ms();
        p.write(&at)?;
    }
    started
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_session_comes_back_with_the_flags_it_was_started_with() {
        let started = s(&[
            "claude",
            "--model",
            "sonnet",
            "--permission-mode",
            "auto",
            "--add-dir",
            "/r",
            "-n",
            "w",
            "do -n w",
        ]);
        let back = flags(&started, "w").unwrap();
        let want = s(&["--model", "sonnet", "--add-dir", "/r", "-n", "w"]);
        assert_eq!(back, want);
        // Parked again after it came back: the first resume and its prompt don't pile up.
        let resumed = s(&["--permission-mode", "plan", "--resume", "id", "go"]);
        let again = [s(&["claude"]), back, resumed].concat();
        assert_eq!(flags(&again, "w").unwrap(), want);
        let joined = s(&["claude", "--permission-mode=auto", "-n", "w", "go"]);
        assert_eq!(flags(&joined, "w").unwrap(), s(&["-n", "w"]));
        assert_eq!(flags(&s(&["claude", "--resume", "id"]), "w"), None);
    }

    #[test]
    fn the_mode_is_the_last_one_the_transcript_itself_records() {
        let t = r#"{"type":"user","permissionMode":"auto"}
{"type":"user","permissionMode":"plan"}
{"type":"user","message":{"content":"{\"permissionMode\":\"bypassPermissions\"}"}}
{"type":"assistant"}"#;
        assert_eq!(mode(t.as_bytes()).as_deref(), Some("plan"));
        assert_eq!(mode("{}".as_bytes()), None);
    }

    #[test]
    fn the_prompt_is_one_short_line_whatever_the_job_is_called() {
        let p = prompt(&format!("{}\nended", "x".repeat(5000)));
        assert!(p.len() < 1000 && !p.contains('\n'), "{p}");
    }
}
