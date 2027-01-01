use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{cleanup_allocated_files, encode_error, AppEvent, ImplMode, ImplWorktreeReadyEvent};
use crate::noninteractive_process::command;

// Provision off the app thread, then use the same tab and callback path as Git.
pub(super) fn start(ready: ImplWorktreeReadyEvent, tx: tokio::sync::mpsc::Sender<AppEvent>) {
    let worker = move |mut ready: ImplWorktreeReadyEvent| {
        let ImplMode::Bet { name } = &ready.mode else {
            unreachable!("BET worker requires BET mode")
        };
        match create(name) {
            Ok(path) => ready.worktree_path = path,
            Err(err) => ready.result = Err(err),
        }
        if let Err(err) = tx.blocking_send(AppEvent::ImplWorktreeReady(Box::new(ready))) {
            let AppEvent::ImplWorktreeReady(ready) = err.0 else {
                return;
            };
            if let ImplMode::Bet { name } = ready.mode {
                if ready.result.is_ok() {
                    rollback(name);
                }
            }
            cleanup_allocated_files(&ready.allocated);
        }
    };
    if let Err((ready, err)) =
        crate::thread_spawn::spawn_named_with("herdr-impl-bet-create", ready, worker)
    {
        cleanup_allocated_files(&ready.allocated);
        let _ = ready.respond_to.send(encode_error(
            ready.request_id,
            "implement_launch_failed",
            format!("could not start BET worktree worker: {err}"),
        ));
    }
}

// BET can enter existing worktrees by name. Never accept a caller-supplied name
// or reuse the per-server impl sequence by itself (including after restarts).
pub(super) fn fresh_name(id: &str) -> String {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("herdr-{id}-{}-{nonce:x}", std::process::id())
}

// The host may opt in for one worktree root. Check before create because BET
// can return a pre-existing checkout. Even a dangling symlink counts as used.
fn approved_project(marker: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let text = match fs::read_to_string(marker) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let root = Path::new(text.trim_end());
    if !root.is_absolute() || root.parent().is_none() || root.canonicalize()? != root {
        return Err(io::Error::other("expected a canonical BET worktree root"));
    }
    let checkout = root.join(name);
    match fs::symlink_metadata(&checkout) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Some(checkout.join("BET"))),
        Err(err) => Err(err),
        Ok(_) => Err(io::Error::other("BET worktree name already exists")),
    }
}

fn create(name: &str) -> Result<PathBuf, String> {
    let marker = crate::config::state_dir().join("claude-bet-worktrees");
    let approved = approved_project(&marker, name)
        .map_err(|e| format!("cannot use {}: {e}", marker.display()))?;
    let out = command("bet")
        .args(["worktree", "create", name, "--json"])
        .output()
        .map_err(|e| format!("could not run bet worktree create {name}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "bet worktree create {name} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // Never delete an unrecognized checkout on malformed output.
    let dir = project_dir(name, &out.stdout)
        .map_err(|e| format!("{e}; inspect bet worktree list --json for {name}"))?;
    if let Some(expected) = approved {
        if dir.as_os_str() != expected.as_os_str() || !dir.join("BET.uproject").is_file() {
            return Err(format!(
                "unexpected BET project for Claude trust; inspect bet worktree list --json for {name}"
            ));
        }
        // Only a newly provisioned checkout can grant trust. Reviews may reuse
        // that same path, but never grant trust to a caller-supplied directory.
        if let Err(err) = crate::integration::trust_claude_project(&dir) {
            rollback(name.to_owned());
            return Err(format!(
                "could not record Claude trust for {}: {err}",
                dir.display()
            ));
        }
    }
    Ok(dir)
}

fn project_dir(name: &str, output: &[u8]) -> Result<PathBuf, String> {
    #[derive(serde::Deserialize)]
    struct Checkout {
        name: String,
        path: PathBuf,
        project_dir: PathBuf,
    }
    let checkout: Checkout =
        serde_json::from_slice(output).map_err(|e| format!("invalid bet worktree JSON: {e}"))?;
    let root = &checkout.path;
    let dir = &checkout.project_dir;
    if checkout.name != name
        || !root.is_absolute()
        || root.file_name() != Some(name.as_ref())
        || dir != &root.join("BET")
        || !dir.is_dir()
        || !dir.to_str().is_some_and(super::single_line)
        || root.canonicalize().ok().as_ref() != Some(root)
        || dir.canonicalize().ok().as_ref() != Some(dir)
    {
        return Err("bet returned an unexpected worktree or missing project directory".into());
    }
    Ok(checkout.project_dir)
}

// Only used after a verified create when the tab fails to launch. BET refuses
// to remove dirty or busy worktrees. Keep this process off the app loop.
pub(super) fn rollback(name: String) {
    let cleanup_name = name.clone();
    if let Err(err) = crate::thread_spawn::spawn_named("herdr-impl-bet-remove", move || {
        if !command("bet")
            .args(["worktree", "remove", &cleanup_name])
            .output()
            .is_ok_and(|o| o.status.success())
        {
            tracing::warn!(name=%cleanup_name,"failed to remove BET worktree after launch failure");
        }
    }) {
        tracing::warn!(%name,%err,"could not start BET worktree cleanup");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_opt_in_only_covers_an_unused_name_under_the_approved_root() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(fresh_name("test"));
        fs::create_dir(&root).unwrap();
        let marker = root.join("marker");
        let name = fresh_name("impl-1");
        assert_eq!(approved_project(&marker, &name).unwrap(), None);
        fs::write(&marker, "relative").unwrap();
        assert!(approved_project(&marker, &name).is_err());
        fs::write(&marker, format!("{}\n", root.display())).unwrap();
        assert_eq!(
            approved_project(&marker, &name).unwrap(),
            Some(root.join(&name).join("BET"))
        );
        fs::create_dir(root.join(&name)).unwrap();
        assert!(approved_project(&marker, &name).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_accept_verified_bet_projects() {
        let name = fresh_name("impl-1");
        let root = std::env::temp_dir().canonicalize().unwrap().join(&name);
        let dir = root.join("BET");
        let json =
            serde_json::to_vec(&serde_json::json!({"name":name,"path":root,"project_dir":dir}))
                .unwrap();
        assert!(project_dir(&name, &json).is_err());
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(project_dir(&name, &json).unwrap(), dir);
        assert!(project_dir("other", &json).is_err());
        assert!(project_dir(&name, b"invalid").is_err());
        let wrong =
            serde_json::to_vec(&serde_json::json!({"name":name,"path":root,"project_dir":root}))
                .unwrap();
        assert!(project_dir(&name, &wrong).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
