//! `reeve usage`: how much of the plan limits (weekly, and 5-hour where there is one) Claude Code and Codex have used,
//! read from what each CLI already exposes. Claude Code hands its statusline command the
//! `rate_limits` it got with its last answer; `reeve usage record` keeps a copy. Codex answers
//! `account/rateLimits/read` in `codex app-server`. When an OpenRouter key is available, its own
//! row shows the key's tier, free-model requests today and credit spend this month against its
//! limit, from `GET /api/v1/key` (see [`openrouter`]). One row per allowance in reeve's ledger
//! shows what is left of an expiring budget (see [`crate::allowance`]).

use crate::msg::{fmt_utc, parse_utc};
use crate::workers::Kind;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// A Claude snapshot older than this says so: no Claude Code session has answered since.
pub const STALE_SECS: u64 = 15 * 60;
const CODEX_TIMEOUT: Duration = Duration::from_secs(20);
const OPENROUTER_TIMEOUT: Duration = Duration::from_secs(20);
const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/key";
const OPENROUTER_SOURCE: &str = "OpenRouter, GET /api/v1/key";
/// The hour of day (UTC) at which OpenRouter's free-model daily request allowance resets.
/// The API doesn't report it; 00:00 UTC was observed from the live allowance resetting there.
pub const FREE_DAILY_RESET_UTC_HOUR: u64 = 0;

/// One plan window a provider reports: `session` (the 5-hour one) or `weekly`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Window {
    pub window: &'static str,
    pub percent: Option<f64>,
    /// When the window resets, UTC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
    /// Why the percent can't be given, e.g. the window reset since the last read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
}

impl Window {
    fn known(window: &'static str, percent: f64, resets_at: Option<String>) -> Window {
        Window {
            window,
            percent: Some(percent),
            resets_at,
            unknown: None,
        }
    }

    fn unknown(window: &'static str, why: String) -> Window {
        Window {
            window,
            percent: None,
            resets_at: None,
            unknown: Some(why),
        }
    }

    /// `(short label, long name)` for lines and messages.
    fn labels(&self) -> (&'static str, &'static str) {
        match self.window {
            "session" => ("5h", "5-hour"),
            _ => ("week", "weekly"),
        }
    }
}

/// Which windows `--max` checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum WindowSel {
    Weekly,
    /// The 5-hour window; providers without one are skipped.
    Session,
    All,
}

impl WindowSel {
    fn includes(self, window: &str) -> bool {
        match self {
            WindowSel::All => true,
            WindowSel::Weekly => window == "weekly",
            WindowSel::Session => window == "session",
        }
    }
}

/// A `--max` value: `65` for every provider, or `claude=65` for one.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub agent: Option<Kind>,
    pub percent: f64,
}

impl Limit {
    pub fn parse(s: &str) -> Result<Limit, String> {
        let (agent, num) = match s.split_once('=') {
            Some((a, n)) => {
                let k = <Kind as clap::ValueEnum>::from_str(a, true)
                    .map_err(|_| format!("unknown provider '{a}' in '{s}'; use claude or codex"))?;
                (Some(k), n)
            }
            None => (None, s),
        };
        let percent = num
            .parse::<f64>()
            .map_err(|_| format!("'{num}' is not a percentage"))?;
        Ok(Limit { agent, percent })
    }
}

/// OpenRouter only: free-model requests today, against the daily free allowance, and when
/// that allowance resets (UTC; see [`FREE_DAILY_RESET_UTC_HOUR`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FreeToday {
    pub used: u64,
    pub limit: u64,
    pub resets_at: String,
}

/// OpenRouter only: credit spend this month, against the key's monthly limit when it has one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MonthlySpend {
    pub usage_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reading {
    pub agent: &'static str,
    /// The subscription the CLI is signed in with, as the CLI names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// What Codex calls the limit it says is reached; it can stop work before a window shows 100%.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<String>,
    /// Only the windows the provider has.
    pub windows: Vec<Window>,
    /// OpenRouter only: free-model requests today.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_today: Option<FreeToday>,
    /// OpenRouter only: credit spend this month against the key limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monthly_spend: Option<MonthlySpend>,
    /// OpenRouter only: where its key came from (`env`, `config`, `command` or `keychain`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_source: Option<&'static str>,
    /// Allowance rows only: the expiring budget this row tracks (see `crate::allowance`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowance: Option<crate::allowance::AllowanceReading>,
    /// Why nothing could be read at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
    /// When the CLI last reported these numbers, UTC.
    pub read_at: Option<String>,
    /// The read is older than `STALE_SECS`.
    pub stale: bool,
    pub source: String,
}

impl Reading {
    fn unknown(agent: &'static str, source: &str, why: &str) -> Reading {
        Reading {
            agent,
            plan: None,
            limit_reached: None,
            windows: vec![],
            free_today: None,
            monthly_spend: None,
            key_source: None,
            allowance: None,
            unknown: Some(why.into()),
            read_at: None,
            stale: false,
            source: source.into(),
        }
    }
}

/// Where `reeve usage record` keeps Claude's numbers: `REEVE_CLAUDE_USAGE`, else
/// `$XDG_STATE_HOME/reeve/usage/claude.json`.
pub fn claude_path() -> io::Result<PathBuf> {
    match std::env::var_os("REEVE_CLAUDE_USAGE").filter(|v| !v.is_empty()) {
        Some(p) => Ok(PathBuf::from(p)),
        None => Ok(crate::workers::Registry::default_dir()?.join("usage/claude.json")),
    }
}

