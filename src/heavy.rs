//! `reeve heavy`: queues heavy commands (builds, test suites, installs) so that many agents on
//! one machine don't run them all at once. There is no daemon: every waiter and runner is a JSON
//! file under the state dir, and a file lock held for a few milliseconds makes each claim atomic.
//!
//! Outside a terminal the job is handed to a runner process of its own, detached from the caller's
//! session and process tree, which waits, runs the command and records its output and outcome under
//! `jobs/`. The caller only follows it, so a caller that is killed (by an agent CLI reaping
//! background tasks under memory pressure, say) loses nothing: the job keeps its place, and the
//! outcome is in `reeve heavy ls`, `reeve heavy follow`, and the worker's inbox.

use crate::bell::{self, Bell, Pending};
use crate::events::Event;
use crate::mem::{self, Mem};
use crate::sched::{self, Expect, History, Priority, Room, Turn};
use crate::slots;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, OnceCell};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Set in the command's environment; a nested `reeve heavy` sees it and runs straight away.
pub const ENV: &str = "REEVE_HEAVY";
const POLL: Duration = Duration::from_millis(250);
/// How often a waiter reads the queue when nothing in it changed, for what no file shows: freed
/// memory, a crashed owner, a run that overran.
const RECHECK: Duration = Duration::from_secs(2);
/// How often the waiter that leads the line looks whether the queue changed. It is the only one
/// that does, so this can be often.
const LEAD: Duration = Duration::from_millis(50);
/// How long a waiter sleeps before it checks for itself, should the one that leads be stuck.
const ASLEEP: Duration = Duration::from_secs(30);
/// How long a follower sleeps between looks for more output while there is some, doubled each time
/// there is none up to `FOLLOW`. The job's end wakes it at once.
const OUTPUT: Duration = Duration::from_millis(50);
const FOLLOW: Duration = Duration::from_secs(1);
/// How much nicer a `--priority low` command runs than the others.
const LOW_NICE: libc::c_int = 10;
/// How long a command may take to stop after a forwarded signal before it is killed.
const GRACE: Duration = Duration::from_secs(5);
const BACKGROUND_HINT: &str = " (agents: start reeve heavy in the background and keep working; \
                               you are told when it ends)";
/// Finished jobs' logs and outcomes are kept this long.
const KEEP_MS: u64 = 24 * 3_600_000;
/// How long a runner may take to say it is up before its caller gives up on it.
const RUNNER_START: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub pid: u32,
    /// The command's process group, once started. The slot stays taken while the group lives,
    /// even if reeve heavy itself was killed.
    pub group: Option<u32>,
    pub label: String,
    pub cwd: String,
    /// When it joined the queue (waiting) or started (running), in ms since the epoch.
    pub since: u64,
    /// The `--lock` key this run holds, or waits for in the lock list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    /// The run's time limit once it runs, in ms; missing means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_ms: Option<u64>,
    /// The detached job this entry belongs to, under `jobs/`; missing for a run in a terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// The named worker that started it, so `reeve watch` knows an idle worker is waiting on
    /// its own job; missing outside a worker or for a run in a terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    /// What its label's history says it takes; missing when there is too little history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<Expect>,
    #[serde(default, skip_serializing_if = "Priority::is_normal")]
    pub priority: Priority,
    /// Every other run's command is paused while it runs; see [`Queue::reconcile`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclusive: bool,
    /// Its command is being stopped or cleaned up, so it isn't paused any more.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ending: bool,
    /// It started in the low lane, so it counts there until it ends; see [`sched::LOW_LANE`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lane: bool,
}

impl Entry {
    fn aged(&self, now: u64) -> Priority {
        self.priority.aged(now.saturating_sub(self.since))
    }

    /// Whether a waiter goes in the low lane: one that has aged past low takes an ordinary slot.
    fn in_lane(&self, now: u64) -> bool {
        sched::low_lane(self.aged(now), self.short(false, now))
    }

    /// Whether it may use an express slot: a waiter expected to be short, or a run that is
    /// and hasn't overrun.
    fn short(&self, running: bool, now: u64) -> bool {
        let ran = if running {
            now.saturating_sub(self.since)
        } else {
            0
        };
        sched::counts_short(self.expect.as_ref(), ran)
    }
}

/// A ticket or slot file, locked for as long as its owner lives. An unlocked file belongs to a
/// process that is gone, whatever its pid is now used for.
pub struct Held {
    pub entry: Entry,
    path: PathBuf,
    _lock: File,
}

/// Why a waiter didn't get a slot.
#[derive(Debug, Clone, PartialEq)]
pub enum Wait {
    /// This many are ahead in line, and one of them could start now.
    Ahead(usize),
    /// Nobody ahead could start and neither can this one: the slots it may use are taken.
    Slots { ahead: usize, running: usize },
    /// It could start, but less memory is free than the floor, in GB.
    Memory { free: f64, floor: f64 },
    /// This exclusive run is going, and nothing starts until it ends.
    Exclusive { label: String, pid: u32 },
    /// A long low-priority run whose lane is full; see [`sched::LOW_LANE`].
    Lane { running: usize },
    /// It could start, but less disk is free than the floor, in GB.
    Disk { free: f64, floor: f64 },
}

/// What must change in a waiter's line for it to be printed again: not the free memory or disk.
fn gist(why: &str) -> &str {
    match why.split_once(" GB free") {
        Some((start, _)) => start.split(':').next().unwrap_or(start),
        None => why,
    }
}

impl std::fmt::Display for Wait {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match *self {
            Wait::Ahead(n) => write!(f, "waiting for a slot: {n} ahead"),
            Wait::Slots { ahead, running } => {
                write!(f, "waiting for a slot: {ahead} ahead, {running} running")
            }
            Wait::Memory { free, floor } => write!(
                f,
                "waiting for memory: {free:.1} GB free, below the {floor:.1} GB floor \
                 (REEVE_HEAVY_MIN_FREE)"
            ),
            Wait::Exclusive { ref label, pid } => {
                write!(f, "waiting for exclusive run {label} (pid {pid}) to end")
            }
            Wait::Lane { running } => write!(
                f,
                "waiting for the low-priority lane: {running} of {} taken",
                sched::LOW_LANE
            ),
            Wait::Disk { free, floor } => write!(
                f,
                "waiting for disk: {free:.1} GB free, below the {floor:.1} GB floor \
                 (REEVE_HEAVY_MIN_DISK)"
            ),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Claim {
    Slot(Box<Held>),
    Wait(Wait),
}

/// What a waiter at the head of the line must find before it gets a slot.
pub struct Gate<'a> {
    /// The waiter's own count, from --slots or REEVE_HEAVY_SLOTS; with neither it nor a live
    /// count, the queue starts auto mode.
    pub slots: Option<usize>,
    /// Slots on top of `slots` that only runs expected to be short may use.
    pub express: usize,
    /// GB that must stay free once one heavy run is going; 0 turns the check off.
    pub min_free_gb: f64,
    pub probe: &'a dyn Fn() -> Option<Mem>,
    /// The load, for the live slot count's auto mode.
    pub load: &'a dyn Fn() -> slots::Sample,
    /// GB of disk that must stay free once one heavy run is going; 0 turns the check off.
    pub min_disk_gb: f64,
    pub disk: &'a dyn Fn() -> Option<f64>,
}

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.path.fmt(f)
    }
}

impl PartialEq for Held {
    fn eq(&self, other: &Held) -> bool {
        self.path == other.path
    }
}

/// An exclusive `--lock` key. Dropping it, or the process ending, releases it.
pub struct KeyLock {
    file: File,
}

impl KeyLock {
    /// `file`, just locked, now saying that `me` holds it.
    fn taken(mut file: File, me: &Entry) -> io::Result<KeyLock> {
        file.set_len(0)?;
        file.write_all(&serde_json::to_vec(me)?)?;
        Ok(KeyLock { file })
    }

    /// Lets the command (and what it starts) inherit the lock, so that it stays taken while
    /// any of them lives, even if reeve heavy is killed.
    fn inherit(&self) {
        use std::os::fd::AsRawFd;
        let fd = self.file.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
        }
    }
}

