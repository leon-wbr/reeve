//! Claude Code: background sessions of its own, hooks, and a Monitor that wakes it.

use super::{Agent, Bg, Caps, LaunchSpec};

pub struct Claude;

pub static AGENT: Claude = Claude;

impl Agent for Claude {
    fn caps(&self) -> Caps {
        Caps {
            bin: "claude",
            herdr_kind: "claude",
            package: "@anthropic-ai/claude-code",
            has_hooks: true,
            guarded: false,
            needs_wake_line: false,
            bg: Bg::Session,
            default_model: None,
            doctor_required: true,
            key_probe: None,
            own_env: &["CLAUDECODE"],
            takes_own: &["--agent", "--bg"],
            unchecked_flags: &[
                "--dangerously-skip-permissions",
                "--allow-dangerously-skip-permissions",
                "--allowedTools",
                "--allowed-tools",
                "--settings",
            ],
            unchecked_flag_values: &[("--permission-mode", "bypassPermissions")],
            unchecked_value: None,
            native_local: Some("/.claude/local/"),
            native_share: Some("/share/claude/versions/"),
        }
    }

    fn launch_args(&self, spec: &LaunchSpec) -> Vec<String> {
        crate::workers::claude_args(spec.name, spec.report, spec.flags)
            .into_iter()
            .chain([spec.prompt.into()])
            .collect()
    }
}
