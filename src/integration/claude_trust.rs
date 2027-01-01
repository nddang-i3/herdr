use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jsonc_parser::cst::CstInputValue;

use super::{claude_settings, config_file, env};

pub(crate) fn trust_claude_project(project: &Path) -> io::Result<()> {
    let home = match std::env::var_os(env::CLAUDE_CONFIG_DIR_ENV_VAR).filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => env::home_dir()?,
    };
    if !home.is_absolute() {
        return Err(io::Error::other("Claude config directory must be absolute"));
    }
    record_trust(&home.join(".claude.json"), project)
}

// Claude Code also locks by creating this directory. Wait off the app thread
// for other launches or Claude itself. Never break another writer's lock.
struct ClaudeLock(PathBuf);

impl ClaudeLock {
    fn acquire(config: &Path) -> io::Result<Self> {
        let lock = config.with_extension("json.lock");
        let start = Instant::now();
        loop {
            match fs::create_dir(&lock) {
                Ok(()) => return Ok(Self(lock)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if start.elapsed() >= Duration::from_secs(2) {
                        return Err(io::Error::other(format!("{} is busy", lock.display())));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for ClaudeLock {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir(&self.0) {
            tracing::warn!(%err, path = %self.0.display(), "could not release Claude config lock");
        }
    }
}

fn record_trust(config: &Path, project: &Path) -> io::Result<()> {
    let key = project
        .to_str()
        .ok_or_else(|| io::Error::other("non-UTF-8 project path"))?;
    let _lock = ClaudeLock::acquire(config)?;
    if !fs::symlink_metadata(config)?.is_file() {
        return Err(io::Error::other("expected a regular .claude.json file"));
    }
    let original = fs::read_to_string(config)?;
    let (root, object) = claude_settings::parse_object(&original, config)?;
    let entry = object
        .object_value_or_create("projects")
        .and_then(|projects| projects.object_value_or_create(key))
        .ok_or_else(|| io::Error::other("invalid Claude projects or project entry"))?;
    const TRUST: &str = "hasTrustDialogAccepted";
    if let Some(prop) = entry.get(TRUST) {
        if prop
            .value()
            .and_then(|v| v.as_boolean_lit())
            .is_some_and(|v| v.value())
        {
            return Ok(());
        }
        return Err(io::Error::other(
            "refusing to override existing Claude trust decision",
        ));
    }
    entry.append(TRUST, CstInputValue::Bool(true));
    // Preserve unrelated state, including number spelling and property order.
    // Verify the resulting JSON before publishing it to other Claude sessions.
    let mut expected: serde_json::Value = serde_json::from_str(&original)?;
    expected["projects"][key][TRUST] = true.into();
    let updated = claude_settings::verify_updated(root.to_string(), config, &expected)?;
    if fs::read_to_string(config)? != original {
        return Err(io::Error::other(
            "Claude config changed during trust update",
        ));
    }
    config_file::write_config(config, updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::SystemTime;

    fn fixture() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("herdr-claude-trust-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        dir.join(".claude.json")
    }

    #[test]
    fn concurrent_launches_preserve_unrelated_state_and_only_trust_exact_paths() {
        let config = fixture();
        let mut expected = json!({
            "other": [true, 17],
            "projects": {
                "/elsewhere": {"hasTrustDialogAccepted": false},
                "/trees/a/BET": {"custom": "value"}
            }
        });
        fs::write(&config, expected.to_string()).unwrap();
        let paths = ["/trees/a/BET", "/trees/b/BET", "/trees/space here/BET"];
        std::thread::scope(|s| {
            for path in paths {
                let config = &config;
                s.spawn(move || record_trust(config, Path::new(path)).unwrap());
            }
        });
        for path in paths {
            expected["projects"][path]["hasTrustDialogAccepted"] = true.into();
        }
        let bytes = fs::read(&config).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            expected
        );
        record_trust(&config, Path::new(paths[0])).unwrap();
        assert_eq!(fs::read(&config).unwrap(), bytes);
        assert!(!config.with_file_name(".claude.json.lock").exists());
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn waits_for_claude_then_reads_the_latest_state() {
        let config = fixture();
        let lock = ClaudeLock::acquire(&config).unwrap();
        assert!(config.with_file_name(".claude.json.lock").is_dir());
        std::thread::scope(|s| {
            let pending = s.spawn(|| record_trust(&config, Path::new("/trees/new/BET")));
            fs::write(&config, r#"{"numStartups":42}"#).unwrap();
            drop(lock);
            pending.join().unwrap().unwrap();
        });
        let result: serde_json::Value =
            serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(
            result,
            json!({
                "numStartups": 42,
                "projects": {"/trees/new/BET":{"hasTrustDialogAccepted":true}}
            })
        );
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn invalid_state_and_explicit_denial_remain_untouched() {
        let config = fixture();
        let project = Path::new("/trees/new/BET");
        assert!(record_trust(&config, project).is_err());
        assert!(!config.exists());
        for original in [
            "{",
            "null",
            r#"{"projects":false}"#,
            r#"{"projects":{},"projects":{}}"#,
            r#"{"projects":{"/trees/new/BET":null}}"#,
            r#"{"projects":{"/trees/new/BET":{"hasTrustDialogAccepted":false}}}"#,
        ] {
            fs::write(&config, original).unwrap();
            assert!(record_trust(&config, project).is_err(), "{original}");
            assert_eq!(fs::read_to_string(&config).unwrap(), original);
            assert!(!config.with_file_name(".claude.json.lock").exists());
        }
        fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }
}
