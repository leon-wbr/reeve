//! `reeve hook context`: a Claude Code or Codex session doesn't see how much context it has used, so
//! this hook tells it once it is past the handoff threshold: on every prompt from then on, and
//! right after the tool call that crossed it, for a session busy with one long turn.

use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const DEFAULT_PERCENT: u64 = 35;
/// No threshold goes past 75% of a window, nor closer than this to its end: Claude Code
/// compacts 33K before the end of its auto-compact window, and a turn can add the rest.
const MARGIN: u64 = 50_000;
/// The usage lines of the last turns sit near the end of a transcript.
const TAIL: u64 = 256 * 1024;

/// `$XDG_CONFIG_HOME/reeve/config.json`, by default `~/.config/reeve/config.json`.
pub fn config_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".config")))
        .map(|d| d.join("reeve/config.json"))
}

fn positive(v: &Value) -> Option<u64> {
    v.as_u64().filter(|n| *n > 0)
}

/// Where a session hands off: `percent` of its window, or `tokens` when set.
#[derive(Debug, PartialEq)]
pub struct Threshold {
    pub tokens: Option<u64>,
    pub percent: u64,
}

impl Threshold {
    pub fn limit(&self, window: u64) -> u64 {
        let cap = (window * 3 / 4).min(window.saturating_sub(MARGIN));
        self.tokens.unwrap_or(window * self.percent / 100).min(cap)
    }
}

/// Each of `REEVE_HANDOFF_TOKENS` and `REEVE_HANDOFF_PERCENT` beats its key in the config file
/// (`handoff_tokens`, `handoff_percent`); a value that isn't a positive whole number is skipped.
/// None when handoffs are off: `REEVE_HANDOFF=off`, or `"handoff": false` without
/// `REEVE_HANDOFF=on`.
pub fn threshold(
    handoff: Option<&str>,
    tokens: Option<&str>,
    percent: Option<&str>,
    config: Option<&str>,
) -> Option<Threshold> {
    let config: Value = config
        .and_then(|c| serde_json::from_str(c).ok())
        .unwrap_or_default();
    let on = match handoff.map(str::trim) {
        Some("on") => true,
        Some("off") => false,
        _ => config["handoff"].as_bool().unwrap_or(true),
    };
    if !on {
        return None;
    }
    let pick = |env: Option<&str>, key: &str| {
        env.and_then(|e| e.trim().parse().ok())
            .filter(|n| *n > 0)
            .or_else(|| positive(&config[key]))
    };
    Some(Threshold {
        tokens: pick(tokens, "handoff_tokens"),
        percent: pick(percent, "handoff_percent").unwrap_or(DEFAULT_PERCENT),
    })
}

/// Context the assistant turn `back` turns before the last one read, from a transcript's tail:
/// Claude Code's `usage` lines, or the `token_count` events in a Codex rollout, whose input
/// tokens already include the cached ones.
pub fn tokens(tail: &str, back: usize) -> Option<u64> {
    tail.lines()
        .rev()
        .filter(|l| l.contains("\"usage\"") || l.contains("\"token_count\""))
        .filter_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            if let Some(last) = codex_info(&v).map(|i| &i["last_token_usage"]) {
                return last["input_tokens"].as_u64();
            }
            let u = v["message"]["usage"].as_object()?.clone();
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            Some(
                n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens"),
            )
        })
        .nth(back)
}

fn codex_info(v: &Value) -> Option<&Value> {
    let p = &v["payload"];
    (v["type"] == "event_msg" && p["type"] == "token_count")
        .then(|| &p["info"])
        .filter(|i| i.is_object())
}

/// Claude Code's default ("auto") auto-compact window by model-id prefix, first match wins, as
/// its `/context` shows it. The model's own window can be larger (1M), but a session ends where
/// it compacts. Neither hooks nor transcripts name this window.
const CLAUDE_WINDOWS: &[(&str, u64)] = &[
    ("claude-opus-5", 400_000),
    ("claude-sonnet-5", 400_000),
    ("claude-fable-5", 400_000),
];
/// For a model the table doesn't know.
const CLAUDE_FALLBACK: u64 = 200_000;