/// A file name for any key: letters, digits, `.`, `_` and `-` as they are, the rest as `%XX`.
fn encode_key(key: &str) -> String {
    key.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b'-' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub struct Queue {
    root: PathBuf,
}

impl Queue {
    pub fn at(root: impl Into<PathBuf>) -> Queue {
        Queue { root: root.into() }
    }

    /// `REEVE_HEAVY_DIR`, else `$XDG_STATE_HOME/reeve/heavy`, else `~/.local/state/reeve/heavy`.
    pub fn default_root() -> PathBuf {
        let var = |k| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        var("REEVE_HEAVY_DIR").unwrap_or_else(|| {
            var("XDG_STATE_HOME")
                .unwrap_or_else(|| var("HOME").unwrap_or_default().join(".local/state"))
                .join("reeve/heavy")
        })
    }

    fn queue_dir(&self) -> PathBuf {
        self.root.join("queue")
    }

    fn slots_dir(&self) -> PathBuf {
        self.root.join("slots")
    }

    /// One flock'd file per key, never removed, so there is no inode to race on.
    fn locks_dir(&self) -> PathBuf {
        self.root.join("locks")
    }

    /// Tickets of runs waiting for a lock key, for `ls`.
    fn lockwait_dir(&self) -> PathBuf {
        self.root.join("lockwait")
    }

    /// Why each waiter waits, one small file per pid, for `ls`. Kept apart from the tickets so
    /// that rewriting it never touches a locked file.
    fn why_dir(&self) -> PathBuf {
        self.root.join("why")
    }

    /// One directory per detached job: what to run, its output, and how it ended.
    fn jobs_dir(&self) -> PathBuf {
        self.root.join("jobs")
    }

    /// Where a waiting job's runner hears that it is its turn.
    fn bell(&self, job: &str) -> PathBuf {
        self.jobs_dir().join(job).join("bell")
    }

    /// Joins the list of runs waiting for `e.lock`.
    pub fn wait_for_lock(&self, e: &Entry) -> io::Result<Held> {
        let name = format!("{:013}-{:010}.json", e.since, e.pid);
        put(&self.lockwait_dir().join(name), e)
    }

    pub fn lock_waiting(&self) -> Vec<Entry> {
        live(&self.lockwait_dir())
    }

    /// Takes the exclusive lock on `key` for `me`, or says who holds it. The lock is the OS's
    /// flock on a file, so it ends with the last process holding the file open, however that
    /// process ends.
    pub fn try_lock(&self, key: &str, me: &Entry) -> io::Result<Result<KeyLock, Option<Entry>>> {
        let f = self.key_file(key)?;
        match f.try_lock() {
            Ok(()) => Ok(Ok(KeyLock::taken(f, me)?)),
            Err(TryLockError::WouldBlock) => {
                // The holder writes its entry just after locking; until then it is unknown.
                Ok(Err(serde_json::from_reader::<_, Entry>(&f).ok()))
            }
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    fn key_file(&self, key: &str) -> io::Result<File> {
        let dir = self.locks_dir();
        fs::create_dir_all(&dir)?;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(format!("{}.lock", encode_key(key))))
    }

    pub fn enqueue(&self, e: &Entry) -> io::Result<Held> {
        let name = format!("{:013}-{:010}.json", e.since, e.pid);
        put(&self.queue_dir().join(name), e)
    }

    /// When the line, the runs and the live slot count last changed. Reading them all takes a
    /// lock and a file per run, so a waiter does that again only once this moved, or now and then.
    fn stamp(&self) -> [Option<SystemTime>; 3] {
        [self.queue_dir(), self.slots_dir(), slots::path(&self.root)]
            .map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
    }

    /// Waiters in line: by priority, aged by how long each has waited, then first come, first
    /// served. The order is recomputed on every read, so tickets are never renamed.
    pub fn waiting(&self) -> Vec<Entry> {
        let now = now_ms();
        let mut v = live(&self.queue_dir());
        v.sort_by_key(|e| std::cmp::Reverse(e.aged(now)));
        v
    }

    pub fn running(&self) -> Vec<Entry> {
        live(&self.slots_dir())
    }

    /// The running exclusive run whose reeve heavy is alive. One whose process is gone holds
    /// nobody, even while its command runs on.
    pub fn exclusive(&self) -> Option<Entry> {
        scan(&self.slots_dir())
            .into_iter()
            .find_map(|(e, owned)| (owned && e.exclusive).then_some(e))
    }

    /// Process groups stopped for an exclusive run, one empty file each.
    fn paused_dir(&self) -> PathBuf {
        self.root.join("paused")
    }

    fn paused(&self) -> Vec<u32> {
        fs::read_dir(self.paused_dir())
            .into_iter()
            .flatten()
            .filter_map(|f| f.ok()?.file_name().to_str()?.parse().ok())
            .collect()
    }

    fn is_paused(&self, e: &Entry) -> bool {
        e.group
            .is_some_and(|g| self.paused_dir().join(g.to_string()).exists())
    }

    /// While an exclusive run goes, stops every other run's command group; once it is gone,
    /// however it went, lets the stopped groups go on. Every `reeve heavy` call does this, and so
    /// does each run's reeve heavy while its command runs, so no group stays stopped.
    pub fn reconcile(&self) -> io::Result<()> {
        if self.exclusive().is_none() && self.paused().is_empty() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let Some(holder) = self.exclusive() else {
            self.paused().into_iter().for_each(|g| self.resume(g));
            return Ok(());
        };
        fs::create_dir_all(self.paused_dir())?;
        for e in self.running() {
            if let Some(g) = e.group.filter(|_| e.pid != holder.pid && !e.ending) {
                // Recorded first, so no group is ever stopped without a trace.
                File::create(self.paused_dir().join(g.to_string()))?;
                signal_group(g, libc::SIGSTOP);
            }
        }
        Ok(())
    }

    fn resume(&self, group: u32) {
        signal_group(group, libc::SIGCONT);
        let _ = fs::remove_file(self.paused_dir().join(group.to_string()));
    }

    /// Takes a run whose command is ending out of any pause, for good: a stopped process can't
    /// act on a signal.
    fn release(&self, slot: &mut Held) -> io::Result<()> {
        let _lock = self.lock()?;
        slot.entry.group.into_iter().for_each(|g| self.resume(g));
        let ending = Entry {
            ending: true,
            ..slot.entry.clone()
        };
        self.update(slot, ending)
    }

    /// Held for a moment around claims and pauses, which must not interleave.
    fn lock(&self) -> io::Result<File> {
        fs::create_dir_all(&self.root)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    /// The named workers with a job running, queued or waiting for a lock: an idle one of
    /// these waits on its own job, which isn't news for whoever follows it.
    pub fn busy_workers(&self) -> std::collections::HashSet<String> {
        [self.running(), self.waiting(), self.lock_waiting()]
            .into_iter()
            .flatten()
            .filter_map(|e| e.worker)
            .collect()
    }

    /// The ids of the jobs `worker` has running, queued or waiting for a lock.
    pub fn jobs_of(&self, worker: &str) -> Vec<String> {
        // In the order a job moves, so one that moves meanwhile is seen twice, not missed.
        let mut ids: Vec<String> = [Self::lock_waiting, Self::waiting, Self::running]
            .iter()
            .flat_map(|list| list(self))
            .filter(|e| e.worker.as_deref() == Some(worker))
            .filter_map(|e| e.job)
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// How the job `id` ended, or None while its runner lives.
    pub fn ended(&self, id: &str) -> Option<String> {
        let dir = self.jobs_dir().join(id);
        let Some(job) = read_json::<Job>(&dir.join("job.json")).filter(|_| msg_safe(id)) else {
            return Some(format!("there is no heavy job {id}"));
        };
        // Asked before the result is read: a runner writes it before it goes.
        let alive = runner_alive(&dir);
        match read_json::<Outcome>(&dir.join("result.json")) {
            Some(o) => Some(format!(
                "heavy job {} ended with exit {} (`reeve heavy follow {id}` prints its output)",
                job.label, o.code
            )),
            None if alive => None,
            None => Some(format!(
                "the runner of heavy job {} ({id}) is gone without a result",
                job.label
            )),
        }
    }

    /// Takes a slot for the ticket's owner if no exclusive run is going or ahead in line, nobody
    /// ahead could start, a slot it may use is free (an express one too, for a run expected to be
    /// short; see [`sched`]), and, when another heavy run is already going, enough memory is
    /// free. The first run always gets its slot, so a machine that is short of memory still makes
    /// progress, one at a time. An exclusive run pauses the others, so it needs no slot or memory
    /// and only another exclusive run goes before it.
    pub fn try_claim(&self, ticket: &mut Held, gate: &Gate) -> io::Result<Claim> {
        // Without the lock, two waiters could both count a free slot before either takes it.
        let _lock = self.lock()?;
        let e = ticket.entry.clone();
        let mut waiting = self.waiting();
        if !waiting.iter().any(|w| w.pid == e.pid) {
            *ticket = self.enqueue(&e)?;
            waiting = self.waiting();
        }
        let at = waiting
            .iter()
            .position(|w| w.pid == e.pid)
            .unwrap_or(waiting.len());
        let runs = self.runs();
        let slots = || {
            self.live_slots(gate, runs.all.len(), waiting.len())
                .or(gate.slots)
        };
        if let Some(wait) = runs.hold(&e, &waiting[..at], gate, slots) {
            return Ok(Claim::Wait(wait));
        }
        let slot = put(
            &self.slots_dir().join(format!("{}.json", e.pid)),
            &Entry {
                since: now_ms(),
                lane: !e.exclusive && e.in_lane(now_ms()),
                ..e
            },
        )?;
        let _ = fs::remove_file(&ticket.path);
        Ok(Claim::Slot(Box::new(slot)))
    }

    fn runs(&self) -> Runs {
        let all = scan(&self.slots_dir());
        let exclusive = all.iter().find(|(e, owned)| *owned && e.exclusive);
        Runs {
            exclusive: exclusive.map(|(e, _)| e.clone()),
            all: all.into_iter().map(|(e, _)| e).collect(),
        }
    }

    /// The live slot count if set, stepped first in auto mode. Unset, and with no count of the
    /// waiter's own, auto mode starts. Called under the queue's lock, so waiters take turns
    /// stepping it.
    fn live_slots(&self, gate: &Gate, running: usize, waiting: usize) -> Option<usize> {
        let mut live = match (slots::read(&self.root), gate.slots) {
            (Some(live), _) => live,
            (None, Some(_)) => return None,
            (None, None) => slots::Live::auto(default_slots(cores()), 1, cores(), now_ms()),
        };
        if live.tick(gate.load, gate.min_free_gb, running, waiting, now_ms()) {
            let _ = slots::write(&self.root, &live);
        }
        Some(live.slots)
    }

    /// One look at the line for every job in it, so that only the waiter that leads needs to
    /// look: rings the bell of each whose turn it is, records why each other one waits, and says
    /// whether it is the turn of `me`, with `gate`.
    fn look(&self, me: u32, gate: &Gate) -> io::Result<bool> {
        let lock = self.lock()?;
        let (waiting, runs) = (self.waiting(), self.runs());
        // Asked once for the whole line, and only if someone in it gets that far.
        let (free, disk) = (OnceCell::new(), OnceCell::new());
        let live = Cell::new(None);
        let (mut mine, mut turns, mut waits) = (false, vec![], vec![]);
        for (at, e) in waiting.iter().enumerate() {
            // One without a bell, in a terminal or of an older reeve, looks for itself.
            let Some(id) = e.job.as_ref().filter(|id| self.bell(id).exists()) else {
                continue;
            };
            let Some(job) = read_json::<Job>(&self.jobs_dir().join(id).join("job.json")) else {
                continue;
            };
            let gate = Gate {
                probe: &|| *free.get_or_init(gate.probe),
                disk: &|| *disk.get_or_init(gate.disk),
                ..job.gate(gate)
            };
            let slots = || {
                if live.get().is_none() {
                    live.set(self.live_slots(&gate, runs.all.len(), waiting.len()));
                }
                live.get().or(gate.slots)
            };
            match runs.hold(e, &waiting[..at], &gate, slots) {
                None if e.pid == me => mine = true,
                None => turns.push(id),
                Some(w) => waits.push((e, id, w)),
            }
        }
        for (e, id, w) in waits {
            // One that just joined says its first line itself.
            if self.why(e.pid).is_some() && self.say_why(e.pid, &w) {
                let log = self.jobs_dir().join(id).join("err.log");
                let _ = OpenOptions::new()
                    .append(true)
                    .open(log)
                    .and_then(|mut f| f.write_all(format!("reeve heavy: {w}\n").as_bytes()));
            }
        }
        drop(lock);
        turns.iter().for_each(|id| bell::ring(&self.bell(id)));
        Ok(mine)
    }

    /// Sleeps until it may be the turn of `me`. The waiter that holds `lead` looks after the whole
    /// line meanwhile; the others sleep until it rings their bell, or it is gone and they lead.
    fn await_turn(&self, me: u32, gate: &Gate, bell: &Bell, lead: &Pending) -> io::Result<()> {
        while stopped().is_none() {
            if !lead.held() {
                bell.wait(ASLEEP);
                if !lead.held() {
                    return Ok(());
                }
                continue;
            }
            let seen = self.stamp();
            if self.look(me, gate)? {
                return Ok(());
            }
            let looked = Instant::now();
            while looked.elapsed() < RECHECK && stopped().is_none() && self.stamp() == seen {
                bell.wait(LEAD);
            }
        }
        Ok(())
    }

    /// Rewrites a slot, e.g. to record the command's process group.
    pub fn update(&self, slot: &mut Held, e: Entry) -> io::Result<()> {
        *slot = put(&slot.path, &e)?;
        Ok(())
    }

    /// Removes a ticket or slot.
    pub fn drop(&self, held: Held) {
        let _ = fs::remove_file(self.why_dir().join(held.entry.pid.to_string()));
        let _ = fs::remove_file(&held.path);
        if held.entry.exclusive {
            // Should this fail, the paused runs' own reeve heavy resumes them a moment later.
            let _ = self.reconcile();
        }
    }

    /// Records why `pid` waits, for `ls`, and says whether its line is worth printing again.
    fn say_why(&self, pid: u32, w: &Wait) -> bool {
        let (why, before) = (w.to_string(), self.why(pid));
        if before.as_ref() == Some(&why) {
            return false;
        }
        let dir = self.why_dir();
        let _ = fs::create_dir_all(&dir);
        let tmp = dir.join(format!(".{pid}.tmp"));
        if fs::write(&tmp, &why).is_ok() {
            let _ = fs::rename(&tmp, dir.join(pid.to_string()));
        }
        before.is_none_or(|b| gist(&b) != gist(&why))
    }

    fn why(&self, pid: u32) -> Option<String> {
        fs::read_to_string(self.why_dir().join(pid.to_string())).ok()
    }

    /// Finished detached jobs nobody followed to the end and nobody has looked at since.
    fn unseen(&self, now: u64) -> Vec<(String, Job, Outcome)> {
        let Ok(rd) = fs::read_dir(self.jobs_dir()) else {
            return vec![];
        };
        let mut v: Vec<(String, Job, Outcome)> = rd
            .filter_map(|d| {
                let d = d.ok()?.path();
                let o: Outcome = read_json(&d.join("result.json"))?;
                if o.followed || d.join("seen").exists() || now.saturating_sub(o.finished) > KEEP_MS
                {
                    return None;
                }
                let j: Job = read_json(&d.join("job.json"))?;
                Some((d.file_name()?.to_string_lossy().into_owned(), j, o))
            })
            .collect();
        v.sort_by_key(|(_, _, o)| o.finished);
        v
    }

    /// The newest job that still waits or runs and is `job`'s [`Job::twin`].
    fn live_twin(&self, job: &Job) -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = fs::read_dir(self.jobs_dir())
            .ok()?
            .filter_map(|d| Some(d.ok()?.path()))
            .collect();
        dirs.sort();
        dirs.into_iter().rev().find(|d| {
            !d.join("result.json").exists()
                && read_json::<Job>(&d.join("job.json")).is_some_and(|j| j.twin(job))
                && runner_alive(d)
        })
    }

    /// Removes jobs that ended, or whose runner is gone, more than a day ago.
    fn prune(&self, now: u64) {
        let Ok(rd) = fs::read_dir(self.jobs_dir()) else {
            return;
        };
        for d in rd.filter_map(|d| d.ok().map(|d| d.path())) {
            let old = |p: &Path| {
                fs::metadata(p)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .is_some_and(|t| now.saturating_sub(t.as_millis() as u64) > KEEP_MS)
            };
            let done = d.join("result.json");
            if (done.exists() && old(&done)) || (!done.exists() && !runner_alive(&d) && old(&d)) {
                let _ = fs::remove_dir_all(&d);
            }
        }
    }
}

/// What runs now, read once to judge any number of waiters.
struct Runs {
    all: Vec<Entry>,
    /// As [`Queue::exclusive`].
    exclusive: Option<Entry>,
}

impl Runs {
    /// Why `e`, with `ahead` of it in line, can't start; None when it can.
    fn hold(
        &self,
        e: &Entry,
        ahead: &[Entry],
        gate: &Gate,
        slots: impl FnOnce() -> Option<usize>,
    ) -> Option<Wait> {
        if let Some(Entry { label, pid, .. }) = &self.exclusive {
            return Some(Wait::Exclusive {
                label: label.clone(),
                pid: *pid,
            });
        }
        if ahead.iter().any(|w| w.exclusive) {
            return Some(Wait::Ahead(ahead.len()));
        }
        if e.exclusive {
            return None;
        }
        self.no_room(e, ahead, gate, slots().unwrap_or(1))
    }

    /// Why `e`, with `ahead` of it in line, can't start for lack of a slot or memory.
    fn no_room(&self, e: &Entry, ahead: &[Entry], gate: &Gate, slots: usize) -> Option<Wait> {
        let now = now_ms();
        let running = &self.all;
        let (lane_running, others): (Vec<&Entry>, Vec<&Entry>) =
            running.iter().partition(|r| r.lane);
        let turn = if e.in_lane(now) {
            let lane_ahead = ahead.iter().filter(|w| w.in_lane(now)).count();
            match sched::lane_turn(lane_ahead, lane_running.len()) {
                Turn::Full => {
                    return Some(Wait::Lane {
                        running: lane_running.len(),
                    });
                }
                t => t,
            }
        } else {
            let others: Vec<bool> = others.iter().map(|r| r.short(true, now)).collect();
            let short: Vec<bool> = ahead
                .iter()
                .filter(|w| !w.in_lane(now))
                .map(|w| w.short(false, now))
                .collect();
            let room = Room {
                slots,
                express: gate.express,
            };
            room.turn(&short, e.short(false, now), &others)
        };
        match turn {
            Turn::Ahead => return Some(Wait::Ahead(ahead.len())),
            Turn::Full => {
                return Some(Wait::Slots {
                    ahead: ahead.len(),
                    running: running.len(),
                });
            }
            Turn::Go => {}
        }
        if running.is_empty() {
            return None;
        }
        if let Some(free) = (gate.disk)().filter(|f| *f < gate.min_disk_gb) {
            return Some(Wait::Disk {
                free,
                floor: gate.min_disk_gb,
            });
        }
        if gate.min_free_gb <= 0.0 {
            return None;
        }
        let free = (gate.probe)()?.free_gb();
        (free < gate.min_free_gb).then_some(Wait::Memory {
            free,
            floor: gate.min_free_gb,
        })
    }
}

/// Locked first, then written aside and renamed into place, so a reader never sees half a file
/// or an unlocked one.
fn put(path: &Path, e: &Entry) -> io::Result<Held> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut f = File::create(&tmp)?;
    f.lock()?;
    f.write_all(&serde_json::to_vec(e)?)?;
    fs::rename(&tmp, path)?;
    Ok(Held {
        entry: e.clone(),
        path: path.into(),
        _lock: f,
    })
}

/// Entries sorted by file name. Files whose owner is gone are removed.
fn live(dir: &Path) -> Vec<Entry> {
    scan(dir).into_iter().map(|(e, _)| e).collect()
}

/// [`live`], saying of each entry whether its owner is alive or only its command's group.
fn scan(dir: &Path) -> Vec<(Entry, bool)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return vec![];
    };
    let mut paths: Vec<PathBuf> = rd
        .filter_map(|d| d.ok().map(|d| d.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|p| {
            loop {
                let mut f = File::open(&p).ok()?;
                // Shared, so that two readers never take each other for the owner.
                let owned = matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock));
                // Read whole first: `from_reader` on a file makes a system call per byte.
                let mut text = Vec::new();
                let _ = f.read_to_end(&mut text);
                let e = serde_json::from_slice::<Entry>(&text)
                    .ok()
                    .filter(|e| owned || e.group.is_some_and(group_alive));
                if let Some(e) = e {
                    return Some((e, owned));
                }
                // `put` may have replaced the file since it was opened, which unlocks the old
                // one; then the new one is read.
                let ino = |m: io::Result<fs::Metadata>| m.ok().map(|m| m.ino());
                if ino(f.metadata()) == ino(fs::metadata(&p)) {
                    let _ = fs::remove_file(&p);
                    return None;
                }
            }
        })
        .collect()
}

