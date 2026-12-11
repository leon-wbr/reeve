//! Pi: Herdr panes only, no hooks reeve installs and no permission prompts of its own, on
//! an OpenRouter model unless its flags pick one. It takes its prompt positionally and
//! `--name` for its session list.

use super::{Agent, Bg, Caps, LaunchSpec};

pub struct Pi;

pub static AGENT: Pi = Pi;

impl Agent for Pi {
    fn caps(&self) -> Caps {
        Caps {
            bin: "pi",
            herdr_kind: "pi",
            package: "@earendil-works/pi-coding-agent",
            has_hooks: false,
            needs_wake_line: true,
            bg: Bg::PaneOnly,
            default_model: Some(crate::workers::FREE_MODEL),
            doctor_required: false,
            key_probe: Some(&["pi", "auth", "check", "--provider", "openrouter"]),
            own_env: &[],
            takes_own: &["--name"],
            unchecked_flags: &[],
            unchecked_flag_values: &[],
            unchecked_value: None,
            native_local: None,
            native_share: None,
        }
    }

    fn launch_args(&self, spec: &LaunchSpec) -> Vec<String> {
        crate::workers::with_model(crate::workers::Kind::Pi, spec.flags)
            .into_iter()
            .chain(["--name".into(), spec.name.into(), spec.prompt.into()])
            .collect()
    }
}
