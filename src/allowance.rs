//! Allowances: budgets that expire when unused (see docs/allowances.md). The ledger lives in
//! reeve's state dir at `usage/allowances.json` (`REEVE_ALLOWANCES` overrides the path) and is
//! migrated on first use from the seed at `usage/anthropic-allowance.json`. An estimate is the
//! last anchor (a balance read off a dashboard) minus spend logged since it, from the CSVs the
//! ledger names; with no anchor this cycle it is the full amount minus spend since the cycle
//! start. When an Anthropic admin key resolves, the cost report
//! (`GET /v1/organizations/cost_report`) replaces the logs for the spend since the cycle start.

use crate::msg::{fmt_utc, parse_utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const DAY: u64 = 86_400;
const COST_REPORT_TIMEOUT: Duration = Duration::from_secs(20);
const COST_REPORT_URL: &str = "https://api.anthropic.com/v1/organizations/cost_report";
const COST_REPORT_SOURCE: &str = "Anthropic cost report, GET /v1/organizations/cost_report";
/// A reset this close with more than this share of the amount left is worth spending up.
const EXPIRING_SECS: u64 = 3 * DAY;
const EXPIRING_SHARE: f64 = 0.10;

fn default_v() -> u64 {
    1
}

fn monthly() -> Period {
    Period::Monthly
}

/// How often an allowance resets: a calendar month (on a fixed day), a week or a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Period {
    Daily,
    Weekly,
    Monthly,
}

impl Period {
    fn parse(s: &str) -> Option<Period> {
        match s.trim().to_ascii_lowercase().as_str() {
            "daily" | "day" | "1d" => Some(Period::Daily),
            "weekly" | "week" | "7d" => Some(Period::Weekly),
            "monthly" | "month" | "30d" => Some(Period::Monthly),
            _ => None,
        }
    }

    fn add(self, at: u64) -> u64 {
        match self {
            Period::Daily => at + DAY,
            Period::Weekly => at + 7 * DAY,
            Period::Monthly => add_months(at, 1),
        }
    }

    fn sub_one(self, at: u64) -> u64 {
        match self {
            Period::Daily => at.saturating_sub(DAY),
            Period::Weekly => at.saturating_sub(7 * DAY),
            Period::Monthly => add_months(at, -1),
        }
    }
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

/// The same day-of-month `n` months from `at` (midnight UTC), clamped to the month's last day.
fn add_months(at: u64, n: i32) -> u64 {
    let (y, m, d) = crate::feedback::civil(at / DAY);
    let total = y as i64 * 12 + (m as i64 - 1) + i64::from(n);
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let nd = (d as i64).min(days_in_month(ny, nm));
    let s = format!("{ny:04}-{nm:02}-{nd:02}T00:00:00Z");
    parse_utc(&s).unwrap_or(at)
}

/// `YYYY-MM-DD` (a UTC date) as midnight epoch seconds.
fn date_parse(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' || !b[..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    parse_utc(&format!("{s}T00:00:00Z"))
}

fn date_fmt(secs: u64) -> String {
    fmt_utc(secs)[..10].to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Anchor {
    pub at: String,
    pub remaining_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpendLog {
    pub path: String,
    pub cost_column: String,
    pub time_column: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Planned {
    pub what: String,
    pub budget_usd: f64,
}

/// How far a new anchor was from the estimate it replaced: positive means the logs counted more
/// spend than really happened, negative that they missed some.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Drift {
    pub at: String,
    pub estimate_usd: f64,
    pub anchor_usd: f64,
    pub drift_usd: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Allowance {
    pub name: String,
    pub label: String,
    /// `anthropic` for the allowance the Admin API cost report can read; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub amount_usd: f64,
    #[serde(default = "monthly")]
    pub period: Period,
    /// `YYYY-MM-DD`, the next reset (midnight UTC).
    pub next_reset: String,
    #[serde(default)]
    pub anchors: Vec<Anchor>,
    #[serde(default)]
    pub spend_logs: Vec<SpendLog>,
    #[serde(default)]
    pub planned: Vec<Planned>,
    #[serde(default)]
    pub drifts: Vec<Drift>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default = "default_v")]
    pub v: u64,
    #[serde(default)]
    pub allowances: Vec<Allowance>,
}

/// One allowance as `reeve usage` shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AllowanceReading {
    pub name: String,
    pub label: String,
    pub amount_usd: f64,
    /// Estimated (or cost-report) balance left in this cycle, never below zero.
    pub remaining_usd: f64,
    /// When the balance was anchored, as `YYYY-MM-DDTHH:MM:SSZ`.
    pub anchored_at: String,
    pub resets_at: String,
    pub pace_per_day_usd: f64,
    pub planned_usd: f64,
    /// `est` (anchor minus logged spend) or `cost report`.
    pub source: String,
    /// Whole days until expiry when the nudge applies (see [`EXPIRING_SECS`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in_days: Option<u64>,
}

/// What an estimate is based on, before rounding for display.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    /// Balance left before clamping at zero; the drift an anchor is judged against.
    pub remaining_raw: f64,
    pub remaining_usd: f64,
    pub anchored_at: u64,
    pub next_reset: u64,
    pub cycle_start: u64,
    pub pace_per_day_usd: f64,
    pub planned_usd: f64,
    pub source: &'static str,
    pub cost_spend_usd: Option<f64>,
}

pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn signed_money(v: f64) -> String {
    if v < 0.0 {
        format!("-${:.2}", -v)
    } else {
        format!("+${:.2}", v)
    }
}

pub(crate) fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::home_dir().map_or_else(|| PathBuf::from(path), |h| h.join(rest)),
        None => PathBuf::from(path),
    }
}

/// The ledger path: `$REEVE_ALLOWANCES`, else `$XDG_STATE_HOME/reeve/usage/allowances.json`.
pub fn ledger_path() -> std::io::Result<PathBuf> {
    match std::env::var_os("REEVE_ALLOWANCES").filter(|v| !v.is_empty()) {
        Some(p) => Ok(PathBuf::from(p)),
        None => Ok(crate::workers::Registry::default_dir()?.join("usage/allowances.json")),
    }
}

/// The seed the ledger migrates from on first use, beside it in reeve's usage dir.
pub fn seed_path() -> std::io::Result<PathBuf> {
    Ok(crate::workers::Registry::default_dir()?.join("usage/anthropic-allowance.json"))
}

