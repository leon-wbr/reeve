//! Where reeve gets its OpenRouter key, shared by `reeve usage`, which reads the key itself,
//! and the OpenCode/Pi launch line, whose shell reads the key from the same sources (see
//! [`shell_line`]). Resolution order:
//!
//! 1. `OPENROUTER_API_KEY`, if set and non-empty;
//! 2. a literal `key` in `~/.config/reeve/config.json` under `openrouter`;
//! 3. a `key_command` there, run with `sh -c` — its trimmed stdout is the key, which covers
//!    1Password (`op read …`), `pass`, `secret-tool` and the macOS Keychain alike;
//! 4. only on macOS, when nothing above is configured: the Keychain item `openrouter-api-key`.
//!
//! The key is held in memory only. It, and anything a key command prints, is never printed or
//! logged.

use serde_json::Value;
use std::fmt;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Once;

/// The Keychain item OpenCode and Pi workers read their OpenRouter key from; the same service
/// name their shells use (see `docs/opencode-pi.md`).
pub const KEYCHAIN_SERVICE: &str = "openrouter-api-key";

/// Where a resolved key came from: the name the `openrouter` usage row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Env,
    Config,
    Command,
    Keychain,
}

impl Source {
    /// `env`, `config`, `command` or `keychain`.
    pub fn name(self) -> &'static str {
        match self {
            Source::Env => "env",
            Source::Config => "config",
            Source::Command => "command",
            Source::Keychain => "keychain",
        }
    }
}

/// A resolved key and its source. The `Debug` impl deliberately leaves the key out.
#[derive(PartialEq)]
pub struct Resolved {
    pub key: String,
    pub source: Source,
}