/// The snapshot to keep from a statusline payload: its `rate_limits` and when, or nothing when
/// Claude Code sent none (an API key, or no answer yet this session).
pub fn snapshot(payload: &str, now: u64) -> Option<Value> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let mut limits = v.get("rate_limits")?.as_object()?.clone();
    limits.insert("at".into(), json!(fmt_utc(now)));
    Some(Value::Object(limits))
}

/// Reads a statusline payload on stdin and keeps its rate limits. It prints nothing and never
/// fails the statusline.
pub fn record(stdin: impl Read, path: &Path, now: u64) -> io::Result<()> {
    let mut payload = String::new();
    stdin.take(1 << 20).read_to_string(&mut payload)?;
    let Some(snap) = snapshot(&payload, now) else {
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(&snap)?)?;
    std::fs::rename(&tmp, path)
}

/// Claude's numbers from a snapshot `record` wrote, as of `now`.
pub fn claude_from(snap: &Value, now: u64, source: &str) -> Reading {
    let at = snap["at"].as_str().and_then(parse_utc);
    let ago = at.map(|a| crate::msg::age(now.saturating_sub(a)));
    let window = |key: &str, name: &'static str| {
        let w = &snap[key];
        let percent = w["used_percentage"].as_f64()?;
        let resets = w["resets_at"].as_u64();
        Some(match resets {
            Some(r) if r <= now => Window::unknown(
                name,
                format!(
                    "the window reset at {} after the last read{}",
                    fmt_utc(r),
                    ago.as_ref()
                        .map(|a| format!(" {a} ago"))
                        .unwrap_or_default()
                ),
            ),
            _ => Window::known(name, percent, resets.map(fmt_utc)),
        })
    };
    Reading {
        agent: "claude",
        plan: None,
        limit_reached: None,
        windows: [
            window("five_hour", "session"),
            window("seven_day", "weekly"),
        ]
        .into_iter()
        .flatten()
        .collect(),
        free_today: None,
        monthly_spend: None,
        key_source: None,
        allowance: None,
        unknown: None,
        read_at: at.map(fmt_utc),
        stale: at.is_none_or(|a| now.saturating_sub(a) > STALE_SECS),
        source: source.into(),
    }
}

/// The plan in Claude Code's account file: its display name, else the organization type
/// without its `claude_` prefix. The statusline payload carries no plan.
pub fn claude_plan(config: &Value) -> Option<String> {
    let account = &config["oauthAccount"];
    account["planDisplayName"]
        .as_str()
        .or_else(|| {
            account["organizationType"]
                .as_str()
                .map(|t| t.trim_start_matches("claude_"))
        })
        .filter(|p| !p.is_empty())
        .map(String::from)
}

/// Claude Code's account file: `$CLAUDE_CONFIG_DIR/.claude.json`, else `~/.claude.json`.
fn claude_config() -> Option<Value> {
    let path = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d).join(".claude.json"),
        None => std::env::home_dir()?.join(".claude.json"),
    };
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

pub fn claude(now: u64) -> Reading {
    let source = "Claude Code's statusline, kept by `reeve usage record`";
    let path = match claude_path() {
        Ok(p) => p,
        Err(e) => return Reading::unknown("claude", source, &e.to_string()),
    };
    let snap = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    match snap {
        Some(s) => Reading {
            plan: claude_config().as_ref().and_then(claude_plan),
            ..claude_from(&s, now, source)
        },
        None => Reading::unknown(
            "claude",
            source,
            &format!(
                "no statusline snapshot at {}; pipe the statusline's input to `reeve usage record`",
                crate::setup::tilde(&path)
            ),
        ),
    }
}

/// Codex's numbers from an `account/rateLimits/read` result, read at `now`.
pub fn codex_from(result: &Value, now: u64) -> Reading {
    let limits = &result["rateLimits"];
    let window = |mins: u64, name: &'static str| {
        let w = ["primary", "secondary"]
            .iter()
            .map(|k| &limits[*k])
            .find(|w| w["windowDurationMins"].as_u64() == Some(mins));
        let (percent, w) = w.and_then(|w| Some((w["usedPercent"].as_f64()?, w)))?;
        Some(Window::known(
            name,
            percent,
            w["resetsAt"].as_u64().map(fmt_utc),
        ))
    };
    Reading {
        agent: "codex",
        plan: limits["planType"].as_str().map(String::from),
        limit_reached: limits["rateLimitReachedType"].as_str().map(String::from),
        windows: [window(300, "session"), window(10_080, "weekly")]
            .into_iter()
            .flatten()
            .collect(),
        free_today: None,
        monthly_spend: None,
        key_source: None,
        allowance: None,
        unknown: None,
        read_at: Some(fmt_utc(now)),
        stale: false,
        source: "codex app-server, account/rateLimits/read".into(),
    }
}

/// Asks `codex app-server` over stdio, the way Codex's own clients do.
fn codex_query(timeout: Duration) -> Result<Value, String> {
    let mut child = Command::new("codex")
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "codex is not on PATH".to_string(),
            _ => format!("codex app-server didn't start: {e}"),
        })?;
    let mut stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v["id"] == 2
            {
                let _ = tx.send(v);
                return;
            }
        }
    });
    let client = json!({"name": "reeve", "version": crate::VERSION});
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"clientInfo": client}}),
        json!({"jsonrpc": "2.0", "method": "initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "account/rateLimits/read"}),
    ];
    let sent = requests
        .iter()
        .try_for_each(|r| writeln!(stdin, "{r}"))
        .and_then(|_| stdin.flush());
    let answer = sent
        .map_err(|e| format!("codex app-server: {e}"))
        .and_then(|_| {
            rx.recv_timeout(timeout).map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => {
                    format!("codex app-server gave no answer in {}s", timeout.as_secs())
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    "codex app-server exited without an answer".to_string()
                }
            })
        });
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let v = answer?;
    match v.get("error") {
        Some(e) => Err(format!(
            "codex app-server: {}",
            e["message"].as_str().unwrap_or("error")
        )),
        None => Ok(v["result"].clone()),
    }
}

