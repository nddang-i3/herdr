//! Resolve the review against the BET registry on the socket worker. Reviews
//! never provision, adopt, sync or remove a Perforce workspace.
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

#[derive(serde::Deserialize)]
struct Checkout {
    name: String,
    path: PathBuf,
    project_dir: PathBuf,
    client: String,
}

async fn probe(program: &str, args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut command = crate::noninteractive_process::command(program);
    command.args(args);
    if let Some(cwd) = cwd {
        // p4 can start its P4CONFIG search at the server's inherited PWD
        // even after current_dir changes the child's working directory.
        command.current_dir(cwd).env("PWD", cwd);
    }
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    // Remote Perforce metadata reads can take tens of seconds during a busy
    // build. They run on the socket worker, independent of the UI and PTYs.
    let timeout = if program == "p4" {
        std::time::Duration::from_secs(45)
    } else {
        super::PROBE_TIMEOUT
    };
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| {
            format!(
                "{program} review probe timed out after {}s",
                timeout.as_secs()
            )
        })?
        .map_err(|err| format!("could not run {program}: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "{program} review probe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| format!("{program} returned invalid UTF-8"))
}

fn select<'a>(selector: &str, entries: &'a [Checkout]) -> Result<&'a Checkout, String> {
    let path = Path::new(selector);
    let absolute = if path.is_absolute() {
        Some(
            path.canonicalize()
                .map_err(|e| format!("invalid BET directory: {e}"))?,
        )
    } else {
        None
    };
    let mut matches = entries.iter().filter(|entry| match &absolute {
        Some(dir) => dir.starts_with(&entry.path),
        None => entry.name == selector,
    });
    let entry = matches
        .next()
        .ok_or("select an existing BET worktree with --worktree NAME or PATH")?;
    let root = &entry.path;
    let project = &entry.project_dir;
    if matches.next().is_some()
        || !root.is_absolute()
        || root.file_name() != Some(entry.name.as_ref())
        || project != &root.join("BET")
        || !project.is_dir()
        || project.canonicalize().ok().as_ref() != Some(project)
        || entry.client.trim().is_empty()
    {
        return Err("invalid or ambiguous BET worktree registration".into());
    }
    Ok(entry)
}

fn check_change(description: &str, expected_client: &str, shelved: bool) -> Result<(), String> {
    let mut fields = description.trim().splitn(3, '|');
    let client = fields.next().unwrap_or_default();
    let status = fields.next().unwrap_or_default();
    let file = fields.next().unwrap_or_default();
    if !file.starts_with("//BET/") {
        return Err(if shelved {
            "no BET files on this shelf"
        } else {
            "no BET files in this changelist (use --shelved for a shelf)"
        }
        .into());
    }
    match (status, shelved) {
        ("submitted", false) | ("pending", true) => Ok(()),
        ("pending", false) if client == expected_client => Ok(()),
        ("pending", false) => Err("pending changelist belongs to a different BET client".into()),
        _ => Err("unexpected Perforce changelist status for this review".into()),
    }
}

pub(super) async fn resolve(
    selector: &str,
    cl: Option<NonZeroU32>,
    shelved: bool,
) -> Result<String, String> {
    if shelved && cl.is_none() {
        return Err("--shelved requires --cl".into());
    }
    let registry = probe("bet", &["worktree", "list", "--json"], None).await?;
    let entries: Vec<Checkout> = serde_json::from_str(&registry)
        .map_err(|e| format!("invalid BET worktree registry: {e}"))?;
    let entry = select(selector, &entries)?;
    let cwd = Some(entry.project_dir.as_path());
    let client = probe("p4", &["-ztag", "-F", "%clientName%", "info", "-s"], cwd).await?;
    if entry.client != client.trim() {
        return Err("Perforce client does not match the selected BET worktree".into());
    }
    if let Some(cl) = cl {
        let number = cl.to_string();
        let mut args = vec![
            "-ztag",
            "-F",
            "%client%|%status%|%depotFile0%",
            "describe",
            "-s",
        ];
        if shelved {
            args.push("-S");
        }
        args.push(&number);
        let description = probe("p4", &args, cwd).await?;
        check_change(&description, client.trim(), shelved).map_err(|e| format!("CL {cl}: {e}"))?;
    }
    entry
        .project_dir
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "BET path must be UTF-8".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn review_probe_pwd_tracks_the_selected_project() {
        // Read the child's environment directly. A shell may repair a stale PWD.
        let project = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .canonicalize()
            .unwrap();
        let pwd = probe("printenv", &["PWD"], Some(&project)).await.unwrap();
        assert_eq!(Path::new(pwd.trim_end()), project);
    }

    #[test]
    fn review_requires_an_existing_registered_project() {
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("herdr-review-bet-{}", std::process::id()));
        let root = base.join("feature");
        let project = root.join("BET");
        let child = project.join("Source");
        let registry = [Checkout {
            name: "feature".into(),
            path: root.clone(),
            project_dir: project.clone(),
            client: "client".into(),
        }];
        assert!(select("feature", &registry).is_err());
        std::fs::create_dir_all(&child).unwrap();
        for selector in ["feature", root.to_str().unwrap(), child.to_str().unwrap()] {
            assert_eq!(select(selector, &registry).unwrap().project_dir, project);
        }
        assert!(select(base.to_str().unwrap(), &registry).is_err());
        assert!(select("missing", &registry).is_err());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn pending_cl_must_belong_to_selected_client_except_explicit_shelves() {
        let pending = "client|pending|//BET/main/BET/source";
        assert!(check_change(pending, "client", false).is_ok());
        assert!(check_change(pending, "other", false).is_err());
        assert!(check_change(pending, "other", true).is_ok());
        assert!(check_change("client|pending|", "client", true).is_err());
        let submitted = "other|submitted|//BET/main/BET/source";
        assert!(check_change(submitted, "client", false).is_ok());
        assert!(check_change(submitted, "client", true).is_err());
        assert!(check_change("other|submitted|//Other/file", "client", false).is_err());
    }
}
