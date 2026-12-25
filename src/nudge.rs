//! Nudging a worker that stopped on an API error, once its API answers again. The follower
//! `reeve run` leaves behind does it, so a network outage needs nobody to type "continue" into
//! each tab afterwards. It types into the tab rather than the inbox: a Claude worker whose
//! Monitor expired during the outage could not re-arm it. A usage limit is left alone: a nudge
//! doesn't lift it.

use crate::workers::{self, Agent, Kind, Worker};
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant};

pub const TEXT: &str = "reeve: the API answers again. Continue where you left off: retry the call \
                        that failed, and don't redo finished steps.";
/// Nudges per stop; a stop that outlasts them is an error a nudge doesn't fix.
pub const TRIES: u32 = 3;
/// Seconds between two nudges of one worker.
pub const GAP: u64 = 300;
/// Seconds after the last nudge that a new stop counts from one again.
pub const RESET: u64 = 3600;

/// Which nudge a worker that is idle for `why` (`None`: working, or idle after a turn) gets now,
/// if any, given the `last` one (its number, when). `online` is asked last: it is the slow part.
pub fn step(
    why: Option<&str>,
    last: Option<(u32, u64)>,
    now: u64,
    online: impl FnOnce() -> bool,
) -> Option<u32> {
    let n = match last {
        Some((n, at)) if now.saturating_sub(at) < RESET => {
            if n >= TRIES || now.saturating_sub(at) < GAP {
                return None;
            }
            n + 1
        }
        _ => 1,
    };
    (!why?.starts_with("usage limit") && online()).then_some(n)
}

/// The host whose answer means the agent's API is reachable again; `REEVE_NET_CHECK` (host:port)
/// overrides it.
pub fn api(kind: Kind) -> String {
    std::env::var("REEVE_NET_CHECK").unwrap_or_else(|_| {
        match kind {
            Kind::Claude => "api.anthropic.com:443",
            Kind::Codex => "chatgpt.com:443",
            Kind::OpenCode | Kind::Pi => "openrouter.ai:443",
        }
        .to_string()
    })
}

/// Whether a TCP connection to `addr` opens, tried every 3 s for up to `wait`.
pub fn reachable(addr: &str, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    loop {
        let up = addr
            .to_socket_addrs()
            .ok()
            .into_iter()
            .flatten()
            .any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(5)).is_ok());
        if up || Instant::now() >= end {
            return up;
        }
        std::thread::sleep(Duration::from_secs(3).min(end - Instant::now()));
    }
}

fn read_marker(path: &Path) -> Option<(u32, u64)> {
    let s = fs::read_to_string(path).ok()?;
    let (n, at) = s.trim().split_once(' ')?;
    Some((n.parse().ok()?, at.parse().ok()?))
}

/// One follower pass for `w`: nudges it if [`step`] says so. Says whether it did.
pub fn pass(w: &Worker) -> bool {
    let marker = w.report.with_extension("nudged");
    let why = (!w.report.is_file() && workers::agent(w) == Agent::Idle)
        .then(|| workers::why_idle(w))
        .flatten();
    let now = workers::now();
    let online = || reachable(&api(w.agent), Duration::ZERO);
    let Some(n) = step(why.as_deref(), read_marker(&marker), now, online) else {
        return false;
    };
    workers::type_in(w, TEXT) && fs::write(&marker, format!("{n} {now}")).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOWN: &str = "API Error: Can't reach the API server";

    #[test]
    fn a_network_stop_is_nudged_once_the_api_answers() {
        assert_eq!(step(Some(DOWN), None, 9000, || true), Some(1));
        assert_eq!(step(Some(DOWN), None, 9000, || false), None);
        assert_eq!(step(None, None, 9000, || panic!("asked")), None);
    }

    #[test]
    fn a_usage_limit_is_never_nudged_and_the_api_is_not_asked() {
        let why = "usage limit: You've hit your usage limit";
        assert_eq!(step(Some(why), None, 9000, || panic!("asked")), None);
    }

    #[test]
    fn nudges_keep_a_gap_and_stop_after_three_even_if_it_worked_in_between() {
        let now = 9000;
        assert_eq!(step(Some(DOWN), Some((1, now - 100)), now, || true), None);
        assert_eq!(
            step(Some(DOWN), Some((1, now - GAP)), now, || true),
            Some(2)
        );
        let spent = Some((TRIES, now - GAP));
        assert_eq!(step(Some(DOWN), spent, now, || panic!("asked")), None);
    }

    #[test]
    fn an_hour_after_the_last_nudge_a_stop_counts_from_one() {
        let now = 9000;
        assert_eq!(
            step(Some(DOWN), Some((TRIES, now - RESET)), now, || true),
            Some(1)
        );
    }

    #[test]
    fn the_check_follows_the_agent_unless_overridden() {
        if std::env::var("REEVE_NET_CHECK").is_err() {
            assert_eq!(api(Kind::Claude), "api.anthropic.com:443");
            assert_eq!(api(Kind::Pi), "openrouter.ai:443");
        }
    }

    #[test]
    fn reachable_sees_a_listener_and_its_absence() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        assert!(reachable(&addr, Duration::ZERO));
        // Not the freed port: a test running beside this one can still hold or get it.
        assert!(!reachable("127.0.0.1:1", Duration::ZERO));
    }

    #[test]
    fn the_marker_round_trips_and_ignores_junk() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("w.nudged");
        assert_eq!(read_marker(&p), None);
        fs::write(&p, "2 1700000000").unwrap();
        assert_eq!(read_marker(&p), Some((2, 1_700_000_000)));
        fs::write(&p, "x").unwrap();
        assert_eq!(read_marker(&p), None);
    }
}