fn group_alive(pgid: u32) -> bool {
    let Ok(pgid) = i32::try_from(pgid) else {
        return false;
    };
    pgid > 0
        && (unsafe { libc::kill(-pgid, 0) } == 0
            || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Signals a command's process group, but never our own, which a call from inside a run is in.
fn signal_group(pgid: u32, sig: i32) {
    if let Ok(pgid) = i32::try_from(pgid)
        && pgid > 1
        && pgid != unsafe { libc::getpgrp() }
    {
        unsafe { libc::kill(-pgid, sig) };
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

pub fn default_slots(cores: usize) -> usize {
    (cores / 4).max(1)
}

/// Express slots by default: one, so short runs needn't wait behind long ones.
pub const DEFAULT_EXPRESS: usize = 1;

/// How many bytes at the end of the event log are read for a label's history: days of runs.
const HISTORY_BYTES: u64 = 8 << 20;

/// The heavy runs in the end of the event log, oldest first. Empty if there is no log.
fn history() -> History {
    let mut h = History::default();
    let Ok(mut f) = crate::events::path().and_then(File::open) else {
        return h;
    };
    let len = f.metadata().map_or(0, |m| m.len());
    if f.seek(SeekFrom::Start(len.saturating_sub(HISTORY_BYTES)))
        .is_err()
    {
        return h;
    }
    // A line at a time: read whole, it would stay in the runner's memory while it waits. The first
    // line may be cut; it doesn't parse and is skipped.
    let (mut lines, mut line) = (io::BufReader::new(f), vec![]);
    while lines.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        if String::from_utf8_lossy(&line).contains("\"heavy_run_ms\"")
            && let Ok(e) = serde_json::from_slice::<Event>(&line)
            && e.command == "heavy"
            && let (Some(label), Some(ms)) = (&e.label, e.heavy_run_ms)
        {
            h.push(label, ms);
        }
        line.clear();
    }
    h
}

/// Free memory, in GB, below which a second heavy run waits.
pub const DEFAULT_MIN_FREE_GB: f64 = 2.0;
/// Free disk, in GB, below which a second heavy run waits: builds died of ENOSPC near this.
pub const DEFAULT_MIN_DISK_GB: f64 = 3.0;

/// Free disk on the volume holding `path`, in GB.
fn disk_free_gb(path: &Path) -> Option<f64> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0)
        .then(|| st.f_bavail as f64 * st.f_frsize as f64 / (1u64 << 30) as f64)
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Args {
    #[command(subcommand)]
    sub: Option<Sub>,
    /// Shown by `reeve heavy ls` [default: the command]
    #[arg(long)]
    label: Option<String>,
    /// How many heavy commands may run at once, while no live count is set (`reeve heavy slots`)
    /// [default: auto, following the load]
    #[arg(long, env = "REEVE_HEAVY_SLOTS", value_parser = clap::value_parser!(u32).range(1..))]
    slots: Option<u32>,
    /// GB of memory that must be free for a run to start while another is going; 0 turns the
    /// check off. The first run always starts
    #[arg(
        long,
        env = "REEVE_HEAVY_MIN_FREE",
        value_name = "GB",
        default_value_t = DEFAULT_MIN_FREE_GB,
        value_parser = parse_gb
    )]
    min_free: f64,
    /// GB of disk that must be free for a run to start while another is going; 0 turns the check
    /// off. The first run always starts
    #[arg(
        long,
        env = "REEVE_HEAVY_MIN_DISK",
        value_name = "GB",
        default_value_t = DEFAULT_MIN_DISK_GB,
        value_parser = parse_gb
    )]
    min_disk: f64,
    /// Slots on top of --slots for runs expected to be short: three in four of the label's last
    /// few runs took at most 3 minutes. 0 turns them off
    #[arg(long, value_name = "N", env = "REEVE_HEAVY_EXPRESS", default_value_t = DEFAULT_EXPRESS)]
    express: usize,
    /// Run only while no other `reeve heavy` holds KEY, on any agent on this machine. For a
    /// resource that can't be shared; prefer making runs independent (own database or port)
    #[arg(long, value_name = "KEY", value_parser = non_empty)]
    lock: Option<String>,
    /// Waiters with a higher priority get the next free slot first; a waiter moves up one level
    /// for every 30 minutes it has waited
    #[arg(long, value_enum, default_value_t)]
    priority: Priority,
    /// Run alone, e.g. a game run: every other heavy run's command is paused (SIGSTOP) until
    /// this one ends, and new ones wait. It needs no free slot and waits only for another
    /// exclusive run (and --lock). Paused time doesn't count against a run's --timeout
    #[arg(long)]
    exclusive: bool,
    /// Longest the command may run once it has a slot (e.g. 45m, 90s). At the limit its process
    /// group is stopped and reeve heavy exits 124. Start visual/e2e runs narrow rather than
    /// raising this; prefer a large value to `none`, which removes the limit
    #[arg(
        long,
        env = "REEVE_HEAVY_TIMEOUT",
        value_name = "DURATION",
        default_value = DEFAULT_TIMEOUT,
        value_parser = parse_limit
    )]
    timeout: Limit,
    #[arg(last = true)]
    cmd: Vec<String>,
}

/// Longest successful heavy run in the event history was 22 min, so nothing that worked is cut.
pub const DEFAULT_TIMEOUT: &str = "30m";

/// A time limit; None is `none`.
type Limit = Option<Duration>;

fn parse_limit(s: &str) -> Result<Limit, String> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let n: u64 = n
        .parse()
        .map_err(|_| format!("`{s}` is not a duration like 45m, 90s or 2h, or `none`"))?;
    let ms = match unit {
        "ms" => n,
        "s" => n.saturating_mul(1000),
        "m" => n.saturating_mul(60_000),
        "h" => n.saturating_mul(3_600_000),
        _ => {
            return Err(format!(
                "`{s}` needs a unit: ms, s, m or h (e.g. 45m), or `none`"
            ));
        }
    };
    if ms == 0 {
        return Err("the limit can't be zero; use `none` for no limit".into());
    }
    Ok(Some(Duration::from_millis(ms)))
}

fn parse_gb(s: &str) -> Result<f64, String> {
    let s = s.trim();
    let n = s.strip_suffix(['G', 'g']).unwrap_or(s);
    match n.parse::<f64>() {
        Ok(gb) if gb.is_finite() && gb >= 0.0 => Ok(gb),
        _ => Err(format!("`{s}` is not a number of GB like 2 or 1.5")),
    }
}

fn show_limit(ms: u64) -> String {
    match ms {
        m if m % 3_600_000 == 0 => format!("{}h", m / 3_600_000),
        m if m % 60_000 == 0 => format!("{}m", m / 60_000),
        m if m % 1000 == 0 => format!("{}s", m / 1000),
        m => format!("{m}ms"),
    }
}

fn non_empty(s: &str) -> Result<String, String> {
    if s.is_empty() {
        Err("the key can't be empty".into())
    } else {
        Ok(s.into())
    }
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Show who runs and who waits, in order, why each waits, and jobs that ended unwatched
    Ls,
    /// Print a job's output as it comes and exit with its code, also once it has ended
    Follow {
        /// The job's id, from `reeve heavy ls` or the line its caller printed
        id: String,
    },
    /// Stop a run or take a waiter out of the queue, by the pid `reeve heavy ls` shows
    Stop { pid: u32 },
    /// Show or set the live slot count, which every waiter reads on each check and which wins
    /// over --slots and REEVE_HEAVY_SLOTS: N, `auto` (follow the load) or `clear`
    Slots {
        /// N, `auto` or `clear`; without it, shows the count and who runs and waits
        value: Option<String>,
        /// Fewest slots auto mode goes down to
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        min: u32,
        /// Most slots auto mode goes up to [default: half the cores]
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        max: Option<u32>,
    },
    /// The detached runner a caller starts; not for direct use
    #[command(name = "__run", hide = true)]
    Runner { dir: PathBuf },
}

