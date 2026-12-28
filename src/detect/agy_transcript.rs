use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::Deserialize;

use super::{manifest::DetectionExplain, AgentDetection, AgentState};

pub(crate) const AGY_BACKGROUND_TASKS_RULE_ID: &str = "background_tasks_working";
pub(crate) const AGY_DAEMON_ONLY_FALLBACK_REASON: &str = "agy_daemon_only_background_tasks";
pub(crate) const ANTIGRAVITY_CLI_DATA_DIR_ENV_VAR: &str = "ANTIGRAVITY_CLI_DATA_DIR";

const MAX_CONVERSATION_ID_LEN: usize = 128;
const BACKGROUND_TASK_PREFIX: &str = "Tool is running as a background task with task id:";
const TASK_DESCRIPTION_PREFIX: &str = "Task Description:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgyBackgroundTaskKind {
    ActiveWork,
    Daemon,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AgyTranscriptBackgroundSummary {
    pub(crate) active_work_tasks: usize,
    pub(crate) active_daemon_tasks: usize,
}

impl AgyTranscriptBackgroundSummary {
    pub(crate) fn has_only_daemons(self) -> bool {
        self.active_work_tasks == 0 && self.active_daemon_tasks > 0
    }
}

#[derive(Debug, Default)]
pub struct AgyTranscriptCache {
    cached_path: Option<PathBuf>,
    cached_mtime: Option<SystemTime>,
    cached_len: Option<u64>,
    cached_summary: Option<AgyTranscriptBackgroundSummary>,
}

impl AgyTranscriptCache {
    pub(crate) fn summary_for_session(
        &mut self,
        session_id: &str,
    ) -> Option<AgyTranscriptBackgroundSummary> {
        let path = transcript_path_for_session(session_id)?;
        let metadata = std::fs::metadata(&path).ok()?;
        let mtime = metadata.modified().ok();
        let len = metadata.len();

        if self.cached_path.as_deref() == Some(path.as_path())
            && self.cached_mtime == mtime
            && self.cached_len == Some(len)
        {
            return self.cached_summary;
        }

        let summary = summarize_agy_transcript_file(&path)?;
        self.cached_path = Some(path);
        self.cached_mtime = mtime;
        self.cached_len = Some(len);
        self.cached_summary = Some(summary);
        Some(summary)
    }
}

pub(crate) fn refine_agy_detection(
    detection: &mut AgentDetection,
    matched_rule_id: Option<&str>,
    agy_session_id: Option<&str>,
    cache: Option<&mut AgyTranscriptCache>,
) {
    if detection.state != AgentState::Working
        || matched_rule_id != Some(AGY_BACKGROUND_TASKS_RULE_ID)
    {
        return;
    }
    if agy_session_has_only_daemons(agy_session_id, cache) {
        detection.state = AgentState::Idle;
        detection.visible_working = false;
    }
}

pub(crate) fn refine_agy_explain(
    explain: &mut DetectionExplain,
    agy_session_id: Option<&str>,
    cache: Option<&mut AgyTranscriptCache>,
) {
    let is_agy_bg_tasks = explain.agent.as_deref() == Some("agy")
        && explain.state == AgentState::Working
        && explain
            .matched_rule
            .as_ref()
            .is_some_and(|rule| rule.id == AGY_BACKGROUND_TASKS_RULE_ID);
    if !is_agy_bg_tasks {
        return;
    }
    if agy_session_has_only_daemons(agy_session_id, cache) {
        explain.state = AgentState::Idle;
        explain.visible_working = false;
        explain.matched_rule = None;
        explain.fallback_reason = Some(AGY_DAEMON_ONLY_FALLBACK_REASON.to_string());
    }
}

fn agy_session_has_only_daemons(
    agy_session_id: Option<&str>,
    cache: Option<&mut AgyTranscriptCache>,
) -> bool {
    let Some(session_id) = agy_session_id else {
        return false;
    };
    let summary = match cache {
        Some(cache) => cache.summary_for_session(session_id),
        None => transcript_path_for_session(session_id)
            .and_then(|path| summarize_agy_transcript_file(&path)),
    };
    summary.is_some_and(AgyTranscriptBackgroundSummary::has_only_daemons)
}