/// The window a session ends at: the one a Codex rollout names, else the Claude auto-compact
/// window the user set (`compact`), else the default for the transcript's Claude model.
pub fn window(tail: &str, compact: Option<u64>) -> u64 {
    let codex = tail
        .lines()
        .rev()
        .filter(|l| l.contains("\"model_context_window\""))
        .find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            positive(&codex_info(&v)?["model_context_window"])
        });
    codex.or(compact).unwrap_or_else(|| {
        let m = model(tail).unwrap_or_default();
        let w = CLAUDE_WINDOWS.iter().find(|(p, _)| m.starts_with(p));
        w.map_or(CLAUDE_FALLBACK, |(_, w)| *w)
    })
}

/// The auto-compact window set by `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, else by `autoCompactWindow`
/// in Claude Code's settings: `auto` (none), or a size such as `500k`, `1m`, `200000` or `200`
/// (thousands).
pub fn compact_window(env: Option<&str>, settings: Option<&str>) -> Option<u64> {
    let size = |s: &str| {
        let s = s.trim().to_ascii_lowercase();
        let (n, unit) = match s.strip_suffix('k') {
            Some(n) => (n, 1000),
            None => s.strip_suffix('m').map_or((&s[..], 1), |n| (n, 1_000_000)),
        };
        let n: u64 = n.trim().parse().ok().filter(|n| *n > 0)?;
        Some(if unit == 1 && n < 10_000 {
            n * 1000
        } else {
            n * unit
        })
    };
    env.and_then(size).or_else(|| {
        let v: Value = serde_json::from_str(settings?).ok()?;
        let w = &v["autoCompactWindow"];
        size(&w.as_str().map_or(w.to_string(), str::to_string))
    })
}

/// The model of the last assistant turn in a Claude Code transcript.
pub fn model(tail: &str) -> Option<String> {
    tail.lines()
        .rev()
        .filter(|l| l.contains("\"model\""))
        .find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            let m = v["message"]["model"].as_str()?;
            (!m.starts_with('<')).then(|| m.to_string())
        })
}

fn k(n: u64) -> String {
    format!("{}K", (n + 500) / 1000)
}

pub fn text(used: u64, limit: u64) -> String {
    format!(
        "Context check: this session has used {} tokens, past the {} handoff threshold. Finish \
         the step in hand, write your handoff notes (goal, what's done, what's next, open \
         questions) to a file, run `reeve handoff --name NAME --notes FILE` with a new name for \
         your successor, and stop once it returns. Don't take on new work.",
        k(used),
        k(limit)
    )
}

/// The notice for a hook payload, given the transcript's tail and the auto-compact window the
/// user set, if any.
pub fn notice(
    payload: &Value,
    tail: &str,
    threshold: &Threshold,
    compact: Option<u64>,
) -> Option<String> {
    let event = payload["hook_event_name"].as_str()?;
    if event != "UserPromptSubmit" && event != "PostToolUse" {
        return None;
    }
    let limit = threshold.limit(window(tail, compact));
    let used = tokens(tail, 0).filter(|u| *u >= limit)?;
    if event == "PostToolUse" && tokens(tail, 1).unwrap_or(0) >= limit {
        return None;
    }
    Some(text(used, limit))
}

pub fn output(event: &str, notice: &str) -> Value {
    json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": notice } })
}