/// What a caller hands its runner, in `jobs/ID/job.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Job {
    cmd: Vec<String>,
    label: String,
    /// The event log's label: the `--label`, else only the program's name.
    ev_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock: Option<String>,
    #[serde(default)]
    slots: Option<usize>,
    #[serde(default)]
    express: usize,
    min_free_gb: f64,
    #[serde(default)]
    min_disk_gb: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit_ms: Option<u64>,
    cwd: String,
    #[serde(default, skip_serializing_if = "Priority::is_normal")]
    priority: Priority,
    #[serde(default)]
    exclusive: bool,
    /// The working tree's state when it was submitted (see [`tree`]); missing outside git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree: Option<String>,
}

impl Job {
    /// What it must find before it starts, with `on`'s ways to look at the machine.
    fn gate<'a>(&self, on: &Gate<'a>) -> Gate<'a> {
        Gate {
            slots: self.slots,
            express: self.express,
            min_free_gb: self.min_free_gb,
            min_disk_gb: self.min_disk_gb,
            ..*on
        }
    }

    /// The same command, with the same label, in the same unchanged tree: its run would show
    /// nothing a new one wouldn't.
    fn twin(&self, other: &Job) -> bool {
        self.tree.is_some()
            && (&self.cmd, &self.label, &self.cwd, &self.tree)
                == (&other.cmd, &other.label, &other.cwd, &other.tree)
    }
}

/// HEAD, what `git status` lists and when each listed path last changed, hashed: any commit, edit,
/// new or removed file changes it. None outside a git repository.
fn tree(cwd: &str) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let o = Command::new("git")
        .args(["status", "--porcelain=v2", "--branch", "-z"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    o.stdout.hash(&mut h);
    for rec in o.stdout.split(|&b| b == 0) {
        // The path is the last field: after 8 spaces for a changed entry, 9 for a rename, 10 for
        // a conflict, 1 for an untracked one.
        let fields = match rec.first() {
            Some(b'1') => 9,
            Some(b'2') => 10,
            Some(b'u') => 11,
            Some(b'?') => 2,
            _ => continue,
        };
        if let Some(path) = rec.splitn(fields, |&b| b == b' ').nth(fields - 1) {
            let path = Path::new(cwd).join(String::from_utf8_lossy(path).as_ref());
            fs::symlink_metadata(path)
                .ok()
                .map(|m| (m.mtime(), m.mtime_nsec()))
                .hash(&mut h);
        }
    }
    Some(format!("{:016x}", h.finish()))
}

/// How a detached job ended, in `jobs/ID/result.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Outcome {
    code: i32,
    finished: u64,
    /// Whether a caller was following it when it ended.
    followed: bool,
}

fn read_json<T: serde::de::DeserializeOwned>(p: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(p).ok()?).ok()
}

fn write_json<T: Serialize>(p: &Path, v: &T) -> io::Result<()> {
    let tmp = p.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(v)?)?;
    fs::rename(tmp, p)
}

/// Whether a job's runner still holds `runner.lock`.
fn runner_alive(dir: &Path) -> bool {
    File::open(dir.join("runner.lock"))
        .is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
}

pub fn main(
    args: Args,
    ev: &mut Event,
    worker: impl FnOnce() -> Option<String>,
) -> io::Result<i32> {
    let q = Queue::at(Queue::default_root());
    // Resumes whatever an exclusive run that died left paused.
    let _ = q.reconcile();
    match args.sub {
        Some(Sub::Ls) => {
            let now = now_ms();
            let (running, waiting, lock_waiting) = (q.running(), q.waiting(), q.lock_waiting());
            let holder = q.exclusive();
            let why = |pid| match (&holder, running.iter().find(|e| e.pid == pid)) {
                (Some(x), Some(e)) if q.is_paused(e) => Some(format!(
                    "paused for exclusive run {} (pid {})",
                    x.label, x.pid
                )),
                _ => q.why(pid),
            };
            print!(
                "{}",
                ls(
                    &running,
                    &waiting,
                    &lock_waiting,
                    &why,
                    &q.unseen(now),
                    &q.jobs_dir(),
                    now
                )
            );
            return Ok(0);
        }
        Some(Sub::Follow { id }) => {
            if !msg_safe(&id) || !q.jobs_dir().join(&id).join("job.json").exists() {
                return Err(io::Error::other(format!(
                    "no heavy job {id}; see `reeve heavy ls`"
                )));
            }
            return follow(&q.jobs_dir().join(&id), None, None);
        }
        Some(Sub::Stop { pid }) => {
            let running = q.running();
            let all = [running.clone(), q.waiting(), q.lock_waiting()].concat();
            let Some(e) = all.iter().find(|e| e.pid == pid) else {
                return Err(io::Error::other(format!(
                    "no heavy run or waiter with pid {pid}; see `reeve heavy ls`"
                )));
            };
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            ev.label = Some(e.label.clone());
            ev.worker = worker();
            let what = if running.contains(e) {
                format!(
                    "{} of its run is lost",
                    age(now_ms().saturating_sub(e.since))
                )
            } else {
                "its place in the queue is lost".into()
            };
            let instead = e.job.as_ref().map_or_else(String::new, |id| {
                format!("; to wait for a job instead of stopping it, `reeve heavy follow {id}`")
            });
            println!("stopping {} (pid {pid}): {what}{instead}", e.label);
            return Ok(0);
        }
        Some(Sub::Slots { value, min, max }) => {
            let fallback = args
                .slots
                .map_or_else(|| default_slots(cores()), |n| n as usize);
            let max = max.map_or(cores().max(min as usize), |m| m as usize);
            set_slots(&q, value.as_deref(), fallback, min as usize, max)?;
            match (slots::read(&q.root), args.slots) {
                (Some(live), _) => println!("{}", live.describe()),
                (None, Some(n)) => println!(
                    "slots: {n} (--slots or REEVE_HEAVY_SLOTS; each waiter keeps the count it \
                     started with until one is set with `reeve heavy slots N|auto`)"
                ),
                (None, None) => {
                    println!("slots: auto, from the next run (`reeve heavy slots N` fixes it)")
                }
            }
            let now = now_ms();
            let why = |pid| q.why(pid);
            print!(
                "{}",
                ls(
                    &q.running(),
                    &q.waiting(),
                    &q.lock_waiting(),
                    &why,
                    &[],
                    &q.jobs_dir(),
                    now
                )
            );
            return Ok(0);
        }
        Some(Sub::Runner { dir }) => {
            ev.skip = true;
            return runner(&q, &dir, worker);
        }
        None => {}
    }
    if args.cmd.is_empty() {
        return Err(io::Error::other(
            "nothing to run: reeve heavy [--label L] -- <command...>",
        ));
    }
    let slots = args.slots.map(|n| n as usize);
    // Without a label only the program's name is logged, not its arguments.
    let ev_label = args.label.clone().unwrap_or_else(|| {
        Path::new(&args.cmd[0])
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    });
    ev.label = Some(ev_label.clone());
    let label = args
        .label
        .unwrap_or_else(|| args.cmd.join(" ").chars().take(40).collect());
    if std::env::var_os(ENV).is_some_and(|v| !v.is_empty()) {
        nested(&args.cmd, ev);
    }
    // In a terminal's foreground job the command runs right here and shares our process group,
    // so Ctrl-C, Ctrl-Z and reads from the terminal work as usual. Elsewhere (agents) a detached
    // runner owns it, and the command gets its own group, killed when it ends so no test workers
    // outlive it.
    let interactive = unsafe { libc::isatty(0) == 1 && libc::tcgetpgrp(0) == libc::getpgrp() };
    let disk = || disk_free_gb(&q.root);
    let gate = Gate {
        slots,
        express: args.express,
        min_free_gb: args.min_free,
        probe: &mem::probe,
        load: &slots::sample,
        min_disk_gb: args.min_disk,
        disk: &disk,
    };
    if interactive {
        let me = Entry {
            priority: args.priority,
            exclusive: args.exclusive,
            ..entry(std::process::id(), label, args.lock.clone(), None)
        };
        return run(&q, me, &args.cmd, &gate, args.timeout, true, ev);
    }
    let job = Job {
        cmd: args.cmd,
        label,
        ev_label,
        lock: args.lock,
        slots,
        express: args.express,
        min_free_gb: args.min_free,
        min_disk_gb: args.min_disk,
        limit_ms: args.timeout.map(|l| l.as_millis() as u64),
        tree: tree(&cwd()),
        cwd: cwd(),
        priority: args.priority,
        exclusive: args.exclusive,
    };
    // The runner logs the run's event, whether or not anyone still follows it.
    ev.skip = true;
    if let Some(dir) = q.live_twin(&job) {
        let id = dir.file_name().unwrap_or_default().to_string_lossy();
        eprintln!(
            "reeve heavy: job {id} runs this command in this unchanged tree already; following it \
             instead of starting another (`reeve heavy stop PID` first to start afresh)"
        );
        return follow(&dir, Some(&job), None);
    }
    let (dir, watch) = submit(&q, &job)?;
    follow(&dir, Some(&job), Some(watch))
}

/// Sets the live slot count: a number, `auto` between `min` and `max` starting from `fallback`,
/// or `clear` to drop it. Nothing given leaves it as it is.
fn set_slots(
    q: &Queue,
    value: Option<&str>,
    fallback: usize,
    min: usize,
    max: usize,
) -> io::Result<()> {
    let Some(v) = value else { return Ok(()) };
    let _lock = q.lock()?;
    let current = slots::read(&q.root).map_or(fallback, |l| l.slots);
    match v {
        "clear" => match fs::remove_file(slots::path(&q.root)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
        "auto" if min > max => Err(io::Error::other(format!(
            "--min {min} is above --max {max}"
        ))),
        "auto" => slots::write(&q.root, &slots::Live::auto(current, min, max, now_ms())),
        n => match n.parse::<usize>() {
            Ok(n) if n >= 1 => slots::write(
                &q.root,
                &slots::Live {
                    slots: n,
                    auto: None,
                },
            ),
            _ => Err(io::Error::other(format!(
                "`{n}` is not a slot count: give a number of at least 1, `auto` or `clear`"
            ))),
        },
    }
}

fn msg_safe(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

fn cwd() -> String {
    std::env::current_dir().map_or_else(|_| String::new(), |d| d.display().to_string())
}

fn entry(pid: u32, label: String, lock: Option<String>, job: Option<String>) -> Entry {
    Entry {
        pid,
        group: None,
        label,
        cwd: cwd(),
        since: now_ms(),
        lock,
        limit_ms: None,
        job,
        worker: None,
        expect: None,
        priority: Priority::Normal,
        exclusive: false,
        ending: false,
        lane: false,
    }
}

/// Inside another `reeve heavy`'s command: replaces itself with the command, which doesn't come
/// back, so this run is logged now, without an exit code.
fn nested(cmd: &[String], ev: &mut Event) -> ! {
    ev.ms = crate::events::now_ms().saturating_sub(ev.ts);
    crate::events::log(ev);
    let err = Command::new(&cmd[0]).args(&cmd[1..]).env(ENV, "1").exec();
    eprintln!("reeve heavy: could not start {}: {err}", cmd[0]);
    std::process::exit(127);
}

/// Writes the job's dir and starts its runner outside the caller's session and process tree:
/// what kills the caller's process group or descendants doesn't reach it.
fn submit(q: &Queue, job: &Job) -> io::Result<(PathBuf, File)> {
    let now = now_ms();
    q.prune(now);
    let id = format!("{now}-{}", std::process::id());
    let dir = q.jobs_dir().join(&id);
    fs::create_dir_all(&dir)?;
    write_json(&dir.join("job.json"), job)?;
    // Held from before the runner starts, so a job that ends at once still counts as followed.
    let watch = watch_lock(&dir)?;
    let log = |name| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))
    };
    let (out, err) = (log("out.log")?, log("err.log")?);
    let mut c = Command::new(std::env::current_exe()?);
    c.args(["heavy", "__run"])
        .arg(&dir)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    detach(&mut c)?;
    Ok((dir, watch))
}