pub(crate) fn is_valid_conversation_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= MAX_CONVERSATION_ID_LEN
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) fn transcript_path_for_session(session_id: &str) -> Option<PathBuf> {
    if !is_valid_conversation_id(session_id) {
        return None;
    }
    let data_dir = antigravity_cli_data_dir()?;
    Some(
        data_dir
            .join("brain")
            .join(session_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
    )
}

fn antigravity_cli_data_dir() -> Option<PathBuf> {
    if let Some(dir) =
        std::env::var_os(ANTIGRAVITY_CLI_DATA_DIR_ENV_VAR).filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    crate::integration::home_dir()
        .ok()
        .map(|home| home.join(".gemini").join("antigravity-cli"))
}

pub(crate) fn summarize_agy_transcript_file(path: &Path) -> Option<AgyTranscriptBackgroundSummary> {
    let file = File::open(path).ok()?;
    Some(summarize_agy_transcript(BufReader::new(file)))
}

#[cfg(test)]
pub(crate) fn summarize_agy_transcript_str(content: &str) -> AgyTranscriptBackgroundSummary {
    summarize_agy_transcript(std::io::Cursor::new(content.as_bytes()))
}

#[derive(Debug, Deserialize)]
struct TranscriptRecord {
    #[serde(default)]
    step_index: Option<u64>,
    #[serde(default, rename = "type")]
    record_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<TranscriptToolCall>,
}

#[derive(Debug, Deserialize)]
struct TranscriptToolCall {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    args: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone)]
struct PlannerToolCall {
    name: String,
    is_daemon: bool,
    is_one_shot_timer: bool,
    command_line: Option<String>,
    prompt: Option<String>,
}

impl PlannerToolCall {
    fn is_background_capable(&self) -> bool {
        matches!(
            self.name.as_str(),
            "run_command" | "schedule" | "run_workflow"
        )
    }

    fn matches_description(&self, description: &str) -> bool {
        if let Some(cmd) = self.command_line.as_deref() {
            if !cmd.is_empty() && (cmd.starts_with(description) || description.starts_with(cmd)) {
                return true;
            }
        }
        if self.name == "schedule" {
            if let Some(prompt) = self.prompt.as_deref() {
                if !prompt.is_empty() && description.contains(prompt) {
                    return true;
                }
            }
            if description.starts_with("Timer:") || description.starts_with("Cron:") {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Copy)]
struct TrackedTask {
    kind: AgyBackgroundTaskKind,
    is_one_shot_timer: bool,
}

pub(crate) fn summarize_agy_transcript<R: BufRead>(
    mut reader: R,
) -> AgyTranscriptBackgroundSummary {
    let mut last_planner: Option<(Option<u64>, Vec<PlannerToolCall>)> = None;
    let mut active_tasks: HashMap<String, TrackedTask> = HashMap::new();
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<TranscriptRecord>(trimmed) else {
            continue;
        };

        match record.record_type.as_deref() {
            Some("PLANNER_RESPONSE") => {
                let mut calls = Vec::with_capacity(record.tool_calls.len());
                for tc in record.tool_calls {
                    let Some(name) = tc.name else {
                        continue;
                    };
                    if name == "manage_task" {
                        let action = tc.args.get("Action").and_then(parse_arg_string);
                        if action.as_deref() == Some("kill") {
                            if let Some(task_id) = tc.args.get("TaskId").and_then(parse_arg_string)
                            {
                                active_tasks.remove(&task_id);
                            }
                        }
                    }
                    let is_daemon = tc
                        .args
                        .get("IsDaemon")
                        .and_then(parse_arg_bool)
                        .unwrap_or(false);
                    let has_duration = tc.args.contains_key("DurationSeconds");
                    let has_cron = tc.args.contains_key("CronExpression");
                    let is_one_shot_timer = name == "schedule" && has_duration && !has_cron;
                    let command_line = tc.args.get("CommandLine").and_then(parse_arg_string);
                    let prompt = tc.args.get("Prompt").and_then(parse_arg_string);
                    calls.push(PlannerToolCall {
                        name,
                        is_daemon,
                        is_one_shot_timer,
                        command_line,
                        prompt,
                    });
                }
                if !calls.is_empty() {
                    last_planner = Some((record.step_index, calls));
                }
            }
            Some("GENERIC") if record.status.as_deref() == Some("RUNNING") => {
                let Some(content) = record.content.as_deref() else {
                    continue;
                };
                let Some(task_id) = extract_background_task_id(content) else {
                    continue;
                };
                let description = extract_task_description(content);
                let matched_call = resolve_planner_call(
                    last_planner.as_ref(),
                    record.step_index,
                    description.as_deref(),
                );
                let (kind, is_one_shot_timer) = match matched_call {
                    Some(call) => (
                        if call.is_daemon {
                            AgyBackgroundTaskKind::Daemon
                        } else {
                            AgyBackgroundTaskKind::ActiveWork
                        },
                        call.is_one_shot_timer,
                    ),
                    None => (AgyBackgroundTaskKind::ActiveWork, false),
                };
                active_tasks.insert(
                    task_id,
                    TrackedTask {
                        kind,
                        is_one_shot_timer,
                    },
                );
            }
            Some("SYSTEM_MESSAGE") => {
                let Some(content) = record.content.as_deref() else {
                    continue;
                };
                apply_system_message_completions(content, &mut active_tasks);
            }
            _ => {}
        }
    }

    let mut summary = AgyTranscriptBackgroundSummary::default();
    for task in active_tasks.values() {
        match task.kind {
            AgyBackgroundTaskKind::ActiveWork => summary.active_work_tasks += 1,
            AgyBackgroundTaskKind::Daemon => summary.active_daemon_tasks += 1,
        }
    }
    summary
}

fn parse_arg_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(raw) => {
            if let Ok(unquoted) = serde_json::from_str::<String>(raw) {
                Some(unquoted)
            } else {
                Some(raw.clone())
            }
        }
        serde_json::Value::Bool(flag) => Some(flag.to_string()),
        serde_json::Value::Number(num) => Some(num.to_string()),
        _ => None,
    }
}

