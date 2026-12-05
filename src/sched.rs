//! Which `reeve heavy` waiter may start, and which runs are expected to be short. Nothing here
//! reads or writes a file: the queue calls it under its lock, and `reeve-bench heavy-replay`
//! calls it to replay the event log.
//!
//! A run is expected to be short when three in four of its label's last few runs took at most
//! [`SHORT_MS`], so one hung or cold run doesn't make a label long. Short runs may use the express slots, on top of the ordinary ones, so a
//! one-minute check doesn't wait behind two half-hour e2e runs. The line itself stays first come,
//! first served: a waiter passes one ahead of it only while that one can't start anyway, or into
//! a free express slot, so a long run is never kept from a slot it could take, and no run starves.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Runs whose label's recent runs mostly took at most this long are short.
pub const SHORT_MS: u64 = 3 * 60_000;
/// A run counted as short that has run this long counts as long from then on, so a wrong guess
/// holds an express slot only briefly.
pub const OVERRUN_MS: u64 = 5 * 60_000;
/// How many of a label's last runs are looked at.
const LABEL_RUNS: usize = 5;
/// How many of the last runs sharing the label's last word are looked at, when the label itself
/// has too few.
const WORD_RUNS: usize = 10;
/// Fewer runs than this say nothing.
const MIN_RUNS: usize = 3;

/// What a label's history says about how long its next run takes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expect {
    /// What three in four of the runs looked at took at most (their 75th percentile), in ms.
    pub ms: u64,
    /// How many runs were looked at.
    pub runs: usize,
    /// The label's last word, when it was the runs sharing that word that were looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word: Option<String>,
}

impl Expect {
    pub fn short(&self) -> bool {
        self.ms <= SHORT_MS
    }
}

impl std::fmt::Display for Expect {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let whose = match &self.word {
            Some(w) => format!("the last {} `{w}` runs", self.runs),
            None => format!("its last {} runs", self.runs),
        };
        let not = if self.short() { "" } else { "not " };
        write!(
            f,
            "{not}short: 3 in 4 of {whose} took at most {}",
            secs(self.ms)
        )
    }
}

fn secs(ms: u64) -> String {
    match ms / 1000 {
        s if s < 120 => format!("{s}s"),
        s => format!("{}m", s / 60),
    }
}

/// The label's last word, with trailing digits dropped: `gate` for `pr12-gate2`, `e2e` for
/// `web:e2e`. Generic labels such as `e2e` or `install` are their own word.
pub fn word(label: &str) -> Option<String> {
    label
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()))
        .rfind(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Run times per label and per last word, oldest first.
#[derive(Debug, Default)]
pub struct History {
    by_label: HashMap<String, Vec<u64>>,
    by_word: HashMap<String, Vec<u64>>,
}

impl History {
    /// Adds a finished run; runs must be added in the order they finished.
    pub fn push(&mut self, label: &str, run_ms: u64) {
        self.by_label
            .entry(label.to_string())
            .or_default()
            .push(run_ms);
        if let Some(w) = word(label) {
            self.by_word.entry(w).or_default().push(run_ms);
        }
    }

    /// The label's own last runs if it has enough, else those sharing its last word, else none.
    pub fn expect(&self, label: &str) -> Option<Expect> {
        let last = |runs: Option<&Vec<u64>>, n: usize| {
            let runs = runs?;
            let tail = &runs[runs.len().saturating_sub(n)..];
            (tail.len() >= MIN_RUNS).then(|| {
                let mut sorted = tail.to_vec();
                sorted.sort_unstable();
                (sorted[(sorted.len() * 3).div_ceil(4) - 1], sorted.len())
            })
        };
        if let Some((ms, runs)) = last(self.by_label.get(label), LABEL_RUNS) {
            return Some(Expect {
                ms,
                runs,
                word: None,
            });
        }
        let w = word(label)?;
        let (ms, runs) = last(self.by_word.get(&w), WORD_RUNS)?;
        Some(Expect {
            ms,
            runs,
            word: Some(w),
        })
    }
}

/// Whether a run counts as short now: expected short, and not yet past [`OVERRUN_MS`].
pub fn counts_short(expect: Option<&Expect>, ran_ms: u64) -> bool {
    expect.is_some_and(Expect::short) && ran_ms < OVERRUN_MS
}

/// A waiter's place: higher ones go first, and within one it is first come, first served.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

/// A waiter moves up one priority for each this long it has waited, so a low one never starves.
/// It is the default `--timeout`: by then every run going when it joined has ended or been
/// stopped, so a low run waits at most about one run's length longer than a normal one would.
pub const AGE_MS: u64 = 30 * 60_000;

impl Priority {
    pub fn is_normal(&self) -> bool {
        *self == Priority::Normal
    }

    /// The priority it has after waiting `waited_ms`.
    pub fn aged(self, waited_ms: u64) -> Priority {
        match (self as u64).saturating_add(waited_ms / AGE_MS) {
            0 => Priority::Low,
            1 => Priority::Normal,
            _ => Priority::High,
        }
    }
}

impl std::fmt::Display for Priority {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
        })
    }
}

