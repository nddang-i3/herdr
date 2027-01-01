use std::fs;
use std::io;
use std::path::{Path, PathBuf};

// Only called by the provisioning worker after git worktree add succeeds.
pub(super) fn after_create(common: &Path, checkout: &Path) -> io::Result<()> {
    let marker = crate::config::state_dir().join("claude-git-worktrees");
    match fs::read_to_string(&marker) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
        Ok(value) if value.trim() == "trust-repository" => {}
        Ok(_) => return Err(io::Error::other(format!("invalid {}", marker.display()))),
    }
    let root = repository_key(common, checkout)?;
    if root.parent().is_none() || root == crate::integration::home_dir()?.canonicalize()? {
        return Err(io::Error::other(
            "refusing to trust a filesystem root or home directory",
        ));
    }
    crate::integration::trust_claude_project(&root)
}

fn repository_key(common: &Path, checkout: &Path) -> io::Result<PathBuf> {
    // Match the original repository identity, including when the launcher is
    // itself in a linked checkout. Check Git's reverse pointer as well.
    let checkout = checkout.canonicalize()?;
    let info = crate::workspace::git_worktree_info(&checkout)
        .ok_or_else(|| io::Error::other("missing Git worktree metadata"))?;
    if !info.is_linked_worktree
        || info.repo_root != checkout
        || info.git_common_dir != common
        || info.git_dir.parent() != Some(common.join("worktrees").as_path())
        || !fs::symlink_metadata(checkout.join(".git"))?.is_file()
    {
        return Err(io::Error::other("unexpected Git worktree or repository"));
    }
    let back = fs::read_to_string(info.git_dir.join("gitdir"))?;
    if info.git_dir.join(back.trim_end()).canonicalize()? != checkout.join(".git") {
        return Err(io::Error::other("Git worktree registration mismatch"));
    }
    // Claude keys regular repositories on the main checkout. For a separate
    // Git directory (including a bare source) the common directory is the key.
    Ok(if common.file_name() == Some(".git".as_ref()) {
        common
            .parent()
            .ok_or_else(|| io::Error::other("missing Git root"))?
            .to_owned()
    } else {
        common.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::super::provision_isolated_impl_worktree;
    use super::super::tests::{init_test_repo, unique_temp_dir};
    use super::*;

    #[test]
    fn git_trust_uses_main_root_and_checks_both_sides_of_registration() {
        let dir = unique_temp_dir("git-trust");
        let repo = dir.join("source");
        let first = dir.join("first");
        let second = dir.join("second");
        init_test_repo(&repo);
        provision_isolated_impl_worktree(&repo, &first, "first", "HEAD").unwrap();
        provision_isolated_impl_worktree(&first, &second, "second", "HEAD").unwrap();
        let common = repo.join(".git").canonicalize().unwrap();
        for path in [&first, &second] {
            assert_eq!(
                repository_key(&common, path).unwrap(),
                repo.canonicalize().unwrap()
            );
        }
        assert!(repository_key(&common, &repo).is_err());
        assert!(repository_key(&dir.join("other/.git"), &second).is_err());
        fs::copy(first.join(".git"), second.join(".git")).unwrap();
        assert!(repository_key(&common, &second).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