fn parse_arg_bool(value: &serde_json::Value) -> Option<bool> {
    match value {
        serde_json::Value::Bool(flag) => Some(*flag),
        serde_json::Value::String(raw) => {
            let normalized = parse_arg_string(value)?;
            match normalized.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => {
                    let _ = raw;
                    None
                }
            }
        }
        _ => None,
    }
}

fn extract_background_task_id(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(BACKGROUND_TASK_PREFIX) {
            let task_id = rest.trim();
            if !task_id.is_empty() {
                return Some(task_id.to_string());
            }
        }
    }
    None
}

fn extract_task_description(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(TASK_DESCRIPTION_PREFIX) {
            let desc = rest.trim();
            if !desc.is_empty() {
                return Some(desc.to_string());
            }
        }
    }
    None
}

fn resolve_planner_call<'a>(
    last_planner: Option<&'a (Option<u64>, Vec<PlannerToolCall>)>,
    generic_step_index: Option<u64>,
    description: Option<&str>,
) -> Option<&'a PlannerToolCall> {
    let (planner_step_index, calls) = last_planner?;

    // Prefer exact step offset when available and compatible.
    if let (Some(planner_idx), Some(generic_idx)) = (*planner_step_index, generic_step_index) {
        if let Some(offset) = planner_idx
            .checked_add(1)
            .and_then(|base| generic_idx.checked_sub(base))
        {
            if let Some(call) = calls.get(offset as usize) {
                if call.is_background_capable() {
                    return Some(call);
                }
            }
        }
    }

    // Fallback: match by command line / timer description.
    if let Some(desc) = description {
        if let Some(call) = calls
            .iter()
            .find(|call| call.is_background_capable() && call.matches_description(desc))
        {
            return Some(call);
        }
    }

    // Fallback: unambiguous single background-capable tool call in the planner turn.
    let mut bg_calls = calls.iter().filter(|call| call.is_background_capable());
    let first = bg_calls.next()?;
    if bg_calls.next().is_none() {
        return Some(first);
    }

    None
}

fn apply_system_message_completions(
    content: &str,
    active_tasks: &mut HashMap<String, TrackedTask>,
) {
    if active_tasks.is_empty() {
        return;
    }

    let sender = extract_message_sender(content);
    let quoted_task_id = extract_terminal_task_id_from_body(content);
    let has_terminal_phrase = is_terminal_task_message(content);

    if let Some(task_id) = quoted_task_id {
        active_tasks.remove(&task_id);
        return;
    }

    if let Some(sender_id) = sender {
        let should_remove = active_tasks
            .get(&sender_id)
            .is_some_and(|task| task.is_one_shot_timer || has_terminal_phrase);
        if should_remove {
            active_tasks.remove(&sender_id);
        }
    }
}