/// Starts `c` in a session of its own, as a grandchild, so it isn't a descendant anything walks
/// down to.
pub fn detach(c: &mut Command) -> io::Result<()> {
    unsafe {
        c.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    c.spawn()?.wait().map(|_| ())
}

/// The detached runner: waits for the job's turn, runs it, and records how it ended. It logs the
/// run's event, and if nobody was following when it ended, tells the worker that started it.
/// The worker is looked up here, not by the caller, as that can mean asking the agent CLI; the
/// runner has the caller's environment to look it up from.
fn runner(q: &Queue, dir: &Path, worker: impl FnOnce() -> Option<String>) -> io::Result<i32> {
    let job: Job = read_json(&dir.join("job.json"))
        .ok_or_else(|| io::Error::other(format!("no job in {}", dir.display())))?;
    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut alive = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("runner.lock"))?;
    alive.lock()?;
    alive.set_len(0)?;
    alive.write_all(std::process::id().to_string().as_bytes())?;
    let mut ev = Event::start("heavy");
    ev.label = Some(job.ev_label.clone());
    let disk = || disk_free_gb(&q.root);
    let gate = Gate {
        slots: job.slots,
        express: job.express,
        min_free_gb: job.min_free_gb,
        probe: &mem::probe,
        load: &slots::sample,
        min_disk_gb: job.min_disk_gb,
        disk: &disk,
    };
    // Looked up before the run, in this detached runner, so the caller never waits on it and
    // `reeve watch` can tell the worker waits on its own job.
    let worker = worker();
    let me = Entry {
        worker: worker.clone(),
        priority: job.priority,
        exclusive: job.exclusive,
        ..entry(
            std::process::id(),
            job.label.clone(),
            job.lock.clone(),
            Some(id.clone()),
        )
    };
    let limit = job.limit_ms.map(Duration::from_millis);
    let code = run(q, me, &job.cmd, &gate, limit, false, &mut ev).unwrap_or_else(|err| {
        eprintln!("reeve heavy: {err}");
        1
    });
    let followed = File::open(dir.join("follow.lock"))
        .is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)));
    let worker = if followed { None } else { worker };
    ev.heavy_unfollowed = (!followed).then_some(true);
    ev.worker = worker.clone();
    ev.finish(code, None);
    crate::events::log(&ev);
    let finished = now_ms();
    write_json(
        &dir.join("result.json"),
        &Outcome {
            code,
            finished,
            followed,
        },
    )?;
    // A parked worker hears of its jobs when it comes back, which a message now would do too soon.
    let parked = |w: &str| {
        crate::workers::Registry::default_dir()
            .is_ok_and(|d| crate::park::reports(&crate::workers::Registry::at(d), w, &q.root, &id))
    };
    if let Some(w) = worker.as_ref().filter(|w| !parked(w)) {
        tell(w, &id, &job, code);
    }
    // Its worker may be parked, and wait for this to come back.
    crate::push::quietly();
    Ok(code)
}

/// A line in the worker's inbox: the caller that would have reported this is gone.
fn tell(worker: &str, id: &str, job: &Job, code: i32) {
    let body = format!(
        "reeve heavy: {} ended with exit {code} after its caller stopped following it; \
         `reeve heavy follow {id}` prints its output",
        job.label
    );
    if let Err(err) = crate::inbox::note(worker, &body) {
        eprintln!("reeve heavy: could not tell {worker}: {err}");
    }
}

/// Copies a job's output to this process's stdout and stderr as it comes, and exits with the
/// job's code. SIGINT is passed on to the runner (which stops the job); SIGTERM and SIGHUP only
/// stop the following, and the job runs on: those are what reaps a background task.
fn follow(dir: &Path, job: Option<&Job>, watch: Option<File>) -> io::Result<i32> {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _watch = match watch {
        Some(w) => w,
        None => watch_lock(dir)?,
    };
    if dir.join("result.json").exists() {
        let _ = File::create(dir.join("seen"));
    }
    let mut out = Tail::open(&dir.join("out.log"));
    let mut err = Tail::open(&dir.join("err.log"));
    let started = Instant::now();
    let mut runner_pid: Option<i32> = None;
    let mut forwarded = false;
    let bell = Bell::new()?;
    bell.on_signal();
    // Rings when the runner lets go of its lock, which it holds for as long as it lives.
    let mut ended: Option<Pending> = None;
    let mut pause = OUTPUT;
    loop {
        let more = out.pump(&mut io::stdout()) | err.pump(&mut io::stderr());
        if let Some(o) = read_json::<Outcome>(&dir.join("result.json")) {
            out.pump(&mut io::stdout());
            err.pump(&mut io::stderr());
            return Ok(o.code);
        }
        runner_pid = runner_pid.or_else(|| {
            fs::read_to_string(dir.join("runner.lock"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
        });
        match stopped() {
            Some(libc::SIGINT) => {
                if let (false, Some(pid)) = (forwarded, runner_pid) {
                    unsafe { libc::kill(pid, libc::SIGINT) };
                    forwarded = true;
                }
            }
            Some(sig) => {
                let label = job.map_or_else(String::new, |j| format!("{} ", j.label));
                eprintln!(
                    "reeve heavy: stopped following; job {label}{id} keeps its place and runs. \
                     `reeve heavy ls` shows it and how it ends, `reeve heavy follow {id}` prints \
                     its output and exit code, `reeve heavy stop PID` stops it"
                );
                return Ok(128 + sig);
            }
            None => {}
        }
        let up = runner_pid.is_some() || started.elapsed() < RUNNER_START;
        // Once `ended` has the lock, `runner_alive` would take this very process for the runner.
        let gone = match &ended {
            Some(e) => e.held(),
            None => runner_pid.is_some() && !runner_alive(dir),
        };
        if !up || gone {
            if let Some(o) = read_json::<Outcome>(&dir.join("result.json")) {
                out.pump(&mut io::stdout());
                err.pump(&mut io::stderr());
                return Ok(o.code);
            }
            eprintln!(
                "reeve heavy: the runner of job {id} is gone without a result; its output is in {}",
                dir.display()
            );
            return Ok(1);
        }
        if ended.is_none() && runner_pid.is_some() {
            ended = Some(bell.lock(File::open(dir.join("runner.lock"))?, true)?);
        }
        pause = if more || ended.is_none() {
            OUTPUT
        } else {
            (pause * 2).min(FOLLOW)
        };
        bell.wait(pause);
    }
}

/// Taken by whoever follows a job, so its runner can tell at the end whether anyone still does.
/// A second follower of the same job reads along without it.
fn watch_lock(dir: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("follow.lock"))?;
    let _ = f.try_lock();
    Ok(f)
}

/// Reads a growing file from where it last stopped.
struct Tail {
    file: Option<File>,
    path: PathBuf,
    at: u64,
}

impl Tail {
    fn open(path: &Path) -> Tail {
        Tail {
            file: None,
            path: path.into(),
            at: 0,
        }
    }

    /// Says whether there was anything new.
    fn pump(&mut self, to: &mut impl Write) -> bool {
        if self.file.is_none() {
            self.file = File::open(&self.path).ok();
        }
        let Some(f) = &mut self.file else {
            return false;
        };
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(self.at)).is_ok() && f.read_to_end(&mut buf).is_ok() {
            self.at += buf.len() as u64;
            // A reader that went away (a closed pipe) doesn't stop the job.
            let _ = to.write_all(&buf).and_then(|_| to.flush());
        }
        !buf.is_empty()
    }
}

static STOP: AtomicI32 = AtomicI32::new(0);
static HITS: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    STOP.store(sig, Ordering::SeqCst);
    HITS.fetch_add(1, Ordering::SeqCst);
    bell::signalled();
}

fn stopped() -> Option<i32> {
    Some(STOP.load(Ordering::SeqCst)).filter(|&s| s != 0)
}

/// Sleeps for `d`, or until a signal comes: `poll` returns on one, where `thread::sleep` sleeps on.
fn nap(d: Duration) {
    if stopped().is_none() {
        unsafe { libc::poll(std::ptr::null_mut(), 0, d.as_millis() as libc::c_int) };
    }
}

/// Waits for the lock and a slot, then runs the command: in a terminal (`interactive`) in our
/// own process group, else in one of its own.
fn run(
    q: &Queue,
    me: Entry,
    cmd: &[String],
    gate: &Gate,
    limit: Limit,
    interactive: bool,
    ev: &mut Event,
) -> io::Result<i32> {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
    let queued = Instant::now();
    // A job's runner sleeps while it waits; a run in a terminal, of which there are few, polls,
    // and so does one whose state dir can't hold a pipe.
    let bell = me.job.as_ref().and_then(|id| Bell::at(&q.bell(id)).ok());
    if let Some(b) = &bell {
        b.on_signal();
    }
    // The key comes first, so that runs waiting for it don't hold slots others could use. It is
    // released when `_key` drops, on every way out of here.
    let key = match &me.lock {
        Some(k) => match take_lock(q, k, &me, bell.as_ref(), interactive)? {
            Some(held) => Some(held),
            None => {
                ev.heavy_wait_ms = Some(queued.elapsed().as_millis() as u64);
                return Ok(128 + stopped().unwrap_or(0));
            }
        },
        None => None,
    };
    let me = Entry {
        expect: ev.label.as_deref().and_then(|l| history().expect(l)),
        ..me
    };
    let mut ticket = q.enqueue(&me)?;
    let mut lead: Option<Pending> = None;
    let mut slot = loop {
        if let Some(sig) = stopped() {
            ev.heavy_wait_ms = Some(queued.elapsed().as_millis() as u64);
            q.drop(ticket);
            return Ok(128 + sig);
        }
        let seen = q.stamp();
        match q.try_claim(&mut ticket, gate)? {
            Claim::Slot(slot) => {
                ev.heavy_wait_ms = Some(queued.elapsed().as_millis() as u64);
                let _ = fs::remove_file(q.why_dir().join(me.pid.to_string()));
                break *slot;
            }
            Claim::Wait(w) => {
                // An agent sees this line only once the command is done; it is told once so that
                // the next call goes better.
                let hint = match q.why(me.pid) {
                    None if !interactive => BACKGROUND_HINT,
                    _ => "",
                };
                if q.say_why(me.pid, &w) {
                    eprintln!("reeve heavy: {w}{hint}");
                }
            }
        }
        if let Some(bell) = &bell {
            if lead.is_none() {
                lead = Some(bell.lock(File::create(q.root.join("leader.lock"))?, false)?);
            }
            if let Some(lead) = &lead {
                q.await_turn(me.pid, gate, bell, lead)?;
            }
            continue;
        }
        let checked = Instant::now();
        while checked.elapsed() < RECHECK {
            nap(POLL);
            if stopped().is_some() || q.stamp() != seen {
                break;
            }
        }
    };
    // Someone else leads the line from here on.
    drop((lead, bell));
    if let Some(id) = &me.job {
        let _ = fs::remove_file(q.bell(id));
    }
    if let Some(sig) = stopped() {
        q.drop(slot);
        return Ok(128 + sig);
    }
    // An exclusive run pauses the others before its command starts.
    if let Err(err) = q.reconcile() {
        eprintln!("reeve heavy: could not pause or resume other runs: {err}");
    }
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).env(ENV, "1");
    if !interactive {
        c.process_group(0);
        if let Some(key) = &key {
            key.inherit();
        }
        // A run nobody waits on yields the CPU to the others and to the terminal; on macOS it also
        // gets background QoS, as under `taskpolicy -b`, which keeps the UI responsive.
        if slot.entry.priority == Priority::Low {
            unsafe {
                c.pre_exec(|| {
                    libc::nice(LOW_NICE);
                    #[cfg(target_os = "macos")]
                    libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, libc::PRIO_DARWIN_BG);
                    Ok(())
                });
            }
        }
    }
    let mut child = match c.spawn() {
        Ok(child) => child,
        Err(err) => {
            q.drop(slot);
            eprintln!("reeve heavy: could not start {}: {err}", cmd[0]);
            return Ok(127);
        }
    };
    let entry = Entry {
        group: (!interactive).then(|| child.id()),
        since: now_ms(),
        limit_ms: limit.map(|l| l.as_millis() as u64),
        ..slot.entry.clone()
    };
    if let Err(err) = q.update(&mut slot, entry) {
        eprintln!("reeve heavy: could not record the command's group: {err}");
    }
    let target = if interactive {
        child.id() as i32
    } else {
        -(child.id() as i32)
    };
    let (status, timed_out, ran) = wait(q, &mut slot, &mut child, target, limit);
    ev.heavy_run_ms = Some(ran.as_millis() as u64);
    if let Some(l) = limit {
        ev.heavy_limit_ms = Some(l.as_millis() as u64);
        ev.timed_out = timed_out.then_some(true);
    }
    if !interactive {
        let _ = q.release(&mut slot);
        kill_group(target);
    }
    q.drop(slot);
    if let (true, Some(l)) = (timed_out, limit) {
        eprintln!(
            "reeve heavy: hit the time limit of {} and stopped the command; narrow the run \
             (only the affected suite or spec) or pass --timeout DURATION|none",
            show_limit(l.as_millis() as u64)
        );
        if stopped().is_none() {
            return Ok(124);
        }
    }
    Ok(stopped().map_or_else(|| code(status), |sig| 128 + sig))
}

