//! One [`Agent`] per CLI reeve can run: facts in [`Caps`], differing behaviour as trait methods.

pub mod claude;
pub mod codex;
pub mod opencode;
pub mod pi;

use serde_json::Value;
use std::path::Path;

/// `reeve run`'s own flags, refused after `--` unless the agent takes them itself.
pub const REEVE_ONLY_FLAGS: &[&str] = &[
    "--cwd",
    "--name",
    "--pane",
    "--keep-open",
    "--force",
    "--agent",
    "--bg",
];

/// How an agent can run in the background, outside a Herdr pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bg {
    Session,
    Exec,
    PaneOnly,
}

/// Facts about an agent CLI, as plain data; differing behaviour is trait methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// The CLI's executable; also its serialized `Kind` id.
    pub bin: &'static str,
    /// Herdr's name for the agent, for `herdr agent start --kind`.
    pub herdr_kind: &'static str,
    /// The npm package `reeve update` upgrades it from.
    pub package: &'static str,
    /// Whether `reeve setup` installs hooks in it (`claude` and `codex` only).
    pub has_hooks: bool,
    /// Whether reeve loads its own guard into it, the CLI having no permission prompts (Pi);
    /// reeve starts it only when the guard installs.
    pub guarded: bool,
    /// Whether an idle pane needs a line typed in (all but Claude's Monitor-woken pane).
    pub needs_wake_line: bool,
    pub bg: Bg,
    /// The model reeve passes unless its flags pick one; `None` keeps the CLI's own default.
    pub default_model: Option<&'static str>,
    /// Whether `reeve doctor` fails without it on PATH (Claude only).
    pub doctor_required: bool,
    /// The agent's own check that it holds an OpenRouter key, when it needs one.
    pub key_probe: Option<&'static [&'static str]>,
    /// Variables marking its own session in a shell it runs (`CLAUDECODE`, `CODEX_*`).
    pub own_env: &'static [&'static str],
    /// [`REEVE_ONLY_FLAGS`] it takes itself, so they may pass after `--`.
    pub takes_own: &'static [&'static str],
    /// Flags that skip its permission checks, refused on the host.
    pub unchecked_flags: &'static [&'static str],
    /// `(flag, value)` pairs that skip them, as `--permission-mode bypassPermissions`.
    pub unchecked_flag_values: &'static [(&'static str, &'static str)],
    /// `(flags, substring)`: a flag whose value holds the substring drops its sandbox.
    pub unchecked_value: Option<(&'static [&'static str], &'static str)>,
    /// A path marker of its own native install under npm's layout, if it has one.
    pub native_local: Option<&'static str>,
    /// A path marker of its own installer's installs, if it has one.
    pub native_share: Option<&'static str>,
}

impl Caps {
    /// Whether its default model is an OpenRouter one, so a worker needs a key for it.
    pub fn needs_openrouter_key(&self) -> bool {
        self.default_model
            .is_some_and(|d| d.starts_with("openrouter/"))
    }

    /// Whether `flag` is reeve's own flag this agent doesn't take itself.
    pub fn refuses_own_flag(&self, flag: &str) -> bool {
        REEVE_ONLY_FLAGS.contains(&flag) && !self.takes_own.contains(&flag)
    }
}

/// What a worker launch needs from its agent: name and flags, report and inbox, prompt last.
pub struct LaunchSpec<'a> {
    pub name: &'a str,
    pub report: &'a Path,
    pub inbox: Option<&'a Path>,
    pub flags: &'a [String],
    pub prompt: &'a str,
}

/// The model `flags` pick (`-m`/`--model` in either form), if any.
fn given_model(flags: &[String]) -> Option<&str> {
    flags
        .iter()
        .enumerate()
        .find_map(|(i, a)| match a.as_str() {
            "-m" | "--model" => flags.get(i + 1).map(String::as_str),
            a => a.strip_prefix("--model=").or(a.strip_prefix("-m=")),
        })
}

/// One agent CLI, as a unit struct in its own module (`claude`, `codex`, ...).
pub trait Agent {
    fn caps(&self) -> Caps;

    /// The agent's arguments for a worker, prompt last (OpenCode: after `--prompt`).
    fn launch_args(&self, spec: &LaunchSpec) -> Vec<String>;

