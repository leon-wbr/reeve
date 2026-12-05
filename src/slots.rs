//! The live slot count of `reeve heavy`: one file in the state dir that every waiter reads on
//! each check, so `reeve heavy slots 3` takes effect for the whole queue at once. Without it each
//! waiter keeps the `--slots` (or `REEVE_HEAVY_SLOTS`) it started with.
//!
//! In auto mode the count follows the machine. There is no daemon: the waiters that check under
//! the queue's lock take turns sampling the load, at most every [`SAMPLE_MS`], and step the count
//! by one. Up needs headroom (two cores idle over the sample, so one stays free for the terminal
//! once the next run starts, and memory for one more run above the floor), and comes at most every
//! [`UP_MS`], so a new run's load shows before the next step. Down comes on pressure (the CPU
//! nearly all busy, or busy with much of it in the kernel, or memory below the floor; with under
//! two cores idle also a run queue twice the cores), at most every [`DOWN_MS`], and drops to what
//! is running at most, so nothing more starts. Between the two it holds. Nothing running is ever
//! stopped. The load average lags minutes behind a spike, so idle cores overrule it.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// CPU ticks since boot: user, nice, system, idle.
pub type Ticks = [u64; 4];

/// The live setting, in `slots.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Live {
    /// The slot count now, set by hand or by auto mode.
    pub slots: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<Auto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Auto {
    pub min: usize,
    pub max: usize,
    /// When the count last changed, ms since the epoch.
    pub changed: u64,
    /// When the load was last sampled, and its CPU ticks then.
    pub sampled: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticks: Option<Ticks>,
    /// What the last sample said, for `reeve heavy slots`.
    #[serde(default)]
    pub why: String,
}

/// The load is looked at no more often than this; CPU use is averaged over the time between.
pub const SAMPLE_MS: u64 = 10_000;
/// A slot is added at most this often, so the last run's load shows before the next is judged.
pub const UP_MS: u64 = 60_000;
/// A slot is taken away at most this often.
pub const DOWN_MS: u64 = 20_000;
/// Cores kept free for interactive use.
const RESERVE_CORES: f64 = 1.0;
/// Memory one more run is expected to need, in GB, on top of the floor.
const RUN_GB: f64 = 2.0;

/// What the OS says, read by [`sample`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub ticks: Option<Ticks>,
    pub load1: Option<f64>,
    pub cores: usize,
    pub free_gb: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    Up,
    Hold,
    Down,
}

/// Whether the machine has room for one more run, has too little, or neither, and why. `busy` and
/// `sys` are the shares of all CPU time between two samples spent busy and in the kernel.
pub fn judge(prev: &Ticks, s: &Sample, floor_gb: f64) -> (Step, String) {
    let cur = s.ticks.unwrap_or(*prev);
    let d: Vec<f64> = (0..4)
        .map(|i| cur[i].saturating_sub(prev[i]) as f64)
        .collect();
    let all: f64 = d.iter().sum();
    let (busy, sys) = if all > 0.0 {
        ((all - d[3]) / all, d[2] / all)
    } else {
        (0.0, 0.0)
    };
    let cores = s.cores.max(1) as f64;
    let idle_cores = (1.0 - busy) * cores;
    let mut why = format!("cpu {:.0}% busy ({:.0}% sys)", busy * 100.0, sys * 100.0);
    if let Some(l) = s.load1 {
        why += &format!(", load {l:.1} on {} cores", s.cores);
    }
    if let Some(f) = s.free_gb {
        why += &format!(", {f:.1} GB free");
    }
    let spare = idle_cores >= RESERVE_CORES + 1.0;
    let queued = !spare && s.load1.is_some_and(|l| l > 2.0 * cores);
    let free = s.free_gb.unwrap_or(f64::INFINITY);
    let step = if all <= 0.0 {
        Step::Hold
    } else if busy >= 0.95 || (busy >= 0.85 && sys >= 0.25) || queued || free < floor_gb {
        Step::Down
    } else if spare && free >= floor_gb + RUN_GB {
        Step::Up
    } else {
        Step::Hold
    };
    (step, why)
}