/// Waits for the lock on `key`, saying who holds it. None if a signal came first.
fn take_lock(
    q: &Queue,
    key: &str,
    me: &Entry,
    bell: Option<&Bell>,
    interactive: bool,
) -> io::Result<Option<KeyLock>> {
    let mut queued: Option<Pending> = None;
    let mut ticket = None;
    let mut said: Option<Option<u32>> = None;
    loop {
        if stopped().is_some() {
            ticket.into_iter().for_each(|t| q.drop(t));
            return Ok(None);
        }
        let got = match queued.as_ref().and_then(Pending::take) {
            Some(f) => Ok(KeyLock::taken(f, me)?),
            None => q.try_lock(key, me)?,
        };
        match got {
            Ok(held) => {
                ticket.into_iter().for_each(|t| q.drop(t));
                return Ok(Some(held));
            }
            Err(holder) => {
                if ticket.is_none() {
                    ticket = Some(q.wait_for_lock(me)?);
                }
                let who = holder.as_ref().map(|h| h.pid);
                if said != Some(who) {
                    let hint = if interactive || said.is_some() {
                        ""
                    } else {
                        BACKGROUND_HINT
                    };
                    let by = holder.map_or_else(String::new, |h| {
                        format!(
                            ", held by {} (pid {}, {})",
                            h.label,
                            h.pid,
                            age(now_ms().saturating_sub(h.since))
                        )
                    });
                    eprintln!("reeve heavy: waiting for lock {key}{by}{hint}");
                    said = Some(who);
                }
            }
        }
        match bell {
            Some(bell) => {
                if queued.is_none() {
                    queued = Some(bell.lock(q.key_file(key)?, false)?);
                }
                bell.wait(ASLEEP);
            }
            None => nap(POLL),
        }
    }
}