    /// What a wake types into an idle pane for `msgs`: none for Claude (its Monitor wakes
    /// it); [`crate::workers::WAKE_PROMPT`] for a hooked agent, whose prompt hook answers
    /// it (Codex); the messages typed in, one line, for a hookless one (OpenCode, Pi).
    fn wake_text(&self, msgs: &[Value]) -> Option<String> {
        let caps = self.caps();
        if !caps.needs_wake_line {
            return None;
        }
        if caps.has_hooks {
            return Some(crate::workers::WAKE_PROMPT.into());
        }
        (!msgs.is_empty()).then(|| {
            msgs.iter()
                .map(crate::inbox::line)
                .collect::<Vec<_>>()
                .join("  ")
        })
    }

    /// Its own OpenRouter key check, when the model picked is on OpenRouter.
    fn key_probe(&self, flags: &[String]) -> Option<&'static [&'static str]> {
        let caps = self.caps();
        let openrouter = match given_model(flags) {
            Some(m) => m.starts_with("openrouter/"),
            None => caps.needs_openrouter_key(),
        };
        caps.key_probe.filter(|_| openrouter)
    }

    /// Whether `flag` in `args` would act without asking: an unchecked flag, a forbidden
    /// `(flag, value)` pair, or a sandbox-dropping value (`prev` is the prior argument).
    fn refuses_flag(&self, flag: &str, value: Option<&str>, prev: &str, arg: &str) -> bool {
        let caps = self.caps();
        caps.unchecked_flags.contains(&flag)
            || caps
                .unchecked_flag_values
                .iter()
                .any(|(f, v)| (*f == flag && value == Some(*v)) || (*f == prev && arg == *v))
            || caps.unchecked_value.is_some_and(|(flags, sub)| {
                (flags.contains(&flag) && value.is_some_and(|v| v.contains(sub)))
                    || (flags.contains(&prev) && arg.contains(sub))
            })
    }

    /// Extra shell line before the agent, beyond the key line; OpenCode's permission export
    /// and its helper-model settings, pinned to `model` when one is given.
    fn launch_extra(&self, _dirs: &[&Path], _model: Option<&str>) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod test {
    use super::{Bg, LaunchSpec, REEVE_ONLY_FLAGS};
    use crate::doctor::Status;
    use crate::workers::Kind;
    use std::path::Path;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// The same contract for every agent, whatever CLI it wraps.
    #[test]
    fn every_agent_meets_the_same_contract() {
        let mut bins = vec![];
        for kind in Kind::ALL {
            let agent = kind.agent();
            let caps = agent.caps();
            bins.push(caps.bin);
            assert!(
                !caps.bin.is_empty() && !caps.herdr_kind.is_empty(),
                "{kind}"
            );
            assert!(
                !caps.package.is_empty() && !caps.package.contains(char::is_whitespace),
                "{kind} one npm package: {:?}",
                caps.package
            );
            // `Kind` stays the serialized id, and the id is the binary's name.
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", caps.bin),
                "{kind}"
            );
            let report = Path::new("/st/reports/x.md");
            let inbox = Path::new("/st/inbox");
            let spec = LaunchSpec {
                name: "x",
                report,
                inbox: Some(inbox),
                flags: &[],
                prompt: "go",
            };
            let args = agent.launch_args(&spec);
            assert_eq!(
                args.last().map(String::as_str),
                Some("go"),
                "{kind}: {args:?}"
            );
            for f in caps.unchecked_flags {
                assert!(
                    crate::run::unchecked_flag(kind, &s(&[f, "go"])).is_some(),
                    "{kind} {f}"
                );
            }
            for (f, v) in caps.unchecked_flag_values {
                for form in [s(&[f, v, "go"]), s(&[&format!("{f}={v}"), "go"])] {
                    assert!(
                        crate::run::unchecked_flag(kind, &form).is_some(),
                        "{kind} {form:?}"
                    );
                }
            }
            if let Some((flags, sub)) = caps.unchecked_value {
                for f in flags {
                    assert!(
                        crate::run::unchecked_flag(kind, &s(&[f, sub, "go"])).is_some(),
                        "{kind} {f} {sub}"
                    );
                }
            }
            // Pinned to main: the reeve flags each CLI takes itself, and its foreign markers.
            let (takes_own, foreign): (&[&str], &[&str]) = match kind {
                Kind::Claude => (
                    &["--agent", "--bg"],
                    &["CODEX_THREAD_ID", "CODEX_SESSION_ID"],
                ),
                Kind::Codex => (&[], &["CLAUDECODE"]),
                Kind::OpenCode => (
                    &["--agent"],
                    &["CLAUDECODE", "CODEX_THREAD_ID", "CODEX_SESSION_ID"],
                ),
                Kind::Pi => (
                    &["--name"],
                    &["CLAUDECODE", "CODEX_THREAD_ID", "CODEX_SESSION_ID"],
                ),
            };
            assert_eq!(caps.takes_own, takes_own, "{kind} takes_own");
            assert_eq!(kind.foreign_env(), foreign, "{kind} foreign_env");
            for f in REEVE_ONLY_FLAGS {
                assert_eq!(
                    crate::run::own_flag(kind, &s(&[f])).is_some(),
                    !caps.takes_own.contains(f),
                    "{kind} {f}"
                );
            }
            let m = |id: &str, body: &str| serde_json::json!({ "id": id, "from": "boss", "to": "x", "body": body });
            let ms = [m("m1", "rebase\nthen push"), m("m2", "and stop")];
            let wake = agent.wake_text(&ms);
            if !caps.needs_wake_line {
                assert_eq!(wake, None, "{kind} needs no typed wake line");
                assert!(caps.has_hooks, "{kind} is woken by its hooks");
            } else if caps.has_hooks {
                assert_eq!(
                    wake.as_deref(),
                    Some(crate::workers::WAKE_PROMPT),
                    "{kind}: {wake:?}"
                );
            } else {
                let t = wake.expect("a wake line");
                assert!(
                    t.contains("message m1 from boss: rebase ⏎ then push"),
                    "{kind}: {t}"
                );
                assert!(t.contains("message m2 from boss: and stop"), "{kind}: {t}");
                assert!(
                    !t.contains('\n') && !t.contains("reeve inbox"),
                    "{kind}: {t}"
                );
                assert_eq!(agent.wake_text(&[]), None, "{kind}: nothing for no message");
            }
            assert!(caps.bg != Bg::PaneOnly || caps.needs_wake_line, "{kind}");
            let npm = format!("/usr/local/lib/node_modules/{}/bin/agent", caps.package);
            assert_eq!(
                crate::update::detect(kind, Path::new(&npm)),
                Some(crate::update::Install::Npm(caps.package)),
                "{kind}"
            );
            assert!(
                crate::doctor::agent_check(caps.bin, Some("agent 1.0"), caps.doctor_required)
                    .is_some(),
                "{kind} doctor"
            );
            assert_eq!(
                crate::doctor::agent_check(caps.bin, None, caps.doctor_required).map(|c| c.status),
                if caps.doctor_required {
                    Some(Status::Fail)
                } else {
                    None
                },
                "{kind} doctor required-ness"
            );
            assert_eq!(
                agent.key_probe(&[]).is_some(),
                caps.needs_openrouter_key(),
                "{kind} key"
            );
            assert_eq!(
                crate::workers::model(kind, &[]),
                caps.default_model,
                "{kind} model"
            );
            // Only OpenCode exports extra config, and only with a model does it pin helpers.
            let extra =
                agent.launch_extra(&[Path::new("/st/reeve")], crate::workers::model(kind, &[]));
            let unpinned = agent.launch_extra(&[], None);
            if kind == Kind::OpenCode {
                let m = crate::workers::model(kind, &[]).unwrap();
                let extra = extra.unwrap();
                assert!(extra.contains("OPENCODE_PERMISSION"), "{kind}: {extra}");
                assert!(extra.contains("OPENCODE_CONFIG_CONTENT"), "{kind}: {extra}");
                assert!(
                    extra.contains(r#""title":{"disable":true}"#),
                    "{kind}: {extra}"
                );
                assert!(
                    extra.contains(r#""title":{"disabled":true}"#),
                    "{kind}: {extra}"
                );
                assert!(
                    extra.contains(&format!(r#""summary":{{"model":"{m}"}}"#)),
                    "{kind}: {extra}"
                );
                assert!(
                    extra.contains(&format!(r#""compaction":{{"model":"{m}"}}"#)),
                    "{kind}: {extra}"
                );
                assert!(
                    extra.contains(&format!(r#""small_model":"{m}""#)),
                    "{kind}: {extra}"
                );
                let unpinned = unpinned.unwrap();
                assert!(unpinned.contains(r#""disable":true"#), "{kind}: {unpinned}");
                assert!(!unpinned.contains("\"model\":"), "{kind}: {unpinned}");
                assert!(!unpinned.contains("small_model"), "{kind}: {unpinned}");
            } else {
                assert_eq!(extra, None, "{kind}");
                assert_eq!(unpinned, None, "{kind}");
            }
        }
        let mut sorted = bins.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), bins.len(), "no shared binary: {bins:?}");
    }
}