pub fn codex(now: u64) -> Reading {
    match codex_query(CODEX_TIMEOUT) {
        Ok(result) => codex_from(&result, now),
        Err(why) => Reading::unknown("codex", "codex app-server, account/rateLimits/read", &why),
    }
}

fn count(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64)
    })
}

/// When the free-model daily allowance next resets after `now` (epoch seconds, UTC): today at
/// [`FREE_DAILY_RESET_UTC_HOUR`], or tomorrow at that hour if it has passed.
fn next_free_reset(now: u64) -> u64 {
    let day = 86_400;
    let reset_today = now - now % day + FREE_DAILY_RESET_UTC_HOUR * 3600;
    if now < reset_today {
        reset_today
    } else {
        reset_today + day
    }
}

/// OpenRouter's numbers from a `GET /api/v1/key` reply, read at `now`: its tier as the plan
/// (`free tier` or `credits`), free-model requests today and credit spend this month.
pub fn openrouter_from(result: &Value, now: u64) -> Reading {
    let data = result.get("data").unwrap_or(result);
    if let Some(e) = result.get("error").or_else(|| data.get("error")) {
        let msg = e["message"].as_str().filter(|m| !m.is_empty());
        let code = e["code"]
            .as_u64()
            .map(|c| c.to_string())
            .or_else(|| e["code"].as_str().map(str::to_string));
        let why = match (code, msg) {
            (Some(c), Some(m)) => format!("HTTP {c}: {m}"),
            (Some(c), None) => format!("HTTP {c}"),
            (None, Some(m)) => m.to_string(),
            (None, None) => "OpenRouter returned an error".to_string(),
        };
        return Reading::unknown("openrouter", OPENROUTER_SOURCE, &why);
    }
    let known = data.is_object()
        && [
            "is_free_tier",
            "usage_monthly",
            "usage",
            "free_model_daily_requests",
            "limit",
        ]
        .iter()
        .any(|k| data.get(*k).is_some_and(|v| !v.is_null()));
    if !known {
        return Reading::unknown(
            "openrouter",
            OPENROUTER_SOURCE,
            "OpenRouter reply had no key data",
        );
    }
    let free_today = data.get("free_model_daily_requests").and_then(|f| {
        Some(FreeToday {
            used: count(&f["used"])?,
            limit: count(&f["limit"])?,
            resets_at: fmt_utc(next_free_reset(now)),
        })
    });
    let monthly_spend = data["usage_monthly"]
        .as_f64()
        .or_else(|| data["usage"].as_f64())
        .map(|usage_usd| MonthlySpend {
            usage_usd,
            limit_usd: data["limit"].as_f64(),
        });
    Reading {
        agent: "openrouter",
        plan: Some(
            if data["is_free_tier"].as_bool().unwrap_or(false) {
                "free tier"
            } else {
                "credits"
            }
            .into(),
        ),
        limit_reached: None,
        windows: vec![],
        free_today,
        monthly_spend,
        key_source: None,
        allowance: None,
        unknown: None,
        read_at: Some(fmt_utc(now)),
        stale: false,
        source: OPENROUTER_SOURCE.into(),
    }
}

/// Splits the body from the HTTP status `curl -w` appends after a `\n`.
pub(crate) fn split_http_code(out: &str) -> (&str, Option<u32>) {
    let out = out.trim_end();
    match out.rsplit_once('\n') {
        Some((body, code)) if !code.is_empty() && code.chars().all(|c| c.is_ascii_digit()) => {
            (body, code.parse().ok())
        }
        _ => (out, None),
    }
}

/// Asks OpenRouter for the key's own numbers. The key goes on the `Authorization` header curl
/// reads from stdin (`-H @-`), so it is never in curl's arguments.
fn openrouter_query(key: &str, timeout: Duration) -> Result<Value, String> {
    let secs = timeout.as_secs().to_string();
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            &secs,
            "-H",
            "@-",
            "-w",
            "\n%{http_code}",
            OPENROUTER_URL,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "curl is not on PATH".to_string(),
            _ => format!("OpenRouter request didn't start: {e}"),
        })?;
    let sent = {
        let mut stdin = child.stdin.take().expect("piped");
        let r = stdin.write_all(format!("Authorization: Bearer {key}\n").as_bytes());
        drop(stdin);
        r
    };
    let out = child
        .wait_with_output()
        .map_err(|e| format!("OpenRouter request: {e}"))?;
    sent.map_err(|e| format!("OpenRouter request: {e}"))?;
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
    let (body, code) = split_http_code(&text);
    let v: Value =
        serde_json::from_str(body).map_err(|_| "OpenRouter reply wasn't JSON".to_string())?;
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
            (None, None) => "OpenRouter returned an error".to_string(),
        });
    }
    Ok(v)
}

fn openrouter_reading(result: Result<Value, String>, now: u64) -> Reading {
    match result {
        Ok(v) => openrouter_from(&v, now),
        Err(why) => Reading::unknown("openrouter", OPENROUTER_SOURCE, &why),
    }
}

