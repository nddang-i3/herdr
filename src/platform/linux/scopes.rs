//! Keep the multiplexer and each PTY out of the launcher's OOM domain.
use portable_pty::CommandBuilder;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static PANE_SCOPES: OnceLock<bool> = OnceLock::new();
const RUN: &[&str] = &[
    "/usr/bin/systemd-run",
    "--user",
    "--scope",
    "--quiet",
    "--expand-environment=no",
    "--slice=herdr.slice",
    "--property=OOMPolicy=continue",
    "--",
];

fn local_path(home: &Path, path: &OsStr) -> Option<OsString> {
    let bin = home.join(".local/bin");
    if !bin.is_dir() || env::split_paths(path).any(|entry| entry == bin) {
        return None;
    }
    env::join_paths(std::iter::once(bin).chain(env::split_paths(path))).ok()
}

pub(crate) fn prepare_server_process(_handoff_import: bool) -> io::Result<bool> {
    // Both SSH bridges and live imports can start with just the system PATH.
    // Do this before the runtime starts, including on hosts without systemd.
    if let (Some(home), Some(path)) = (env::var_os("HOME"), env::var_os("PATH")) {
        if let Some(path) = local_path(Path::new(&home), &path) {
            env::set_var("PATH", path);
        }
    }
    if !Path::new("/run/systemd/system").exists() || env::var_os("XDG_RUNTIME_DIR").is_none() {
        return Ok(false);
    }

    // Move this PID in place. Re-launching the server would lose inherited
    // handoff descriptors and break the launcher's PID tracking.
    let pid = std::process::id().to_string();
    let unit = format!("herdr-server-{pid}.scope");
    let result = Command::new("/usr/bin/busctl")
        .args([
            "--user",
            "--timeout=1",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &unit,
            "fail",
            "3",
            "Slice",
            "s",
            "herdr.slice",
            "OOMPolicy",
            "s",
            "continue",
            "PIDs",
            "au",
            "1",
            &pid,
            "0",
        ])
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&result.stderr).into_owned(),
        ));
    }
    // StartTransientUnit queues the move. Do not launch panes until it finishes.
    let deadline = Instant::now() + Duration::from_secs(1);
    let suffix = format!("/herdr.slice/{unit}");
    while !std::fs::read_to_string("/proc/self/cgroup")?
        .lines()
        .any(|l| l.ends_with(&suffix))
    {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "server scope did not activate",
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Probe the exact options once. Older systemd releases expand dollar
    // signs in argv and cannot safely wrap arbitrary commands.
    let available = Command::new(RUN[0])
        .args(&RUN[1..])
        .arg("/usr/bin/true")
        .output()
        .is_ok_and(|output| output.status.success());
    let _ = PANE_SCOPES.set(available);
    Ok(true)
}

pub(super) fn scope_pane(cmd: &mut CommandBuilder) {
    if PANE_SCOPES.get() == Some(&true) {
        wrap_command(cmd);
    }
}

fn wrap_command(cmd: &mut CommandBuilder) {
    if cmd.is_default_prog() {
        // portable-pty normally uses a leading '-' in argv[0] for login shells.
        let shell = cmd.get_shell();
        cmd.get_argv_mut().extend([shell.into(), "-l".into()]);
    }
    cmd.get_argv_mut()
        .splice(..0, RUN.iter().map(OsString::from));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_commands_survive_minimal_ssh_path_without_reordering_existing_paths() {
        let home = env::temp_dir().join(format!("herdr-path-{}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        let bin = home.join(".local/bin");
        assert!(local_path(&home, OsStr::new("/bin")).is_none());
        std::fs::create_dir_all(&bin).unwrap();
        let path = local_path(&home, OsStr::new("/bin:/usr/bin")).unwrap();
        assert_eq!(env::split_paths(&path).next().unwrap(), bin);
        assert!(local_path(&home, &path).is_none());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn scope_keeps_login_shell_and_literal_command_arguments() {
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.env("SHELL", "/bin/sh");
        wrap_command(&mut cmd);
        assert_eq!(&cmd.get_argv()[RUN.len()..], ["/bin/sh", "-l"]);
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", "echo $$ $HOME", "two words"]);
        wrap_command(&mut cmd);
        assert_eq!(
            &cmd.get_argv()[RUN.len()..],
            ["sh", "-c", "echo $$ $HOME", "two words"]
        );
    }
}
