//! `reeve hop`: leave the home Wi-Fi for another network, run a command there, and always come
//! back: when the command ends, fails or runs past its cap, on Ctrl-C, SIGTERM or SIGHUP, and,
//! through a detached guard, when the hop itself is killed. A Mac has one Wi-Fi radio, so while
//! it is away every agent on it is offline; the hop returns only once the API answers again.
//! The guard tells a worker that ran the hop in its inbox, which wakes it. macOS only:
//! `networksetup` joins, `security` reads a password. Passwords are never printed or logged.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// How long the API may take to answer after rejoining home.
const ONLINE_WAIT: Duration = Duration::from_secs(120);
/// How long past its delay and cap the guard gives a hop before it brings the Wi-Fi back.
const GUARD_GRACE: u64 = 300;

pub trait Wifi {
    fn join(&mut self, ssid: &str, password: Option<&str>) -> Result<(), String>;
    /// Whether the agents' API answers, waiting a while for it.
    fn online(&mut self) -> bool;
    /// How long to wait between two tries of a join.
    fn pause(&self) -> Duration {
        Duration::from_secs(10)
    }
}

pub trait Keychain {
    fn password(&self, item: &str) -> Option<String>;
}

#[derive(Clone, Debug)]
pub struct Net {
    pub ssid: String,
    /// The Keychain item with its password; without one, macOS must know the network.
    pub keychain: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Back {
    pub home: bool,
    pub online: bool,
}

fn join(
    wifi: &mut impl Wifi,
    kc: &impl Keychain,
    net: &Net,
    tries: u32,
    log: &mut impl FnMut(&str),
) -> bool {
    for i in 1..=tries {
        let pw = net.keychain.as_deref().and_then(|k| kc.password(k));
        match wifi.join(&net.ssid, pw.as_deref()) {
            Ok(()) => return true,
            Err(e) => {
                let e = pw
                    .iter()
                    .filter(|p| !p.is_empty())
                    .fold(e, |e, p| e.replace(p.as_str(), "***"));
                log(&format!(
                    "joining {} failed (try {i}/{tries}): {e}",
                    net.ssid
                ));
            }
        }
        if i < tries {
            std::thread::sleep(wifi.pause());
        }
    }
    false
}

/// Rejoins `home` and waits for the API; says how far it got.
pub fn come_home(
    home: &Net,
    wifi: &mut impl Wifi,
    kc: &impl Keychain,
    log: &mut impl FnMut(&str),
) -> Back {
    log(&format!("rejoining {}", home.ssid));
    let joined = join(wifi, kc, home, 3, log);
    let back = Back {
        home: joined,
        online: joined && wifi.online(),
    };
    if !back.online {
        log(&format!(
            "NOT back on {} with the API answering: rejoin the Wi-Fi by hand",
            home.ssid
        ));
    }
    back
}

/// Joins `away`, runs the command there if that worked and nothing asked to stop, then rejoins
/// `home` whatever happened. Returns the command's exit code (`None` if it never ran).
pub fn hop(
    away: &Net,
    home: &Net,
    wifi: &mut impl Wifi,
    kc: &impl Keychain,
    stop: impl Fn() -> bool,
    run: impl FnOnce() -> i32,
    log: &mut impl FnMut(&str),
) -> (Option<i32>, Back) {
    log(&format!("joining {}", away.ssid));
    let code = if join(wifi, kc, away, 2, log) && !stop() {
        Some(run())
    } else {
        None
    };
    (code, come_home(home, wifi, kc, log))
}

/// `networksetup` on one interface, with the API's address for the online check.
pub struct Mac {
    pub interface: String,
    pub check: String,
}

impl Wifi for Mac {
    fn join(&mut self, ssid: &str, password: Option<&str>) -> Result<(), String> {
        let o = Command::new("networksetup")
            .args(["-setairportnetwork", &self.interface, ssid])
            .args(password)
            .output()
            .map_err(|e| e.to_string())?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        let lower = text.to_lowercase();
        let failed = ["error", "fail", "could not", "unable"]
            .iter()
            .any(|w| lower.contains(w));
        if o.status.success() && !failed {
            Ok(())
        } else {
            Err(text.trim().chars().take(160).collect())
        }
    }