fn extract_message_sender(content: &str) -> Option<String> {
    for line in content.lines() {
        let Some(pos) = line.find("sender=") else {
            continue;
        };
        let rest = &line[pos + "sender=".len()..];
        let sender = rest.split_whitespace().next().unwrap_or("");
        if !sender.is_empty() {
            return Some(sender.to_string());
        }
    }
    None
}

fn extract_terminal_task_id_from_body(content: &str) -> Option<String> {
    const PREFIX: &str = "Task id \"";
    let mut rest = content;
    while let Some(pos) = rest.find(PREFIX) {
        let after_prefix = &rest[pos + PREFIX.len()..];
        let Some(end_quote) = after_prefix.find('"') else {
            break;
        };
        let task_id = &after_prefix[..end_quote];
        let tail = after_prefix[end_quote + 1..].trim_start();
        if tail.starts_with("finished")
            || tail.starts_with("was canceled")
            || tail.starts_with("was cancelled")
            || tail.starts_with("failed")
        {
            return Some(task_id.to_string());
        }
        rest = &after_prefix[end_quote + 1..];
    }
    None
}

fn is_terminal_task_message(content: &str) -> bool {
    content.contains("finished with result:")
        || content.contains("was canceled with result:")
        || content.contains("was cancelled with result:")
        || content.contains("failed with result:")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::manifest::{DetectionExplain, MatchedRule};
    use std::io::Write;

    #[test]
    fn non_daemon_command_counts_as_active_work_until_system_message_finishes() {
        let running = concat!(
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"sleep 25\"","IsDaemon":"false","WaitMsBeforeAsync":"500"}}]}"#,
            "\n",
            r#"{"step_index":4,"type":"GENERIC","status":"RUNNING","content":"Created At: 2026-12-28T12:58:30-05:00\nTool is running as a background task with task id: conv-1/task-4\nTask Description: sleep 25\n"}"#,
            "\n",
        );
        let summary = summarize_agy_transcript_str(running);
        assert_eq!(summary.active_work_tasks, 1);
        assert_eq!(summary.active_daemon_tasks, 0);
        assert!(!summary.has_only_daemons());

        let finished = format!(
            "{running}{}\n",
            r#"{"step_index":6,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T17:58:55Z sender=conv-1/task-4 priority=MESSAGE_PRIORITY_HIGH content=Task id \"conv-1/task-4\" finished with result:\nDuration: 25s\n</SYSTEM_MESSAGE>"}"#
        );
        let summary = summarize_agy_transcript_str(&finished);
        assert_eq!(summary.active_work_tasks, 0);
        assert_eq!(summary.active_daemon_tasks, 0);
        assert!(!summary.has_only_daemons());
    }

    #[test]
    fn daemon_command_counts_as_daemon_only_and_clears_on_cancel() {
        let running = concat!(
            r#"{"step_index":9,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"python3 -m http.server 0\"","IsDaemon":"true","WaitMsBeforeAsync":"500"}}]}"#,
            "\n",
            r#"{"step_index":10,"type":"GENERIC","status":"RUNNING","content":"Created At: 2026-12-28T12:59:33-05:00\nTool is running as a background task with task id: conv-1/task-10\nTask Description: python3 -m http.server 0\n"}"#,
            "\n",
        );
        let summary = summarize_agy_transcript_str(running);
        assert_eq!(summary.active_work_tasks, 0);
        assert_eq!(summary.active_daemon_tasks, 1);
        assert!(summary.has_only_daemons());

        let canceled = format!(
            "{running}{}\n",
            r#"{"step_index":13,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-28T18:00:15Z sender=conv-1/task-10 priority=MESSAGE_PRIORITY_LOW content=Task id \"conv-1/task-10\" was canceled with result:\nTool execution was canceled\n</SYSTEM_MESSAGE>"}"#
        );
        let summary = summarize_agy_transcript_str(&canceled);
        assert_eq!(summary.active_daemon_tasks, 0);
        assert!(!summary.has_only_daemons());
    }

    #[test]
    fn parallel_daemon_and_non_daemon_tasks_stay_active_until_non_daemon_completes() {
        let transcript = concat!(
            r#"{"step_index":20,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"npm run dev\"","IsDaemon":true}},{"name":"run_command","args":{"CommandLine":"\"cargo test\"","IsDaemon":false}}]}"#,
            "\n",
            r#"{"step_index":21,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: conv-2/task-21\nTask Description: npm run dev\n"}"#,
            "\n",
            r#"{"step_index":22,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: conv-2/task-22\nTask Description: cargo test\n"}"#,
            "\n",
        );
        let both = summarize_agy_transcript_str(transcript);
        assert_eq!(both.active_daemon_tasks, 1);
        assert_eq!(both.active_work_tasks, 1);
        assert!(!both.has_only_daemons());

        // Timeout progress notification must NOT clear the active work task.
        let timeout_ping = format!(
            "{transcript}{}\n",
            r#"{"step_index":23,"type":"SYSTEM_MESSAGE","status":"DONE","content":"[Message] timestamp=x sender=conv-2/task-22 priority=MESSAGE_PRIORITY_HIGH content=Task id \"conv-2/task-22\" is still running after 60s."}"#
        );
        let still_both = summarize_agy_transcript_str(&timeout_ping);
        assert_eq!(still_both.active_work_tasks, 1);
        assert!(!still_both.has_only_daemons());

        // Once the non-daemon finishes, only the daemon remains.
        let after_test = format!(
            "{timeout_ping}{}\n",
            r#"{"step_index":24,"type":"SYSTEM_MESSAGE","status":"DONE","content":"[Message] timestamp=x sender=conv-2/task-22 priority=MESSAGE_PRIORITY_HIGH content=Task id \"conv-2/task-22\" finished with result:\nCommand exited with code 0."}"#
        );
        let only_daemon = summarize_agy_transcript_str(&after_test);
        assert_eq!(only_daemon.active_work_tasks, 0);
        assert_eq!(only_daemon.active_daemon_tasks, 1);
        assert!(only_daemon.has_only_daemons());
    }

    #[test]
    fn schedules_distinguish_one_shot_timers_from_daemon_crons_and_honor_kill() {
        let transcript = concat!(
            r#"{"step_index":30,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"schedule","args":{"DurationSeconds":"20","Prompt":"\"ping\""}},{"name":"schedule","args":{"CronExpression":"\"*/5 * * * *\"","IsDaemon":"true","Prompt":"\"poll\""}}]}"#,
            "\n",
            r#"{"step_index":31,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: conv-3/task-31\nTask Description: Timer: 20s, Prompt: ping\n"}"#,
            "\n",
            r#"{"step_index":32,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: conv-3/task-32\nTask Description: Cron: */5 * * * *, Prompt: poll\n"}"#,
            "\n",
        );
        let both = summarize_agy_transcript_str(transcript);
        assert_eq!(both.active_work_tasks, 1);
        assert_eq!(both.active_daemon_tasks, 1);
        assert!(!both.has_only_daemons());

        // One-shot timer fires -> completes; daemon cron fires -> remains active daemon.
        let after_ticks = format!(
            "{transcript}{}\n{}\n",
            r#"{"step_index":33,"type":"SYSTEM_MESSAGE","status":"DONE","content":"[Message] timestamp=x sender=conv-3/task-31 priority=MESSAGE_PRIORITY_HIGH content=ping"}"#,
            r#"{"step_index":34,"type":"SYSTEM_MESSAGE","status":"DONE","content":"[Message] timestamp=x sender=conv-3/task-32 priority=MESSAGE_PRIORITY_HIGH content=poll"}"#,
        );
        let after = summarize_agy_transcript_str(&after_ticks);
        assert_eq!(after.active_work_tasks, 0);
        assert_eq!(after.active_daemon_tasks, 1);
        assert!(after.has_only_daemons());

        // manage_task kill removes the cron; manage_task status does not.
        let after_status = format!(
            "{after_ticks}{}\n",
            r#"{"step_index":35,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"status\"","TaskId":"\"conv-3/task-32\""}}]}"#
        );
        assert_eq!(
            summarize_agy_transcript_str(&after_status).active_daemon_tasks,
            1
        );

        let after_kill = format!(
            "{after_status}{}\n",
            r#"{"step_index":36,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"conv-3/task-32\""}}]}"#
        );
        assert_eq!(
            summarize_agy_transcript_str(&after_kill).active_daemon_tasks,
            0
        );
    }

    #[test]
    fn done_generic_steps_quoting_task_text_do_not_create_phantom_tasks() {
        let transcript = concat!(
            r#"{"step_index":1,"type":"GENERIC","status":"DONE","content":"Showing lines 1-10\nTool is running as a background task with task id: fake/task-1\n"}"#,
            "\n",
        );
        let summary = summarize_agy_transcript_str(transcript);
        assert_eq!(summary, AgyTranscriptBackgroundSummary::default());
    }

    #[test]
    fn conversation_id_validation_blocks_path_traversal() {
        assert!(is_valid_conversation_id(
            "8ce763bd-e62f-4be6-9b90-9c9de60c8392"
        ));
        assert!(is_valid_conversation_id("conv_123"));
        assert!(!is_valid_conversation_id(""));
        assert!(!is_valid_conversation_id("../etc/passwd"));
        assert!(!is_valid_conversation_id("a/b"));
        assert!(!is_valid_conversation_id("a\\b"));
        assert!(!is_valid_conversation_id(".."));
        assert!(!is_valid_conversation_id(
            &"a".repeat(MAX_CONVERSATION_ID_LEN + 1)
        ));
    }

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir =
                std::env::temp_dir().join(format!("herdr-{label}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn refine_only_downgrades_background_tasks_rule_when_transcript_has_only_daemons() {
        let _env_guard = crate::integration::integration_env_lock();
        let temp = TestTempDir::new("agy-transcript");
        let session_id = "test-daemon-session-1";
        let log_dir = temp
            .path()
            .join("brain")
            .join(session_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let transcript_path = log_dir.join("transcript.jsonl");
        let daemon_line = concat!(
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"\"python3 -m http.server\"","IsDaemon":"true"}}]}"#,
            "\n",
            r#"{"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: test-daemon-session-1/task-2\nTask Description: python3 -m http.server\n"}"#,
            "\n",
        );
        std::fs::write(&transcript_path, daemon_line).unwrap();

        let previous = std::env::var_os(ANTIGRAVITY_CLI_DATA_DIR_ENV_VAR);
        std::env::set_var(ANTIGRAVITY_CLI_DATA_DIR_ENV_VAR, temp.path());

        let mut cache = AgyTranscriptCache::default();

        // background_tasks_working downgrades to Idle when only daemon is active.
        let mut detection = AgentDetection {
            state: AgentState::Working,
            skip_state_update: false,
            visible_idle: false,
            visible_blocker: false,
            visible_working: true,
        };
        refine_agy_detection(
            &mut detection,
            Some(AGY_BACKGROUND_TASKS_RULE_ID),
            Some(session_id),
            Some(&mut cache),
        );
        assert_eq!(detection.state, AgentState::Idle);
        assert!(!detection.visible_working);

        // Mid-turn rules (e.g. esc_cancel_footer_working) are NEVER downgraded even if a daemon is running.
        let mut mid_turn = AgentDetection {
            state: AgentState::Working,
            skip_state_update: false,
            visible_idle: false,
            visible_blocker: false,
            visible_working: true,
        };
        refine_agy_detection(
            &mut mid_turn,
            Some("esc_cancel_footer_working"),
            Some(session_id),
            Some(&mut cache),
        );
        assert_eq!(mid_turn.state, AgentState::Working);
        assert!(mid_turn.visible_working);

        // Explain path surfaces the daemon-only fallback reason.
        let mut explain = DetectionExplain {
            agent: Some("agy".to_string()),
            state: AgentState::Working,
            source: None,
            matched_rule: Some(MatchedRule {
                id: AGY_BACKGROUND_TASKS_RULE_ID.to_string(),
                priority: 90,
                region: "bottom_non_empty_lines(3)".to_string(),
                state: AgentState::Working,
            }),
            screen_detection_skipped: false,
            visible_idle: false,
            visible_blocker: false,
            visible_working: true,
            skip_state_update: false,
            skipped_update_reason: None,
            fallback_reason: None,
            evaluated_rules: Vec::new(),
            warning: None,
            manifest_version: None,
            cached_remote_version: None,
            local_override_shadowing_remote: false,
            remote_update_status: None,
            remote_update_error: None,
        };
        refine_agy_explain(&mut explain, Some(session_id), Some(&mut cache));
        assert_eq!(explain.state, AgentState::Idle);
        assert!(!explain.visible_working);
        assert_eq!(
            explain.fallback_reason.as_deref(),
            Some(AGY_DAEMON_ONLY_FALLBACK_REASON)
        );

        // Appending a non-daemon task invalidates cache and keeps Working.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript_path)
            .unwrap();
        writeln!(
            file,
            r#"{{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{{"name":"run_command","args":{{"CommandLine":"\"cargo build\"","IsDaemon":"false"}}}}]}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"step_index":4,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: test-daemon-session-1/task-4\nTask Description: cargo build\n"}}"#
        )
        .unwrap();
        drop(file);

        let mut working_again = AgentDetection {
            state: AgentState::Working,
            skip_state_update: false,
            visible_idle: false,
            visible_blocker: false,
            visible_working: true,
        };
        refine_agy_detection(
            &mut working_again,
            Some(AGY_BACKGROUND_TASKS_RULE_ID),
            Some(session_id),
            Some(&mut cache),
        );
        assert_eq!(working_again.state, AgentState::Working);
        assert!(working_again.visible_working);

        match previous {
            Some(val) => std::env::set_var(ANTIGRAVITY_CLI_DATA_DIR_ENV_VAR, val),
            None => std::env::remove_var(ANTIGRAVITY_CLI_DATA_DIR_ENV_VAR),
        }
    }

    #[test]
    fn deterministic_fuzz_transcript_parser_invariants() {
        // Seeded xorshift64* PRNG for deterministic, zero-dependency fuzzing.
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                self.0 = x;
                x.wrapping_mul(0x2545_F491_4F6C_DD1D)
            }
            fn range(&mut self, n: usize) -> usize {
                (self.next() as usize) % n
            }
        }

        let mut rng = Rng(0xA617_F022_C0DE_2026);
        for trial in 0..500 {
            let mut transcript = String::new();
            let mut expected_active: HashMap<String, (AgyBackgroundTaskKind, bool)> =
                HashMap::new();
            let mut step = 1u64;

            for _ in 0..25 {
                match rng.range(7) {
                    0 => {
                        // Start a clean non-daemon or daemon command.
                        let is_daemon = rng.range(2) == 0;
                        let task_id = format!("fuzz-{trial}/task-{}", step + 1);
                        let cmd = format!("cmd_{step}");
                        let daemon_repr = match rng.range(3) {
                            0 => format!("{is_daemon}"),
                            1 => format!("\"{is_daemon}\""),
                            _ => format!("\"\\\"{is_daemon}\\\"\""),
                        };
                        transcript.push_str(&format!(
                            "{{\"step_index\":{step},\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"CommandLine\":\"\\\"{cmd}\\\"\",\"IsDaemon\":{daemon_repr}}}}}]}}\n"
                        ));
                        step += 1;
                        transcript.push_str(&format!(
                            "{{\"step_index\":{step},\"type\":\"GENERIC\",\"status\":\"RUNNING\",\"content\":\"Created At: x\\nTool is running as a background task with task id: {task_id}\\nTask Description: {cmd}\\n\"}}\n"
                        ));
                        step += 1;
                        expected_active.insert(
                            task_id,
                            (
                                if is_daemon {
                                    AgyBackgroundTaskKind::Daemon
                                } else {
                                    AgyBackgroundTaskKind::ActiveWork
                                },
                                false,
                            ),
                        );
                    }
                    1 => {
                        // Finish a random active task if any.
                        if let Some(task_id) = expected_active.keys().next().cloned() {
                            let verb = match rng.range(3) {
                                0 => "finished with result:",
                                1 => "was canceled with result:",
                                _ => "failed with result:",
                            };
                            transcript.push_str(&format!(
                                "{{\"step_index\":{step},\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"[Message] timestamp=x sender={task_id} priority=MESSAGE_PRIORITY_HIGH content=Task id \\\"{task_id}\\\" {verb}\\nok\"}}\n"
                            ));
                            step += 1;
                            expected_active.remove(&task_id);
                        }
                    }
                    2 => {
                        // Kill a random active task via manage_task.
                        if let Some(task_id) = expected_active.keys().next().cloned() {
                            transcript.push_str(&format!(
                                "{{\"step_index\":{step},\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{{\"name\":\"manage_task\",\"args\":{{\"Action\":\"\\\"kill\\\"\",\"TaskId\":\"\\\"{task_id}\\\"\"}}}}]}}\n"
                            ));
                            step += 1;
                            expected_active.remove(&task_id);
                        }
                    }
                    3 => {
                        // Emit non-terminal timeout ping for an active command task (must NOT clear it).
                        if let Some(task_id) = expected_active
                            .iter()
                            .find(|(_, (_, is_timer))| !*is_timer)
                            .map(|(id, _)| id.clone())
                        {
                            transcript.push_str(&format!(
                                "{{\"step_index\":{step},\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"[Message] timestamp=x sender={task_id} priority=MESSAGE_PRIORITY_HIGH content=Task id \\\"{task_id}\\\" is still running\"}}\n"
                            ));
                            step += 1;
                        }
                    }
                    4 => {
                        // Inject malformed/truncated/garbage lines that must be safely ignored.
                        let garbage = match rng.range(5) {
                            0 => "{truncated json",
                            1 => "",
                            2 => "[]",
                            3 => {
                                r#"{"type":"GENERIC","status":"DONE","content":"Tool is running as a background task with task id: phantom/1"}"#
                            }
                            _ => r#"{"step_index":999,"type":"UNKNOWN","args":null}"#,
                        };
                        transcript.push_str(garbage);
                        transcript.push('\n');
                    }
                    5 => {
                        // One-shot timer start + optional immediate fire.
                        let task_id = format!("fuzz-{trial}/timer-{}", step + 1);
                        transcript.push_str(&format!(
                            "{{\"step_index\":{step},\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{{\"name\":\"schedule\",\"args\":{{\"DurationSeconds\":\"10\",\"Prompt\":\"\\\"wake\\\"\"}}}}]}}\n"
                        ));
                        step += 1;
                        transcript.push_str(&format!(
                            "{{\"step_index\":{step},\"type\":\"GENERIC\",\"status\":\"RUNNING\",\"content\":\"Created At: x\\nTool is running as a background task with task id: {task_id}\\nTask Description: Timer: 10s, Prompt: wake\\n\"}}\n"
                        ));
                        step += 1;
                        expected_active
                            .insert(task_id.clone(), (AgyBackgroundTaskKind::ActiveWork, true));
                        if rng.range(2) == 0 {
                            transcript.push_str(&format!(
                                "{{\"step_index\":{step},\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"[Message] timestamp=x sender={task_id} priority=MESSAGE_PRIORITY_HIGH content=wake\"}}\n"
                            ));
                            step += 1;
                            expected_active.remove(&task_id);
                        }
                    }
                    _ => {
                        // Status check via manage_task (must NOT remove task).
                        if let Some(task_id) = expected_active.keys().next().cloned() {
                            transcript.push_str(&format!(
                                "{{\"step_index\":{step},\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{{\"name\":\"manage_task\",\"args\":{{\"Action\":\"\\\"status\\\"\",\"TaskId\":\"\\\"{task_id}\\\"\"}}}}]}}\n"
                            ));
                            step += 1;
                        }
                    }
                }
            }

            let summary = summarize_agy_transcript_str(&transcript);
            let exp_work = expected_active
                .values()
                .filter(|(k, _)| *k == AgyBackgroundTaskKind::ActiveWork)
                .count();
            let exp_daemon = expected_active
                .values()
                .filter(|(k, _)| *k == AgyBackgroundTaskKind::Daemon)
                .count();
            assert_eq!(
                summary.active_work_tasks, exp_work,
                "trial {trial}: work count mismatch"
            );
            assert_eq!(
                summary.active_daemon_tasks, exp_daemon,
                "trial {trial}: daemon count mismatch"
            );
            assert_eq!(
                summary.has_only_daemons(),
                exp_work == 0 && exp_daemon > 0,
                "trial {trial}: has_only_daemons mismatch"
            );
        }
    }

    #[test]
    fn fuzz_adversarial_malformed_transcripts_never_panic() {
        let corpus = [
            "",
            "\0\0\0\n",
            "{\"type\":\"GENERIC\",\"status\":\"RUNNING\",\"content\":\"Tool is running as a background task with task id: \"}\n",
            "{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Task id \\\"unterminated\"}\n",
            "{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"sender=  \\nTask id \\\"\\\" finished\"}\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"step_index\":18446744073709551615,\"tool_calls\":[{\"name\":\"run_command\",\"args\":{\"IsDaemon\":[1,2,3],\"CommandLine\":null}}]}\n{\"type\":\"GENERIC\",\"step_index\":0,\"status\":\"RUNNING\",\"content\":\"Tool is running as a background task with task id: edge/overflow\"}\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[{\"name\":\"manage_task\",\"args\":{\"Action\":\"\\\"kill\\\"\",\"TaskId\":12345}}]}\n",
        ];
        for sample in corpus {
            let _ = summarize_agy_transcript_str(sample);
        }
        // Overflow/invalid IsDaemon must fail-safe to ActiveWork (never silently hide work).
        let overflow = summarize_agy_transcript_str(corpus[5]);
        assert_eq!(overflow.active_work_tasks, 1);
        assert_eq!(overflow.active_daemon_tasks, 0);
    }
}