/// OpenRouter's reading when a key is available — resolved by `crate::openrouter_key::resolve`
/// (env, then config key, then config key command, then the macOS Keychain default) — `None`,
/// and so no row at all, when no key is configured anywhere. A configured source that fails
/// (a key command exiting non-zero) is one `unknown` row.
pub fn openrouter(now: u64) -> Option<Reading> {
    match crate::openrouter_key::resolve() {
        Ok(Some(resolved)) => {
            let mut reading =
                openrouter_reading(openrouter_query(&resolved.key, OPENROUTER_TIMEOUT), now);
            reading.key_source = Some(resolved.source.name());
            Some(reading)
        }
        Ok(None) => None,
        Err(failure) => {
            let mut reading = Reading::unknown("openrouter", OPENROUTER_SOURCE, &failure.why);
            reading.key_source = Some(failure.source.name());
            Some(reading)
        }
    }
}

/// Why a harness can't take new work at `now`: Codex says its limit is reached, or a window it
/// reports (and that hasn't reset since) is full. `None` when it can, or nothing is known.
pub fn spent(r: &Reading, now: u64) -> Option<String> {
    if let Some(kind) = &r.limit_reached {
        return Some(format!("{} says its limit is reached ({kind})", r.agent));
    }
    let w = r
        .windows
        .iter()
        .find(|w| w.percent.is_some_and(|p| p >= 100.0))?;
    let resets = w
        .resets_at
        .as_deref()
        .and_then(parse_utc)
        .map(|t| format!("; it resets in {}", left(t.saturating_sub(now))))
        .unwrap_or_default();
    Some(format!(
        "{} {} window is {} used{resets}",
        r.agent,
        w.labels().1,
        pct(w.percent.unwrap_or(100.0))
    ))
}

/// Used share of a window over which a new worker is warned it may not finish.
const NEAR: f64 = 80.0;

fn other(agent: &str) -> &'static str {
    if agent == "codex" { "claude" } else { "codex" }
}

/// A warning for a new worker when a window of its harness is nearly spent, else `None`.
pub fn near_limit(r: &Reading) -> Option<String> {
    let over = over(
        std::slice::from_ref(r),
        &[Limit {
            agent: None,
            percent: NEAR,
        }],
        WindowSel::All,
    );
    (!over.is_empty()).then(|| {
        format!(
            "{}: the worker may stop at the limit, which `reeve ls` shows as idle on a usage \
             limit; `--agent {}` avoids it",
            over.join(", "),
            other(r.agent)
        )
    })
}

/// Whether a new worker may start on the harness `r` reads: `Err` when it is spent, else a
/// warning when it is nearly so.
pub fn before_start(r: &Reading, now: u64) -> Result<Option<String>, String> {
    match spent(r, now) {
        Some(why) => Err(format!(
            "{why}, so a new {} worker would stop at once; use `--agent {}`, wait for the reset, \
             or pass --force",
            r.agent,
            other(r.agent)
        )),
        None => Ok(near_limit(r)),
    }
}

/// [`before_start`] for `agent` now; Codex is asked briefly so a start isn't held up, and a
/// harness whose usage can't be read may start.
pub fn start_check(agent: Kind) -> Result<Option<String>, String> {
    let now = crate::msg::now_secs();
    let r = match agent {
        Kind::Claude => claude(now),
        Kind::Codex => match codex_query(Duration::from_secs(5)) {
            Ok(result) => codex_from(&result, now),
            Err(_) => return Ok(None),
        },
        Kind::OpenCode | Kind::Pi => return Ok(None),
    };
    before_start(&r, now)
}

/// One row per allowance in the ledger (see `crate::allowance`), on a bare `reeve usage` only:
/// an allowance is not a harness, and `--agent` filters are for harnesses. The seed migrates to
/// the ledger on this first read; a ledger that cannot be read is one `unknown` row.
pub fn allowances(now: u64) -> Vec<Reading> {
    let loaded = match crate::allowance::load() {
        Ok(Some(l)) => l,
        Ok(None) => return vec![],
        Err(e) => {
            return vec![Reading::unknown(
                "allowance",
                "reeve's allowance ledger",
                &e.to_string(),
            )];
        }
    };
    if loaded.migrated
        && let Err(e) = crate::allowance::save(&loaded.ledger)
    {
        eprintln!(
            "reeve: could not write the migrated allowance ledger {}: {e}",
            crate::allowance::ledger_path()
                .map_or_else(|_| String::new(), |p| crate::setup::tilde(&p))
        );
    }
    loaded
        .ledger
        .allowances
        .iter()
        .map(|orig| {
            let mut a = orig.clone();
            crate::allowance::apply_rollover(&mut a, now);
            let (cost, _) = crate::allowance::cost_for(&a, now);
            let est = crate::allowance::estimate(&a, now, cost);
            let source = if est.source == "cost report" {
                crate::allowance::COST_REPORT_LABEL.to_string()
            } else {
                "allowance ledger: last anchor minus logged spend".to_string()
            };
            Reading {
                agent: "allowance",
                plan: None,
                limit_reached: None,
                windows: vec![],
                free_today: None,
                monthly_spend: None,
                key_source: None,
                allowance: Some(crate::allowance::reading_for(&a, &est, now)),
                unknown: None,
                read_at: Some(fmt_utc(now)),
                stale: false,
                source,
            }
        })
        .collect()
}

pub fn read(agent: Option<Kind>, now: u64) -> Vec<Reading> {
    let want = |k| agent.is_none_or(|a| a == k);
    let claude = want(Kind::Claude).then(|| std::thread::spawn(move || claude(now)));
    // OpenRouter is a provider row, not an agent: it rides along on a bare `reeve usage` and on
    // the OpenCode/Pi filters whose workers spend from it, never on a Claude or Codex filter.
    let openrouter = matches!(agent, None | Some(Kind::OpenCode | Kind::Pi))
        .then(|| std::thread::spawn(move || openrouter(now)));
    // Allowance rows likewise ride only on a bare `reeve usage`.
    let allowances = agent
        .is_none()
        .then(|| std::thread::spawn(move || allowances(now)));
    let codex = want(Kind::Codex).then(|| codex(now));
    claude
        .map(|h| h.join().expect("claude reading"))
        .into_iter()
        .chain(codex)
        .chain(
            openrouter
                .map(|h| h.join().expect("openrouter reading"))
                .into_iter()
                .flatten(),
        )
        .chain(
            allowances
                .map(|h| h.join().expect("allowance readings"))
                .into_iter()
                .flatten(),
        )
        .collect()
}