impl Live {
    /// Auto mode between `min` and `max`, starting from `slots`.
    pub fn auto(slots: usize, min: usize, max: usize, now: u64) -> Live {
        Live {
            slots: slots.clamp(min, max),
            auto: Some(Auto {
                min,
                max,
                changed: now,
                sampled: 0,
                ticks: None,
                why: String::new(),
            }),
        }
    }

    /// In auto mode, samples the load if it is time and steps the count; says whether anything
    /// changed that should be written back. `running` and `waiting` are the queue's runs.
    pub fn tick(
        &mut self,
        probe: &dyn Fn() -> Sample,
        floor_gb: f64,
        running: usize,
        waiting: usize,
        now: u64,
    ) -> bool {
        let slots = self.slots;
        let Some(a) = &mut self.auto else {
            return false;
        };
        if now.saturating_sub(a.sampled) < SAMPLE_MS {
            return false;
        }
        let s = probe();
        let prev = a.ticks;
        a.sampled = now;
        a.ticks = s.ticks;
        let Some(prev) = prev else {
            a.why = "first sample taken".into();
            return true;
        };
        let (step, why) = judge(&prev, &s, floor_gb);
        let since = now.saturating_sub(a.changed);
        let next = match step {
            Step::Up if waiting > 0 && running >= slots && since >= UP_MS => (slots + 1).min(a.max),
            Step::Down if since >= DOWN_MS => slots.saturating_sub(1).min(running).max(a.min),
            _ => slots,
        };
        let verdict = match step {
            Step::Up if waiting == 0 || running < slots => "room, nothing waits for it",
            Step::Up => "room for one more",
            Step::Hold => "holding",
            Step::Down => "too busy",
        };
        a.why = format!("{verdict}: {why}");
        if next != slots {
            a.changed = now;
            self.slots = next;
        }
        true
    }

    /// One line for `reeve heavy slots`.
    pub fn describe(&self) -> String {
        match &self.auto {
            None => format!(
                "slots: {} (live; `reeve heavy slots clear` drops it)",
                self.slots
            ),
            Some(a) => {
                let why = if a.why.is_empty() {
                    String::new()
                } else {
                    format!("; {}", a.why)
                };
                format!(
                    "slots: auto, now {} (min {}, max {}){why}",
                    self.slots, a.min, a.max
                )
            }
        }
    }
}

pub fn path(root: &Path) -> std::path::PathBuf {
    root.join("slots.json")
}

pub fn read(root: &Path) -> Option<Live> {
    serde_json::from_slice(&std::fs::read(path(root)).ok()?).ok()
}

/// Written aside and renamed into place, so a reader never sees half of it.
pub fn write(root: &Path, live: &Live) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    let tmp = root.join(".slots.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(live)?)?;
    std::fs::rename(tmp, path(root))
}

/// The load now: CPU ticks, the 1-minute load average, cores and free memory.
pub fn sample() -> Sample {
    let mut load = [0f64; 3];
    let load1 = (unsafe { libc::getloadavg(load.as_mut_ptr(), 3) } >= 1).then_some(load[0]);
    Sample {
        ticks: ticks(),
        load1,
        cores: std::thread::available_parallelism().map_or(1, |n| n.get()),
        free_gb: crate::mem::probe().map(|m| m.free_gb()),
    }
}

#[cfg(target_os = "macos")]
fn ticks() -> Option<Ticks> {
    let mut info = libc::host_cpu_load_info { cpu_ticks: [0; 4] };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    #[allow(deprecated)]
    let ok = unsafe {
        libc::host_statistics(
            libc::mach_host_self(),
            libc::HOST_CPU_LOAD_INFO,
            &mut info as *mut libc::host_cpu_load_info as libc::host_info_t,
            &mut count,
        )
    } == 0;
    let t = info.cpu_ticks.map(u64::from);
    let (u, s, i, n) = (
        libc::CPU_STATE_USER as usize,
        libc::CPU_STATE_SYSTEM as usize,
        libc::CPU_STATE_IDLE as usize,
        libc::CPU_STATE_NICE as usize,
    );
    ok.then_some([t[u], t[n], t[s], t[i]])
}