fn validate(a: &Allowance) -> Result<(), String> {
    if a.name.trim().is_empty() {
        return Err("an allowance has no name".into());
    }
    if !a.amount_usd.is_finite() || a.amount_usd <= 0.0 {
        return Err(format!("allowance {} has no positive amount", a.name));
    }
    if date_parse(&a.next_reset).is_none() {
        return Err(format!(
            "allowance {} has a next_reset that is not YYYY-MM-DD: {:?}",
            a.name, a.next_reset
        ));
    }
    for anchor in &a.anchors {
        if parse_utc(&anchor.at).is_none() || !anchor.remaining_usd.is_finite() {
            return Err(format!("allowance {} has a malformed anchor", a.name));
        }
    }
    Ok(())
}

/// The ledger in `v`, migrated from the seed at `seed`, read from `path` when there is one there.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub ledger: Ledger,
    pub migrated: bool,
}

pub fn load_at(path: &Path, seed: &Path) -> std::io::Result<Option<Loaded>> {
    let err = |e: String| std::io::Error::other(e);
    if path.exists() {
        let text = fs::read_to_string(path)
            .map_err(|e| err(format!("allowance ledger {}: {e}", path.display())))?;
        let ledger: Ledger = serde_json::from_str(&text)
            .map_err(|e| err(format!("allowance ledger {}: {e}", path.display())))?;
        for a in &ledger.allowances {
            validate(a).map_err(|e| err(format!("allowance ledger {}: {e}", path.display())))?;
        }
        return Ok(Some(Loaded {
            ledger,
            migrated: false,
        }));
    }
    if seed.exists() {
        let text = fs::read_to_string(seed)
            .map_err(|e| err(format!("allowance seed {}: {e}", seed.display())))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| err(format!("allowance seed {}: {e}", seed.display())))?;
        let ledger = migrate_value(&v)
            .map_err(|e| err(format!("allowance seed {}: {e}", seed.display())))?;
        return Ok(Some(Loaded {
            ledger,
            migrated: true,
        }));
    }
    Ok(None)
}

pub fn load() -> std::io::Result<Option<Loaded>> {
    load_at(&ledger_path()?, &seed_path()?)
}

/// Writes the ledger whole, by a temporary file and a rename, so a reader never sees half of it.
pub fn save_at(path: &Path, ledger: &Ledger) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(ledger)?))?;
    fs::rename(&tmp, path)
}

pub fn save(ledger: &Ledger) -> std::io::Result<()> {
    save_at(&ledger_path()?, ledger)
}

/// The seed format (`allowance_usd`, `next_reset`, `anchors`, `spend_logs`, `planned`) as a
/// one-allowance ledger: the monthly Anthropic API allowance of `docs/allowances.md`.
pub fn migrate_value(v: &Value) -> Result<Ledger, String> {
    let amount = v["allowance_usd"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or("allowance_usd is missing or not a positive number")?;
    let reset_raw = v["next_reset"]
        .as_str()
        .ok_or("next_reset is missing or not text")?;
    let next_reset = if reset_raw.len() > 10 {
        reset_raw[..10].to_string()
    } else {
        reset_raw.to_string()
    };
    if date_parse(&next_reset).is_none() {
        return Err(format!(
            "next_reset is not a YYYY-MM-DD date: {reset_raw:?}"
        ));
    }
    let period = v["period"]
        .as_str()
        .and_then(Period::parse)
        .or_else(|| match v["period_days"].as_u64() {
            Some(1) => Some(Period::Daily),
            Some(7) => Some(Period::Weekly),
            Some(_) => Some(Period::Monthly),
            None => None,
        })
        .unwrap_or(Period::Monthly);
    let num = |o: &Value, keys: &[&str]| keys.iter().find_map(|k| o[*k].as_f64());
    let mut anchors = vec![];
    if let Some(list) = v["anchors"].as_array() {
        for a in list {
            let at = a["at"].as_str().unwrap_or_default();
            let remaining = num(a, &["remaining_usd", "balance_usd"])
                .ok_or("an anchor has no remaining_usd number")?;
            if parse_utc(at).is_none() {
                return Err(format!(
                    "an anchor time is not YYYY-MM-DDTHH:MM:SSZ: {at:?}"
                ));
            }
            anchors.push(Anchor {
                at: at.to_string(),
                remaining_usd: remaining,
                source: a["source"].as_str().map(String::from),
            });
        }
    }
    let mut spend_logs = vec![];
    if let Some(list) = v["spend_logs"].as_array() {
        for s in list {
            let path = s["path"]
                .as_str()
                .ok_or("a spend log has no path")?
                .to_string();
            spend_logs.push(SpendLog {
                path,
                cost_column: s["cost_column"].as_str().unwrap_or("cost_usd").to_string(),
                time_column: s["time_column"].as_str().unwrap_or("time").to_string(),
            });
        }
    }
    let mut planned = vec![];
    if let Some(list) = v["planned"].as_array() {
        for p in list {
            let budget =
                num(p, &["budget_usd", "usd"]).ok_or("a planned spend has no budget_usd number")?;
            planned.push(Planned {
                what: p["what"].as_str().unwrap_or_default().to_string(),
                budget_usd: budget,
            });
        }
    }
    let a = Allowance {
        name: "anthropic-api".into(),
        label: "anthropic api".into(),
        provider: Some("anthropic".into()),
        amount_usd: amount,
        period,
        next_reset,
        anchors,
        spend_logs,
        planned,
        drifts: vec![],
    };
    validate(&a)?;
    Ok(Ledger {
        v: 1,
        allowances: vec![a],
    })
}

/// The effective next reset at `now`: rolled forward whole periods past any that have passed.
pub fn rolled_next_reset(period: Period, next_reset: u64, now: u64) -> u64 {
    let mut next = next_reset;
    while next <= now {
        next = period.add(next);
    }
    next
}

/// Rolls `a` to `now` in place when its reset has passed: the next reset moves on, planned
/// spends of the old cycle drop, and the balance starts again from the full amount.
pub fn apply_rollover(a: &mut Allowance, now: u64) -> bool {
    let Some(reset) = date_parse(&a.next_reset) else {
        return false;
    };
    let next = rolled_next_reset(a.period, reset, now);
    if next == reset {
        return false;
    }
    a.next_reset = date_fmt(next);
    a.planned.clear();
    true
}

fn csv_fields(line: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.trim_end_matches(['\r', '\n']).chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                cur.push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(cur.trim().to_string());
                cur = String::new();
            }
            _ => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    out
}

