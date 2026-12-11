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
            guarded: false,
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

    fn launch_extra(&self, dirs: &[&Path], model: Option<&str>) -> Option<String> {
        let mut exports = vec![];
        if !dirs.is_empty() {
            // OpenCode asks before it touches a file outside its folder, which would block
            // the report; `OPENCODE_PERMISSION` merges into its config and allows `dirs`.
            let allow: serde_json::Map<_, _> = dirs
                .iter()
                .map(|d| (format!("{}/*", d.display()), "allow".into()))
                .collect();
            let perm = serde_json::json!({ "external_directory": allow }).to_string();
            exports.push(format!(
                "export OPENCODE_PERMISSION='{}'",
                perm.replace('\'', r"'\''")
            ));
        }
        // Its title, summary and compaction helpers otherwise run on a paid small model:
        // turn the title off and pin the rest to the worker's model, in both spellings
        // (`agent` in 1.19, `agents` after) so either OpenCode reads them.
        let mut agent = serde_json::json!({ "title": { "disable": true } });
        let mut agents = serde_json::json!({ "title": { "disabled": true } });
        if let Some(m) = model {
            for a in [&mut agent, &mut agents] {
                a["summary"] = serde_json::json!({ "model": m });
                a["compaction"] = serde_json::json!({ "model": m });
            }
        }
        let mut config = serde_json::json!({ "agent": agent, "agents": agents });
        if let Some(m) = model {
            config["small_model"] = m.into();
        }
        let content = config.to_string();
        exports.push(format!(
            "export OPENCODE_CONFIG_CONTENT='{}'",
            content.replace('\'', r"'\''")
        ));
        Some(exports.join("; "))
    }
}

#[cfg(test)]
mod test {
    use super::OpenCode;
    use crate::agents::Agent;
    use std::path::Path;

    #[test]
    fn helpers_are_turned_off_or_pinned_to_the_workers_model() {
        let dirs = [Path::new("/st/reeve")];
        let extra = OpenCode
            .launch_extra(&dirs, Some("openrouter/a:free"))
            .unwrap();
        assert_eq!(
            extra,
            "export OPENCODE_PERMISSION='{\"external_directory\":{\"/st/reeve/*\":\"allow\"}}'; \
             export OPENCODE_CONFIG_CONTENT='{\"agent\":{\"title\":{\"disable\":true},\
             \"summary\":{\"model\":\"openrouter/a:free\"},\"compaction\":{\"model\":\"openrouter/a:free\"}},\
             \"agents\":{\"title\":{\"disabled\":true},\"summary\":{\"model\":\"openrouter/a:free\"},\
             \"compaction\":{\"model\":\"openrouter/a:free\"}},\"small_model\":\"openrouter/a:free\"}'"
        );
        // No model, no pins: the title is still off, and nothing points at a model.
        let unpinned = OpenCode.launch_extra(&[], None).unwrap();
        assert!(unpinned.contains(r#""disable":true"#), "{unpinned}");
        assert!(!unpinned.contains("\"model\":"), "{unpinned}");
        assert!(!unpinned.contains("small_model"), "{unpinned}");
        assert!(!unpinned.contains("OPENCODE_PERMISSION"), "{unpinned}");
        // A quote in the model cannot break out of the shell string.
        let quoted = OpenCode.launch_extra(&[], Some("a'b")).unwrap();
        assert!(quoted.contains(r"a'\''b"), "{quoted}");
    }
}