/// How many runs may go at once: `slots` of any kind, and `express` more that only short runs
/// may use. Fewer than `express` short runs going always leaves room for another, even when more
/// runs go than that adds up to (the live count was lowered, say).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Room {
    pub slots: usize,
    pub express: usize,
}

impl Room {
    fn express_free(&self, running: &[bool]) -> bool {
        running.iter().filter(|s| **s).count() < self.express
    }

    /// Whether a run that is short or not could start next to `running` (true for each running
    /// run that counts as short).
    pub fn fits(&self, short: bool, running: &[bool]) -> bool {
        let all = running.len();
        let long = running.iter().filter(|s| !**s).count();
        let total = all < self.slots + self.express;
        if short {
            total || self.express_free(running)
        } else {
            long < self.slots && total
        }
    }

    /// Whether the waiter `me` may start, given the waiters ahead of it in line and the runs
    /// going. A short one with a free express slot waits only for short ones ahead: starting it
    /// takes no slot a long one could have.
    pub fn turn(&self, ahead: &[bool], me: bool, running: &[bool]) -> Turn {
        let express = me && self.express_free(running);
        if ahead
            .iter()
            .any(|&s| (s || !express) && self.fits(s, running))
        {
            Turn::Ahead
        } else if self.fits(me, running) {
            Turn::Go
        } else {
            Turn::Full
        }
    }
}

/// Long runs nobody waits on run in a lane of their own, this many at a time, beside the slots:
/// a sweep held a slot for hours while one-minute checks queued behind it. They run niced and still
/// need the free memory, so the lane costs the others little.
pub const LOW_LANE: usize = 1;

/// Whether a run goes in the low lane: `--priority low` and not short (by its expectation, or
/// overrun). Its original priority counts, not the one it has aged to.
pub fn low_lane(priority: Priority, short: bool) -> bool {
    priority == Priority::Low && !short
}

