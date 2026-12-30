use std::path::PathBuf;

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

fn create(name: &str) -> Result<PathBuf, String> {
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
    project_dir(name, &out.stdout)
        .map_err(|e| format!("{e}; inspect bet worktree list --json for {name}"))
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