fn tail_of(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
    let mut buf = vec![];
    f.read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads the hook payload from stdin and prints the hook's output, if any. A hook must never
/// get in the session's way, so every failure means no output. A session that handed off
/// passes its prompts on instead (see `handoff::on_prompt`).
pub fn hook(stdin: impl Read) -> Option<String> {
    hook_with(stdin, messages, || fs::read_to_string(config_path()?).ok())
}

/// `hook`, with where the session's messages and reeve's config come from.
fn hook_with(
    stdin: impl Read,
    messages: impl FnOnce(&Value) -> Option<String>,
    config: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let payload: Value = serde_json::from_reader(stdin).ok()?;
    if let Some(out) = crate::handoff::on_prompt(&payload) {
        return Some(out.to_string());
    }
    let event = payload["hook_event_name"].as_str()?;
    if event == "PermissionDenied" {
        tell_parent(&payload);
        return None;
    }
    if event == "Stop" {
        return on_stop(&payload, messages(&payload), || unreported(&payload))
            .map(|v| v.to_string());
    }
    if event != "UserPromptSubmit" && event != "PostToolUse" {
        return None;
    }
    let check = || {
        let env = |k| std::env::var(k).ok();
        let (tokens, percent) = (env("REEVE_HANDOFF_TOKENS"), env("REEVE_HANDOFF_PERCENT"));
        let read = |p: Option<PathBuf>| fs::read_to_string(p?).ok();
        let config = config();
        let handoff = env("REEVE_HANDOFF");
        let t = threshold(
            handoff.as_deref(),
            tokens.as_deref(),
            percent.as_deref(),
            config.as_deref(),
        )?;
        let tail = tail_of(Path::new(payload["transcript_path"].as_str()?)).ok()?;
        let claude = crate::setup::Paths::default_dir().ok();
        let settings = read(claude.map(|d| d.join("settings.json")));
        let compact = env("CLAUDE_CODE_AUTO_COMPACT_WINDOW");
        notice(
            &payload,
            &tail,
            &t,
            compact_window(compact.as_deref(), settings.as_deref()),
        )
    };
    let parts: Vec<String> = [messages(&payload), check()]
        .into_iter()
        .flatten()
        .collect();
    (!parts.is_empty()).then(|| output(event, &parts.join("\n\n")).to_string())
}

/// What a Stop hook (installed for Codex, which has no Monitor to wake it) answers: unread
/// messages keep the turn going; so does, once, a named worker's missing report, since a Codex
/// worker that ends its turn to wait on a job is never woken by the job.
fn on_stop(
    payload: &Value,
    messages: Option<String>,
    unreported: impl FnOnce() -> Option<(String, PathBuf)>,
) -> Option<Value> {
    let reason = match messages {
        Some(m) => m,
        None if payload["stop_hook_active"] == true => return None,
        None => {
            let (name, report) = unreported()?;
            format!(
                "reeve: you are worker {name} and haven't written your report to {}. If the task \
                 is done, or you can't take it further without the user, write it now. If you \
                 are waiting on a job (CI, `reeve heavy`, a build), keep this turn going and poll \
                 it: once your turn ends, only a message wakes you.",
                report.display()
            )
        }
    };
    Some(json!({ "decision": "block", "reason": reason }))
}

/// The named worker this session is, with its report's path, while that report is unwritten.
/// A worker kept open (a handoff successor, the user's own session) writes none.
fn unreported(payload: &Value) -> Option<(String, PathBuf)> {
    use crate::workers;
    let r = workers::Registry::at(workers::Registry::default_dir().ok()?);
    let w = workers::caller(&r, &session(payload))?;
    let report = r.report_path(&w.name);
    let kept_open = crate::autoclose::keep_open_path(&r, &w.name).exists();
    (!kept_open && !report.exists()).then_some((w.name, report))
}

/// A worker's parent hears from its inbox that auto mode denied the worker an action, which
/// otherwise shows only as a partial report or an idle worker.
fn tell_parent(payload: &Value) -> Option<()> {
    use crate::{msg, workers};
    let r = workers::Registry::at(workers::Registry::default_dir().ok()?);
    let w = workers::caller(&r, &session(payload))?;
    let store = msg::Store::open().ok()?;
    let m = msg::compose(
        &w.name,
        w.parent.as_deref()?,
        &denial(&w.name, payload),
        None,
        None,
        msg::now_secs(),
    )
    .ok()?;
    msg::write_atomic(&store.inbox(), &m).ok()
}

pub fn denial(name: &str, payload: &Value) -> String {
    let tool = payload["tool_name"].as_str().unwrap_or("a tool");
    let cmd = payload["tool_input"]["command"].as_str();
    let what: String = cmd.unwrap_or(tool).chars().take(160).collect();
    let why = payload["reason"]
        .as_str()
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    let allow = cmd
        .and_then(allow_rule)
        .map(|r| format!("allow `{r}` in that project's .claude/settings.json, or "))
        .unwrap_or_default();
    format!(
        "{name} blocked: auto mode denied `{what}`{why}. Publishing on a public repo: it pushes and          puts the text in its report for the user. Where the user lets workers do this, {allow}do          it yourself or ask the user"
    )
}

/// An allow rule for a command's leading words, such as `Bash(gh pr create:*)`.
pub fn allow_rule(cmd: &str) -> Option<String> {
    let words: Vec<&str> = cmd
        .split_whitespace()
        .take(3)
        .take_while(|w| {
            w.chars().all(|c| c.is_ascii_lowercase() || c == '-') && !w.starts_with('-')
        })
        .collect();
    (words.len() >= 2).then(|| format!("Bash({}:*)", words.join(" ")))
}

/// How the session of a session-start hook started (`startup`, `resume`, `clear`, `compact`), from
/// the payload on stdin; empty when there is none. `reeve ls --brief` is also run by hand, where
/// stdin may stay open, so it waits only briefly.
pub fn start_source() -> String {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return String::new();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let payload: Option<Value> = serde_json::Deserializer::from_reader(std::io::stdin())
            .into_iter()
            .next()
            .and_then(Result::ok);
        let _ = tx.send(payload);
    });
    rx.recv_timeout(std::time::Duration::from_secs(1))
        .ok()
        .flatten()
        .and_then(|p| Some(p["source"].as_str()?.to_string()))
        .unwrap_or_default()
}

