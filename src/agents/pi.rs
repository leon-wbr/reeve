//! Pi: Herdr panes only, no hooks reeve installs and no permission prompts of its own, on
//! an OpenRouter model unless its flags pick one. It takes its prompt positionally and
//! `--name` for its session list. reeve loads its guard extension ([`GUARD`]) into every Pi it
//! starts, so its calls run unasked unless a rule blocks them.

use super::{Agent, Bg, Caps, LaunchSpec};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub struct Pi;

pub static AGENT: Pi = Pi;

/// reeve's guard extension for Pi: the rule table and the `tool_call` handler that applies it.
pub const GUARD: &str = include_str!("pi-guard.ts");

/// Where the guard goes: reeve's state dir, above the reports dir the worker may write.
pub fn guard_path(report: &Path) -> PathBuf {
    let state = report
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new("."));
    state.join("pi-guard.ts")
}

/// The worker's blocked calls, one JSON line each, next to its report.
pub fn guard_log(report: &Path) -> PathBuf {
    report.with_extension("guard.log")
}

/// Pi's arguments that load the guard: the dirs it may write besides its own folder (its
/// reports dir and reeve's inbox) and the log it writes blocks to.
pub fn guard_args(report: &Path, inbox: Option<&Path>) -> Vec<String> {
    let dirs: Vec<String> = report
        .parent()
        .into_iter()
        .chain(inbox)
        .map(|d| d.display().to_string())
        .collect();
    [
        "-e".into(),
        guard_path(report).display().to_string(),
        "--reeve-guard-dirs".into(),
        dirs.join(":"),
        "--reeve-guard-log".into(),
        guard_log(report).display().to_string(),
    ]
    .into()
}

/// Writes the guard where [`guard_args`] loads it, replacing it whole, and clears the last
/// run's log. A Pi that can't get it isn't started.
pub fn install_guard(report: &Path) -> io::Result<()> {
    let path = guard_path(report);
    fs::create_dir_all(report.parent().unwrap_or(Path::new(".")))?;
    if fs::read_to_string(&path).ok().as_deref() != Some(GUARD) {
        let tmp = path.with_extension(format!("ts.{}", std::process::id()));
        fs::write(&tmp, GUARD)?;
        fs::rename(&tmp, &path)?;
    }
    match fs::remove_file(guard_log(report)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// A line for the report: how many calls the guard blocked, by rule; none when it blocked none.
pub fn guard_note(report: &Path) -> Option<String> {
    let log = guard_log(report);
    let text = fs::read_to_string(&log).ok()?;
    let mut by_rule = BTreeMap::<String, usize>::new();
    for line in text.lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
        let rule = v["rule"].as_str().unwrap_or("unknown");
        *by_rule.entry(rule.into()).or_default() += 1;
    }
    let n: usize = by_rule.values().sum();
    (n > 0).then(|| {
        let rules: Vec<String> = by_rule.iter().map(|(r, c)| format!("{r} {c}")).collect();
        format!(
            "reeve's guard blocked {n} call{}: {} ({})",
            if n == 1 { "" } else { "s" },
            rules.join(", "),
            log.display()
        )
    })
}

/// `report` with the guard's note, if it blocked anything, at its end.
pub fn with_guard_note(report: String, path: &Path) -> String {
    match guard_note(path) {
        Some(note) => format!("{}\n\n{note}\n", report.trim_end()),
        None => report,
    }
}

impl Agent for Pi {
    fn caps(&self) -> Caps {
        Caps {
            bin: "pi",
            herdr_kind: "pi",
            package: "@earendil-works/pi-coding-agent",
            has_hooks: false,
            guarded: true,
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
            .chain(guard_args(spec.report, spec.inbox))
            .chain(["--name".into(), spec.name.into(), spec.prompt.into()])
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pi_worker_loads_reeves_guard_with_its_dirs_and_log() {
        let report = Path::new("/st/reports/w.md");
        let spec = LaunchSpec {
            name: "w",
            report,
            inbox: Some(Path::new("/st/inbox")),
            flags: &[],
            prompt: "go",
        };
        let args = AGENT.launch_args(&spec);
        let at = args.iter().position(|a| a == "-e").expect("-e");
        assert_eq!(args[at + 1], "/st/pi-guard.ts");
        let flag = |f: &str| {
            args.iter()
                .position(|a| a == f)
                .map(|i| args[i + 1].as_str())
        };
        assert_eq!(flag("--reeve-guard-dirs"), Some("/st/reports:/st/inbox"));
        assert_eq!(flag("--reeve-guard-log"), Some("/st/reports/w.guard.log"));
        assert_eq!(args.last().map(String::as_str), Some("go"));
        let worker = crate::workers::agent_args(crate::workers::Kind::Pi, "w", report, None, &[]);
        assert!(
            worker.windows(2).any(|p| p == ["-e", "/st/pi-guard.ts"]),
            "{worker:?}"
        );
        assert!(AGENT.caps().guarded);
        assert!(GUARD.contains("pi.on(\"tool_call\""));
    }

    #[test]
    fn the_guard_is_installed_and_its_blocks_reach_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("reports/w.md");
        fs::create_dir_all(report.parent().unwrap()).unwrap();
        fs::write(guard_log(&report), "old\n").unwrap();
        install_guard(&report).unwrap();
        assert_eq!(fs::read_to_string(guard_path(&report)).unwrap(), GUARD);
        assert!(
            !guard_log(&report).exists(),
            "a rerun starts with no blocks"
        );
        assert_eq!(with_guard_note("done\n".into(), &report), "done\n");
        let line = |r: &str| format!("{{\"tool\":\"bash\",\"rule\":\"{r}\"}}\n");
        fs::write(
            guard_log(&report),
            line("keychain") + &line("force-push") + &line("keychain"),
        )
        .unwrap();
        let out = with_guard_note("done\nall green\n".into(), &report);
        assert!(
            out.starts_with(
                "done\nall green\n\nreeve's guard blocked 3 calls: force-push 1, keychain 2 ("
            ),
            "{out}"
        );
        let blocked = Path::new("/nonexistent/reports/w.md");
        assert!(install_guard(blocked).is_err());
    }
}
