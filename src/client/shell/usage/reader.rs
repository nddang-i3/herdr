//! The same read-only CLI adapter runs on the client and over SSH. Stream
//! completed providers so that a stuck CLI cannot hold up the other two.
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

pub(super) const SERVICES: [&str; 3] = ["Claude", "Codex", "agy"];
pub(super) type Window = (u8, Option<u64>);
pub(super) type Limits = BTreeMap<String, Window>;
type Groups = BTreeMap<String, Limits>;

#[derive(Debug)]
pub(super) struct Row {
    pub service: usize,
    pub account: String,
    pub groups: Groups,
}

fn valid(text: &str) -> bool {
    text.len() <= 256 && !text.chars().any(char::is_control)
}

fn parse(line: &str) -> Option<Row> {
    let (name, account, groups): (String, String, Groups) = serde_json::from_str(line).ok()?;
    let service = SERVICES.iter().position(|&s| s == name)?;
    if account.is_empty()
        || !valid(&account)
        || groups.len() > 32
        || groups.iter().any(|(name, limits)| {
            !valid(name)
                || limits
                    .iter()
                    .any(|(kind, (left, _))| !matches!(kind.as_str(), "5h" | "week") || *left > 100)
        })
    {
        return None;
    }
    Some(Row {
        service,
        account,
        groups,
    })
}

async fn query(target: Option<String>, tx: mpsc::Sender<Row>) -> std::io::Result<()> {
    let mut cmd = if let Some(target) = target {
        let mut ssh = Command::new("ssh");
        ssh.args([
            "-T",
            "-oBatchMode=yes",
            "-oConnectTimeout=5",
            "-oStrictHostKeyChecking=yes",
            "--",
            &target,
            "python3",
        ]);
        ssh
    } else {
        Command::new("python3")
    };
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("HERDR_") {
            cmd.env_remove(key);
        }
    }
    let mut child = cmd
        .args(["-I", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        input.write_all(include_bytes!("reader.py")).await?;
    }
    if let Some(output) = child.stdout.take() {
        let mut lines = BufReader::new(output.take(65536)).lines();
        let mut seen = [false; SERVICES.len()];
        while let Some(line) = lines.next_line().await? {
            if let Some(row) = parse(&line) {
                if seen[row.service] {
                    continue;
                }
                seen[row.service] = true;
                if tx.send(row).await.is_err() {
                    break;
                }
            }
        }
    }
    child.wait().await?;
    Ok(())
}

pub(super) struct Job {
    pub rows: mpsc::Receiver<Row>,
    pub received: [bool; SERVICES.len()],
    task: tokio::task::JoinHandle<()>,
}

impl Job {
    pub fn start(target: Option<String>) -> Self {
        let (tx, rows) = mpsc::channel(SERVICES.len());
        let task = tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(23), query(target, tx)).await;
        });
        Self {
            rows,
            received: Default::default(),
            task,
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_rows_and_control_characters() {
        for line in [
            r#"["unknown","ok",{}]"#,
            r#"["Codex","bad\nlabel",{}]"#,
            r#"["agy","x@y",{"Gemini":{"week":[101,null]}}]"#,
            r#"["Claude","x@y",{"Fable":{"other":[91,null]}}]"#,
        ] {
            assert!(parse(line).is_none());
        }
    }

    #[tokio::test]
    async fn partial_refresh_keeps_completed_rows_and_removes_stale_accounts() {
        use super::super::Machine;
        use std::time::{Instant, SystemTime};
        let mut m = Machine::new(
            crate::client::endpoint::ClientEndpointId::Local,
            "test".into(),
            None,
        );
        m.rows[0] = parse(r#"["Claude","old@test",{}]"#);
        m.rows[1] = parse(r#"["Codex","old@test",{}]"#);
        let (tx, rows) = mpsc::channel(3);
        m.job = Some(Job {
            rows,
            received: Default::default(),
            task: tokio::spawn(async {}),
        });
        tx.send(parse(r#"["Claude","Signed out",{}]"#).unwrap())
            .await
            .unwrap();
        assert!(m.poll(Instant::now(), SystemTime::now()));
        assert_eq!(m.rows[0].as_ref().unwrap().account, "Signed out");
        assert!(m.rows[1].is_some());
        drop(tx);
        assert!(m.poll(Instant::now(), SystemTime::now()));
        assert!(m.rows[1].is_none());
        assert_eq!(m.rows[0].as_ref().unwrap().account, "Signed out");
        assert!(m.job.is_none());
    }
}