/// The session a hook runs in, with the payload's session id when the environment has none.
fn session(payload: &Value) -> crate::workers::Caller {
    let mut c = crate::workers::Caller::from_env();
    let unset = c.claude_session.is_none() && c.codex_thread.is_none();
    if let Some(sid) = payload["session_id"].as_str().filter(|_| unset) {
        c.claude_session = Some(sid.to_string());
    }
    c
}

/// The messages sent to this session, as a named worker or by its session id (pushed reports,
/// see `push`), that it hasn't been shown yet, claimed so no other hook or follow shows them
/// again. Reports that are due are pushed first. Who the session is gets looked up only when
/// some message is unread, so a quiet inbox costs a registry read and a directory read.
fn messages(payload: &Value) -> Option<String> {
    use crate::{inbox, msg, push, workers};
    push::quietly();
    let store = msg::Store::open().ok()?;
    let unread = inbox::unread(&store, msg::now_secs());
    if unread.is_empty() {
        return None;
    }
    let r = workers::Registry::at(workers::Registry::default_dir().ok()?);
    let got: Vec<Value> = push::addresses(&r, &session(payload))
        .iter()
        .flat_map(|a| inbox::claim_from(&store, &unread, a))
        .collect();
    (!got.is_empty()).then(|| inbox::context(&got))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(input: u64, read: u64, created: u64) -> String {
        json!({
            "type": "assistant",
            "message": { "model": "claude-opus-5-5", "usage": {
                "input_tokens": input,
                "cache_read_input_tokens": read,
                "cache_creation_input_tokens": created,
                "output_tokens": 99
            }}
        })
        .to_string()
    }

    fn transcript(turns: &[u64]) -> String {
        turns
            .iter()
            .flat_map(|t| {
                [
                    r#"{"type":"user","message":{"content":"hi"}}"#.into(),
                    turn(1, *t - 1, 0),
                ]
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn abs(tokens: u64) -> Threshold {
        Threshold {
            tokens: Some(tokens),
            percent: DEFAULT_PERCENT,
        }
    }

    const PCT: Threshold = Threshold {
        tokens: None,
        percent: DEFAULT_PERCENT,
    };

    const ONE_M: Option<u64> = Some(1_000_000);

    fn payload(event: &str) -> Value {
        json!({ "hook_event_name": event, "transcript_path": "/t.jsonl" })
    }

    #[test]
    fn the_last_turn_counts_its_input_and_cache_but_not_its_output() {
        let t = [turn(10, 200, 3000), "not json".into(), turn(1, 2, 3)].join("\n");
        assert_eq!(tokens(&t, 0), Some(6));
        assert_eq!(tokens(&t, 1), Some(3210));
        assert_eq!(tokens(&t, 2), None);
        assert_eq!(tokens("", 0), None);
    }

    fn codex_turn(input: u64, window: u64) -> String {
        json!({
            "type": "event_msg",
            "payload": { "type": "token_count", "info": {
                "total_token_usage": { "input_tokens": input * 3, "cached_input_tokens": 9 },
                "last_token_usage": { "input_tokens": input, "cached_input_tokens": input / 2, "output_tokens": 99 },
                "model_context_window": window
            }}
        })
        .to_string()
    }

    #[test]
    fn a_codex_turn_counts_its_last_input_cache_included() {
        let empty = r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#;
        let t = [
            codex_turn(1000, 258_400),
            empty.into(),
            codex_turn(2000, 258_400),
        ]
        .join("\n");
        assert_eq!(tokens(&t, 0), Some(2000));
        assert_eq!(tokens(&t, 1), Some(1000));
        assert_eq!(tokens(&t, 2), None);
        assert_eq!(window(&t, ONE_M), 258_400);
    }

    #[test]
    fn a_codex_session_is_told_at_its_share_of_its_window() {
        let p = payload("UserPromptSubmit");
        let t = |used| [codex_turn(10, 258_400), codex_turn(used, 258_400)].join("\n");
        assert_eq!(notice(&p, &t(90_000), &PCT, None), None);
        let n = notice(&p, &t(95_000), &PCT, None).unwrap();
        assert!(
            n.contains("95K tokens, past the 90K handoff threshold"),
            "{n}"
        );
        assert!(notice(&p, &t(100_000), &abs(90_000), None).is_some());
        // A token count past 75% of the window is lowered to it.
        assert_eq!(notice(&p, &t(193_000), &abs(350_000), None), None);
        assert!(notice(&p, &t(194_000), &abs(350_000), None).is_some());
    }

    #[test]
    fn a_claude_window_is_the_auto_compact_one_set_else_the_models_default() {
        let with = |m: &str| {
            json!({"type": "assistant", "message": {"model": m, "usage": {"input_tokens": 1}}})
                .to_string()
        };
        assert_eq!(window(&with("claude-opus-5-5"), None), 400_000);
        assert_eq!(window(&with("claude-opus-5-5"), ONE_M), 1_000_000);
        assert_eq!(window(&with("claude-new-9"), None), CLAUDE_FALLBACK);
        assert_eq!(window("", None), CLAUDE_FALLBACK);
        let t = [with("claude-opus-5-5"), with("<synthetic>")].join("\n");
        assert_eq!(model(&t), Some("claude-opus-5-5".into()));
    }

    #[test]
    fn the_auto_compact_window_comes_from_the_env_else_the_settings() {
        let s = |v: Value| json!({ "autoCompactWindow": v }).to_string();
        for (v, want) in [
            ("500k", 500_000),
            ("1M", 1_000_000),
            ("200000", 200_000),
            ("200", 200_000),
        ] {
            assert_eq!(compact_window(Some(v), None), Some(want), "{v}");
        }
        assert_eq!(
            compact_window(None, Some(&s(json!(600_000)))),
            Some(600_000)
        );
        assert_eq!(compact_window(None, Some(&s(json!("300k")))), Some(300_000));
        assert_eq!(
            compact_window(Some("500k"), Some(&s(json!(600_000)))),
            Some(500_000)
        );
        for bad in ["auto", "", "x", "0"] {
            assert_eq!(compact_window(Some(bad), None), None, "{bad}");
            assert_eq!(compact_window(None, Some(&s(json!(bad)))), None, "{bad}");
        }
        assert_eq!(compact_window(None, Some("{}")), None);
    }

    #[test]
    fn a_claude_session_is_told_at_its_share_well_before_autocompact() {
        let p = payload("UserPromptSubmit");
        assert_eq!(notice(&p, &transcript(&[139_999]), &PCT, None), None);
        let n = notice(&p, &transcript(&[140_000]), &PCT, None).unwrap();
        assert!(n.contains("past the 140K handoff threshold"), "{n}");
        assert!(notice(&p, &transcript(&[350_000]), &PCT, ONE_M).is_some());
        // Neither a large share nor a token count gets past 75% of the window, or past 50K
        // before its end, while Claude Code compacts 33K before it.
        let greedy = Threshold {
            tokens: None,
            percent: 95,
        };
        assert_eq!(notice(&p, &transcript(&[299_999]), &greedy, None), None);
        assert!(notice(&p, &transcript(&[300_000]), &greedy, None).is_some());
        assert!(notice(&p, &transcript(&[300_000]), &abs(700_000), None).is_some());
        let small = Some(100_000);
        assert!(notice(&p, &transcript(&[50_000]), &greedy, small).is_some());
    }

    #[test]
    fn the_env_beats_the_config_which_beats_the_default() {
        let t = |tokens, percent| Some(Threshold { tokens, percent });
        let config = r#"{"handoff_tokens": 200000, "handoff_percent": 40}"#;
        assert_eq!(threshold(None, None, None, None), Some(PCT));
        assert_eq!(
            threshold(None, None, None, Some(config)),
            t(Some(200_000), 40)
        );
        assert_eq!(
            threshold(None, Some("500000"), Some("20"), Some(config)),
            t(Some(500_000), 20)
        );
        for bad in ["", "x", "0", "-5"] {
            assert_eq!(
                threshold(None, Some(bad), Some(bad), Some(config)),
                t(Some(200_000), 40),
                "{bad}"
            );
        }
        for bad in [
            r#"{"handoff_tokens": "x", "handoff_percent": 0}"#,
            r#"{"handoff_tokens": 0, "handoff_percent": "x"}"#,
            "{ nope",
            "{}",
        ] {
            assert_eq!(threshold(None, None, None, Some(bad)), Some(PCT), "{bad}");
        }
    }

    #[test]
    fn handoffs_turn_off_in_the_config_or_the_env_and_the_env_wins() {
        let off = Some(r#"{"handoff": false, "handoff_percent": 40}"#);
        assert_eq!(threshold(None, None, None, off), None);
        assert_eq!(threshold(Some("off"), None, None, None), None);
        assert_eq!(threshold(Some("on"), None, None, off).unwrap().percent, 40);
        assert_eq!(threshold(Some("x"), None, None, off), None);
        let on = Some(r#"{"handoff": true}"#);
        assert_eq!(threshold(None, None, None, on), Some(PCT));
        assert_eq!(threshold(Some("off"), None, None, on), None);
    }

    #[test]
    fn prompts_are_told_on_every_turn_past_the_threshold() {
        let p = payload("UserPromptSubmit");
        assert_eq!(
            notice(&p, &transcript(&[100_000, 349_999]), &abs(350_000), ONE_M),
            None
        );
        for t in [&[100_000, 350_000][..], &[400_000, 410_000]] {
            let n = notice(&p, &transcript(t), &abs(350_000), ONE_M).unwrap();
            assert!(n.starts_with("Context check:"), "{n}");
        }
        assert_eq!(notice(&p, "", &abs(350_000), ONE_M), None);
    }

    #[test]
    fn a_tool_call_is_told_only_when_it_crossed_the_threshold() {
        let p = payload("PostToolUse");
        assert!(notice(&p, &transcript(&[300_000, 360_000]), &abs(350_000), ONE_M).is_some());
        assert!(notice(&p, &transcript(&[360_000]), &abs(350_000), ONE_M).is_some());
        assert_eq!(
            notice(&p, &transcript(&[360_000, 370_000]), &abs(350_000), ONE_M),
            None
        );
        assert_eq!(
            notice(&p, &transcript(&[300_000, 340_000]), &abs(350_000), ONE_M),
            None
        );
    }

    #[test]
    fn other_events_are_never_told() {
        for e in ["SessionStart", "Stop", "PreToolUse"] {
            assert_eq!(
                notice(&payload(e), &transcript(&[900_000]), &abs(350_000), ONE_M),
                None,
                "{e}"
            );
        }
    }

    #[test]
    fn the_notice_names_both_numbers_and_the_handoff_command() {
        let n = text(412_345, 350_000);
        assert!(
            n.contains("412K tokens, past the 350K handoff threshold"),
            "{n}"
        );
        assert!(n.contains("reeve handoff --name NAME --notes FILE"), "{n}");
        assert!(n.contains("stop"), "{n}");
        let o = output("PostToolUse", &n);
        assert_eq!(o["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        assert_eq!(o["hookSpecificOutput"]["additionalContext"], n);
    }

    #[test]
    fn a_denial_names_the_worker_the_command_and_what_to_do() {
        let p = json!({
            "hook_event_name": "PermissionDenied",
            "tool_name": "Bash",
            "tool_input": { "command": "gh pr create --title t --body b" },
            "reason": "[External System Writes]",
        });
        let d = denial("fix-a", &p);
        assert!(
            d.starts_with("fix-a blocked: auto mode denied `gh pr create --title t --body b` ([External System Writes])"),
            "{d}"
        );
        assert!(d.contains("`Bash(gh pr create:*)`"), "{d}");
        assert!(d.contains("report"), "{d}");
        let p = json!({ "tool_name": "Edit", "tool_input": { "file_path": "/x" } });
        assert!(denial("w", &p).starts_with("w blocked: auto mode denied `Edit`"));
        assert!(!denial("w", &p).contains("Bash("));
        assert_eq!(
            allow_rule("git push origin --delete x"),
            Some("Bash(git push origin:*)".into())
        );
        assert_eq!(allow_rule("FOO=1 make"), None);
    }

    #[test]
    fn a_stop_shows_unread_messages_and_reminds_a_worker_without_a_report_once() {
        let stop = |active: bool| json!({ "hook_event_name": "Stop", "stop_hook_active": active });
        let report = Some(("w".to_string(), PathBuf::from("/r/w.md")));
        let m = on_stop(&stop(true), Some("reeve: a message".into()), || {
            report.clone()
        })
        .unwrap();
        assert_eq!(m["decision"], "block");
        assert_eq!(m["reason"], "reeve: a message");
        let nudge = on_stop(&stop(false), None, || report.clone()).unwrap();
        let why = nudge["reason"].as_str().unwrap();
        assert!(why.contains("worker w") && why.contains("/r/w.md"), "{why}");
        assert!(why.contains("poll"), "{why}");
        assert_eq!(on_stop(&stop(true), None, || report.clone()), None);
        assert_eq!(on_stop(&stop(false), None, || None), None);
    }

    fn missing_msg() -> String {
        json!({ "hook_event_name": "PostToolUse", "transcript_path": "/nope" }).to_string()
    }

    #[test]
    fn the_hook_reads_only_the_transcripts_tail_and_stays_quiet_on_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.jsonl");
        let filler = r#"{"type":"user","message":{"content":"x"}}"#.repeat(10_000);
        fs::write(&file, [filler, transcript(&[900_000])].join("\n")).unwrap();
        let p = json!({ "hook_event_name": "UserPromptSubmit", "transcript_path": file });
        // The user's own config, which may turn handoffs off, stays out of it.
        let hook = |b: &[u8]| hook_with(b, |_| None, || None);
        let out: Value = serde_json::from_str(&hook(p.to_string().as_bytes()).unwrap()).unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["hookEventName"],
            "UserPromptSubmit"
        );
        assert_eq!(hook(&b"not json"[..]), None);
        // Messages show without a transcript, and beside the context check.
        let mail = |b: &[u8]| hook_with(b, |_| Some("reeve: a message for you".into()), || None);
        let m: Value = serde_json::from_str(&mail(missing_msg().as_bytes()).unwrap()).unwrap();
        assert_eq!(
            m["hookSpecificOutput"]["additionalContext"],
            "reeve: a message for you"
        );
        let both: Value = serde_json::from_str(&mail(p.to_string().as_bytes()).unwrap()).unwrap();
        let ctx = both["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            ctx.starts_with("reeve: a message") && ctx.contains("Context check"),
            "{ctx}"
        );
        let start = json!({ "hook_event_name": "SessionStart" }).to_string();
        assert_eq!(mail(start.as_bytes()), None);
        let missing = json!({ "hook_event_name": "UserPromptSubmit", "transcript_path": "/nope" });
        assert_eq!(hook(missing.to_string().as_bytes()), None);
    }
}
