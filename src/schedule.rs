//! `reeve schedule`: launchd starts a named worker at a set time (macOS). Each schedule's
//! LaunchAgent runs `reeve schedule start NAME …` and is the only record of it, so there is
//! nothing to keep in step with it.

use crate::workers::{self, Backend, Kind, Registry, State, Worker};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;

const PREFIX: &str = "local.reeve.schedule.";
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
/// What launchd doesn't pass on and a worker needs: PATH, and where reeve and the agent CLIs
/// keep their files if that was moved.
const ENV: [&str; 7] = [
    "PATH",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "REEVE_HOME",
    "REEVE_EVENTS",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
];

#[derive(Subcommand)]
pub enum Cmd {
    /// Start a worker named NAME-MMDD at a set time, through a LaunchAgent
    Add {
        name: String,
        #[command(flatten)]
        job: Job,
    },
    /// List schedules: when each starts next, and how its last run ended
    Ls,
    /// Start one now, through launchd, as NAME-MMDD-HHMM; the day's own start still happens
    Run { name: String },
    /// Unload a schedule and delete its LaunchAgent; its workers and their reports stay
    Rm { name: String },
    /// What the LaunchAgent runs
    #[command(hide = true)]
    Start {
        name: String,
        #[command(flatten)]
        job: Job,
    },
}

#[derive(clap::Args)]
pub struct Job {
    /// When to start it, on this Mac's clock
    #[arg(long, value_name = "HH:MM")]
    at: At,
    /// Which days, e.g. `mon-fri` or `mon,thu`
    #[arg(long, default_value = "mon-sun")]
    days: Days,
    /// Start the agent in DIR, a folder the agent trusts [default: here]
    #[arg(
        long,
        value_name = "DIR",
        default_value = ".",
        hide_default_value = true
    )]
    cwd: PathBuf,
    /// The prompt, read at each start
    #[arg(long, value_name = "FILE")]
    prompt_file: PathBuf,
    /// The agent CLI to run: claude or codex
    #[arg(long, value_enum, default_value_t = Kind::Claude)]
    agent: Kind,
    /// Arguments passed to the agent
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct At(i32, i32);

impl FromStr for At {
    type Err = String;
    fn from_str(s: &str) -> Result<At, String> {
        s.split_once(':')
            .and_then(|(h, m)| Some(At(h.parse().ok()?, m.parse().ok()?)))
            .filter(|At(h, m)| (0..24).contains(h) && (0..60).contains(m))
            .ok_or_else(|| "expected HH:MM, e.g. 12:30".into())
    }
}

impl fmt::Display for At {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.0, self.1)
    }
}

/// Weekdays as launchd and `tm_wday` count them, from Sunday = 0.
#[derive(Debug, Clone, PartialEq)]
struct Days(Vec<usize>);

impl FromStr for Days {
    type Err = String;
    fn from_str(s: &str) -> Result<Days, String> {
        let day = |d: &str| {
            DAYS.iter()
                .position(|x| *x == d)
                .ok_or_else(|| format!("{d:?} is no day; expected e.g. mon-fri or mon,thu"))
        };
        let mut out = vec![];
        for part in s.split(',') {
            let (from, to) = part.split_once('-').unwrap_or((part, part));
            let (from, to) = (day(from)?, day(to)?);
            out.extend((from..=from + (to + 7 - from) % 7).map(|d| d % 7));
        }
        out.sort();
        out.dedup();
        Ok(Days(out))
    }
}

impl fmt::Display for Days {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let days: Vec<_> = self.0.iter().map(|d| DAYS[*d]).collect();
        f.write_str(&days.join(","))
    }
}

impl Job {
    /// The options as `reeve run` takes them too.
    fn run_args(&self) -> Vec<String> {
        let mut v = vec![
            "--cwd".into(),
            self.cwd.display().to_string(),
            "--prompt-file".into(),
            self.prompt_file.display().to_string(),
            "--agent".into(),
            self.agent.to_string(),
            "--".into(),
        ];
        v.extend(self.args.iter().cloned());
        v
    }
}