#[cfg(not(target_os = "macos"))]
fn ticks() -> Option<Ticks> {
    parse_proc_stat(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// The `cpu` line of /proc/stat: user, nice, system, idle (with iowait counted as idle).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_proc_stat(s: &str) -> Option<Ticks> {
    let f: Vec<u64> = s
        .lines()
        .find(|l| l.starts_with("cpu "))?
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    Some([
        *f.first()?,
        *f.get(1)?,
        *f.get(2)?,
        f.get(3)? + f.get(4).unwrap_or(&0),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sample whose CPU spent `busy` of 1000 ticks busy, `sys` of them in the kernel.
    fn at(busy: u64, sys: u64, load1: f64, free_gb: f64) -> Sample {
        Sample {
            ticks: Some([1000 + busy - sys, 0, 1000 + sys, 1000 + 1000 - busy]),
            load1: Some(load1),
            cores: 10,
            free_gb: Some(free_gb),
        }
    }

    const START: Ticks = [1000, 0, 1000, 1000];

    #[test]
    fn a_sample_reads_as_room_pressure_or_neither() {
        let step = |s: Sample| judge(&START, &s, 2.0).0;
        assert_eq!(step(at(500, 50, 5.0, 8.0)), Step::Up);
        // Today's machine: all cores busy, a third of it in the kernel, load 28.
        let (s, why) = judge(&START, &at(970, 310, 28.0, 3.0), 2.0);
        assert_eq!(s, Step::Down);
        assert_eq!(
            why,
            "cpu 97% busy (31% sys), load 28.0 on 10 cores, 3.0 GB free"
        );
        assert_eq!(step(at(880, 300, 9.0, 8.0)), Step::Down);
        assert_eq!(step(at(500, 50, 5.0, 1.5)), Step::Down);
        // Idle cores overrule a load average that lags behind a spike.
        assert_eq!(step(at(500, 50, 25.0, 8.0)), Step::Up);
        assert_eq!(step(at(670, 50, 11.6, 8.0)), Step::Up);
        // With under two cores idle, a run queue twice the cores is pressure.
        assert_eq!(step(at(850, 50, 25.0, 8.0)), Step::Down);
        // Less than two cores idle: the reserve core would go to the next run.
        assert_eq!(step(at(850, 50, 8.0, 8.0)), Step::Hold);
        // Memory for the floor but not for one more run.
        assert_eq!(step(at(500, 50, 5.0, 3.0)), Step::Hold);
        // No time passed between samples: nothing to judge.
        assert_eq!(
            step(Sample {
                ticks: Some(START),
                ..at(0, 0, 1.0, 8.0)
            }),
            Step::Hold
        );
    }

    /// Ticks `secs` seconds after START with `busy` per mille busy throughout.
    fn after(base: Ticks, busy: u64, load1: f64) -> Sample {
        let s = at(busy, 50.min(busy), load1, 8.0);
        let t = s.ticks.unwrap();
        Sample {
            ticks: Some([0, 1, 2, 3].map(|i| base[i] + t[i] - START[i])),
            ..s
        }
    }

    fn live(slots: usize) -> Live {
        let mut l = Live::auto(slots, 1, 4, 0);
        l.auto.as_mut().unwrap().ticks = Some(START);
        l
    }

    #[test]
    fn auto_adds_a_slot_while_runs_wait_and_there_is_room_at_most_once_a_minute() {
        let mut l = live(2);
        let idle = after(START, 300, 3.0);
        // A run waits and both slots are taken: one more.
        assert!(l.tick(&|| idle, 2.0, 2, 1, UP_MS));
        assert_eq!(l.slots, 3);
        assert!(
            l.describe().contains("room for one more"),
            "{}",
            l.describe()
        );
        // Ten seconds on there is still room, but the last step was too recent.
        let t = l.auto.as_ref().unwrap().ticks.unwrap();
        assert!(l.tick(&|| after(t, 300, 3.0), 2.0, 3, 1, UP_MS + SAMPLE_MS));
        assert_eq!(l.slots, 3);
        // Nothing waits: room alone doesn't add a slot.
        let t = l.auto.as_ref().unwrap().ticks.unwrap();
        assert!(l.tick(&|| after(t, 300, 3.0), 2.0, 3, 0, 3 * UP_MS));
        assert_eq!(l.slots, 3);
        let t = l.auto.as_ref().unwrap().ticks.unwrap();
        l.tick(&|| after(t, 300, 3.0), 2.0, 3, 1, 4 * UP_MS);
        assert_eq!(l.slots, 4);
        let t = l.auto.as_ref().unwrap().ticks.unwrap();
        l.tick(&|| after(t, 300, 3.0), 2.0, 4, 1, 6 * UP_MS);
        assert_eq!(l.slots, 4, "never past max");
    }

    #[test]
    fn auto_steps_up_on_idle_cores_while_the_load_average_is_still_high() {
        // 5 Dec 2026: held at 2 slots for many minutes with 4 runs waiting.
        let mut l = live(2);
        l.tick(&|| after(START, 670, 11.6), 2.0, 2, 4, UP_MS);
        assert_eq!(l.slots, 3, "{}", l.describe());
    }

    #[test]
    fn under_pressure_auto_drops_to_what_runs_and_never_below_min() {
        let mut l = live(4);
        let busy = |l: &Live| after(l.auto.as_ref().unwrap().ticks.unwrap(), 990, 28.0);
        let s = busy(&l);
        assert!(l.tick(&|| s, 2.0, 2, 3, DOWN_MS));
        assert_eq!(
            l.slots, 2,
            "down to the two running, so nothing more starts"
        );
        let s = busy(&l);
        l.tick(&|| s, 2.0, 2, 3, DOWN_MS + SAMPLE_MS);
        assert_eq!(l.slots, 2, "a step down at most every DOWN_MS");
        let s = busy(&l);
        l.tick(&|| s, 2.0, 2, 3, 2 * DOWN_MS);
        assert_eq!(l.slots, 1);
        let s = busy(&l);
        l.tick(&|| s, 2.0, 2, 3, 3 * DOWN_MS);
        assert_eq!(l.slots, 1, "never below min");
        assert!(
            l.describe()
                .starts_with("slots: auto, now 1 (min 1, max 4); too busy: cpu 99%")
        );
    }

    #[test]
    fn auto_samples_at_most_every_sample_ms_and_starts_from_a_first_sample() {
        let mut l = Live::auto(9, 1, 4, 0);
        assert_eq!(l.slots, 4, "clamped into min..max");
        let s = at(500, 50, 3.0, 8.0);
        assert!(l.tick(&|| s, 2.0, 4, 1, SAMPLE_MS));
        assert_eq!(l.slots, 4);
        assert!(!l.tick(&|| panic!("sampled too soon"), 2.0, 4, 1, SAMPLE_MS + 1));
        let mut fixed = Live {
            slots: 3,
            auto: None,
        };
        assert!(!fixed.tick(
            &|| panic!("a fixed count samples nothing"),
            2.0,
            3,
            1,
            UP_MS
        ));
    }

    #[test]
    fn the_setting_round_trips_through_its_file() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(read(d.path()), None);
        let l = Live::auto(2, 1, 5, 7);
        write(d.path(), &l).unwrap();
        assert_eq!(read(d.path()), Some(l));
    }

    #[test]
    fn proc_stat_gives_user_nice_system_and_idle_with_iowait() {
        let s = "cpu  10 2 30 400 5 0 0 0 0 0\ncpu0 1 1 1 1 1\n";
        assert_eq!(parse_proc_stat(s), Some([10, 2, 30, 405]));
        assert_eq!(parse_proc_stat("intr 1"), None);
    }

    #[test]
    fn the_real_sample_reads_this_machine() {
        let s = sample();
        assert!(s.cores >= 1);
        assert!(s.ticks.is_some() && s.load1.is_some(), "{s:?}");
    }
}