/// A spend-log time: `YYYY-MM-DDTHH:MM:SSZ`, the same without `Z`, `YYYY-MM-DD HH:MM:SS`,
/// a plain `YYYY-MM-DD` date, or epoch seconds.
fn parse_time_cell(s: &str) -> Option<u64> {
    let s = s.trim().trim_matches('"');
    if let Some(t) = parse_utc(s) {
        return Some(t);
    }
    if s.len() == 10 && s.contains('-') {
        return date_parse(s);
    }
    if s.len() >= 19 {
        let head = &s[..19];
        let t = head.replace(' ', "T");
        if let Some(v) = parse_utc(&format!("{t}Z")) {
            return Some(v);
        }
    }
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    s.parse::<f64>()
        .ok()
        .filter(|f| f.is_finite() && *f >= 0.0)
        .map(|f| f as u64)
}

/// Cost logged in one CSV between `since` and `now` (inclusive); a missing or unreadable log
/// counts nothing, which the next anchor's drift then shows.
fn spend_since(log: &SpendLog, since: u64, now: u64) -> f64 {
    let Ok(file) = fs::File::open(expand(&log.path)) else {
        return 0.0;
    };
    let mut lines = BufReader::new(file).lines();
    let Some(Ok(header)) = lines.next() else {
        return 0.0;
    };
    let cols = csv_fields(&header);
    let (Some(ci), Some(ti)) = (
        cols.iter().position(|c| c == &log.cost_column),
        cols.iter().position(|c| c == &log.time_column),
    ) else {
        return 0.0;
    };
    let mut total = 0.0;
    for line in lines.map_while(Result::ok) {
        let f = csv_fields(&line);
        let (Some(cost), Some(at)) = (f.get(ci), f.get(ti)) else {
            continue;
        };
        let (Ok(cost), Some(at)) = (cost.parse::<f64>(), parse_time_cell(at)) else {
            continue;
        };
        if cost.is_finite() && (since..=now).contains(&at) {
            total += cost;
        }
    }
    total
}

pub fn logged_spend(a: &Allowance, since: u64, now: u64) -> f64 {
    a.spend_logs
        .iter()
        .map(|l| spend_since(l, since, now))
        .sum()
}

/// The balance estimate for `a` at `now`, with `cost_spend` (spend since the cycle start,
/// from the cost report) when one was read.
pub fn estimate(a: &Allowance, now: u64, cost_spend: Option<f64>) -> Estimate {
    let reset = date_parse(&a.next_reset).unwrap_or(now);
    let next_reset = rolled_next_reset(a.period, reset, now);
    let rolled = next_reset != reset;
    let cycle_start = a.period.sub_one(next_reset);
    let (remaining_raw, anchored_at, source) = if let Some(spent) = cost_spend {
        (a.amount_usd - spent, cycle_start, "cost report")
    } else if let Some(anchor) = a
        .anchors
        .iter()
        .filter_map(|x| {
            parse_utc(&x.at)
                .filter(|t| *t >= cycle_start && *t <= now)
                .map(|t| (t, x))
        })
        .max_by_key(|(t, _)| *t)
    {
        let (at, anchor) = anchor;
        (anchor.remaining_usd - logged_spend(a, at, now), at, "est")
    } else {
        (
            a.amount_usd - logged_spend(a, cycle_start, now),
            cycle_start,
            "est",
        )
    };
    let remaining_usd = remaining_raw.max(0.0);
    let secs_left = next_reset.saturating_sub(now);
    Estimate {
        remaining_raw,
        remaining_usd,
        anchored_at,
        next_reset,
        cycle_start,
        pace_per_day_usd: if secs_left > 0 {
            remaining_usd / (secs_left as f64 / DAY as f64)
        } else {
            0.0
        },
        planned_usd: if rolled || a.planned.is_empty() {
            0.0
        } else {
            a.planned.iter().map(|p| p.budget_usd).sum()
        },
        source,
        cost_spend_usd: cost_spend,
    }
}

/// Whether the nudge applies: the reset is under [`EXPIRING_SECS`] away and over
/// [`EXPIRING_SHARE`] of the amount is still left.
pub fn expiring_in(a: &Allowance, est: &Estimate, now: u64) -> Option<u64> {
    let secs_left = est.next_reset.saturating_sub(now);
    (secs_left > 0
        && secs_left < EXPIRING_SECS
        && est.remaining_usd > EXPIRING_SHARE * a.amount_usd
        && est.remaining_usd > 0.0)
        .then_some(secs_left / DAY)
}

pub fn reading_for(a: &Allowance, est: &Estimate, now: u64) -> AllowanceReading {
    AllowanceReading {
        name: a.name.clone(),
        label: a.label.clone(),
        amount_usd: round2(a.amount_usd),
        remaining_usd: round2(est.remaining_usd),
        anchored_at: fmt_utc(est.anchored_at),
        resets_at: fmt_utc(est.next_reset),
        pace_per_day_usd: round2(est.pace_per_day_usd),
        planned_usd: round2(est.planned_usd),
        source: est.source.to_string(),
        expires_in_days: expiring_in(a, est, now),
    }
}

/// `anthropic api  ~$79.50 left of $200 (est., anchored 2026-12-11)  resets in 11d  pace $7.23/day to use it up  planned $10`
pub fn render_reading(r: &AllowanceReading, now: u64) -> String {
    let secs_left = parse_utc(&r.resets_at).map_or(0, |t| t.saturating_sub(now));
    let days = secs_left.div_ceil(DAY);
    let (tilde, source) = if r.source == "cost report" {
        ("", "(cost report)".to_string())
    } else {
        (
            "~",
            format!(
                "(est., anchored {})",
                date_fmt(parse_utc(&r.anchored_at).unwrap_or(0))
            ),
        )
    };
    let line = format!(
        "{}  {}${:.2} left of {} {}  resets in {}d  pace ${:.2}/day to use it up  planned {}",
        r.label,
        tilde,
        r.remaining_usd,
        crate::usage::money(r.amount_usd),
        source,
        days,
        r.pace_per_day_usd,
        crate::usage::money(r.planned_usd),
    );
    match r.expires_in_days {
        Some(0) => format!("{line}  ${:.2} expires in <1d", r.remaining_usd),
        Some(d) => format!("{line}  ${:.2} expires in {d}d", r.remaining_usd),
        None => line,
    }
}

// ---- the Anthropic admin key and cost report ----

/// Where the admin key came from: the environment or a config key command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminSource {
    Env,
    Command,
}

/// An admin key and its source; `Debug` leaves the key out.
#[derive(PartialEq)]
pub struct AdminResolved {
    pub key: String,
    pub source: AdminSource,
}