fn pct(p: f64) -> String {
    if p.fract() == 0.0 {
        format!("{p:.0}%")
    } else {
        format!("{p:.1}%")
    }
}

/// `45m`, `2h10m`, `3d4h`: time left, for a line.
fn left(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
        _ => format!("{}d{}h", secs / 86_400, secs / 3600 % 24),
    }
}

/// `$50` for a whole-dollar limit, `$12.50` otherwise: the limit half of a spend part.
pub(crate) fn money(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("${v:.0}")
    } else {
        format!("${v:.2}")
    }
}

/// One line per agent: `claude  plan Ultra  week 89% (resets in 1d4h)  read 2m ago`; a provider
/// shows only the windows it has.
pub fn render(r: &Reading, now: u64) -> String {
    let head = format!("{:<6}  ", r.agent)
        + &r.plan
            .as_ref()
            .map(|p| format!("plan {p}  "))
            .unwrap_or_default();
    if let Some(why) = &r.unknown {
        let via = r
            .key_source
            .map(|s| format!(" (via {s})"))
            .unwrap_or_default();
        return format!("{head}unknown: {why}{via}");
    }
    if let Some(a) = &r.allowance {
        return crate::allowance::render_reading(a, now);
    }
    let mut parts: Vec<String> = r
        .windows
        .iter()
        .map(|w| {
            let short = w.labels().0;
            match w.percent {
                Some(percent) => {
                    let resets = w
                        .resets_at
                        .as_deref()
                        .and_then(parse_utc)
                        .map(|t| format!(" (resets in {})", left(t.saturating_sub(now))))
                        .unwrap_or_default();
                    format!("{short} {}{resets}", pct(percent))
                }
                None => format!("{short} unknown ({})", w.unknown.as_deref().unwrap_or("")),
            }
        })
        .collect();
    if let Some(f) = &r.free_today {
        let resets = parse_utc(&f.resets_at)
            .map(|t| format!(", resets in {}", left(t.saturating_sub(now))))
            .unwrap_or_default();
        parts.push(format!("free {}/{} today{resets}", f.used, f.limit));
    }
    if let Some(m) = &r.monthly_spend {
        parts.push(match m.limit_usd {
            Some(limit) if limit > 0.0 => {
                format!("${:.2} of {}/month", m.usage_usd, money(limit))
            }
            _ => format!("${:.2}/month", m.usage_usd),
        });
    }
    if let Some(s) = r.key_source {
        parts.push(format!("via {s}"));
    }
    let read = match r.read_at.as_deref().and_then(parse_utc) {
        Some(t) if now.saturating_sub(t) < 5 => "read now".to_string(),
        Some(t) => format!("read {} ago", crate::msg::age(now.saturating_sub(t))),
        None => "read at an unknown time".to_string(),
    };
    let stale = if r.stale {
        "; stale: no Claude Code session has answered since"
    } else {
        ""
    };
    format!("{head}{}  {read}{stale}", parts.join("  "))
}

/// Each selected window a reading knows that is over its limit, as `codex weekly 40% is over
/// 30%`. A limit with a provider prefix beats a bare one; a provider without the window is skipped.
/// OpenRouter's daily free requests and monthly spend are windows of their own, so only
/// [`WindowSel::All`] checks them; a bare limit applies to them, a `claude=`/`codex=` one does not.
pub fn over(readings: &[Reading], limits: &[Limit], sel: WindowSel) -> Vec<String> {
    readings
        .iter()
        .flat_map(|r| {
            let kind = match r.agent {
                "claude" => Some(Kind::Claude),
                "codex" => Some(Kind::Codex),
                _ => None,
            };
            let max = kind
                .and_then(|k| {
                    limits
                        .iter()
                        .rev()
                        .find(|l| l.agent == Some(k))
                        .map(|l| l.percent)
                })
                .or_else(|| {
                    limits
                        .iter()
                        .rev()
                        .find(|l| l.agent.is_none())
                        .map(|l| l.percent)
                });
            let Some(max) = max else {
                return Vec::new();
            };
            let checks = r
                .windows
                .iter()
                .filter_map(|w| w.percent.map(|p| (w.window, w.labels().1, p)))
                .chain(
                    r.free_today
                        .iter()
                        .filter(|f| f.limit > 0)
                        .map(|f| ("daily", "daily", 100.0 * f.used as f64 / f.limit as f64)),
                )
                .chain(r.monthly_spend.iter().filter_map(|m| {
                    m.limit_usd
                        .filter(|l| *l > 0.0)
                        .map(|l| ("monthly", "monthly", 100.0 * m.usage_usd / l))
                }));
            checks
                .filter(|&(window, _, percent)| sel.includes(window) && percent > max)
                .map(move |(_, long, percent)| {
                    format!("{} {} {} is over {}", r.agent, long, pct(percent), pct(max))
                })
                .collect()
        })
        .collect()
}