/// Waits for the command, passing on any signal reeve heavy gets. It is killed if it hasn't
/// stopped after `GRACE`, or at once on a second signal. Once it has run for `limit` it is
/// stopped the same way as if signalled; the flag says that happened. Time paused for an
/// exclusive run counts neither towards the limit nor in the run time returned.
fn wait(
    q: &Queue,
    slot: &mut Held,
    child: &mut Child,
    target: i32,
    limit: Limit,
) -> (ExitStatus, bool, Duration) {
    let mut forwarded = None;
    let mut deadline = None;
    let mut timed_out = false;
    let mut ran = Duration::ZERO;
    let (mut last, mut check) = (Instant::now(), Instant::now());
    loop {
        let now = Instant::now();
        if !q.is_paused(&slot.entry) {
            ran += now - last;
        }
        last = now;
        if let Ok(Some(status)) = child.try_wait() {
            return (status, timed_out, ran);
        }
        if now >= check {
            let _ = q.reconcile();
            check = now + POLL;
        }
        let mut send = |sig| {
            unsafe { libc::kill(target, sig) };
            let _ = q.release(slot);
        };
        if !timed_out && limit.is_some_and(|l| ran >= l) {
            timed_out = true;
            send(libc::SIGTERM);
            deadline.get_or_insert(Instant::now() + GRACE);
        }
        if let Some(sig) = stopped().filter(|&s| forwarded != Some(s)) {
            forwarded = Some(sig);
            send(sig);
            deadline.get_or_insert(Instant::now() + GRACE);
        }
        if deadline.is_some_and(|d| Instant::now() > d) || HITS.load(Ordering::SeqCst) > 1 {
            unsafe { libc::kill(target, libc::SIGKILL) };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whatever the command left running in its group (test workers, watchers) goes with it.
fn kill_group(target: i32) {
    if unsafe { libc::kill(target, libc::SIGTERM) } != 0 {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { libc::kill(target, 0) } == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe { libc::kill(target, libc::SIGKILL) };
}

fn code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

fn ls(
    running: &[Entry],
    waiting: &[Entry],
    lock_waiting: &[Entry],
    why: &dyn Fn(u32) -> Option<String>,
    unseen: &[(String, Job, Outcome)],
    jobs: &Path,
    now: u64,
) -> String {
    let rows: Vec<(&str, &Entry)> = running
        .iter()
        .map(|e| ("running", e))
        .chain(waiting.iter().map(|e| ("waiting", e)))
        .chain(lock_waiting.iter().map(|e| ("waiting", e)))
        .collect();
    if rows.is_empty() && unseen.is_empty() {
        return "no heavy commands\n".into();
    }
    let width = rows
        .iter()
        .map(|(_, e)| e.label.chars().count())
        .chain(unseen.iter().map(|(_, j, _)| j.label.chars().count()))
        .max()
        .unwrap_or(0);
    let mut s: String = rows
        .iter()
        .map(|(state, e)| {
            let paused = why(e.pid).filter(|w| *state == "running" && w.starts_with("paused "));
            let state = if paused.is_some() { "paused" } else { *state };
            // A run that is in the lock list waits for its key; any other with a key holds it.
            let in_lock_list = lock_waiting.contains(e);
            let lock = match &e.lock {
                Some(k) if in_lock_list => format!("  waits for lock {k}"),
                Some(k) => format!("  holds lock {k}"),
                None => String::new(),
            };
            let limit = match e.limit_ms {
                _ if state == "waiting" => String::new(),
                Some(ms) => format!("  limit {}", show_limit(ms)),
                None => "  no limit".into(),
            };
            let reason = match state {
                "waiting" if !in_lock_list => why(e.pid)
                    .map(|w| format!("  waits for {}", w.trim_start_matches("waiting for ")))
                    .unwrap_or_default(),
                _ => paused.map(|w| format!("  {w}")).unwrap_or_default(),
            };
            let exclusive = if e.exclusive { "  exclusive" } else { "" };
            let priority = match (state, e.aged(now)) {
                ("waiting", p) if p != e.priority => {
                    format!("  priority {p} (from {})", e.priority)
                }
                _ if e.priority.is_normal() => String::new(),
                _ => format!("  priority {}", e.priority),
            };
            let expect = e
                .expect
                .as_ref()
                .map(|x| format!("  {x}"))
                .unwrap_or_default();
            format!(
                "{state:<7}  {:<width$}  pid {:<6}  {:>5}  {}\
                 {limit}{exclusive}{priority}{lock}{reason}{expect}\n",
                e.label,
                e.pid,
                age(now.saturating_sub(e.since)),
                e.cwd
            )
        })
        .collect();
    for (id, j, o) in unseen {
        s += &format!(
            "ended    {:<width$}  exit {:<5}  {:>5} ago  {}  unwatched: reeve heavy follow {id}  ({})\n",
            j.label,
            o.code,
            age(now.saturating_sub(o.finished)),
            j.cwd,
            jobs.join(id).display()
        );
    }
    s
}

fn age(ms: u64) -> String {
    match ms / 1000 {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h{:02}m", s / 3600, s / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, label: &str, since: u64) -> Entry {
        Entry {
            pid,
            group: None,
            label: label.into(),
            cwd: "/w".into(),
            since,
            lock: None,
            limit_ms: None,
            job: None,
            worker: None,
            expect: None,
            priority: Priority::Normal,
            exclusive: false,
            ending: false,
            lane: false,
        }
    }

    /// An entry whose label's last runs all took `ms`.
    fn expecting(pid: u32, label: &str, since: u64, ms: u64) -> Entry {
        Entry {
            expect: Some(Expect {
                ms,
                runs: 5,
                word: None,
            }),
            ..entry(pid, label, since)
        }
    }

    fn job(label: &str) -> Job {
        Job {
            cmd: vec!["cargo".into()],
            label: label.into(),
            ev_label: "cargo".into(),
            lock: None,
            slots: Some(1),
            express: 1,
            min_free_gb: 2.0,
            min_disk_gb: 0.0,
            limit_ms: None,
            cwd: "/w".into(),
            priority: Priority::Normal,
            exclusive: false,
            tree: None,
        }
    }

    fn labels(v: Vec<Entry>) -> Vec<String> {
        v.into_iter().map(|e| e.label).collect()
    }

    fn queue() -> (tempfile::TempDir, Queue) {
        let d = tempfile::tempdir().unwrap();
        let q = Queue::at(d.path());
        (d, q)
    }

    fn idle() -> slots::Sample {
        slots::Sample {
            ticks: Some([0, 0, 0, 1000]),
            load1: Some(0.0),
            cores: 10,
            free_gb: Some(16.0),
        }
    }

    fn gate(slots: usize) -> Gate<'static> {
        Gate {
            slots: Some(slots),
            express: 0,
            min_free_gb: 0.0,
            probe: &|| None,
            load: &idle,
            min_disk_gb: 0.0,
            disk: &|| None,
        }
    }

    fn slot(c: Claim) -> Held {
        match c {
            Claim::Slot(s) => *s,
            other => panic!("expected a slot, got {other:?}"),
        }
    }

    /// What a crashed owner leaves behind. Unlocking rather than dropping keeps a test thread
    /// that forks meanwhile (and so shares the file until it execs) from keeping the lock.
    fn crash(h: Held) {
        h._lock.unlock().unwrap();
    }

    fn count(dir: PathBuf) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "json")
            })
            .count()
    }

    #[test]
    fn a_free_slot_is_claimed_and_released() {
        let (_d, q) = queue();
        let mut t = q.enqueue(&entry(1, "build", 1)).unwrap();
        let s = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        assert!(q.waiting().is_empty());
        assert_eq!(labels(q.running()), ["build"]);
        q.drop(s);
        assert!(q.running().is_empty());
    }

    #[test]
    fn a_live_slot_count_wins_over_the_waiters_own_and_takes_effect_on_its_next_check() {
        let (_d, q) = queue();
        let mut holder = q.enqueue(&entry(1, "holder", 1)).unwrap();
        let _held = slot(q.try_claim(&mut holder, &gate(1)).unwrap());
        let mut t = q.enqueue(&entry(2, "next", 2)).unwrap();
        assert!(matches!(
            q.try_claim(&mut t, &gate(1)).unwrap(),
            Claim::Wait(_)
        ));
        set_slots(&q, Some("2"), 1, 1, 4).unwrap();
        let _next = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        // Lowered below what runs: nothing is stopped, and nothing more starts.
        set_slots(&q, Some("1"), 1, 1, 4).unwrap();
        assert_eq!(q.running().len(), 2);
        let mut u = q.enqueue(&entry(3, "third", 3)).unwrap();
        assert!(matches!(
            q.try_claim(&mut u, &gate(8)).unwrap(),
            Claim::Wait(_)
        ));
        set_slots(&q, Some("clear"), 1, 1, 4).unwrap();
        slot(q.try_claim(&mut u, &gate(8)).unwrap());
        assert!(set_slots(&q, Some("0"), 1, 1, 4).is_err());
        assert!(set_slots(&q, Some("auto"), 1, 5, 4).is_err());
    }

    #[test]
    fn in_auto_mode_a_waiter_steps_the_count_from_the_load() {
        let (_d, q) = queue();
        let mut holder = q.enqueue(&entry(1, "holder", 1)).unwrap();
        let _held = slot(q.try_claim(&mut holder, &gate(1)).unwrap());
        set_slots(&q, Some("auto"), 1, 1, 4).unwrap();
        // The first sample was taken long enough ago, at an idle machine's ticks.
        let mut live = slots::read(&q.root).unwrap();
        let a = live.auto.as_mut().unwrap();
        (a.ticks, a.sampled, a.changed) = (Some([0, 0, 0, 0]), 1, 1);
        slots::write(&q.root, &live).unwrap();
        let mut t = q.enqueue(&entry(2, "next", 2)).unwrap();
        slot(q.try_claim(&mut t, &gate(1)).unwrap());
        assert_eq!(slots::read(&q.root).unwrap().slots, 2);
    }

    #[test]
    fn with_every_slot_taken_the_first_waiter_waits() {
        let (_d, q) = queue();
        let mut holder = q.enqueue(&entry(1, "holder", 1)).unwrap();
        let _held = slot(q.try_claim(&mut holder, &gate(1)).unwrap());
        let mut t = q.enqueue(&entry(2, "next", 2)).unwrap();
        assert_eq!(
            q.try_claim(&mut t, &gate(1)).unwrap(),
            Claim::Wait(Wait::Slots {
                ahead: 0,
                running: 1
            })
        );
        slot(q.try_claim(&mut t, &gate(2)).unwrap());
    }

    #[test]
    fn the_stamp_moves_when_a_run_starts_or_ends_a_waiter_joins_or_the_count_is_set() {
        let (_d, q) = queue();
        let mut last = q.stamp();
        let mut moved = |what: &str| {
            let now = q.stamp();
            assert_ne!(last, now, "{what}");
            last = now;
            // Some filesystems' clocks tick only every 10 ms.
            std::thread::sleep(Duration::from_millis(20));
        };
        std::thread::sleep(Duration::from_millis(20));
        let mut t = q.enqueue(&entry(1, "a", 1)).unwrap();
        moved("a waiter joined");
        let run = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        moved("a run started");
        q.drop(run);
        moved("a run ended");
        set_slots(&q, Some("3"), 1, 1, 1).unwrap();
        moved("the live count was set");
        assert_eq!(q.stamp(), q.stamp());
    }

    #[test]
    fn a_run_expected_to_be_short_takes_the_express_slot_past_a_long_waiter() {
        let (_d, q) = queue();
        let g = Gate {
            express: 1,
            ..gate(1)
        };
        let mut long = q.enqueue(&expecting(1, "e2e", 1, 900_000)).unwrap();
        let _long = slot(q.try_claim(&mut long, &g).unwrap());
        let mut next = q.enqueue(&entry(2, "build", 2)).unwrap();
        let mut quick = q.enqueue(&expecting(3, "fmt", 3, 5_000)).unwrap();
        assert_eq!(
            q.try_claim(&mut next, &g).unwrap(),
            Claim::Wait(Wait::Slots {
                ahead: 0,
                running: 1
            })
        );
        let _quick = slot(q.try_claim(&mut quick, &g).unwrap());
        assert_eq!(labels(q.running()), ["e2e", "fmt"]);
        // The express slot is taken now, and a second short run waits.
        let mut again = q.enqueue(&expecting(4, "fmt", 4, 5_000)).unwrap();
        assert_eq!(
            q.try_claim(&mut again, &g).unwrap(),
            Claim::Wait(Wait::Slots {
                ahead: 1,
                running: 2
            })
        );
        // Without express slots it waits its turn, as before.
        assert_eq!(
            q.try_claim(&mut again, &gate(1)).unwrap(),
            Claim::Wait(Wait::Slots {
                ahead: 1,
                running: 2
            })
        );
    }

    #[test]
    fn a_short_waiter_gets_the_express_slot_when_runs_exceed_the_live_count() {
        let (_d, q) = queue();
        let g = Gate {
            express: 1,
            ..gate(3)
        };
        let _running: Vec<Held> = (1..=3)
            .map(|pid| {
                let mut t = q
                    .enqueue(&expecting(pid, "e2e", pid.into(), 900_000))
                    .unwrap();
                slot(q.try_claim(&mut t, &g).unwrap())
            })
            .collect();
        set_slots(&q, Some("auto"), 1, 1, 1).unwrap();
        let _aged = q
            .enqueue(&with(4, "bench", sched::AGE_MS + 1000, Priority::Low))
            .unwrap();
        let mut quick = q
            .enqueue(&Entry {
                priority: Priority::Low,
                ..expecting(5, "nice-test", now_ms(), 16_000)
            })
            .unwrap();
        let _quick = slot(q.try_claim(&mut quick, &g).unwrap());
    }

    #[test]
    fn a_short_run_that_overruns_counts_as_long() {
        let (_d, q) = queue();
        let g = Gate {
            express: 1,
            ..gate(1)
        };
        let mut a = q.enqueue(&expecting(1, "fmt", 1, 5_000)).unwrap();
        let mut a = slot(q.try_claim(&mut a, &g).unwrap());
        // It started long enough ago to be past its overrun.
        let old = Entry {
            since: now_ms() - sched::OVERRUN_MS,
            ..a.entry.clone()
        };
        q.update(&mut a, old).unwrap();
        let mut b = q.enqueue(&entry(2, "build", 2)).unwrap();
        assert_eq!(
            q.try_claim(&mut b, &g).unwrap(),
            Claim::Wait(Wait::Slots {
                ahead: 0,
                running: 1
            })
        );
    }

    #[test]
    fn slots_and_tickets_whose_owner_is_gone_are_reclaimed() {
        let (_d, q) = queue();
        let mut t = q.enqueue(&entry(1, "gone", 1)).unwrap();
        crash(slot(q.try_claim(&mut t, &gate(1)).unwrap()));
        crash(q.enqueue(&entry(2, "gone-too", 2)).unwrap());
        let mut t = q.enqueue(&entry(3, "next", 3)).unwrap();
        let _s = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        assert_eq!(labels(q.running()), ["next"]);
        assert_eq!(count(q.slots_dir()), 1);
        assert_eq!(count(q.queue_dir()), 0);
    }

    #[test]
    fn a_worker_is_busy_while_a_job_of_its_own_runs_or_waits() {
        let (_d, q) = queue();
        let mine = |pid, w: &str| Entry {
            worker: Some(w.into()),
            ..entry(pid, "t", pid.into())
        };
        let mut t = q.enqueue(&mine(1, "runs")).unwrap();
        let _s = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        let _w = q.enqueue(&mine(2, "waits")).unwrap();
        let _l = q.wait_for_lock(&mine(3, "locked")).unwrap();
        let _n = q.enqueue(&entry(4, "nobody's", 4)).unwrap();
        crash(q.enqueue(&mine(5, "crashed")).unwrap());
        let mut busy: Vec<String> = q.busy_workers().into_iter().collect();
        busy.sort();
        assert_eq!(busy, ["locked", "runs", "waits"]);
    }

    #[test]
    fn a_slot_being_rewritten_is_never_taken_for_a_dead_one() {
        let (_d, q) = queue();
        let mut t = q.enqueue(&entry(1, "job", 1)).unwrap();
        let mut s = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for _ in 0..3000 {
                    let e = s.entry.clone();
                    q.update(&mut s, e).unwrap();
                }
            });
            while !writer.is_finished() {
                assert_eq!(q.running().len(), 1);
            }
        });
    }

    #[test]
    fn a_live_pid_does_not_keep_an_unlocked_file() {
        let (_d, q) = queue();
        crash(
            q.enqueue(&entry(std::process::id(), "reused pid", 1))
                .unwrap(),
        );
        assert!(q.waiting().is_empty());
    }

    #[test]
    fn a_slot_whose_runner_died_stays_taken_while_its_command_group_runs() {
        let (_d, q) = queue();
        let mut t = q.enqueue(&entry(1, "orphan", 1)).unwrap();
        let mut s = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        let group = Some(unsafe { libc::getpgrp() } as u32);
        let e = Entry {
            group,
            ..s.entry.clone()
        };
        q.update(&mut s, e).unwrap();
        crash(s);
        assert_eq!(labels(q.running()), ["orphan"]);
    }

    #[test]
    fn waiters_go_in_fifo_order_even_when_a_slot_is_free() {
        let (_d, q) = queue();
        let mut second = q.enqueue(&entry(2, "second", 2000)).unwrap();
        let mut first = q.enqueue(&entry(1, "first", 1000)).unwrap();
        assert_eq!(labels(q.waiting()), ["first", "second"]);
        assert_eq!(
            q.try_claim(&mut second, &gate(2)).unwrap(),
            Claim::Wait(Wait::Ahead(1))
        );
        let _a = slot(q.try_claim(&mut first, &gate(2)).unwrap());
        let _b = slot(q.try_claim(&mut second, &gate(2)).unwrap());
    }

    fn with(pid: u32, label: &str, waited: u64, priority: Priority) -> Entry {
        Entry {
            priority,
            ..entry(pid, label, now_ms() - waited)
        }
    }

    #[test]
    fn a_higher_priority_waiter_goes_first_and_fifo_holds_within_a_priority() {
        let (_d, q) = queue();
        let mut low = q.enqueue(&with(1, "bench", 4000, Priority::Low)).unwrap();
        let _t1 = q
            .enqueue(&with(2, "first", 3000, Priority::Normal))
            .unwrap();
        let _t2 = q.enqueue(&with(3, "urgent", 2000, Priority::High)).unwrap();
        let mut second = q
            .enqueue(&with(4, "second", 1000, Priority::Normal))
            .unwrap();
        assert_eq!(labels(q.waiting()), ["urgent", "first", "second", "bench"]);
        assert_eq!(
            q.try_claim(&mut second, &gate(1)).unwrap(),
            Claim::Wait(Wait::Ahead(2))
        );
        // Not expected short, the low one runs in its own lane, past them all.
        let _lane = slot(q.try_claim(&mut low, &gate(1)).unwrap());
    }

    #[test]
    fn a_low_waiter_that_waited_long_enough_goes_ahead() {
        let (_d, q) = queue();
        let _t4 = q.enqueue(&with(1, "new", 1000, Priority::Normal)).unwrap();
        let _t5 = q.enqueue(&with(2, "urgent", 1000, Priority::High)).unwrap();
        let _t6 = q
            .enqueue(&with(3, "bench", sched::AGE_MS + 1000, Priority::Low))
            .unwrap();
        assert_eq!(labels(q.waiting()), ["urgent", "bench", "new"]);
        let _t7 = q
            .enqueue(&with(4, "old", 2 * sched::AGE_MS + 1000, Priority::Low))
            .unwrap();
        assert_eq!(labels(q.waiting()), ["old", "urgent", "bench", "new"]);
    }

    #[test]
    fn a_low_waiter_aged_past_low_leaves_the_lane_for_an_ordinary_slot() {
        // 6 Dec 2026: three aged low runs waited over an hour behind one long one in the lane.
        let (_d, q) = queue();
        let mut long = q.enqueue(&with(1, "sweep", 0, Priority::Low)).unwrap();
        let _lane = slot(q.try_claim(&mut long, &gate(2)).unwrap());
        let mut fresh = q.enqueue(&with(2, "regen", 1000, Priority::Low)).unwrap();
        let lane_full = Claim::Wait(Wait::Lane { running: 1 });
        assert_eq!(q.try_claim(&mut fresh, &gate(2)).unwrap(), lane_full);
        let mut old = q
            .enqueue(&with(3, "check", sched::AGE_MS + 1000, Priority::Low))
            .unwrap();
        let _old = slot(q.try_claim(&mut old, &gate(2)).unwrap());
        assert_eq!(q.try_claim(&mut fresh, &gate(2)).unwrap(), lane_full);
    }

    #[test]
    fn a_short_low_run_that_overruns_stays_out_of_the_lane() {
        let (_d, q) = queue();
        let mut quick = q
            .enqueue(&Entry {
                priority: Priority::Low,
                ..expecting(1, "dry", 1, 60_000)
            })
            .unwrap();
        let mut quick = slot(q.try_claim(&mut quick, &gate(2)).unwrap());
        let overrun = Entry {
            since: now_ms() - sched::OVERRUN_MS,
            ..quick.entry.clone()
        };
        q.update(&mut quick, overrun).unwrap();
        let mut long = q.enqueue(&with(2, "sweep", 1000, Priority::Low)).unwrap();
        slot(q.try_claim(&mut long, &gate(2)).unwrap());
    }

    #[test]
    fn without_a_live_or_explicit_count_the_queue_starts_auto_mode_up_to_all_cores() {
        let (_d, q) = queue();
        let mut t = q.enqueue(&entry(1, "a", 1)).unwrap();
        let _a = slot(q.try_claim(&mut t, &gate(1)).unwrap());
        assert_eq!(
            slots::read(&q.root),
            None,
            "an explicit count writes nothing"
        );
        let auto = Gate {
            slots: None,
            ..gate(1)
        };
        let mut t = q.enqueue(&entry(2, "b", 2)).unwrap();
        let _b = slot(q.try_claim(&mut t, &auto).unwrap());
        let a = slots::read(&q.root).unwrap().auto.unwrap();
        assert_eq!((a.min, a.max), (1, cores()));
    }

    #[test]
    fn a_waiter_whose_ticket_vanished_rejoins_the_queue() {
        let (_d, q) = queue();
        let mut t = q.enqueue(&entry(2, "lost", 1)).unwrap();
        fs::remove_file(&t.path).unwrap();
        let _first = q.enqueue(&entry(1, "first", 0)).unwrap();
        assert_eq!(
            q.try_claim(&mut t, &gate(1)).unwrap(),
            Claim::Wait(Wait::Ahead(1))
        );
        assert_eq!(labels(q.waiting()), ["first", "lost"]);
    }

    #[test]
    fn a_lock_is_exclusive_per_key_and_free_once_released() {
        let (_d, q) = queue();
        let me = entry(1, "a", 1);
        let held = q.try_lock("db", &me).unwrap().ok().unwrap();
        let other = q.try_lock("db", &entry(2, "b", 2)).unwrap();
        assert_eq!(other.err().unwrap().map(|h| h.pid), Some(1));
        assert!(q.try_lock("other", &me).unwrap().is_ok());
        // As in crash(), a concurrent fork can keep the descriptor alive until exec.
        held.file.unlock().unwrap();
        assert!(q.try_lock("db", &entry(2, "b", 2)).unwrap().is_ok());
    }

    #[test]
    fn keys_become_safe_distinct_file_names() {
        assert_eq!(encode_key("app-e2e_db.1"), "app-e2e_db.1");
        assert_eq!(encode_key("a/b"), "a%2Fb");
        assert_ne!(encode_key("a/b"), encode_key("a%2Fb"));
    }

    #[test]
    fn limits_parse_with_a_unit_or_none() {
        let ms = |s| parse_limit(s).unwrap().map(|d| d.as_millis());
        assert_eq!(ms("90s"), Some(90_000));
        assert_eq!(ms("45m"), Some(2_700_000));
        assert_eq!(ms("2h"), Some(7_200_000));
        assert_eq!(ms("500ms"), Some(500));
        assert_eq!(ms("none"), None);
        assert!(parse_limit("45").is_err());
        assert!(parse_limit("0s").is_err());
        assert!(parse_limit("fast").is_err());
        assert_eq!(ms(DEFAULT_TIMEOUT), Some(1_800_000));
        assert_eq!(show_limit(2_700_000), "45m");
    }

    #[test]
    fn below_the_memory_floor_only_the_first_run_starts() {
        let (_d, q) = queue();
        let tight = || {
            Some(Mem {
                total: 16 << 30,
                free_pct: 10,
            })
        };
        let g = Gate {
            min_free_gb: 2.0,
            probe: &tight,
            ..gate(4)
        };
        let mut a = q.enqueue(&entry(1, "a", 1)).unwrap();
        let _a = slot(q.try_claim(&mut a, &g).unwrap());
        let mut b = q.enqueue(&entry(2, "b", 2)).unwrap();
        match q.try_claim(&mut b, &g).unwrap() {
            Claim::Wait(w @ Wait::Memory { free, floor }) => {
                assert!((free - 1.6).abs() < 1e-9 && floor == 2.0);
                assert!(w.to_string().contains("1.6 GB free"), "{w}");
            }
            other => panic!("expected a wait for memory, got {other:?}"),
        }
        // A floor of 0 turns the check off, and so does a machine reeve can't read.
        let off = Gate {
            min_free_gb: 0.0,
            ..g
        };
        let _b = slot(q.try_claim(&mut b, &off).unwrap());
        let mut c = q.enqueue(&entry(3, "c", 3)).unwrap();
        let unknown = Gate {
            min_free_gb: 2.0,
            ..gate(4)
        };
        slot(q.try_claim(&mut c, &unknown).unwrap());
    }

    #[test]
    fn below_the_disk_floor_only_the_first_run_starts() {
        let (_d, q) = queue();
        let g = Gate {
            min_disk_gb: 3.0,
            disk: &|| Some(1.5),
            ..gate(4)
        };
        let mut a = q.enqueue(&entry(1, "a", 1)).unwrap();
        let _a = slot(q.try_claim(&mut a, &g).unwrap());
        let mut b = q.enqueue(&entry(2, "b", 2)).unwrap();
        let w = Wait::Disk {
            free: 1.5,
            floor: 3.0,
        };
        assert_eq!(q.try_claim(&mut b, &g).unwrap(), Claim::Wait(w.clone()));
        assert!(w.to_string().contains("1.5 GB free"), "{w}");
        slot(q.try_claim(&mut b, &gate(4)).unwrap());
    }

    fn exclusive(pid: u32, label: &str) -> Entry {
        Entry {
            exclusive: true,
            ..entry(pid, label, pid.into())
        }
    }

    #[test]
    fn an_exclusive_run_needs_no_slot_or_memory_and_holds_every_other_start_until_it_ends() {
        let (_d, q) = queue();
        let tight = || {
            Some(Mem {
                total: 16 << 30,
                free_pct: 10,
            })
        };
        let g = Gate {
            min_free_gb: 2.0,
            probe: &tight,
            ..gate(1)
        };
        let mut a = q.enqueue(&entry(1, "a", 1)).unwrap();
        let _a = slot(q.try_claim(&mut a, &g).unwrap());
        let mut b = q.enqueue(&entry(2, "b", 2)).unwrap();
        let mut game = q.enqueue(&exclusive(3, "game")).unwrap();
        let game = slot(q.try_claim(&mut game, &g).unwrap());
        let held = || {
            Claim::Wait(Wait::Exclusive {
                label: "game".into(),
                pid: 3,
            })
        };
        let mut second = q.enqueue(&exclusive(4, "second")).unwrap();
        assert_eq!(q.try_claim(&mut b, &gate(8)).unwrap(), held());
        assert_eq!(q.try_claim(&mut second, &gate(8)).unwrap(), held());
        q.drop(game);
        // The next exclusive run in line goes before one that has a slot free behind it.
        let mut c = q.enqueue(&entry(5, "c", 5)).unwrap();
        assert_eq!(
            q.try_claim(&mut c, &gate(8)).unwrap(),
            Claim::Wait(Wait::Ahead(2))
        );
        slot(q.try_claim(&mut second, &g).unwrap());
    }

    #[test]
    fn an_exclusive_run_whose_reeve_is_gone_holds_nobody() {
        let (_d, q) = queue();
        let mut game = q.enqueue(&exclusive(1, "game")).unwrap();
        let mut game = slot(q.try_claim(&mut game, &gate(2)).unwrap());
        // Its command's group lives on, so its slot stays taken.
        let e = Entry {
            group: Some(unsafe { libc::getpgrp() } as u32),
            ..game.entry.clone()
        };
        q.update(&mut game, e).unwrap();
        crash(game);
        let mut next = q.enqueue(&entry(2, "next", 2)).unwrap();
        let _next = slot(q.try_claim(&mut next, &gate(2)).unwrap());
        assert_eq!(labels(q.running()), ["game", "next"]);
    }

    /// A waiter that is a detached job wanting `slots`, with the bell its runner would hear.
    fn queued_job(q: &Queue, e: Entry, slots: usize) -> (Held, Bell) {
        let id = format!("1-{}", e.pid);
        let dir = q.jobs_dir().join(&id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("err.log"), "").unwrap();
        let job = Job {
            slots: Some(slots),
            express: 0,
            min_free_gb: 0.0,
            ..job(&e.label)
        };
        write_json(&dir.join("job.json"), &job).unwrap();
        let bell = Bell::at(&q.bell(&id)).unwrap();
        let e = Entry { job: Some(id), ..e };
        (q.enqueue(&e).unwrap(), bell)
    }

    fn rang(b: &Bell) -> bool {
        let t = Instant::now();
        b.wait(Duration::from_secs(1));
        t.elapsed() < Duration::from_millis(900)
    }

    #[test]
    fn one_look_calls_whose_turn_it_is_and_tells_the_others_why_they_wait() {
        let (_d, q) = queue();
        let (mut first, _b1) = queued_job(&q, entry(1, "first", 1), 1);
        let (second, b2) = queued_job(&q, entry(2, "second", 2), 1);
        let (third, b3) = queued_job(&q, entry(3, "third", 3), 1);
        let log = |pid| fs::read_to_string(q.jobs_dir().join(format!("1-{pid}/err.log"))).unwrap();
        assert!(q.look(1, &gate(1)).unwrap(), "its own turn");
        assert_eq!(log(3), "", "a waiter says its first line itself");
        let run = slot(q.try_claim(&mut first, &gate(1)).unwrap());
        for e in [&second, &third] {
            assert!(q.say_why(e.entry.pid, &Wait::Ahead(9)));
        }
        // Led by the last in line: nobody can start, and each hears of its place once.
        for _ in 0..2 {
            assert!(!q.look(3, &gate(1)).unwrap());
        }
        assert_eq!(
            log(2),
            "reeve heavy: waiting for a slot: 0 ahead, 1 running\n"
        );
        assert_eq!(
            log(3),
            "reeve heavy: waiting for a slot: 1 ahead, 1 running\n"
        );
        assert!(!rang(&b3));
        q.drop(run);
        assert!(!q.look(3, &gate(1)).unwrap());
        assert!(rang(&b2) && !rang(&b3));
        assert!(q.why(3).unwrap().contains("1 ahead"));
    }

    #[test]
    fn a_look_judges_each_waiter_by_its_own_settings() {
        let (_d, q) = queue();
        let (mut first, _b) = queued_job(&q, entry(1, "first", 1), 1);
        let _run = slot(q.try_claim(&mut first, &gate(1)).unwrap());
        let (_two, b2) = queued_job(&q, entry(2, "two", 2), 2);
        let (_one, b1) = queued_job(&q, entry(3, "one", 3), 1);
        assert!(!q.look(3, &gate(1)).unwrap());
        assert!(
            rang(&b2) && !rang(&b1),
            "only the first allows a second run"
        );
        // Unless a live count is set, which wins for all of them.
        set_slots(&q, Some("1"), 1, 1, 4).unwrap();
        assert!(!q.look(3, &gate(1)).unwrap());
        assert!(!rang(&b2));
    }

    #[test]
    fn a_line_is_worth_repeating_only_when_more_than_the_free_figure_changed() {
        let mem = |free| Wait::Memory { free, floor: 2.0 }.to_string();
        let disk = |free| Wait::Disk { free, floor: 2.0 }.to_string();
        assert_eq!(gist(&mem(1.0)), gist(&mem(1.5)));
        assert_ne!(gist(&mem(1.0)), gist(&disk(1.0)));
        let ahead = |n| Wait::Ahead(n).to_string();
        assert_ne!(gist(&ahead(1)), gist(&ahead(2)));
    }

    #[test]
    fn min_free_parses_gb_with_or_without_the_unit() {
        assert_eq!(parse_gb("2"), Ok(2.0));
        assert_eq!(parse_gb("1.5G"), Ok(1.5));
        assert_eq!(parse_gb("0"), Ok(0.0));
        assert!(parse_gb("-1").is_err() && parse_gb("lots").is_err());
    }

    #[test]
    fn ls_says_why_each_waiter_waits_and_shows_unwatched_ends() {
        let job = job("build");
        let ended = Outcome {
            code: 101,
            finished: 0,
            followed: false,
        };
        let why = |pid| {
            (pid == 2).then(|| {
                Wait::Slots {
                    ahead: 0,
                    running: 1,
                }
                .to_string()
            })
        };
        let out = ls(
            &[expecting(1, "test", 0, 5_000)],
            &[
                entry(2, "next", 0),
                Entry {
                    priority: Priority::Low,
                    ..entry(3, "bench", 119_000)
                },
            ],
            &[],
            &why,
            &[("17-9".into(), job, ended)],
            Path::new("/s/jobs"),
            120_000,
        );
        assert!(
            out.contains("next") && out.contains("waits for a slot: 0 ahead, 1 running"),
            "{out}"
        );
        assert!(out.contains("next") && !out.contains("normal"), "{out}");
        assert!(out.contains("priority low"), "{out}");
        assert!(
            out.lines()
                .next()
                .unwrap()
                .ends_with("short: 3 in 4 of its last 5 runs took at most 5s"),
            "{out}"
        );
        let last = out.lines().last().unwrap();
        assert!(
            last.starts_with("ended") && last.contains("exit 101") && last.contains("2m ago"),
            "{out}"
        );
        assert!(last.contains("reeve heavy follow 17-9"), "{out}");
    }

    #[test]
    fn default_slots_is_a_quarter_of_the_cores_and_at_least_one() {
        assert_eq!(default_slots(16), 4);
        assert_eq!(default_slots(10), 2);
        assert_eq!(default_slots(2), 1);
        assert_eq!(default_slots(0), 1);
    }
}