    fn online(&mut self) -> bool {
        crate::nudge::reachable(&self.check, ONLINE_WAIT)
    }
}

/// The network `interface` is on now, from `networksetup -getairportnetwork`.
pub fn current(interface: &str) -> Option<String> {
    let o = Command::new("networksetup")
        .args(["-getairportnetwork", interface])
        .output()
        .ok()?;
    parse_current(&String::from_utf8_lossy(&o.stdout))
}

fn parse_current(out: &str) -> Option<String> {
    let name = out.trim().strip_prefix("Current Wi-Fi Network: ")?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The login Keychain through `security`; the value goes to `networksetup` and nowhere else.
pub struct Security;

impl Keychain for Security {
    fn password(&self, item: &str) -> Option<String> {
        let o = Command::new("security")
            .args(["find-generic-password", "-s", item, "-w"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let pw = String::from_utf8_lossy(&o.stdout)
            .trim_end_matches('\n')
            .to_string();
        (o.status.success() && !pw.is_empty()).then_some(pw)
    }
}

static STOP: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    STOP.store(sig, Ordering::SeqCst);
}

fn stopped() -> Option<i32> {
    Some(STOP.load(Ordering::SeqCst)).filter(|&s| s != 0)
}

/// Runs `cmd` in its own process group until it ends, the cap passes (124) or a signal stops
/// the hop (128 + signal); the group is stopped then, killed if it lingers.
fn run_capped(cmd: &[String], cap: Duration) -> i32 {
    let mut child = match Command::new(&cmd[0])
        .args(&cmd[1..])
        .process_group(0)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("reeve hop: could not start {}: {e}", cmd[0]);
            return 127;
        }
    };
    let end = Instant::now() + cap;
    loop {
        if let Ok(Some(s)) = child.try_wait() {
            return s.code().unwrap_or(1);
        }
        let why = stopped()
            .map(|s| 128 + s)
            .or((Instant::now() >= end).then_some(124));
        if let Some(code) = why {
            eprintln!(
                "reeve hop: stopping the command ({})",
                if code == 124 {
                    "past its cap".to_string()
                } else {
                    format!("signal {}", code - 128)
                }
            );
            let pg = child.id() as i32;
            unsafe { libc::kill(-pg, libc::SIGTERM) };
            let soft = Instant::now() + Duration::from_secs(5);
            while Instant::now() < soft && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(100));
            }
            unsafe { libc::kill(-pg, libc::SIGKILL) };
            let _ = child.wait();
            return code;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub struct Args {
    pub away: Net,
    pub home: Option<Net>,
    pub interface: String,
    pub delay: u64,
    pub cap: u64,
}

fn marker(pid: u32) -> io::Result<PathBuf> {
    let dir = crate::workers::Registry::default_dir()?.join("hops");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{pid}.done")))
}

fn say(line: &str) {
    eprintln!("reeve hop: {line}");
}

/// `reeve hop`.
pub fn main(a: Args, cmd: &[String]) -> io::Result<i32> {
    let home = match a.home {
        Some(h) => h,
        None => Net {
            ssid: current(&a.interface).ok_or_else(|| {
                io::Error::other(format!(
                    "can't tell which network {} is on; pass --home SSID",
                    a.interface
                ))
            })?,
            keychain: None,
        },
    };
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
    }
    let me = std::process::id();
    let done = marker(me)?;
    let _ = std::fs::remove_file(&done);
    spawn_guard(
        me,
        &a.away.ssid,
        &home,
        &a.interface,
        a.delay + a.cap + GUARD_GRACE,
    )?;
    say(&format!(
        "leaving for {} in {}s; the guard brings the Wi-Fi back if this dies",
        a.away.ssid, a.delay
    ));
    let leave = Instant::now() + Duration::from_secs(a.delay);
    while Instant::now() < leave && stopped().is_none() {
        std::thread::sleep(Duration::from_millis(100));
    }
    if let Some(sig) = stopped() {
        std::fs::write(&done, "")?;
        return Ok(128 + sig);
    }
    let mut wifi = Mac {
        interface: a.interface,
        check: crate::nudge::api(crate::workers::Kind::Claude),
    };
    let cap = Duration::from_secs(a.cap);
    let (code, back) = hop(
        &a.away,
        &home,
        &mut wifi,
        &Security,
        || stopped().is_some(),
        || run_capped(cmd, cap),
        &mut |l| say(l),
    );
    std::fs::write(&done, "")?;
    match code {
        Some(c) => say(&format!("the command ended with exit {c}")),
        None => say(&format!(
            "could not join {}; the command did not run",
            a.away.ssid
        )),
    }
    Ok(match (code, back.online) {
        (_, false) => 3,
        (None, true) => 2,
        (Some(c), true) => c,
    })
}

fn spawn_guard(pid: u32, away: &str, home: &Net, interface: &str, secs: u64) -> io::Result<()> {
    let mut c = Command::new(std::env::current_exe()?);
    c.args([
        "hop-guard",
        &pid.to_string(),
        "--away",
        away,
        "--home",
        &home.ssid,
    ])
    .args(["--interface", interface, "--within", &secs.to_string()]);
    if let Some(k) = &home.keychain {
        c.args(["--home-keychain", k]);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// `reeve hop-guard PID`: waits while hop PID lives, up to `within` seconds. If it ends without
/// its marker, or runs over, rejoins home and tells the worker that ran it.
pub fn guard(pid: u32, away: &str, home: Net, interface: String, within: u64) -> io::Result<i32> {
    let done = marker(pid)?;
    let end = Instant::now() + Duration::from_secs(within);
    let alive = || unsafe { libc::kill(pid as i32, 0) } == 0;
    while !done.exists() && alive() && Instant::now() < end {
        std::thread::sleep(Duration::from_secs(1));
    }
    if done.exists() {
        let _ = std::fs::remove_file(&done);
        return Ok(0);
    }
    let mut wifi = Mac {
        interface,
        check: crate::nudge::api(crate::workers::Kind::Claude),
    };
    let back = come_home(&home, &mut wifi, &Security, &mut |_| {});
    let r = crate::workers::Registry::at(crate::workers::Registry::default_dir()?);
    let all = r.all()?;
    if let Some(w) = crate::workers::own_worker(&all, &crate::workers::Caller::from_env()) {
        let state = match (back.home, back.online) {
            (true, true) => format!("rejoined {} and the API answers", home.ssid),
            (true, false) => format!("rejoined {}, but the API doesn't answer yet", home.ssid),
            _ => format!(
                "could NOT rejoin {}; ask the user to rejoin it by hand",
                home.ssid
            ),
        };
        let id = crate::inbox::note(
            &w.name,
            &format!(
                "reeve hop: your hop to {away} died or ran over without coming back; the guard {state}. \
                 Check what the command left behind, then carry on."
            ),
        )?;
        crate::workers::wake(w, &id);
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cret-pw";

    /// A Wi-Fi that records joins (with whether a password came along) and fails the first
    /// `fail` joins of each SSID in it.
    #[derive(Default)]
    struct FakeWifi {
        joins: Vec<(String, bool)>,
        fail: Vec<(String, u32)>,
        online: bool,
    }

    impl Wifi for FakeWifi {
        fn join(&mut self, ssid: &str, pw: Option<&str>) -> Result<(), String> {
            self.joins.push((ssid.into(), pw.is_some()));
            if let Some((_, n)) = self.fail.iter_mut().find(|(s, n)| s == ssid && *n > 0) {
                *n -= 1;
                return Err(format!(
                    "Could not join {ssid} with password {}",
                    pw.unwrap_or("")
                ));
            }
            Ok(())
        }
        fn online(&mut self) -> bool {
            self.online
        }
        fn pause(&self) -> Duration {
            Duration::ZERO
        }
    }

    /// Answers SECRET for `kc-away` and nothing else.
    #[derive(Default)]
    struct FakeKeychain;

    impl Keychain for FakeKeychain {
        fn password(&self, item: &str) -> Option<String> {
            (item == "kc-away").then(|| SECRET.into())
        }
    }

    fn nets() -> (Net, Net) {
        (
            Net {
                ssid: "Router".into(),
                keychain: Some("kc-away".into()),
            },
            Net {
                ssid: "Home".into(),
                keychain: None,
            },
        )
    }

    fn go(wifi: &mut FakeWifi, stop: bool, code: i32) -> (Option<i32>, Back, Vec<String>) {
        let (away, home) = nets();
        let mut log = vec![];
        let (c, b) = hop(
            &away,
            &home,
            wifi,
            &FakeKeychain,
            || stop,
            || code,
            &mut |l| log.push(l.to_string()),
        );
        (c, b, log)
    }

    #[test]
    fn a_hop_joins_runs_and_comes_home() {
        let mut w = FakeWifi {
            online: true,
            ..Default::default()
        };
        let (code, back, _) = go(&mut w, false, 7);
        assert_eq!(code, Some(7));
        assert_eq!(
            back,
            Back {
                home: true,
                online: true
            }
        );
        assert_eq!(w.joins, [("Router".into(), true), ("Home".into(), false)]);
    }

    #[test]
    fn a_failed_join_skips_the_command_and_still_comes_home() {
        let mut w = FakeWifi {
            online: true,
            fail: vec![("Router".into(), 9)],
            ..Default::default()
        };
        let (code, back, log) = go(&mut w, false, 0);
        assert_eq!(code, None);
        assert!(back.home && back.online);
        let tries = w.joins.iter().filter(|(s, _)| s == "Router").count();
        assert_eq!(tries, 2);
        assert_eq!(w.joins.last().unwrap().0, "Home");
        assert!(log.iter().any(|l| l.contains("failed (try 2/2)")));
    }

    #[test]
    fn a_stop_before_the_command_skips_it_and_comes_home() {
        let mut w = FakeWifi {
            online: true,
            ..Default::default()
        };
        let (code, _, _) = go(&mut w, true, 0);
        assert_eq!(code, None);
        assert_eq!(w.joins.last().unwrap().0, "Home");
    }

    #[test]
    fn home_is_retried_and_a_failure_is_said_loudly() {
        let mut w = FakeWifi {
            online: true,
            fail: vec![("Home".into(), 2)],
            ..Default::default()
        };
        let (_, back, _) = go(&mut w, false, 0);
        assert!(back.home, "the third try gets home");
        let mut w = FakeWifi {
            online: true,
            fail: vec![("Home".into(), 9)],
            ..Default::default()
        };
        let (_, back, log) = go(&mut w, false, 0);
        assert_eq!(
            back,
            Back {
                home: false,
                online: false
            }
        );
        assert!(log.last().unwrap().starts_with("NOT back on Home"));
        let mut w = FakeWifi::default();
        let (_, back, _) = go(&mut w, false, 0);
        assert_eq!(
            back,
            Back {
                home: true,
                online: false
            }
        );
    }

    #[test]
    fn the_password_never_reaches_the_log() {
        let mut w = FakeWifi {
            online: true,
            fail: vec![("Router".into(), 9)],
            ..Default::default()
        };
        let (_, _, log) = go(&mut w, false, 0);
        let all = log.join("\n");
        assert!(all.contains("***"), "{all}");
        assert!(!all.contains(SECRET), "{all}");
    }

    #[test]
    fn the_current_network_comes_from_networksetup() {
        assert_eq!(
            parse_current("Current Wi-Fi Network: Home 5G\n").as_deref(),
            Some("Home 5G")
        );
        assert_eq!(
            parse_current("You are not associated with an AirPort network.\n"),
            None
        );
    }

    #[test]
    fn a_command_past_its_cap_is_stopped_with_124() {
        let t = Instant::now();
        let cmd = ["sh", "-c", "sleep 30"].map(String::from);
        assert_eq!(run_capped(&cmd, Duration::from_millis(300)), 124);
        assert!(t.elapsed() < Duration::from_secs(10));
        assert_eq!(
            run_capped(
                &["sh", "-c", "exit 5"].map(String::from),
                Duration::from_secs(10)
            ),
            5
        );
    }
}
