//! `reeve hook context`: a Claude Code or Codex session doesn't see how much context it has used, so
//! this hook tells it once it is past the handoff threshold: on every prompt from then on, and
//! right after the tool call that crossed it, for a session busy with one long turn.

use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const DEFAULT_TOKENS: u64 = 350_000;
pub const ENV: &str = "REEVE_HANDOFF_TOKENS";
/// The key in reeve's config file.
pub const KEY: &str = "handoff_tokens";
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

/// The env var, then `handoff_tokens` in the config file, then the default; a value that isn't a
/// positive whole number is skipped.
pub fn threshold(env: Option<&str>, config: Option<&str>) -> u64 {
    env.and_then(|e| e.trim().parse().ok())
        .filter(|n| *n > 0)
        .or_else(|| positive(&serde_json::from_str::<Value>(config?).ok()?[KEY]))
        .unwrap_or(DEFAULT_TOKENS)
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

/// The model's context window, which only a Codex rollout names.
pub fn window(tail: &str) -> Option<u64> {
    tail.lines()
        .rev()
        .filter(|l| l.contains("\"model_context_window\""))
        .find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            positive(&codex_info(&v)?["model_context_window"])
        })
}

/// Hand off at this share of a known window, the same share as Claude's 350K of 1M.
const WINDOW_PERCENT: u64 = 35;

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

/// The notice for a hook payload, given the transcript's tail. A threshold above the share of
/// the window that the transcript names is lowered to it.
pub fn notice(payload: &Value, tail: &str, limit: u64) -> Option<String> {
    let event = payload["hook_event_name"].as_str()?;
    if event != "UserPromptSubmit" && event != "PostToolUse" {
        return None;
    }
    let limit = window(tail).map_or(limit, |w| limit.min(w * WINDOW_PERCENT / 100));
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
    hook_with(stdin, messages)
}

/// `hook`, with where the session's messages come from.
fn hook_with(stdin: impl Read, messages: impl FnOnce(&Value) -> Option<String>) -> Option<String> {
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
        let tail = tail_of(Path::new(payload["transcript_path"].as_str()?)).ok()?;
        let env = std::env::var(ENV).ok();
        let config = config_path().and_then(|p| fs::read_to_string(p).ok());
        notice(
            &payload,
            &tail,
            threshold(env.as_deref(), config.as_deref()),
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
    let now = msg::now_secs();
    if inbox::unread_counts(&store, now).is_empty() {
        return None;
    }
    let r = workers::Registry::at(workers::Registry::default_dir().ok()?);
    let got: Vec<Value> = push::addresses(&r, &session(payload))
        .iter()
        .flat_map(|a| inbox::claim(&store, a, now))
        .collect();
    (!got.is_empty()).then(|| inbox::context(&got))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(input: u64, read: u64, created: u64) -> String {
        json!({
            "type": "assistant",
            "message": { "usage": {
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
        assert_eq!(window(&t), Some(258_400));
        assert_eq!(window(&transcript(&[5])), None);
    }

    #[test]
    fn a_codex_session_is_told_before_its_window_fills() {
        let p = payload("UserPromptSubmit");
        let t = |used| [codex_turn(10, 258_400), codex_turn(used, 258_400)].join("\n");
        assert_eq!(notice(&p, &t(90_000), 350_000), None);
        let n = notice(&p, &t(95_000), 350_000).unwrap();
        assert!(
            n.contains("95K tokens, past the 90K handoff threshold"),
            "{n}"
        );
        assert!(notice(&p, &t(100_000), 90_000).is_some());
    }

    #[test]
    fn the_env_beats_the_config_which_beats_the_default() {
        let config = r#"{"handoff_tokens": 200000}"#;
        assert_eq!(threshold(None, None), 350_000);
        assert_eq!(threshold(None, Some(config)), 200_000);
        assert_eq!(threshold(Some("500000"), Some(config)), 500_000);
        for bad in ["", "x", "0", "-5"] {
            assert_eq!(threshold(Some(bad), Some(config)), 200_000, "{bad}");
        }
        for bad in [
            r#"{"handoff_tokens": "x"}"#,
            r#"{"handoff_tokens": 0}"#,
            "{ nope",
            "{}",
        ] {
            assert_eq!(threshold(None, Some(bad)), 350_000, "{bad}");
        }
    }

    #[test]
    fn prompts_are_told_on_every_turn_past_the_threshold() {
        let p = payload("UserPromptSubmit");
        assert_eq!(notice(&p, &transcript(&[100_000, 349_999]), 350_000), None);
        for t in [&[100_000, 350_000][..], &[400_000, 410_000]] {
            let n = notice(&p, &transcript(t), 350_000).unwrap();
            assert!(n.starts_with("Context check:"), "{n}");
        }
        assert_eq!(notice(&p, "", 350_000), None);
    }

    #[test]
    fn a_tool_call_is_told_only_when_it_crossed_the_threshold() {
        let p = payload("PostToolUse");
        assert!(notice(&p, &transcript(&[300_000, 360_000]), 350_000).is_some());
        assert!(notice(&p, &transcript(&[360_000]), 350_000).is_some());
        assert_eq!(notice(&p, &transcript(&[360_000, 370_000]), 350_000), None);
        assert_eq!(notice(&p, &transcript(&[300_000, 340_000]), 350_000), None);
    }

    #[test]
    fn other_events_are_never_told() {
        for e in ["SessionStart", "Stop", "PreToolUse"] {
            assert_eq!(
                notice(&payload(e), &transcript(&[900_000]), 350_000),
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
        let hook = |b: &[u8]| hook_with(b, |_| None);
        let out: Value = serde_json::from_str(&hook(p.to_string().as_bytes()).unwrap()).unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["hookEventName"],
            "UserPromptSubmit"
        );
        assert_eq!(hook(&b"not json"[..]), None);
        // Messages show without a transcript, and beside the context check.
        let mail = |b: &[u8]| hook_with(b, |_| Some("reeve: a message for you".into()));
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