impl fmt::Debug for AdminResolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdminResolved")
            .field("key", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

#[derive(Debug, PartialEq)]
pub struct AdminFailure {
    pub source: AdminSource,
    pub why: String,
}

fn trimmed(v: &str) -> Option<String> {
    let t = v.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn resolve_admin_from(
    env: Option<String>,
    command: Option<String>,
    run: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<Option<AdminResolved>, AdminFailure> {
    if let Some(key) = env.and_then(|v| trimmed(&v)) {
        return Ok(Some(AdminResolved {
            key,
            source: AdminSource::Env,
        }));
    }
    match command.and_then(|c| trimmed(&c)) {
        Some(cmd) => run(&cmd)
            .map_err(|why| AdminFailure {
                source: AdminSource::Command,
                why,
            })
            .map(|k| {
                k.and_then(|v| trimmed(&v)).map(|key| AdminResolved {
                    key,
                    source: AdminSource::Command,
                })
            }),
        None => Ok(None),
    }
}

fn run_admin_command(cmd: &str) -> Result<Option<String>, String> {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .map_err(|e| format!("admin key command failed: {e}"))?;
    if !out.status.success() {
        return Err(match out.status.code() {
            Some(n) => format!("admin key command failed: exit {n}"),
            None => format!("admin key command failed: {}", out.status),
        });
    }
    Ok(trimmed(&String::from_utf8_lossy(&out.stdout)))
}

fn config_admin_command() -> Option<String> {
    let path = crate::context::config_path()?;
    let text = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v["anthropic"]["admin_key_command"]
        .as_str()
        .map(String::from)
}

/// The admin key, resolved like OpenRouter's (see `crate::openrouter_key`): `ANTHROPIC_ADMIN_KEY`,
/// else `anthropic.admin_key_command` in reeve's config file, run with `sh -c`. Never printed.
pub fn resolve_admin_key() -> Result<Option<AdminResolved>, AdminFailure> {
    resolve_admin_from(
        std::env::var("ANTHROPIC_ADMIN_KEY").ok(),
        config_admin_command(),
        run_admin_command,
    )
}

fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn cost_report_url(starting_at: &str, ending_at: &str, page: Option<&str>) -> String {
    let mut url = format!(
        "{COST_REPORT_URL}?starting_at={}&ending_at={}&group_by%5B%5D=description&limit=1000",
        urlenc(starting_at),
        urlenc(ending_at)
    );
    if let Some(p) = page.filter(|p| !p.is_empty()) {
        url.push_str(&format!("&page_token={}", urlenc(p)));
    }
    url
}

/// The cost report's spend in USD. Amounts arrive as strings of cents (no decimal point) or as
/// numbers/plain dollar strings; non-USD results are skipped.
pub fn cost_spend_from(v: &Value) -> Result<f64, String> {
    fn amount_usd(v: &Value) -> Option<f64> {
        match v {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            Value::String(s) => {
                let s = s.trim();
                let n: f64 = s.parse().ok()?;
                if s.contains(['.', 'e', 'E']) {
                    Some(n)
                } else {
                    Some(n / 100.0)
                }
            }
            _ => None,
        }
    }
    fn bucket_usd(bucket: &Value) -> Option<f64> {
        if let Some(results) = bucket["results"].as_array() {
            let mut total = 0.0;
            let mut seen = false;
            for r in results {
                if let Some(cur) = r["currency"].as_str()
                    && !cur.eq_ignore_ascii_case("USD")
                {
                    continue;
                }
                if let Some(n) = amount_usd(&r["amount"]) {
                    total += n;
                    seen = true;
                }
            }
            return seen.then_some(total);
        }
        amount_usd(&bucket["amount"])
    }
    let buckets: &Vec<Value> = match v.get("data").and_then(Value::as_array) {
        Some(b) => b,
        None => match v.as_array() {
            Some(b) => b,
            None => return Err("cost report reply had no data".into()),
        },
    };
    let mut total = 0.0;
    let mut seen = false;
    for b in buckets {
        if let Some(n) = bucket_usd(b) {
            total += n;
            seen = true;
        }
    }
    if seen {
        Ok(total)
    } else {
        Err("cost report reply had no amounts".into())
    }
}

/// Asks the cost report for `a`'s cycle-to-date spend. The key rides curl's stdin headers
/// (`-H @-`), never its arguments, as with OpenRouter.
fn cost_report_query(key: &str, url: &str) -> Result<Value, String> {
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            &COST_REPORT_TIMEOUT.as_secs().to_string(),
            "-H",
            "@-",
            "-w",
            "\n%{http_code}",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "curl is not on PATH".to_string(),
            _ => format!("cost report request didn't start: {e}"),
        })?;
    let sent = {
        let mut stdin = child.stdin.take().expect("piped");
        let r = stdin
            .write_all(format!("x-api-key: {key}\nanthropic-version: 2023-06-01\n").as_bytes());
        drop(stdin);
        r
    };
    let out = child
        .wait_with_output()
        .map_err(|e| format!("cost report request: {e}"))?;
    sent.map_err(|e| format!("cost report request: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let why = err
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        return Err(if why.is_empty() {
            format!("curl exited with {}", out.status)
        } else {
            why.to_string()
        });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (body, code) = crate::usage::split_http_code(&text);
    let v: Value =
        serde_json::from_str(body).map_err(|_| "cost report reply wasn't JSON".to_string())?;
    if let Some(code) = code.filter(|c| *c >= 400) {
        return Err(match v["error"]["message"].as_str() {
            Some(m) if !m.is_empty() => format!("HTTP {code}: {m}"),
            _ => format!("HTTP {code}"),
        });
    }
    if let Some(e) = v.get("error") {
        let msg = e["message"].as_str().filter(|m| !m.is_empty());
        let ecode = e["code"]
            .as_u64()
            .map(|c| c.to_string())
            .or_else(|| e["code"].as_str().map(str::to_string));
        return Err(match (ecode, msg) {
            (Some(c), Some(m)) => format!("HTTP {c}: {m}"),
            (Some(c), None) => format!("HTTP {c}"),
            (None, Some(m)) => m.to_string(),
            (None, None) => "cost report returned an error".to_string(),
        });
    }
    Ok(v)
}

pub fn cost_report_spend(key: &str, a: &Allowance, now: u64) -> Result<f64, String> {
    let reset = date_parse(&a.next_reset).unwrap_or(now);
    let next = rolled_next_reset(a.period, reset, now);
    let cycle_start = a.period.sub_one(next);
    if now <= cycle_start {
        return Err("the cycle has not started yet".into());
    }
    let mut total = 0.0;
    let mut page: Option<String> = None;
    for _ in 0..20 {
        let url = cost_report_url(&fmt_utc(cycle_start), &fmt_utc(now), page.as_deref());
        let v = cost_report_query(key, &url)?;
        total += cost_spend_from(&v)?;
        page = v["next_page"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(String::from);
        if page.is_none() {
            break;
        }
    }
    Ok(round2(total))
}

/// The cost-report spend for `a` at `now` when its provider has one and a key resolves, with a
/// short note when a configured source failed (the caller then falls back to the logs).
pub fn cost_for(a: &Allowance, now: u64) -> (Option<f64>, Option<String>) {
    if a.provider.as_deref() != Some("anthropic") {
        return (None, None);
    }
    match resolve_admin_key() {
        Ok(Some(resolved)) => match cost_report_spend(&resolved.key, a, now) {
            Ok(spent) => (Some(spent), None),
            Err(why) => (
                None,
                Some(format!("cost report unavailable: {why}; using local logs")),
            ),
        },
        Ok(None) => (None, None),
        Err(f) => (
            None,
            Some(format!(
                "cost report unavailable: {}; using local logs",
                f.why
            )),
        ),
    }
}

// ---- commands ----

fn normalize(s: &str) -> String {
    s.trim().to_ascii_lowercase().replace([' ', '_'], "-")
}

fn find_mut<'a>(ledger: &'a mut Ledger, query: &str) -> Option<&'a mut Allowance> {
    let q = normalize(query);
    ledger
        .allowances
        .iter_mut()
        .find(|a| normalize(&a.name) == q || normalize(&a.label) == q)
}

fn load_for_write_at(path: &Path, seed: &Path) -> std::io::Result<(Ledger, bool)> {
    match load_at(path, seed)? {
        Some(loaded) => Ok((loaded.ledger, loaded.migrated)),
        None => Err(std::io::Error::other(format!(
            "no allowance ledger at {} and no seed at {} to migrate; \
             create the ledger or put the seed there first",
            crate::setup::tilde(path),
            crate::setup::tilde(seed)
        ))),
    }
}

fn find_or_err<'a>(ledger: &'a mut Ledger, query: &str) -> std::io::Result<&'a mut Allowance> {
    let known: Vec<String> = ledger.allowances.iter().map(|a| a.name.clone()).collect();
    match find_mut(ledger, query) {
        Some(a) => Ok(a),
        None => Err(std::io::Error::other(format!(
            "no allowance {query:?}; known allowances: {}",
            if known.is_empty() {
                "(none)".to_string()
            } else {
                known.join(", ")
            }
        ))),
    }
}