impl fmt::Debug for Resolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resolved")
            .field("key", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

/// Why a configured source failed to yield a key: today only a key command can, and its `why`
/// names only the exit status, never the command's output.
#[derive(Debug, PartialEq)]
pub struct Failure {
    pub source: Source,
    pub why: String,
}

/// `~/.config/reeve/config.json`'s `openrouter` section: a literal key and/or a command that
/// prints one. Either may be absent, empty or not a string, and then counts as unconfigured.
#[derive(Debug, Default, PartialEq)]
struct Config {
    key: Option<String>,
    key_command: Option<String>,
}

impl Config {
    fn from_value(v: &Value) -> Config {
        Config {
            key: v["openrouter"]["key"].as_str().map(String::from),
            key_command: v["openrouter"]["key_command"].as_str().map(String::from),
        }
    }

    fn from_text(text: &str) -> Config {
        serde_json::from_str(text)
            .map(|v| Config::from_value(&v))
            .unwrap_or_default()
    }
}

fn trimmed(v: &str) -> Option<String> {
    let t = v.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn trimmed_owned(v: Option<String>) -> Option<String> {
    v.and_then(|s| trimmed(&s))
}

/// The resolution order above, with the Keychain lookup, the key command and the platform
/// passed in so tests need no real secrets, commands or Keychain. A configured key command is
/// authoritative: its trimmed output is the key (empty output means no key), and a failure is
/// an error — neither falls through to the Keychain, which would silently switch keys.
fn resolve_from(
    env: Option<String>,
    config: &Config,
    on_macos: bool,
    keychain: impl FnOnce() -> Option<String>,
    command: impl FnOnce(&str) -> Result<Option<String>, String>,
) -> Result<Option<Resolved>, Failure> {
    let resolved = |key: String, source: Source| Ok(Some(Resolved { key, source }));
    if let Some(key) = trimmed_owned(env) {
        return resolved(key, Source::Env);
    }
    if let Some(key) = trimmed_owned(config.key.clone()) {
        return resolved(key, Source::Config);
    }
    if let Some(cmd) = trimmed_owned(config.key_command.clone()) {
        return command(&cmd)
            .map(trimmed_owned)
            .map_err(|why| Failure {
                source: Source::Command,
                why,
            })
            .map(|k| {
                k.map(|key| Resolved {
                    key,
                    source: Source::Command,
                })
            });
    }
    if on_macos {
        return Ok(trimmed_owned(keychain()).map(|key| Resolved {
            key,
            source: Source::Keychain,
        }));
    }
    Ok(None)
}

/// The warning for a config file holding a literal key while group- or world-readable, or
/// `None` when its mode keeps the key to its owner. The key itself is never in it.
#[cfg(unix)]
fn loose_key_warning(path: &Path, mode: u32) -> Option<String> {
    (mode & 0o077 != 0).then(|| {
        format!(
            "{} holds a literal OpenRouter key and is readable by group/other; \
             run chmod 600 {} to keep it private",
            path.display(),
            path.display()
        )
    })
}

#[cfg(unix)]
fn warn_if_loose(path: &Path, config: &Config) {
    if trimmed_owned(config.key.clone()).is_none() {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    use std::os::unix::fs::PermissionsExt;
    if let Some(warning) = loose_key_warning(path, meta.permissions().mode()) {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| eprintln!("reeve: {warning}"));
    }
}

#[cfg(not(unix))]
fn warn_if_loose(_path: &Path, _config: &Config) {}

fn load_config() -> Config {
    let Some(path) = crate::context::config_path() else {
        return Config::default();
    };
    let config = fs::read_to_string(&path)
        .map(|text| Config::from_text(&text))
        .unwrap_or_default();
    warn_if_loose(&path, &config);
    config
}

fn keychain_key() -> Option<String> {
    let out = Command::new("security")
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether the Keychain item exists, checked without reading it (no `-w`).
fn keychain_item() -> bool {
    Command::new("security")
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn configured_from(env: Option<String>, config: &Config, keychain: bool) -> bool {
    trimmed_owned(env).is_some()
        || trimmed_owned(config.key.clone()).is_some()
        || trimmed_owned(config.key_command.clone()).is_some()
        || keychain
}

/// Whether any source above is configured — the environment names a key, the config file has a
/// literal key or a key command, or (on macOS) the Keychain item exists. Reads no key and runs
/// no command, so `reeve run` can tell a configured key from none before a worker's first turn.
pub fn configured() -> bool {
    configured_from(
        std::env::var("OPENROUTER_API_KEY").ok(),
        &load_config(),
        cfg!(target_os = "macos") && keychain_item(),
    )
}

/// The shell guards that put the key in `OPENROUTER_API_KEY` for a worker, in resolution order,
/// for `config` at `path`: an already-set variable wins, then the config file's literal key
/// (re-read by the shell from the file, so the literal never enters the line), then its key
/// command, then the Keychain item. Each guard only exports while the variable is still empty.
fn shell_line_from(config: &Config, path: Option<&Path>) -> String {
    let guard = |value: String| {
        format!(r#"[ -n "$OPENROUTER_API_KEY" ] || export OPENROUTER_API_KEY="{value}""#)
    };
    let mut lines = vec![];
    if trimmed_owned(config.key.clone()).is_some()
        && let Some(path) = path
    {
        let path = path.display().to_string().replace('\'', r"'\''");
        lines.push(guard(format!(
            r##"$(sed -n 's/.*"key"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' '{path}' 2>/dev/null | head -n 1)"##
        )));
    }
    if let Some(cmd) = trimmed_owned(config.key_command.clone()) {
        lines.push(guard(format!("$({cmd} 2>/dev/null)")));
    }
    lines.push(guard(format!(
        "$(security find-generic-password -s {KEYCHAIN_SERVICE} -w 2>/dev/null)"
    )));
    lines.join("; ")
}

/// [`shell_line_from`] for reeve's real config file.
pub fn shell_line() -> String {
    shell_line_from(&load_config(), crate::context::config_path().as_deref())
}

/// Runs a configured key command with `sh -c`. Its stdout (trimmed) is the key; its stderr is
/// captured and thrown away, never shown. A failure names only the exit status.
fn run_key_command(cmd: &str) -> Result<Option<String>, String> {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .output()
        .map_err(|e| format!("key command failed: {e}"))?;
    if !out.status.success() {
        return Err(match out.status.code() {
            Some(n) => format!("key command failed: exit {n}"),
            None => format!("key command failed: {}", out.status),
        });
    }
    Ok(trimmed(&String::from_utf8_lossy(&out.stdout)))
}

/// The OpenRouter key, resolved as the module doc describes: `Ok(Some(_))` to read with,
/// `Ok(None)` when no key is configured anywhere (and so there is nothing to read), or
/// `Err(_)` when a configured key command failed.
pub fn resolve() -> Result<Option<Resolved>, Failure> {
    let config = load_config();
    resolve_from(
        std::env::var("OPENROUTER_API_KEY").ok(),
        &config,
        cfg!(target_os = "macos"),
        keychain_key,
        run_key_command,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn config(key: Option<&str>, key_command: Option<&str>) -> Config {
        Config {
            key: key.map(String::from),
            key_command: key_command.map(String::from),
        }
    }

    fn key(r: Result<Option<Resolved>, Failure>) -> Result<Option<String>, String> {
        r.map(|o| o.map(|x| x.key)).map_err(|f| f.why)
    }

    #[test]
    fn the_env_wins_over_the_config_and_the_keychain() {
        let consulted = Cell::new(false);
        let r = resolve_from(
            Some(" env-key \n".into()),
            &config(Some("config-key"), Some("get the key")),
            true,
            || {
                consulted.set(true);
                Some("keychain-key".into())
            },
            |_| panic!("key command ran despite the env key"),
        );
        assert_eq!(key(r), Ok(Some("env-key".into())));
        assert!(!consulted.get(), "keychain consulted despite the env key");
    }

    #[test]
    fn a_config_literal_key_wins_over_the_command_and_the_keychain() {
        for env in [None, Some("   ".into())] {
            let r = resolve_from(
                env,
                &config(Some(" config-key "), Some("get the key")),
                true,
                || panic!("keychain consulted despite the config key"),
                |_| panic!("key command ran despite the config key"),
            );
            assert_eq!(key(r), Ok(Some("config-key".into())));
        }
    }

    #[test]
    fn a_config_command_wins_over_the_keychain_and_its_output_is_trimmed() {
        let r = resolve_from(
            None,
            &config(None, Some("op read op://Private/OpenRouter/credential")),
            true,
            || panic!("keychain consulted despite the key command"),
            |cmd| {
                assert_eq!(cmd, "op read op://Private/OpenRouter/credential");
                Ok(Some(" cmd-key \n".into()))
            },
        );
        assert_eq!(key(r), Ok(Some("cmd-key".into())));
    }

    #[test]
    fn a_failing_config_command_is_an_error_not_a_keychain_fallback() {
        let r = resolve_from(
            None,
            &config(None, Some("exit 3")),
            true,
            || panic!("keychain consulted after the key command failed"),
            |_| Err("key command failed: exit 3".into()),
        );
        assert_eq!(key(r), Err("key command failed: exit 3".into()));
    }

    #[test]
    fn an_empty_command_output_means_no_key_and_no_keychain_fallback() {
        let r = resolve_from(
            None,
            &config(None, Some("true")),
            true,
            || panic!("keychain consulted despite the configured command"),
            |_| Ok(Some("  \n".into())),
        );
        assert_eq!(key(r), Ok(None));
    }

    #[test]
    fn the_keychain_is_the_default_only_on_macos_with_nothing_configured() {
        let r = resolve_from(
            None,
            &config(None, None),
            true,
            || Some(" keychain-key\n".into()),
            |_| panic!("no key command is configured"),
        );
        assert_eq!(key(r), Ok(Some("keychain-key".into())));

        let r = resolve_from(
            None,
            &config(None, None),
            false,
            || panic!("keychain consulted off macOS"),
            |_| panic!("no key command is configured"),
        );
        assert_eq!(key(r), Ok(None));
    }

    #[test]
    fn nothing_anywhere_means_no_key() {
        for env in [None, Some(String::new())] {
            let r = resolve_from(
                env,
                &config(None, None),
                true,
                || None,
                |_| panic!("no key command is configured"),
            );
            assert_eq!(key(r), Ok(None));
        }
        // An empty literal key and an empty command count as unconfigured, so the
        // Keychain default still applies.
        let r = resolve_from(
            None,
            &config(Some("  "), Some("")),
            true,
            || Some("keychain-key".into()),
            |_| panic!("empty key command ran"),
        );
        assert_eq!(key(r), Ok(Some("keychain-key".into())));
    }

    #[test]
    fn the_config_parses_its_key_and_command_and_ignores_the_rest() {
        let c = Config::from_text(
            r#"{"openrouter": {"key": "literal", "key_command": "op read x", "other": 1}, "handoff": false}"#,
        );
        assert_eq!(c, config(Some("literal"), Some("op read x")));
        assert_eq!(Config::from_text("not json"), Config::default());
        assert_eq!(
            Config::from_text(r#"{"openrouter": {"key": 42, "key_command": true}}"#),
            Config::default()
        );
        assert_eq!(
            Config::from_text(r#"{"openrouter": null}"#),
            Config::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_loose_literal_key_file_warns_and_a_private_one_does_not() {
        let path = Path::new("config.json");
        for mode in [0o644, 0o640, 0o604, 0o777, 0o100644] {
            let w = loose_key_warning(path, mode).unwrap_or_else(|| panic!("{mode:o} must warn"));
            assert!(w.contains("chmod 600"), "{w}");
            assert!(w.contains("config.json"), "{w}");
        }
        for mode in [0o600, 0o400, 0o100600] {
            assert_eq!(loose_key_warning(path, mode), None, "{mode:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_key_command_runs_under_sh_and_its_output_is_never_in_an_error() {
        assert_eq!(
            run_key_command("printf ' fake-key\\n'"),
            Ok(Some("fake-key".into()))
        );
        assert_eq!(run_key_command("printf ''"), Ok(None));
        let err = run_key_command("printf 'sentinel-out\\n'; printf 'sentinel-err\\n' >&2; exit 3")
            .unwrap_err();
        assert_eq!(err, "key command failed: exit 3");
        assert!(!err.contains("sentinel"), "{err}");
    }

    #[test]
    fn each_source_is_named_and_a_failing_command_names_its_source() {
        let source = |r: Result<Option<Resolved>, Failure>| match r {
            Ok(Some(x)) => x.source.name(),
            Ok(None) => "none",
            Err(f) => f.source.name(),
        };
        assert_eq!(
            source(resolve_from(
                Some("env-key".into()),
                &config(None, None),
                true,
                || None,
                |_| panic!("no command"),
            )),
            "env"
        );
        assert_eq!(
            source(resolve_from(
                None,
                &config(Some("config-key"), None),
                true,
                || None,
                |_| panic!("no command"),
            )),
            "config"
        );
        assert_eq!(
            source(resolve_from(
                None,
                &config(None, Some("get the key")),
                true,
                || panic!("no keychain"),
                |_| Ok(Some("cmd-key".into())),
            )),
            "command"
        );
        assert_eq!(
            source(resolve_from(
                None,
                &config(None, Some("exit 3")),
                true,
                || panic!("no keychain"),
                |_| Err("key command failed: exit 3".into()),
            )),
            "command"
        );
        assert_eq!(
            source(resolve_from(
                None,
                &config(None, None),
                true,
                || Some("keychain-key".into()),
                |_| panic!("no command"),
            )),
            "keychain"
        );
    }

    #[test]
    fn a_configured_source_counts_without_reading_a_key() {
        assert!(configured_from(
            Some(" env-key ".into()),
            &config(None, None),
            false
        ));
        assert!(configured_from(
            None,
            &config(Some("config-key"), None),
            false
        ));
        assert!(configured_from(
            None,
            &config(None, Some("get the key")),
            false
        ));
        assert!(configured_from(None, &config(None, None), true));
        assert!(!configured_from(None, &config(None, None), false));
        assert!(!configured_from(
            Some("   ".into()),
            &config(Some(" "), Some("")),
            false
        ));
    }

    #[test]
    fn the_launch_line_guards_each_source_and_never_holds_the_literal_key() {
        let path = Path::new("/home/x/.config/reeve/config.json");
        let line = shell_line_from(
            &config(
                Some("literal-secret"),
                Some("op read op://Private/OpenRouter/credential"),
            ),
            Some(path),
        );
        assert!(line.contains(r#"[ -n "$OPENROUTER_API_KEY" ]"#), "{line}");
        assert!(line.contains("sed -n"), "{line}");
        assert!(line.contains("/home/x/.config/reeve/config.json"), "{line}");
        assert!(
            line.contains("$(op read op://Private/OpenRouter/credential"),
            "{line}"
        );
        assert!(
            line.contains("find-generic-password -s openrouter-api-key -w"),
            "{line}"
        );
        assert!(!line.contains("literal-secret"), "{line}");
        // Config order: the literal's re-read comes before the command, the Keychain last.
        let sed = line.find("sed -n").unwrap();
        let cmd = line.find("op read").unwrap();
        let keychain = line.find("find-generic-password").unwrap();
        assert!(sed < cmd && cmd < keychain, "{line}");
        // Nothing configured: only the Keychain guard, as before.
        assert_eq!(
            shell_line_from(&config(None, None), None),
            r#"[ -n "$OPENROUTER_API_KEY" ] || export OPENROUTER_API_KEY="$(security find-generic-password -s openrouter-api-key -w 2>/dev/null)""#
        );
        // A literal with no path to re-read from adds no branch.
        assert!(!shell_line_from(&config(Some("literal-secret"), None), None).contains("sed"));
    }
}
