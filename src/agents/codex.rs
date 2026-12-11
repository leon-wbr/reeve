//! Codex: hooks of its own, but an idle pane still needs a prompt typed in, and its
//! background form is a detached `codex exec`, not a session it lists itself.

use super::{Agent, Bg, Caps, LaunchSpec};

pub struct Codex;

pub static AGENT: Codex = Codex;

impl Agent for Codex {
    fn caps(&self) -> Caps {
        Caps {
            bin: "codex",
            herdr_kind: "codex",
            package: "@openai/codex",
            has_hooks: true,
            guarded: false,
            needs_wake_line: true,
            bg: Bg::Exec,
            default_model: None,
            doctor_required: false,
            key_probe: None,
            own_env: &["CODEX_THREAD_ID", "CODEX_SESSION_ID"],
            takes_own: &[],
            unchecked_flags: &["--dangerously-bypass-approvals-and-sandbox", "--yolo"],
            unchecked_flag_values: &[],
            unchecked_value: Some((&["-s", "--sandbox", "-c", "--config"], "danger-full-access")),
            native_local: None,
            native_share: None,
        }
    }

    fn launch_args(&self, spec: &LaunchSpec) -> Vec<String> {
        crate::workers::codex_args(spec.report, spec.inbox, spec.flags)
            .into_iter()
            .chain([spec.prompt.into()])
            .collect()
    }
}