/// `reeve allowance anchor <name> <amount>`: record a dashboard balance, judging it against the
/// estimate it replaces and keeping the drift.
pub fn anchor_at(
    path: &Path,
    seed: &Path,
    name: &str,
    amount: f64,
    now: u64,
) -> std::io::Result<String> {
    if !amount.is_finite() || amount < 0.0 {
        return Err(std::io::Error::other(format!(
            "anchor amount must be a number of dollars, not {amount}"
        )));
    }
    let (mut ledger, _) = load_for_write_at(path, seed)?;
    let a = find_or_err(&mut ledger, name)?;
    apply_rollover(a, now);
    let est = estimate(a, now, None);
    let drift = amount - est.remaining_raw;
    a.anchors.push(Anchor {
        at: fmt_utc(now),
        remaining_usd: amount,
        source: Some("reeve allowance anchor".into()),
    });
    a.drifts.push(Drift {
        at: fmt_utc(now),
        estimate_usd: round2(est.remaining_raw),
        anchor_usd: amount,
        drift_usd: round2(drift),
    });
    let line = format!(
        "{} anchored at ${:.2} (est. was ~${:.2}; drift {})",
        a.name,
        amount,
        est.remaining_usd,
        signed_money(drift)
    );
    save_at(path, &ledger)?;
    Ok(line)
}

pub fn anchor_cmd(name: &str, amount: f64, now: u64) -> std::io::Result<String> {
    anchor_at(&ledger_path()?, &seed_path()?, name, amount, now)
}

/// `reeve allowance plan <name> <what> <usd>`: record a planned spend against an allowance.
pub fn plan_at(
    path: &Path,
    seed: &Path,
    name: &str,
    what: &str,
    usd: f64,
    now: u64,
) -> std::io::Result<String> {
    let what = what.trim();
    if what.is_empty() {
        return Err(std::io::Error::other("planned spend needs a name"));
    }
    if !usd.is_finite() || usd <= 0.0 {
        return Err(std::io::Error::other(format!(
            "planned amount must be a positive number of dollars, not {usd}"
        )));
    }
    let (mut ledger, _) = load_for_write_at(path, seed)?;
    let a = find_or_err(&mut ledger, name)?;
    apply_rollover(a, now);
    a.planned.push(Planned {
        what: what.to_string(),
        budget_usd: usd,
    });
    let total: f64 = a.planned.iter().map(|p| p.budget_usd).sum();
    let line = format!(
        "{} planned ${:.2} for {} (planned total {})",
        a.name,
        usd,
        what,
        crate::usage::money(total)
    );
    save_at(path, &ledger)?;
    Ok(line)
}

pub fn plan_cmd(name: &str, what: &str, usd: f64, now: u64) -> std::io::Result<String> {
    plan_at(&ledger_path()?, &seed_path()?, name, what, usd, now)
}

pub fn clear_cmd(name: &str) -> std::io::Result<String> {
    let path = ledger_path()?;
    let (mut ledger, _) = load_for_write_at(&path, &seed_path()?)?;
    let a = find_or_err(&mut ledger, name)?;
    a.planned.clear();
    save_at(&path, &ledger)?;
    Ok(format!("{name} planned spends cleared"))
}

/// `reeve allowance`: one block per allowance, with its planned spends and last 3 drifts.
pub fn list_at(path: &Path, seed: &Path, now: u64) -> std::io::Result<String> {
    list_at_fetch(path, seed, now, true)
}