/// `reeve usage`: prints the readings, and with `max` exits 1 when a selected window is over it.
pub fn main(agent: Option<Kind>, json: bool, max: &[Limit], window: WindowSel) -> io::Result<i32> {
    let now = crate::msg::now_secs();
    let readings = read(agent, now);
    if json {
        println!("{}", serde_json::to_string_pretty(&readings)?);
    } else {
        for r in &readings {
            println!("{}", render(r, now));
        }
    }
    let over = over(&readings, max, window);
    for o in &over {
        eprintln!("reeve: {o}");
    }
    Ok(i32::from(!over.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_793_800_000;

    fn snap(five: Option<(u64, u64)>, week: Option<(u64, u64)>, at: u64) -> Value {
        let w = |x: Option<(u64, u64)>| {
            x.map(|(p, r)| json!({"used_percentage": p, "resets_at": r}))
                .unwrap_or(Value::Null)
        };
        let mut v = json!({"at": fmt_utc(at)});
        if five.is_some() {
            v["five_hour"] = w(five);
        }
        if week.is_some() {
            v["seven_day"] = w(week);
        }
        v
    }

    #[test]
    fn the_snapshot_keeps_the_statusline_rate_limits_and_when() {
        let p = r#"{"model":{"id":"x"},"rate_limits":{"five_hour":{"used_percentage":3,"resets_at":5},"seven_day":{"used_percentage":89,"resets_at":9}}}"#;
        let s = snapshot(p, NOW).unwrap();
        assert_eq!(s["five_hour"]["used_percentage"], 3);
        assert_eq!(s["seven_day"]["resets_at"], 9);
        assert_eq!(s["at"], fmt_utc(NOW));
        assert_eq!(s.get("model"), None);
        assert_eq!(snapshot(r#"{"model":{}}"#, NOW), None);
        assert_eq!(snapshot("not json", NOW), None);
    }

    #[test]
    fn record_writes_the_snapshot_and_leaves_it_alone_without_rate_limits() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("usage/claude.json");
        let p = r#"{"rate_limits":{"seven_day":{"used_percentage":50,"resets_at":9}}}"#;
        record(p.as_bytes(), &path, NOW).unwrap();
        record(&b"{}"[..], &path, NOW + 60).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["seven_day"]["used_percentage"], 50);
        assert_eq!(v["at"], fmt_utc(NOW));
    }

    fn known(r: &Reading, name: &str) -> Option<f64> {
        r.windows.iter().find(|w| w.window == name)?.percent
    }

    #[test]
    fn claude_reports_only_the_windows_it_has() {
        let r = claude_from(&snap(None, Some((89, NOW + 90_000)), NOW - 120), NOW, "s");
        assert_eq!(r.windows.len(), 1);
        assert_eq!(known(&r, "weekly"), Some(89.0));
        assert!(!r.stale);
        assert_eq!(
            render(&r, NOW),
            "claude  week 89% (resets in 1d1h)  read 2m ago"
        );
    }

    #[test]
    fn an_old_claude_snapshot_is_stale_and_a_window_that_reset_since_is_unknown() {
        let s = snap(Some((70, NOW - 60)), Some((40, NOW + 7200)), NOW - 3 * 3600);
        let r = claude_from(&s, NOW, "s");
        assert!(r.stale);
        let five = r.windows.iter().find(|w| w.window == "session").unwrap();
        assert!(
            five.unknown
                .as_ref()
                .is_some_and(|u| u.contains("reset at") && u.contains("3h ago"))
        );
        let line = render(&r, NOW);
        assert!(line.contains("week 40% (resets in 2h00m)"), "{line}");
        assert!(
            line.ends_with("read 3h ago; stale: no Claude Code session has answered since"),
            "{line}"
        );
    }

    #[test]
    fn codex_windows_are_matched_by_length_not_by_name() {
        let res = json!({"rateLimits": {
            "primary": {"usedPercent": 5, "windowDurationMins": 10080, "resetsAt": NOW + 600},
            "secondary": {"usedPercent": 1.5, "windowDurationMins": 300, "resetsAt": NOW + 60},
        }});
        let r = codex_from(&res, NOW);
        assert_eq!(
            render(&r, NOW),
            "codex   5h 1.5% (resets in 1m)  week 5% (resets in 10m)  read now"
        );
        let none = codex_from(&json!({"rateLimits": {"primary": null}}), NOW);
        assert!(none.windows.is_empty());
    }

    #[test]
    fn a_codex_worker_is_warned_of_a_nearly_spent_window() {
        let at = |five: f64, week: f64| {
            codex_from(
                &json!({"rateLimits": {
                    "primary": {"usedPercent": five, "windowDurationMins": 300, "resetsAt": NOW + 3600},
                    "secondary": {"usedPercent": week, "windowDurationMins": 10080},
                }}),
                NOW,
            )
        };
        assert_eq!(near_limit(&at(50.0, 60.0)), None);
        let w = near_limit(&at(84.0, 60.0)).unwrap();
        assert!(w.starts_with("codex 5-hour 84% is over 80%"), "{w}");
        assert!(w.contains("--agent claude"), "{w}");
        assert!(near_limit(&at(10.0, 95.0)).unwrap().contains("weekly 95%"));
        assert_eq!(near_limit(&Reading::unknown("codex", "s", "x")), None);
    }

    #[test]
    fn each_reading_names_its_plan() {
        let account =
            json!({"oauthAccount": {"planDisplayName": "Ultra", "organizationType": "claude_max"}});
        assert_eq!(claude_plan(&account).as_deref(), Some("Ultra"));
        let older = json!({"oauthAccount": {"organizationType": "claude_max"}});
        assert_eq!(claude_plan(&older).as_deref(), Some("max"));
        assert_eq!(claude_plan(&json!({})), None);
        let mut r = claude_from(&snap(None, Some((81, NOW + 90_000)), NOW), NOW, "s");
        r.plan = claude_plan(&account);
        assert_eq!(
            render(&r, NOW),
            "claude  plan Ultra  week 81% (resets in 1d1h)  read now"
        );
        let res = json!({"rateLimits": {"planType": "plus",
            "primary": {"usedPercent": 5, "windowDurationMins": 10080}}});
        let r = codex_from(&res, NOW);
        assert_eq!(r.plan.as_deref(), Some("plus"));
        assert_eq!(render(&r, NOW), "codex   plan plus  week 5%  read now");
    }

    #[test]
    fn a_harness_is_spent_when_a_window_is_full_or_codex_says_its_limit_is_reached() {
        let at = |five: f64, reached: Value| {
            codex_from(
                &json!({"rateLimits": {
                    "primary": {"usedPercent": five, "windowDurationMins": 300, "resetsAt": NOW + 3600},
                    "secondary": {"usedPercent": 20, "windowDurationMins": 10080},
                    "rateLimitReachedType": reached,
                }}),
                NOW,
            )
        };
        assert_eq!(spent(&at(99.0, Value::Null), NOW), None);
        let full = spent(&at(100.0, Value::Null), NOW).unwrap();
        assert!(full.contains("codex 5-hour window is 100% used"), "{full}");
        assert!(full.contains("resets in 1h00m"), "{full}");
        let reached = spent(&at(40.0, json!("rate_limit_reached")), NOW).unwrap();
        assert!(reached.contains("rate_limit_reached"), "{reached}");
        let stale_reset = claude_from(&snap(None, Some((100, NOW - 60)), NOW - 7200), NOW, "s");
        assert_eq!(spent(&stale_reset, NOW), None);
        let claude_full = claude_from(&snap(None, Some((100, NOW + 60)), NOW), NOW, "s");
        assert!(
            spent(&claude_full, NOW)
                .unwrap()
                .starts_with("claude weekly window")
        );
        assert_eq!(spent(&Reading::unknown("codex", "s", "x"), NOW), None);
    }

    #[test]
    fn a_spent_harness_refuses_a_new_worker_and_names_the_other_one() {
        let claude = |p| claude_from(&snap(None, Some((p, NOW + 60)), NOW), NOW, "s");
        let refused = before_start(&claude(100), NOW).unwrap_err();
        assert!(refused.contains("`--agent codex`"), "{refused}");
        assert!(refused.contains("--force"), "{refused}");
        let warned = before_start(&claude(85), NOW).unwrap().unwrap();
        assert!(warned.contains("`--agent codex`"), "{warned}");
        assert_eq!(before_start(&claude(10), NOW), Ok(None));
    }

    #[test]
    fn a_reading_that_failed_is_one_unknown() {
        let r = Reading::unknown("codex", "s", "codex is not on PATH");
        assert_eq!(render(&r, NOW), "codex   unknown: codex is not on PATH");
    }

    fn both() -> Vec<Reading> {
        vec![
            claude_from(&snap(None, Some((63, NOW + 9000)), NOW), NOW, "s"),
            codex_from(
                &json!({"rateLimits": {
                    "primary": {"usedPercent": 87, "windowDurationMins": 300},
                    "secondary": {"usedPercent": 10, "windowDurationMins": 10080},
                }}),
                NOW,
            ),
        ]
    }

    fn lim(s: &str) -> Limit {
        Limit::parse(s).unwrap()
    }

    #[test]
    fn a_busy_codex_session_window_does_not_fail_a_weekly_max() {
        let r = both();
        assert!(over(&r, &[lim("65")], WindowSel::Weekly).is_empty());
        assert_eq!(
            over(&r, &[lim("65")], WindowSel::Session),
            ["codex 5-hour 87% is over 65%"]
        );
        assert_eq!(
            over(&r, &[lim("65")], WindowSel::All),
            ["codex 5-hour 87% is over 65%"]
        );
    }

    #[test]
    fn over_names_provider_and_window_and_skips_providers_without_the_window() {
        let r = both();
        assert_eq!(
            over(&r, &[lim("60")], WindowSel::Weekly),
            ["claude weekly 63% is over 60%"]
        );
        // Claude has no session window: only Codex can be over.
        assert_eq!(
            over(&r, &[lim("50")], WindowSel::Session),
            ["codex 5-hour 87% is over 50%"]
        );
    }

    #[test]
    fn max_takes_a_provider_prefix_and_the_prefix_beats_a_bare_number() {
        let r = both();
        assert!(over(&r, &[lim("claude=65"), lim("codex=90")], WindowSel::All).is_empty());
        assert_eq!(
            over(&r, &[lim("claude=50"), lim("codex=90")], WindowSel::All),
            ["claude weekly 63% is over 50%"]
        );
        assert_eq!(
            over(&r, &[lim("5"), lim("claude=70")], WindowSel::Weekly),
            ["codex weekly 10% is over 5%"]
        );
        assert!(Limit::parse("gemini=5").is_err());
        assert!(Limit::parse("claude=x").is_err());
    }

    #[test]
    fn json_is_a_list_of_windows_per_provider() {
        let r = claude_from(&snap(None, Some((89, NOW + 60)), NOW), NOW, "s");
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["windows"].as_array().unwrap().len(), 1);
        assert_eq!(v["windows"][0]["window"], "weekly");
        assert_eq!(v["windows"][0]["percent"], 89.0);
        assert_eq!(v["stale"], false);
    }

    #[test]
    fn openrouter_reply_shows_its_tier_free_requests_and_monthly_spend() {
        // Obviously fake values, in the shape `GET /api/v1/key` answers.
        let paid = json!({"data": {
            "is_free_tier": false,
            "limit": 50,
            "limit_remaining": 50,
            "limit_reset": "monthly",
            "usage": 0,
            "usage_daily": 0,
            "usage_weekly": 0,
            "usage_monthly": 0,
            "free_model_daily_requests": {"used": 68, "limit": 1000, "remaining": 932},
        }});
        let r = openrouter_from(&paid, NOW);
        assert_eq!(r.agent, "openrouter");
        assert_eq!(r.plan.as_deref(), Some("credits"));
        assert_eq!(
            r.free_today,
            Some(FreeToday {
                used: 68,
                limit: 1000,
                resets_at: "2026-11-05T00:00:00Z".into(),
            })
        );
        assert_eq!(
            r.monthly_spend,
            Some(MonthlySpend {
                usage_usd: 0.0,
                limit_usd: Some(50.0)
            })
        );
        assert_eq!(
            render(&r, NOW),
            "openrouter  plan credits  free 68/1000 today, resets in 10h13m  $0.00 of $50/month  read now"
        );
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["free_today"]["used"], 68);
        assert_eq!(v["free_today"]["limit"], 1000);
        assert_eq!(v["free_today"]["resets_at"], "2026-11-05T00:00:00Z");
        assert_eq!(v["monthly_spend"]["usage_usd"], 0.0);
        assert_eq!(v["monthly_spend"]["limit_usd"], 50.0);

        let free = json!({"data": {
            "is_free_tier": true,
            "limit": null,
            "usage_monthly": 0,
            "free_model_daily_requests": {"used": 68, "limit": 1000, "remaining": 932},
        }});
        let r = openrouter_from(&free, NOW);
        assert_eq!(r.plan.as_deref(), Some("free tier"));
        assert_eq!(
            render(&r, NOW),
            "openrouter  plan free tier  free 68/1000 today, resets in 10h13m  $0.00/month  read now"
        );

        let frac = json!({"data": {
            "is_free_tier": false,
            "limit": 12.5,
            "usage_monthly": 1.234,
            "free_model_daily_requests": {"used": 1, "limit": 1000},
        }});
        let line = render(&openrouter_from(&frac, NOW), NOW);
        assert!(line.contains("$1.23 of $12.50/month"), "{line}");
    }

    #[test]
    fn the_free_daily_allowance_resets_at_midnight_utc() {
        assert_eq!(FREE_DAILY_RESET_UTC_HOUR, 0);
        // 2026-11-04 20:06:00 UTC: the next reset is 00:00 UTC, 3h54m away.
        let evening = 1_793_822_760;
        assert_eq!(next_free_reset(evening), evening + 3 * 3600 + 54 * 60);
        assert_eq!(fmt_utc(next_free_reset(evening)), "2026-11-05T00:00:00Z");
        // At the reset itself the next one is a day away; a second before it, a second.
        let midnight = 1_793_836_800;
        assert_eq!(next_free_reset(midnight), midnight + 86_400);
        assert_eq!(next_free_reset(midnight - 1), midnight);
        let r = openrouter_from(
            &json!({"data": {
                "is_free_tier": true,
                "limit": null,
                "usage_monthly": 0,
                "free_model_daily_requests": {"used": 68, "limit": 1000},
            }}),
            evening,
        );
        assert_eq!(
            render(&r, evening),
            "openrouter  plan free tier  free 68/1000 today, resets in 3h54m  $0.00/month  read now"
        );
        // The row names where the key came from when the resolver supplied one.
        let mut r = r;
        r.key_source = Some("keychain");
        assert_eq!(
            render(&r, evening),
            "openrouter  plan free tier  free 68/1000 today, resets in 3h54m  $0.00/month  via keychain  read now"
        );
    }

    #[test]
    fn an_openrouter_failure_is_one_unknown() {
        let r = openrouter_reading(Err("HTTP 401: Invalid API key".into()), NOW);
        assert_eq!(
            render(&r, NOW),
            "openrouter  unknown: HTTP 401: Invalid API key"
        );
        // A failed key command (see crate::openrouter_key) reads the same way, with its source.
        let mut r = openrouter_reading(Err("key command failed: exit 3".into()), NOW);
        assert_eq!(
            render(&r, NOW),
            "openrouter  unknown: key command failed: exit 3"
        );
        r.key_source = Some("command");
        assert_eq!(
            render(&r, NOW),
            "openrouter  unknown: key command failed: exit 3 (via command)"
        );
        let e = json!({"error": {"message": "Invalid API key", "code": 401}});
        assert_eq!(
            render(&openrouter_from(&e, NOW), NOW),
            "openrouter  unknown: HTTP 401: Invalid API key"
        );
        let r = openrouter_from(&json!({"data": {}}), NOW);
        assert!(
            render(&r, NOW).contains("unknown: OpenRouter reply had no key data"),
            "{}",
            render(&r, NOW)
        );
        assert_eq!(split_http_code("{\"a\":1}\n401"), ("{\"a\":1}", Some(401)));
        assert_eq!(split_http_code("{\"a\":1}"), ("{\"a\":1}", None));
    }

    #[test]
    fn openrouter_daily_and_monthly_are_checked_only_under_all() {
        let r = openrouter_from(
            &json!({"data": {
                "is_free_tier": false,
                "limit": 50,
                "usage_monthly": 45,
                "free_model_daily_requests": {"used": 950, "limit": 1000},
            }}),
            NOW,
        );
        assert!(over(std::slice::from_ref(&r), &[lim("80")], WindowSel::Weekly).is_empty());
        assert_eq!(
            over(std::slice::from_ref(&r), &[lim("80")], WindowSel::All),
            [
                "openrouter daily 95% is over 80%",
                "openrouter monthly 90% is over 80%"
            ]
        );
        // A claude=/codex= prefix does not apply to OpenRouter.
        assert!(over(&[r], &[lim("claude=80"), lim("codex=80")], WindowSel::All).is_empty());
    }
}