/// [`Room::turn`] for a waiter in the low lane, given how many in the lane are ahead of it and
/// running; nobody outside the lane counts.
pub fn lane_turn(ahead: usize, running: usize) -> Turn {
    if running >= LOW_LANE {
        Turn::Full
    } else if ahead > 0 {
        Turn::Ahead
    } else {
        Turn::Go
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Turn {
    /// It may start.
    Go,
    /// One ahead of it in line could start now, so that one goes first.
    Ahead,
    /// Nobody ahead could start, and neither can it.
    Full,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(runs: &[(&str, u64)]) -> History {
        let mut h = History::default();
        for (label, ms) in runs {
            h.push(label, *ms);
        }
        h
    }

    #[test]
    fn gates_and_checks_are_short_despite_an_outlier_and_sweeps_are_not() {
        for (label, secs) in [
            ("pr-gate", [92, 81, 2127, 74, 92]),
            ("pr-check", [120, 10, 25, 605, 110]),
            ("clippy", [87, 104, 9, 35, 12]),
            ("e2e", [67, 45, 188, 66, 38]),
            ("build", [63, 68, 51, 41, 6]),
        ] {
            let h = history(&secs.map(|s| (label, s * 1000)));
            assert!(h.expect(label).unwrap().short(), "{label}");
        }
        for (label, mins) in [("sweep", [25, 1, 64, 7, 49]), ("det", [78, 33, 1, 37, 28])] {
            let h = history(&mins.map(|m| (label, m * 60_000)));
            assert!(!h.expect(label).unwrap().short(), "{label}");
        }
    }

    #[test]
    fn only_a_labels_last_five_runs_count_and_one_slow_one_is_forgiven() {
        let h = history(&[
            ("fmt", 900_000),
            ("fmt", 5_000),
            ("fmt", 9_000),
            ("fmt", 700_000),
            ("fmt", 8_000),
            ("fmt", 6_000),
        ]);
        let e = h.expect("fmt").unwrap();
        assert_eq!((e.ms, e.runs, e.word.as_deref()), (9_000, 5, None));
        assert!(e.short());
        assert_eq!(
            e.to_string(),
            "short: 3 in 4 of its last 5 runs took at most 9s"
        );
    }

    #[test]
    fn two_slow_runs_among_the_last_five_make_a_label_not_short() {
        let h = history(&[
            ("e2e", 30_000),
            ("e2e", 900_000),
            ("e2e", 40_000),
            ("e2e", 960_000),
            ("e2e", 20_000),
        ]);
        let e = h.expect("e2e").unwrap();
        assert!(!e.short());
        assert_eq!(
            e.to_string(),
            "not short: 3 in 4 of its last 5 runs took at most 15m"
        );
    }

    #[test]
    fn a_label_with_too_few_runs_falls_back_to_its_last_word_then_to_nothing() {
        let h = history(&[
            ("a-gate", 20_000),
            ("b-gate2", 30_000),
            ("c-gate", 10_000),
            ("new-gate", 1_000),
        ]);
        let e = h.expect("new-gate").unwrap();
        assert_eq!((e.ms, e.runs, e.word.as_deref()), (20_000, 4, Some("gate")));
        assert_eq!(
            e.to_string(),
            "short: 3 in 4 of the last 4 `gate` runs took at most 20s"
        );
        assert_eq!(h.expect("lint"), None);
        assert_eq!(history(&[("x", 1), ("x", 1)]).expect("x"), None);
    }

    #[test]
    fn the_last_word_drops_separators_trailing_digits_and_case() {
        assert_eq!(word("pr12-gate2").as_deref(), Some("gate"));
        assert_eq!(word("web:e2e").as_deref(), Some("e2e"));
        assert_eq!(word("e2e").as_deref(), Some("e2e"));
        assert_eq!(word("Build").as_deref(), Some("build"));
        assert_eq!(word("monitor-42").as_deref(), Some("monitor"));
        assert_eq!(word("--"), None);
    }

    #[test]
    fn a_short_run_counts_as_long_once_it_overruns() {
        let short = Expect {
            ms: 10_000,
            runs: 5,
            word: None,
        };
        let long = Expect {
            ms: 600_000,
            ..short.clone()
        };
        assert!(counts_short(Some(&short), 1_000));
        assert!(!counts_short(Some(&short), OVERRUN_MS));
        assert!(!counts_short(Some(&long), 0));
        assert!(!counts_short(None, 0));
    }

    const ROOM: Room = Room {
        slots: 2,
        express: 1,
    };

    #[test]
    fn short_runs_may_use_the_express_slot_and_long_ones_may_not() {
        let two_long = [false, false];
        assert!(!ROOM.fits(false, &two_long));
        assert!(ROOM.fits(true, &two_long));
        assert!(!ROOM.fits(true, &[false, false, true]));
        // Short runs in the ordinary slots leave them to a long one, up to the total.
        assert!(ROOM.fits(false, &[true, true]));
        assert!(!ROOM.fits(false, &[true, true, true]));
        let off = Room {
            slots: 2,
            express: 0,
        };
        assert!(!off.fits(true, &two_long));
    }

    #[test]
    fn a_free_express_slot_stays_free_for_a_short_run_however_many_long_ones_run() {
        // The live count was lowered, or older waiters started past it.
        let over = [false; 5];
        assert!(ROOM.fits(true, &over));
        assert!(!ROOM.fits(false, &over));
        assert!(!ROOM.fits(true, &[false, false, false, true]));
    }

    #[test]
    fn long_waiters_never_hold_back_a_short_one_with_a_free_express_slot() {
        let two_long = [false, false];
        assert_eq!(ROOM.turn(&[false], true, &two_long), Turn::Go);
        assert_eq!(ROOM.turn(&[false], false, &two_long), Turn::Full);
        // Even one that could start: the express slot isn't its to take.
        assert_eq!(ROOM.turn(&[false], true, &[false]), Turn::Go);
        // Short ones keep their order.
        assert_eq!(ROOM.turn(&[false, true], true, &two_long), Turn::Ahead);
        // With the express slot taken, it waits its turn behind one that could start.
        assert_eq!(ROOM.turn(&[false], true, &[true]), Turn::Ahead);
        assert_eq!(ROOM.turn(&[], false, &[false]), Turn::Go);
    }

    #[test]
    fn a_stream_of_short_runs_never_keeps_a_long_one_from_a_free_slot() {
        // A long run waits at the head while short ones keep arriving behind it.
        let mut running: Vec<bool> = vec![false, false];
        let mut started_long = false;
        for _ in 0..10 {
            if ROOM.turn(&[], false, &running) == Turn::Go {
                started_long = true;
                break;
            }
            if ROOM.turn(&[false], true, &running) == Turn::Go {
                running.push(true);
            }
            // The oldest run ends.
            running.remove(0);
        }
        assert!(started_long, "the long run never started: {running:?}");
    }

    #[test]
    fn a_waiter_ages_up_one_level_every_age_ms_up_to_high() {
        use Priority::*;
        assert_eq!(Low.aged(AGE_MS - 1), Low);
        assert_eq!(Low.aged(AGE_MS), Normal);
        assert_eq!(Low.aged(2 * AGE_MS), High);
        assert_eq!(Normal.aged(AGE_MS), High);
        assert_eq!(High.aged(10 * AGE_MS), High);
    }

    #[test]
    fn long_low_priority_runs_wait_only_for_each_other_in_their_lane() {
        assert!(low_lane(Priority::Low, false));
        assert!(!low_lane(Priority::Low, true));
        assert!(!low_lane(Priority::Normal, false));
        assert_eq!(lane_turn(0, 0), Turn::Go);
        assert_eq!(lane_turn(1, 0), Turn::Ahead);
        assert_eq!(lane_turn(0, LOW_LANE), Turn::Full);
    }

    #[test]
    fn with_express_off_the_line_is_plain_fifo() {
        let off = Room {
            slots: 1,
            express: 0,
        };
        assert_eq!(off.turn(&[], true, &[false]), Turn::Full);
        assert_eq!(off.turn(&[false], true, &[false]), Turn::Full);
        assert_eq!(off.turn(&[false], true, &[]), Turn::Ahead);
        assert_eq!(off.turn(&[], false, &[]), Turn::Go);
    }
}