fn list_at_fetch(path: &Path, seed: &Path, now: u64, fetch_cost: bool) -> std::io::Result<String> {
    let Some(loaded) = load_at(path, seed)? else {
        return Ok(format!(
            "no allowances tracked; the ledger at {} starts from a seed at {}",
            crate::setup::tilde(path),
            crate::setup::tilde(seed)
        ));
    };
    if loaded.migrated {
        let _ = save_at(path, &loaded.ledger);
    }
    let mut blocks = vec![];
    for orig in &loaded.ledger.allowances {
        let mut a = orig.clone();
        apply_rollover(&mut a, now);
        let (cost, note) = if fetch_cost {
            cost_for(&a, now)
        } else {
            (None, None)
        };
        let est = estimate(&a, now, cost);
        let mut lines = vec![render_reading(&reading_for(&a, &est, now), now)];
        if !a.planned.is_empty() {
            let total: f64 = a.planned.iter().map(|p| p.budget_usd).sum();
            let items: Vec<String> = a
                .planned
                .iter()
                .map(|p| format!("{} ${:.2}", p.what, p.budget_usd))
                .collect();
            lines.push(format!(
                "  planned {} total: {}",
                crate::usage::money(total),
                items.join("; ")
            ));
        }
        if a.drifts.is_empty() {
            lines.push(
                "  drifts: none yet; a new anchor is compared with the estimate it replaces".into(),
            );
        } else {
            let shown: Vec<String> = a
                .drifts
                .iter()
                .rev()
                .take(3)
                .map(|d| {
                    format!(
                        "{} {}",
                        d.at.get(..10).unwrap_or(&d.at),
                        signed_money(d.drift_usd)
                    )
                })
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            lines.push(format!("  last drifts: {}", shown.join(", ")));
        }
        if let Some(spent) = est.cost_spend_usd {
            lines.push(format!(
                "  cost report: ${spent:.2} spent since {}",
                date_fmt(est.cycle_start)
            ));
        } else if let Some(note) = note {
            lines.push(format!("  {note}"));
        } else if fetch_cost && a.provider.as_deref() == Some("anthropic") {
            lines.push(
                "  cost report: no admin key (ANTHROPIC_ADMIN_KEY or anthropic.admin_key_command); using local logs".into(),
            );
        }
        blocks.push(lines.join("\n"));
    }
    Ok(if blocks.is_empty() {
        "no allowances tracked".into()
    } else {
        blocks.join("\n")
    })
}

pub fn list_cmd(now: u64) -> std::io::Result<String> {
    list_at(&ledger_path()?, &seed_path()?, now)
}

