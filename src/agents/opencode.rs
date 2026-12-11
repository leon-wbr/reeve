//! OpenCode: Herdr panes only, no hooks reeve installs, on an OpenRouter model unless its
//! flags pick one. Its TUI takes its first message as `--prompt`; a positional is a
//! project directory.

use super::{Agent, Bg, Caps, LaunchSpec};
use std::path::Path;

pub struct OpenCode;

pub static AGENT: OpenCode = OpenCode;

impl Agent for OpenCode {
    fn caps(&self) -> Caps {
        Caps {
            bin: "opencode",
            herdr_kind: "opencode",
            package: "opencode-ai",
            has_hooks: false,
            needs_wake_line: true,
            bg: Bg::PaneOnly,
            default_model: Some(crate::workers::FREE_MODEL),
            doctor_required: false,
            key_probe: Some(&["opencode", "models", "openrouter"]),
            own_env: &[],
            takes_own: &["--agent"],
            unchecked_flags: &["--auto"],
            unchecked_flag_values: &[],
            unchecked_value: None,
            native_local: None,
            native_share: None,
        }
    }

    fn launch_args(&self, spec: &LaunchSpec) -> Vec<String> {
        crate::workers::with_model(crate::workers::Kind::OpenCode, spec.flags)
            .into_iter()
            .chain(["--prompt".into(), spec.prompt.into()])
            .collect()
    }

    fn launch_extra(&self, dirs: &[&Path]) -> Option<String> {
        if dirs.is_empty() {
            return None;
        }
        // OpenCode asks before it touches a file outside its folder, which would block
        // the report; `OPENCODE_PERMISSION` merges into its config and allows `dirs`.
        let allow: serde_json::Map<_, _> = dirs
            .iter()
            .map(|d| (format!("{}/*", d.display()), "allow".into()))
            .collect();
        let perm = serde_json::json!({ "external_directory": allow }).to_string();
        Some(format!(
            "export OPENCODE_PERMISSION='{}'",
            perm.replace('\'', r"'\''")
        ))
    }
}