fn local(t: u64) -> libc::tm {
    let t = t as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

fn same_day(a: u64, b: u64) -> bool {
    let (a, b) = (local(a), local(b));
    (a.tm_year, a.tm_yday) == (b.tm_year, b.tm_yday)
}

/// The first set time after `now`.
fn next(now: u64, days: &Days, at: At) -> Option<u64> {
    (0..=7).find_map(|d| {
        let mut tm = local(now);
        tm.tm_mday += d;
        (tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (at.0, at.1, 0, -1);
        let t = unsafe { libc::mktime(&mut tm) } as u64;
        (t > now && days.0.contains(&(tm.tm_wday as usize))).then_some(t)
    })
}

/// Whether `worker` was started by schedule `name`: NAME-MMDD, NAME-MMDD-HHMM, or a successor.
fn is_of(name: &str, worker: &str) -> bool {
    worker
        .strip_prefix(name)
        .and_then(|r| r.strip_prefix('-'))
        .is_some_and(|r| r.len() >= 4 && r.chars().all(|c| c.is_ascii_digit() || c == '-'))
}

/// Why the start of `worker` that launchd just made doesn't go ahead, if it doesn't. `asked`:
/// by `reeve schedule run`. `runs` are the schedule's earlier workers, each with whether it is
/// still working.
fn skip(
    now: u64,
    worker: &str,
    asked: bool,
    job: &Job,
    runs: &[(&Worker, bool)],
) -> Option<String> {
    if let Some((w, _)) = runs.iter().find(|(_, working)| *working) {
        return Some(format!("{} is still working", w.name));
    }
    if runs
        .iter()
        .any(|(w, _)| w.name == worker && same_day(w.started, now))
    {
        return Some(format!("{worker} was already started today"));
    }
    if asked {
        return None;
    }
    // On waking, launchd makes up for a start missed on an earlier day too. The minute allows
    // for a start that comes a moment early.
    next(now + 60, &job.days, job.at)
        .filter(|t| same_day(*t, now))
        .map(|_| format!("missed on an earlier day, and today's comes at {}", job.at))
}

fn plist(name: &str) -> io::Result<PathBuf> {
    std::env::home_dir()
        .map(|h| h.join(format!("Library/LaunchAgents/{PREFIX}{name}.plist")))
        .ok_or_else(|| io::Error::other("no home dir"))
}

fn target(name: &str) -> String {
    format!("gui/{}/{PREFIX}{name}", unsafe { libc::getuid() })
}

fn log(name: &str) -> io::Result<PathBuf> {
    Ok(Registry::default_dir()?.join(format!("logs/schedule-{name}.log")))
}

/// Left by `reeve schedule run` for the start it asks launchd for.
fn by_hand(name: &str) -> io::Result<PathBuf> {
    log(name).map(|l| l.with_extension("now"))
}

/// The schedule in `NAME`'s LaunchAgent, if reeve wrote one.
fn load(name: &str) -> io::Result<Job> {
    let path = plist(name)?;
    if !path.is_file() {
        return Err(io::Error::other(format!(
            "no schedule {name}; see `reeve schedule ls`"
        )));
    }
    let args = [
        "-extract".as_ref(),
        "ProgramArguments".as_ref(),
        "json".as_ref(),
        "-o".as_ref(),
        "-".as_ref(),
        path.as_os_str(),
    ];
    let argv: Vec<String> = serde_json::from_str(&workers::stdout("plutil", args)?)?;
    match crate::Cli::try_parse_from(argv).map(|c| c.command) {
        Ok(Some(crate::Top::Schedule(Cmd::Start { name: n, job }))) if n == name => Ok(job),
        _ => Err(io::Error::other(format!(
            "{} is not a schedule this reeve wrote",
            path.display()
        ))),
    }
}

pub fn main(r: &Registry, cmd: Cmd) -> io::Result<i32> {
    if !cfg!(target_os = "macos") {
        return Err(io::Error::other(
            "`reeve schedule` is macOS only; docs/schedule.md has the crontab line for Linux",
        ));
    }
    match cmd {
        Cmd::Add { name, job } => add(&name, job),
        Cmd::Ls => ls(r),
        Cmd::Run { name } => run(&name),
        Cmd::Rm { name } => rm(&name),
        Cmd::Start { name, job } => start(r, &name, &job),
    }
}

fn add(name: &str, mut job: Job) -> io::Result<i32> {
    workers::check_name(&format!("{name}-1231-2359")).map_err(io::Error::other)?;
    if matches!(job.agent, Kind::OpenCode | Kind::Pi) {
        return Err(io::Error::other(format!(
            "a {} worker needs Herdr, which launchd doesn't start it in",
            job.agent
        )));
    }
    let path = plist(name)?;
    if path.exists() {
        return Err(io::Error::other(format!(
            "schedule {name} exists; `reeve schedule rm {name}` first"
        )));
    }
    crate::read_prompt(&job.prompt_file)?;
    crate::host_check(job.agent, &job.args)?;
    if let Some(f) = crate::run::own_flag(job.agent, &job.args) {
        return Err(io::Error::other(crate::run::own_refusal(&f)));
    }
    job.prompt_file = job.prompt_file.canonicalize()?;
    job.cwd = job
        .cwd
        .canonicalize()
        .map_err(|e| io::Error::other(format!("--cwd {}: {e}", job.cwd.display())))?;

    let mut argv = vec![
        std::env::current_exe()?.display().to_string(),
        "schedule".into(),
        "start".into(),
        name.into(),
        "--at".into(),
        job.at.to_string(),
        "--days".into(),
        job.days.to_string(),
    ];
    argv.extend(job.run_args());
    let mut env: serde_json::Map<_, _> = ENV
        .iter()
        .filter_map(|k| Some((k.to_string(), json!(std::env::var(k).ok()?))))
        .collect();
    env.insert("REEVE_ACTOR".into(), json!("schedule"));
    let log = log(name)?;
    let times: Vec<_> = job
        .days
        .0
        .iter()
        .map(|d| json!({ "Weekday": d, "Hour": job.at.0, "Minute": job.at.1 }))
        .collect();
    let agent = json!({
        "Label": format!("{PREFIX}{name}"),
        "ProgramArguments": argv,
        "EnvironmentVariables": env,
        "StartCalendarInterval": times,
        "StandardErrorPath": log,
    });
    for f in [&log, &path] {
        fs::create_dir_all(f.parent().expect("a dir"))?;
    }
    fs::write(&path, agent.to_string())?;
    let loaded = workers::stdout(
        "plutil",
        ["-convert".as_ref(), "xml1".as_ref(), path.as_os_str()],
    )
    .and_then(|_| {
        let domain = target(name).replace(&format!("/{PREFIX}{name}"), "");
        workers::stdout(
            "launchctl",
            ["bootstrap".as_ref(), domain.as_ref(), path.as_os_str()],
        )
    });
    if let Err(e) = loaded {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    println!(
        "added {name}: next start {}\n`reeve schedule run {name}` tries it now",
        next(workers::now(), &job.days, job.at).map_or("never".into(), stamp)
    );
    Ok(0)
}

fn stamp(t: u64) -> String {
    let tm = local(t);
    format!(
        "{} {:02}-{:02} {}",
        DAYS[tm.tm_wday as usize],
        tm.tm_mon + 1,
        tm.tm_mday,
        At(tm.tm_hour, tm.tm_min)
    )
}

fn loaded(name: &str) -> bool {
    workers::stdout("launchctl", ["print", &target(name)]).is_ok()
}

fn ls(r: &Registry) -> io::Result<i32> {
    let dir = plist("x")?.parent().expect("a dir").to_path_buf();
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let file = e.ok()?.file_name().into_string().ok()?;
            Some(
                file.strip_prefix(PREFIX)?
                    .strip_suffix(".plist")?
                    .to_string(),
            )
        })
        .collect();
    names.sort();
    if names.is_empty() {
        println!("no schedules; `reeve schedule add` makes one");
    }
    let all = r.all()?;
    let now = workers::now();
    for name in names {
        let job = match load(&name) {
            Ok(job) => job,
            Err(e) => {
                println!("{name}  {e}");
                continue;
            }
        };
        let next = match next(now, &job.days, job.at) {
            Some(t) if loaded(&name) => stamp(t),
            _ => "never, launchd hasn't loaded it".into(),
        };
        let last = all
            .iter()
            .filter(|w| is_of(&name, &w.name))
            .max_by_key(|w| w.started)
            .map_or("none".into(), |w| {
                let report = fs::read_to_string(&w.report).unwrap_or_default();
                let how = match crate::waiting::parse_report(&report).0 {
                    s if s.is_empty() => workers::state(w).to_string(),
                    s => s,
                };
                let age = workers::age(now.saturating_sub(w.started));
                format!("{} {how}, started {age} ago", w.name)
            });
        println!(
            "{name}  {} {}  next: {next}  last: {last}",
            job.days, job.at
        );
        let log = fs::read_to_string(log(&name)?).unwrap_or_default();
        if let Some(l) = log.lines().last().filter(|l| l.contains(SKIPPED)) {
            println!("  {l}");
        }
    }
    Ok(0)
}

const SKIPPED: &str = "start skipped: ";

fn run(name: &str) -> io::Result<i32> {
    load(name)?;
    let mark = by_hand(name)?;
    fs::write(&mark, "")?;
    if let Err(e) = workers::stdout("launchctl", ["kickstart", &target(name)]) {
        let _ = fs::remove_file(mark);
        return Err(e);
    }
    println!("launchd is starting {name}; `reeve schedule ls` shows how it goes");
    Ok(0)
}

fn rm(name: &str) -> io::Result<i32> {
    load(name)?;
    if loaded(name) {
        workers::stdout("launchctl", ["bootout", &target(name)])?;
    }
    fs::remove_file(plist(name)?)?;
    let _ = fs::remove_file(log(name)?);
    let _ = fs::remove_file(by_hand(name)?);
    println!("removed {name}");
    Ok(0)
}

fn start(r: &Registry, name: &str, job: &Job) -> io::Result<i32> {
    let now = workers::now();
    let tm = local(now);
    let mut worker = format!("{name}-{:02}{:02}", tm.tm_mon + 1, tm.tm_mday);
    let asked = fs::remove_file(by_hand(name)?).is_ok();
    if asked {
        worker += &format!("-{:02}{:02}", tm.tm_hour, tm.tm_min);
    }
    let mine: Vec<Worker> = r
        .all()?
        .into_iter()
        .filter(|w| is_of(name, &w.name))
        .collect();
    let heavy = crate::heavy::Queue::at(crate::heavy::Queue::default_root()).busy_workers();
    let states = workers::states(&mine);
    let runs: Vec<_> = mine
        .iter()
        .zip(&states)
        .map(|(w, (s, _))| {
            let working = match s {
                State::Starting | State::Running | State::Blocked => true,
                State::Idle => heavy.contains(&w.name),
                State::Done | State::Gone | State::Unknown => false,
            };
            (w, working)
        })
        .collect();
    if let Some(why) = skip(now, &worker, asked, job, &runs) {
        eprintln!("reeve: {} {SKIPPED}{why}", stamp(now));
        return Ok(0);
    }
    // Not a skip, which would only be in the log: `claude agents` or Herdr failed.
    let unknown = mine
        .iter()
        .zip(&states)
        .find(|(_, (s, _))| *s == State::Unknown)
        .map(|(w, _)| format!("can't tell whether {} is still working", w.name));
    let why = match signed_out(job.agent).or(unknown) {
        Some(why) => why,
        None => {
            let o = Command::new(std::env::current_exe()?)
                .args(["run", "--name", &worker])
                .args(job.run_args())
                .stdin(Stdio::null())
                .output()?;
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            eprintln!("{err}");
            if o.status.success() {
                return Ok(0);
            }
            err
        }
    };
    failed(r, &worker, job, &why)?;
    Err(io::Error::other(format!("{worker} didn't start: {why}")))
}

/// Why `kind` would stop at its first turn. A background session starts without a login too, and
/// then sits blocked, which would hold up every later start.
fn signed_out(kind: Kind) -> Option<String> {
    let (args, login) = match kind {
        Kind::Codex => (["login", "status"], "codex login"),
        _ => (["auth", "status"], "claude auth login"),
    };
    // A CLI that isn't there is for `reeve run` to report.
    let o = Command::new(kind.bin())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    (!o.status.success()).then(|| format!("{kind} is not signed in; run `{login}`"))
}

/// Records a start that failed as a worker with a `failed` report, so `reeve waiting` shows it.
fn failed(r: &Registry, name: &str, job: &Job, why: &str) -> io::Result<()> {
    let report = r.report_path(name);
    fs::create_dir_all(report.parent().unwrap_or(Path::new(".")))?;
    let last = why.lines().last().unwrap_or("no reason given");
    let last = last.strip_prefix("reeve: ").unwrap_or(last);
    fs::write(
        &report,
        format!("failed\n\nIt didn't start: {last}\n\n```text\n{why}\n```\n"),
    )?;
    r.put(Worker {
        name: name.into(),
        backend: Backend::Bg,
        agent: job.agent,
        cwd: job.cwd.clone(),
        started: workers::now(),
        report,
        handle: String::new(),
        starting: false,
        error: Some(why.into()),
        parent: None,
        pushed: false,
        terminal: None,
        predecessor: None,
        dismissed: false,
        session: None,
        extra: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-28 is a Monday.
    fn at(day: i32, h: i32, m: i32) -> u64 {
        let mut tm = local(0);
        (tm.tm_year, tm.tm_mon, tm.tm_mday) = (126, 11, day);
        (tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_isdst) = (h, m, 0, -1);
        unsafe { libc::mktime(&mut tm) as u64 }
    }

    fn job(days: &str, at: &str) -> Job {
        Job {
            at: at.parse().unwrap(),
            days: days.parse().unwrap(),
            cwd: "/w".into(),
            prompt_file: "/p.md".into(),
            agent: Kind::Claude,
            args: vec![],
        }
    }

    fn worker(name: &str, started: u64) -> Worker {
        serde_json::from_value(json!({
            "name": name, "backend": "bg", "cwd": "/w", "started": started,
            "report": "/r.md", "handle": "h",
        }))
        .unwrap()
    }

    #[test]
    fn days_and_times_read_back_as_they_print() {
        let days = |s: &str| s.parse::<Days>().map(|d| d.to_string());
        assert_eq!(days("mon-fri").unwrap(), "mon,tue,wed,thu,fri");
        assert_eq!(days("mon-sun").unwrap(), "sun,mon,tue,wed,thu,fri,sat");
        assert_eq!(days("sat-mon,mon").unwrap(), "sun,mon,sat");
        assert_eq!(days("thu,mon").unwrap(), "mon,thu");
        assert!(days("weekdays").is_err() && days("").is_err());
        assert_eq!("9:05".parse::<At>().unwrap().to_string(), "09:05");
        for bad in ["24:00", "12:60", "12", "-1:00"] {
            assert!(bad.parse::<At>().is_err(), "{bad}");
        }
    }

    #[test]
    fn the_next_start_is_the_first_set_time_still_ahead() {
        let j = job("mon-fri", "12:30");
        let next = |now| next(now, &j.days, j.at).unwrap();
        assert_eq!(next(at(28, 9, 0)), at(28, 12, 30));
        assert_eq!(next(at(28, 12, 30)), at(29, 12, 30));
        assert_eq!(next(at(26, 9, 0)), at(28, 12, 30), "over the weekend");
        let j = job("mon", "12:30");
        assert_eq!(
            super::next(at(21, 13, 0), &j.days, j.at),
            Some(at(28, 12, 30))
        );
    }

    #[test]
    fn a_schedules_workers_are_told_by_their_dated_names() {
        for w in ["prep-1228", "prep-1228-1015", "prep-1228-2"] {
            assert!(is_of("prep", w), "{w}");
        }
        for w in ["prep", "prep-x-1228", "prep-2", "preparation-1228"] {
            assert!(!is_of("prep", w), "{w}");
        }
    }

    #[test]
    fn a_day_gets_one_automatic_start_and_none_beside_a_run_still_working() {
        let j = job("mon-fri", "12:30");
        let now = at(28, 12, 30);
        let auto = "prep-1228";
        assert_eq!(skip(now, auto, false, &j, &[]), None);
        assert_eq!(skip(now - 5, auto, false, &j, &[]), None, "a moment early");

        let today = worker("prep-1228", now);
        let later = at(28, 15, 0);
        let why = skip(later, auto, false, &j, &[(&today, false)]).unwrap();
        assert_eq!(why, "prep-1228 was already started today");
        assert_eq!(
            skip(later, "prep-1228-1500", true, &j, &[(&today, false)]),
            None,
            "by hand"
        );

        let by_hand = worker("prep-1228-1015", at(28, 10, 15));
        assert_eq!(skip(now, auto, false, &j, &[(&by_hand, false)]), None);
        let last_year = worker("prep-1228", now - 365 * 86400);
        assert_eq!(skip(now, auto, false, &j, &[(&last_year, false)]), None);

        let friday = worker("prep-1225", at(25, 12, 30));
        for asked in [false, true] {
            let why = skip(now, auto, asked, &j, &[(&friday, true)]).unwrap();
            assert_eq!(why, "prep-1225 is still working");
        }
    }

    #[test]
    fn a_start_made_up_for_on_waking_gives_way_to_one_still_to_come_that_day() {
        let j = job("mon-fri", "12:30");
        let auto = "prep-1229";
        assert_eq!(skip(at(28, 15, 0), auto, false, &j, &[]), None, "same day");
        assert_eq!(
            skip(at(26, 9, 0), auto, false, &j, &[]),
            None,
            "Friday's, on Sat"
        );
        let why = skip(at(29, 9, 0), auto, false, &j, &[]).unwrap();
        assert!(why.contains("today's comes at 12:30"), "{why}");
        assert_eq!(
            skip(at(29, 9, 0), "prep-1229-0900", true, &j, &[]),
            None,
            "by hand"
        );
    }
}