/// Where the cost report reading is credited in a usage row's source.
pub const COST_REPORT_LABEL: &str = COST_REPORT_SOURCE;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // 2026-12-11T00:00:00Z, at midnight so day arithmetic in the tests is exact.
    const NOW: u64 = 1_796_947_200;

    fn allowance() -> Allowance {
        Allowance {
            name: "anthropic-api".into(),
            label: "anthropic api".into(),
            provider: Some("anthropic".into()),
            amount_usd: 200.0,
            period: Period::Monthly,
            next_reset: date_fmt(NOW + 11 * DAY),
            anchors: vec![Anchor {
                at: fmt_utc(NOW - 2 * DAY),
                remaining_usd: 120.0,
                source: Some("Fixture, Console".into()),
            }],
            spend_logs: vec![],
            planned: vec![
                Planned {
                    what: "fixture-shader-learn".into(),
                    budget_usd: 8.5,
                },
                Planned {
                    what: "fixture-benchmark".into(),
                    budget_usd: 1.5,
                },
            ],
            drifts: vec![],
        }
    }

    fn ledger(a: Allowance) -> Ledger {
        Ledger {
            v: 1,
            allowances: vec![a],
        }
    }

    fn seed_value() -> Value {
        json!({
            "_doc": "fixture seed",
            "allowance_usd": 200,
            "next_reset": "2026-12-23",
            "anchors": [{"at": "2026-12-11T21:20:00Z", "remaining_usd": 10.54, "source": "Fixture, Console"}],
            "spend_logs": [{"path": "~/work/fixture/learn.csv", "cost_column": "cost_usd", "time_column": "time"}],
            "planned": [{"what": "fixture-shader-learn", "budget_usd": 8.5}, {"what": "fixture-benchmark", "budget_usd": 1.5}]
        })
    }

    #[test]
    fn the_seed_migrates_to_a_one_allowance_ledger_monthly_on_its_reset_day() {
        let l = migrate_value(&seed_value()).unwrap();
        assert_eq!(l.v, 1);
        let a = &l.allowances[0];
        assert_eq!(a.name, "anthropic-api");
        assert_eq!(a.label, "anthropic api");
        assert_eq!(a.provider.as_deref(), Some("anthropic"));
        assert_eq!(a.amount_usd, 200.0);
        assert_eq!(a.period, Period::Monthly);
        assert_eq!(a.next_reset, "2026-12-23");
        assert_eq!(a.anchors[0].remaining_usd, 10.54);
        assert_eq!(a.anchors[0].at, "2026-12-11T21:20:00Z");
        assert_eq!(a.spend_logs[0].path, "~/work/fixture/learn.csv");
        assert_eq!(a.planned.len(), 2);
        assert!(a.drifts.is_empty());
        // A malformed seed is an error naming the field, never a silent empty ledger.
        assert!(migrate_value(&json!({"allowance_usd": 0})).is_err());
        assert!(migrate_value(&json!({"allowance_usd": 5, "next_reset": "soon"})).is_err());
    }

    #[test]
    fn a_monthly_reset_rolls_on_its_fixed_day_and_a_passed_one_starts_full() {
        // Dec 23 -> Jan 23 -> Feb 23; Jan 31 clamps to Feb 28 in a non-leap year.
        let dec23 = date_parse("2026-12-23").unwrap();
        assert_eq!(date_fmt(Period::Monthly.add(dec23)), "2027-01-23");
        let jan31 = date_parse("2027-01-31").unwrap();
        assert_eq!(date_fmt(Period::Monthly.add(jan31)), "2027-02-28");
        assert_eq!(
            date_fmt(Period::Monthly.sub_one(date_parse("2026-12-23").unwrap())),
            "2026-11-23"
        );
        // Two cycles past Dec 23, the effective reset is Feb 23 and the estimate is the full
        // amount minus this cycle's logged spend (no logs here: the full $200), planned cleared.
        let mut a = allowance();
        a.next_reset = "2026-12-23".into();
        let after = date_parse("2027-02-01").unwrap() + 3600;
        let est = estimate(&a, after, None);
        assert_eq!(date_fmt(est.next_reset), "2027-02-23");
        assert_eq!(date_fmt(est.cycle_start), "2027-01-23");
        assert_eq!(est.remaining_usd, 200.0);
        assert_eq!(est.planned_usd, 0.0);
        assert!(apply_rollover(&mut a, after));
        assert_eq!(a.next_reset, "2027-02-23");
        assert!(a.planned.is_empty());
        assert!(!apply_rollover(&mut a, after), "rolling again is a no-op");
    }

    #[test]
    fn spend_logs_sum_only_the_rows_at_or_after_the_anchor_in_the_named_columns() {
        let t = tempfile::tempdir().unwrap();
        let since = NOW - 2 * DAY;
        let path = t.path().join("learn.csv");
        std::fs::write(
            &path,
            format!(
                "time,cost_usd,note\n\
                 {},999.00,before\n\
                 {},30.00,rfc3339\n\
                 {},10.50,space format\n\
                 {},\"2.50\",quoted\n\
                 {},5.00,future\n\
                 not-a-time,7.00,bad time\n\
                 {},oops,bad cost\n",
                fmt_utc(since - 1),
                fmt_utc(since),
                fmt_utc(NOW - 3600).replace('T', " ").trim_end_matches('Z'),
                fmt_utc(NOW - 60),
                fmt_utc(NOW + DAY),
                fmt_utc(NOW - 30),
            ),
        )
        .unwrap();
        let log = SpendLog {
            path: path.display().to_string(),
            cost_column: "cost_usd".into(),
            time_column: "time".into(),
        };
        assert_eq!(spend_since(&log, since, NOW), 43.0);
        // A missing log, or one without the named columns, counts nothing.
        let missing = SpendLog {
            path: t.path().join("gone.csv").display().to_string(),
            ..log.clone()
        };
        assert_eq!(spend_since(&missing, since, NOW), 0.0);
        let wrong = SpendLog {
            cost_column: "nope".into(),
            ..log
        };
        assert_eq!(spend_since(&wrong, since, NOW), 0.0);
        // Epoch-seconds cells parse too.
        assert_eq!(parse_time_cell(&NOW.to_string()), Some(NOW));
        assert_eq!(parse_time_cell("2026-12-11"), date_parse("2026-12-11"));
    }

    #[test]
    fn the_estimate_is_the_anchor_minus_logged_spend_and_pace_spreads_what_is_left() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("learn.csv");
        std::fs::write(
            &path,
            format!(
                "time,cost_usd\n{},{}\n{},{}\n",
                fmt_utc(NOW - DAY),
                "30.00",
                fmt_utc(NOW - 3600),
                "10.50"
            ),
        )
        .unwrap();
        let mut a = allowance();
        a.spend_logs = vec![SpendLog {
            path: path.display().to_string(),
            cost_column: "cost_usd".into(),
            time_column: "time".into(),
        }];
        let est = estimate(&a, NOW, None);
        assert_eq!(est.remaining_usd, 79.5);
        assert_eq!(est.anchored_at, NOW - 2 * DAY);
        assert_eq!(est.source, "est");
        assert_eq!(est.planned_usd, 10.0);
        let r = reading_for(&a, &est, NOW);
        assert_eq!(r.remaining_usd, 79.5);
        assert_eq!(r.expires_in_days, None, "11d out is no nudge");
        let line = render_reading(&r, NOW);
        assert_eq!(
            line,
            format!(
                "anthropic api  ~$79.50 left of $200 (est., anchored {})  resets in 11d  pace $7.23/day to use it up  planned $10",
                date_fmt(NOW - 2 * DAY)
            ),
            "{line}"
        );
    }

    #[test]
    fn with_no_anchor_this_cycle_the_estimate_starts_from_the_full_amount() {
        let mut a = allowance();
        a.anchors.clear();
        let est = estimate(&a, NOW, None);
        assert_eq!(est.remaining_usd, 200.0);
        assert_eq!(est.anchored_at, est.cycle_start);
        let r = reading_for(&a, &est, NOW);
        assert!(
            render_reading(&r, NOW).contains(&format!("anchored {}", date_fmt(est.cycle_start)))
        );
    }

    #[test]
    fn the_cost_report_replaces_the_logs_since_the_cycle_start() {
        let a = allowance();
        let est = estimate(&a, NOW, Some(45.0));
        assert_eq!(est.remaining_usd, 155.0);
        assert_eq!(est.source, "cost report");
        assert_eq!(est.anchored_at, est.cycle_start);
        let line = render_reading(&reading_for(&a, &est, NOW), NOW);
        assert_eq!(
            line,
            "anthropic api  $155.00 left of $200 (cost report)  resets in 11d  pace $14.09/day to use it up  planned $10",
            "{line}"
        );
    }

    #[test]
    fn the_nudge_needs_under_three_days_and_over_ten_percent_left() {
        let mut a = allowance();
        a.next_reset = date_fmt(NOW + 2 * DAY);
        let est = estimate(&a, NOW, None);
        // 120 left of 200 two days out: nudges, and the row says so.
        assert_eq!(expiring_in(&a, &est, NOW), Some(2));
        let line = render_reading(&reading_for(&a, &est, NOW), NOW);
        assert!(line.contains("$120.00 expires in 2d"), "{line}");
        // Exactly 3d out, or exactly 10% left, does not.
        a.next_reset = date_fmt(NOW + 3 * DAY);
        assert_eq!(expiring_in(&a, &estimate(&a, NOW, None), NOW), None);
        a.next_reset = date_fmt(NOW + 2 * DAY);
        a.anchors[0].remaining_usd = 20.0;
        assert_eq!(expiring_in(&a, &estimate(&a, NOW, None), NOW), None);
        a.anchors[0].remaining_usd = 19.0;
        assert_eq!(expiring_in(&a, &estimate(&a, NOW, None), NOW), None);
        a.anchors[0].remaining_usd = 21.0;
        assert_eq!(expiring_in(&a, &estimate(&a, NOW, None), NOW), Some(2));
    }

    #[test]
    fn a_new_anchor_records_the_drift_against_the_estimate_it_replaces() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("learn.csv");
        // Logs count $40.50 since the anchor; the dashboard says $62 is left of the $120 anchor,
        // so $8 of spend never hit the logs: estimate $79.50, drift -$17.50.
        std::fs::write(
            &path,
            format!("time,cost_usd\n{},{}\n", fmt_utc(NOW - DAY), "40.50"),
        )
        .unwrap();
        let mut a = allowance();
        a.spend_logs = vec![SpendLog {
            path: path.display().to_string(),
            cost_column: "cost_usd".into(),
            time_column: "time".into(),
        }];
        let ledger_path = t.path().join("allowances.json");
        save_at(&ledger_path, &ledger(a)).unwrap();
        let seed = t.path().join("anthropic-allowance.json");
        let line = anchor_at(&ledger_path, &seed, "anthropic api", 62.0, NOW).unwrap();
        assert_eq!(
            line, "anthropic-api anchored at $62.00 (est. was ~$79.50; drift -$17.50)",
            "{line}"
        );
        let loaded = load_at(&ledger_path, &seed).unwrap().unwrap();
        let a = &loaded.ledger.allowances[0];
        assert_eq!(a.anchors.len(), 2);
        assert_eq!(a.anchors[1].remaining_usd, 62.0);
        assert_eq!(a.drifts.len(), 1);
        assert_eq!(a.drifts[0].estimate_usd, 79.5);
        assert_eq!(a.drifts[0].drift_usd, -17.5);
        // The list shows that drift, and a plan appends to the same cycle.
        let shown = list_at_fetch(&ledger_path, &seed, NOW, false).unwrap();
        // No admin key in the test env may still resolve through a real config-less HOME, so
        // only the anchored-estimate facts are asserted here.
        assert!(shown.contains("~$62.00 left"), "{shown}");
        assert!(
            shown.contains(&format!("last drifts: {} -$17.50", date_fmt(NOW))),
            "{shown}"
        );
        let line = plan_at(
            &ledger_path,
            &seed,
            "anthropic-api",
            "extra fixture",
            2.0,
            NOW,
        )
        .unwrap();
        assert!(line.contains("planned total $12"), "{line}");
        let loaded = load_at(&ledger_path, &seed).unwrap().unwrap();
        assert_eq!(loaded.ledger.allowances[0].planned.len(), 3);
        // Unknown names and bad amounts are errors naming what is known.
        assert!(anchor_at(&ledger_path, &seed, "nope", 1.0, NOW).is_err());
        assert!(anchor_at(&ledger_path, &seed, "anthropic-api", -1.0, NOW).is_err());
        assert!(plan_at(&ledger_path, &seed, "anthropic-api", "x", 0.0, NOW).is_err());
    }

    #[test]
    fn the_list_shows_only_the_last_three_drifts() {
        let t = tempfile::tempdir().unwrap();
        let mut a = allowance();
        a.anchors.clear();
        for (i, d) in [-1.0f64, -2.0, 3.0, -4.0].iter().enumerate() {
            a.drifts.push(Drift {
                at: fmt_utc(NOW - DAY + i as u64 * 3600),
                estimate_usd: 100.0,
                anchor_usd: 100.0 + d,
                drift_usd: *d,
            });
        }
        let ledger_path = t.path().join("allowances.json");
        save_at(&ledger_path, &ledger(a)).unwrap();
        let shown = list_at_fetch(&ledger_path, &t.path().join("seed.json"), NOW, false).unwrap();
        assert!(shown.contains("last drifts:"), "{shown}");
        assert!(
            !shown.contains("-$1.00"),
            "the oldest drift drops off: {shown}"
        );
        assert!(shown.contains("-$2.00"), "{shown}");
        assert!(shown.contains("+$3.00"), "{shown}");
        assert!(shown.contains("-$4.00"), "{shown}");
    }

    #[test]
    fn loading_migrates_the_seed_once_and_then_reads_the_ledger() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("allowances.json");
        let seed = t.path().join("anthropic-allowance.json");
        std::fs::write(&seed, serde_json::to_string(&seed_value()).unwrap()).unwrap();
        let loaded = load_at(&path, &seed).unwrap().unwrap();
        assert!(loaded.migrated);
        save_at(&path, &loaded.ledger).unwrap();
        let again = load_at(&path, &seed).unwrap().unwrap();
        assert!(!again.migrated);
        assert_eq!(again.ledger.allowances[0].anchors[0].remaining_usd, 10.54);
        // Neither file: no ledger, no error.
        let empty = t.path().join("empty");
        assert!(
            load_at(&empty.join("a.json"), &empty.join("s.json"))
                .unwrap()
                .is_none()
        );
        let shown = list_at(&empty.join("a.json"), &empty.join("s.json"), NOW).unwrap();
        assert!(shown.contains("no allowances tracked"), "{shown}");
    }

    #[test]
    fn cost_report_amounts_are_cents_strings_or_dollars_and_non_usd_is_skipped() {
        let v = json!({"data": [{"results": [
            {"amount": "4500", "currency": "USD", "description": "m1"},
            {"amount": 12.5, "currency": "USD", "description": "m2"},
            {"amount": "2.25", "currency": "USD", "description": "m3"},
            {"amount": "99900", "currency": "EUR", "description": "skipped"},
        ]}]});
        assert_eq!(cost_spend_from(&v).unwrap(), 45.0 + 12.5 + 2.25);
        // A flat bucket amount, and an error / empty reply, read the way the caller needs.
        assert_eq!(
            cost_spend_from(&json!({"data": [{"amount": "1000"}]})).unwrap(),
            10.0
        );
        assert!(cost_spend_from(&json!({"data": []})).is_err());
        assert!(cost_spend_from(&json!({"nope": 1})).is_err());
        let url = cost_report_url("2026-11-23T00:00:00Z", "2026-12-11T21:31:26Z", None);
        assert!(
            url.starts_with("https://api.anthropic.com/v1/organizations/cost_report?"),
            "{url}"
        );
        assert!(
            url.contains("starting_at=2026-11-23T00%3A00%3A00Z"),
            "{url}"
        );
        assert!(url.contains("group_by%5B%5D=description"), "{url}");
        assert!(!url.contains("fake-key"), "{url}");
    }

    #[test]
    fn the_admin_key_resolves_env_then_command_and_never_leaks_a_failing_commands_output() {
        let ok = |_: &str| Ok(Some(" cmd-key \n".to_string()));
        let r = resolve_admin_from(Some(" env-key ".into()), Some("get it".into()), |_| {
            panic!("command ran despite the env key")
        })
        .unwrap()
        .unwrap();
        assert_eq!(r.key, "env-key");
        assert_eq!(r.source, AdminSource::Env);
        assert!(!format!("{r:?}").contains("env-key"), "{r:?}");
        let r = resolve_admin_from(None, Some("get it".into()), ok)
            .unwrap()
            .unwrap();
        assert_eq!(r.key, "cmd-key");
        assert_eq!(r.source, AdminSource::Command);
        assert!(
            resolve_admin_from(None, None, |_| panic!("no command"))
                .unwrap()
                .is_none()
        );
        // A failing command is an error naming only its exit status.
        let err =
            run_admin_command("printf 'sentinel-out\\n'; printf 'sentinel-err\\n' >&2; exit 3")
                .unwrap_err();
        assert_eq!(err, "admin key command failed: exit 3");
        assert!(!err.contains("sentinel"), "{err}");
        assert_eq!(
            run_admin_command("printf ' fake\\n'"),
            Ok(Some("fake".into()))
        );
    }
}
