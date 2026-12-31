//! Pons events wake the main chat (#65).
//!
//! `ponsd` watches the registered repos for notifications (the same
//! [`Notification`]s the app and `/v1/events` get, see `pons_core::notify`)
//! and records verified running-task transitions as activity only.
//! The remaining notifications form one `event` message per batch, which
//! starts a turn like any other message (queued behind a running one, merged
//! with whatever else is queued).
//!
//! - **Only chats in use.** A repo whose chat was never used (no `chat.json`)
//!   is never woken, so turning Pons on doesn't start paid Claude Code turns.
//! - **Settings** per repo in `<chat dir>/events.json`: a master switch and
//!   one switch per [`NotifyKind`], all on by default. Independent of the OS
//!   notification switches in `notify.toml`.
//! - **Self-caused events are skipped.** The chat's actions are its tool
//!   calls (it runs as `agent:main-chat`, thread `pons:chat/<repo>`), all in
//!   its transcript. An event is the chat's own when a tool call that causes
//!   that kind of event, on the same lane, was in progress during the poll
//!   window that saw it (see [`caused_by_chat`]): landing, testing or syncing
//!   a lane, running the queue, editing a lane's files, stopping an agent.
//!   An agent the chat *started* finishing is not its own doing: that's the
//!   point of waking it.
//! - **No loops.** Since everything the chat does is filtered out, a turn
//!   started by events can't wake the chat with events it caused. As a
//!   backstop, after [`MAX_EVENT_CHAIN`] event messages in a row without a
//!   person's message, model wakeups pause until someone writes to the chat.

use std::collections::BTreeSet;
use std::path::Path;

use pons_core::notify::{KindSetting, Notification, NotifyKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::failures::{self, FailureChange, FailureFile, FailureSettings};
use super::{ChatEntry, ChatEntryKind, ChatSendOptions, ChatSent, chat_dir, lanes_dir, update};

/// Event messages in a row (no message from a person in between) after
/// which events stop waking the chat. `$PONS_CHAT_EVENT_CHAIN` overrides.
pub const MAX_EVENT_CHAIN: usize = 20;
/// Who event messages are from.
pub const EVENT_SENDER: &str = "pons";
/// How far back of the poll window a tool call still counts, for actions
/// that took effect just before the previous snapshot finished.
pub const ATTRIBUTION_SLACK_MS: i64 = 5_000;
/// How much of the end of the transcript is read to attribute events.
const TAIL_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EventsFile {
    #[serde(default = "yes")]
    enabled: bool,
    /// Kinds switched off. Unknown names are kept.
    #[serde(default)]
    off: BTreeSet<String>,
    /// Failure alerts (#244): failures inside a watched chat's running turn.
    #[serde(default, skip_serializing_if = "FailureFile::is_default")]
    failures: FailureFile,
}

fn yes() -> bool {
    true
}

impl Default for EventsFile {
    fn default() -> Self {
        Self {
            enabled: true,
            off: BTreeSet::new(),
            failures: FailureFile::default(),
        }
    }
}

/// `pons chat events`: the master switch and each kind's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatEventSettings {
    /// Whether Pons events wake this repo's chat at all.
    pub enabled: bool,
    pub kinds: Vec<KindSetting>,
    /// Failure alerts this chat gets as a watcher (#244).
    #[serde(default)]
    pub failures: FailureSettings,
}

impl ChatEventSettings {
    /// Whether an event of `kind` wakes the chat.
    pub fn wakes(&self, kind: NotifyKind) -> bool {
        self.enabled && self.kinds.iter().any(|k| k.kind == kind && k.enabled)
    }
}

fn settings_path(root: &Path) -> std::path::PathBuf {
    chat_dir(root).join("events.json")
}

fn read_file(root: &Path) -> EventsFile {
    std::fs::read_to_string(settings_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn view(file: &EventsFile) -> ChatEventSettings {
    ChatEventSettings {
        enabled: file.enabled,
        kinds: NotifyKind::DERIVED
            .into_iter()
            .map(|kind| KindSetting {
                kind,
                enabled: !file.off.contains(kind.as_str()),
                description: kind.description().to_owned(),
            })
            .collect(),
        failures: file.failures.view(),
    }
}

/// The repo's chat event settings (all on when never set).
pub fn settings(root: &Path) -> ChatEventSettings {
    view(&read_file(root))
}

fn parse_kinds(names: &[String]) -> Result<Vec<NotifyKind>, String> {
    let mut out = Vec::new();
    for name in names {
        if name.trim() == "all" {
            out.extend(NotifyKind::DERIVED);
        } else {
            let kind: NotifyKind = name.parse().map_err(|e: pons_core::ParseError| e.0)?;
            if !NotifyKind::DERIVED.contains(&kind) {
                return Err(format!(
                    "{kind} doesn't wake the chat (it comes from the chat)"
                ));
            }
            out.push(kind);
        }
    }
    Ok(out)
}

/// Change the settings: `on` sets the master switch, then `enable` and
/// `disable` switch kinds (`all` for every kind), and `failures` changes the
/// failure alerts. Returns the new settings.
pub fn set(
    root: &Path,
    on: Option<bool>,
    enable: &[String],
    disable: &[String],
    failures: &FailureChange,
) -> Result<ChatEventSettings, String> {
    let enable = parse_kinds(enable)?;
    let disable = parse_kinds(disable)?;
    let mut file = read_file(root);
    file.failures.apply(failures)?;
    if let Some(on) = on {
        file.enabled = on;
    }
    for kind in enable {
        file.off.remove(kind.as_str());
    }
    for kind in disable {
        file.off.insert(kind.as_str().to_owned());
    }
    let dir = chat_dir(root);
    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let path = settings_path(root);
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(&file).unwrap())
        .map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("writing {}: {e}", path.display()))?;
    Ok(view(&file))
}

/// Whether events may wake this repo's chat: it has been used and the
/// master switch is on.
pub fn wanted(root: &Path) -> bool {
    chat_dir(root).join("chat.json").exists() && read_file(root).enabled
}

/// The last part of the transcript (whole lines only).
fn tail_entries(root: &Path) -> Vec<ChatEntry> {
    read_tail(root).unwrap_or_default()
}

fn read_tail(root: &Path) -> std::io::Result<Vec<ChatEntry>> {
    use std::io::{Read, Seek, SeekFrom};
    let path = chat_dir(root).join("transcript.jsonl");
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let start = file.metadata()?.len().saturating_sub(TAIL_BYTES);
    let mut raw = Vec::new();
    file.seek(SeekFrom::Start(start))?;
    file.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let mut text: &str = &text;
    if start > 0 {
        text = text.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
    }
    let complete = match text.rfind('\n') {
        Some(i) => &text[..=i],
        None => "",
    };
    Ok(complete
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect())
}

/// The kinds of event a chat tool call can cause, and the lanes it acts on
/// (`None`: any lane, e.g. running the whole queue). Empty when it causes
/// none.
fn effects(root: &Path, name: &str, input: &Value) -> (Vec<NotifyKind>, Option<Vec<String>>) {
    use NotifyKind::*;
    let lane = || input["lane"].as_str().map(|l| vec![l.to_owned()]);
    let lanes = || {
        input["lanes"].as_array().map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
    };
    let tool = name.strip_prefix("mcp__pons__").unwrap_or(name);
    match tool {
        "pons_land" => (
            vec![Landed, ChecksFailed, LaneReady, ApprovalNeeded],
            lane(),
        ),
        "pons_set_land" => (vec![Landed, ChecksFailed, LaneReady, QueueFailed], None),
        "pons_queue_run" => (
            vec![Landed, ChecksFailed, LaneReady, QueueFailed],
            lanes().filter(|l| !l.is_empty()),
        ),
        "pons_queue_add" => (vec![QueueFailed], lanes()),
        "pons_test" => (vec![ChecksFailed, LaneReady], lane()),
        "pons_sync" => (
            vec![ChecksFailed, LaneReady, ApprovalNeeded, LanesOverlap],
            lane(),
        ),
        "pons_snapshot" | "pons_undo" => (vec![LaneReady, ApprovalNeeded, LanesOverlap], lane()),
        "pons_agent_stop" => (vec![AgentFinished], lane()),
        // Task changes the chat makes itself (#79); a worker finishing later
        // is not its doing.
        "pons_task_new" | "pons_task_split" | "pons_task_step" | "pons_task_retry"
        | "pons_task_land" | "pons_task_remove" => (vec![TaskStatus, Landed, AgentFinished], None),
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            let path = input["file_path"]
                .as_str()
                .or_else(|| input["notebook_path"].as_str())
                .unwrap_or_default();
            let lanes_dir = lanes_dir(root);
            let lane = Path::new(path)
                .strip_prefix(&lanes_dir)
                .ok()
                .and_then(|rest| rest.components().next())
                .map(|c| c.as_os_str().to_string_lossy().into_owned());
            match lane {
                Some(lane) => (
                    vec![LaneReady, ApprovalNeeded, LanesOverlap],
                    Some(vec![lane]),
                ),
                None => (Vec::new(), None),
            }
        }
        _ => (Vec::new(), None),
    }
}

/// A tool call the chat made: when its result came back (`None`: still
/// running) and what it can cause.
struct Action {
    end: Option<i64>,
    kinds: Vec<NotifyKind>,
    lanes: Option<Vec<String>>,
}

fn actions(root: &Path, entries: &[ChatEntry]) -> Vec<Action> {
    let mut out: Vec<(String, Action)> = Vec::new();
    for entry in entries {
        match &entry.entry {
            ChatEntryKind::ToolCall { id, name, input } => {
                let (kinds, lanes) = effects(root, name, input);
                if !kinds.is_empty() {
                    out.push((
                        id.clone(),
                        Action {
                            end: None,
                            kinds,
                            lanes,
                        },
                    ));
                }
            }
            ChatEntryKind::ToolResult { id, .. } => {
                if let Some((_, action)) = out.iter_mut().find(|(i, a)| i == id && a.end.is_none())
                {
                    action.end = Some(entry.ts);
                }
            }
            // A turn that ended took its unfinished calls with it.
            ChatEntryKind::TurnEnd { .. } => {
                for (_, action) in out.iter_mut().filter(|(_, a)| a.end.is_none()) {
                    action.end = Some(entry.ts);
                }
            }
            _ => {}
        }
    }
    out.into_iter().map(|(_, a)| a).collect()
}

fn caused(actions: &[Action], since_ms: i64, n: &Notification) -> bool {
    actions.iter().any(|a| {
        a.kinds.contains(&n.kind)
            && a.end.is_none_or(|end| end >= since_ms)
            && match (&a.lanes, &n.lane) {
                (None, _) | (_, None) => true,
                (Some(lanes), Some(lane)) => lanes.contains(lane),
            }
    })
}

/// Whether the chat itself caused `n`: one of its tool calls that can cause
/// this kind of event on this lane was in progress at or after `since_ms`
/// (unix ms; the start of the poll window, slack included).
pub fn caused_by_chat(root: &Path, since_ms: i64, n: &Notification) -> bool {
    caused(&actions(root, &tail_entries(root)), since_ms, n)
}

/// Recheck a single project's due batch against one fresh transcript tail.
/// Preserve each poll's own cutoff and keep the original batch for retries.
pub fn external_events(root: &Path, batch: &[(Notification, i64)]) -> Vec<Notification> {
    if batch.is_empty() {
        return Vec::new();
    }
    let recent = actions(root, &tail_entries(root));
    batch
        .iter()
        .filter(|(n, window)| !caused(&recent, window.saturating_sub(ATTRIBUTION_SLACK_MS), n))
        .map(|(n, _)| n.clone())
        .collect()
}

/// The events from one poll that should wake `root`'s chat: kinds switched
/// on, and not caused by the chat. `window_start` is when the previous poll
/// started (unix ms); [`ATTRIBUTION_SLACK_MS`] is taken off it.
pub fn select(root: &Path, events: Vec<Notification>, window_start: i64) -> Vec<Notification> {
    if events.is_empty() || !wanted(root) {
        return Vec::new();
    }
    let settings = settings(root);
    let events: Vec<Notification> = events
        .into_iter()
        .filter(|n| settings.wakes(n.kind))
        .collect();
    if events.is_empty() {
        return events;
    }
    let actions = actions(root, &tail_entries(root));
    let since = window_start - ATTRIBUTION_SLACK_MS;
    events
        .into_iter()
        .filter(|n| !caused(&actions, since, n))
        .collect()
}

/// One message for a batch of events, and failure alert lines (#244).
pub fn render(events: &[Notification], alerts: &[String]) -> String {
    let line = |n: &Notification| {
        let mut text = n.title.clone();
        if !n.body.trim().is_empty() {
            text.push_str(": ");
            text.push_str(n.body.trim());
        }
        text
    };
    let lines: Vec<String> = events
        .iter()
        .map(line)
        .chain(alerts.iter().map(|a| uppercase_first(a)))
        .collect();
    match lines.as_slice() {
        [one] => one.clone(),
        many => {
            let mut text = format!("{} things happened:", many.len());
            for l in many {
                text.push_str("\n- ");
                text.push_str(l);
            }
            text
        }
    }
}

fn uppercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn max_chain() -> usize {
    std::env::var("PONS_CHAT_EVENT_CHAIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(MAX_EVENT_CHAIN)
}

const PAUSED: &str = "Pons events paused";

/// A task is routine only while it is actually running. Never infer this
/// from keywords in a goal, failure, agent reply or user-supplied text.
const TASK_PROGRESS: &str = "task_progress";
const RECENT_TASKS: usize = 256;

fn running_task(
    root: &Path,
    n: &Notification,
    tasks: &std::collections::HashMap<String, crate::tasks::Task>,
) -> Option<String> {
    if n.kind != NotifyKind::TaskStatus || Path::new(&n.repo) != root {
        return None;
    }
    let id = n.title.strip_prefix("Task ")?.split_once(' ')?.0;
    let task = tasks.get(id)?;
    if task.id != id
        || task.lane != n.lane
        || task.goal.lines().next().unwrap_or_default() != n.body
    {
        return None;
    }
    let (transition, cursor) = running_transition(task)?;
    (n.title == format!("Task {id} {transition}")).then_some(cursor)
}

fn running_transition(task: &crate::tasks::Task) -> Option<(&'static str, String)> {
    if task.status != crate::tasks::TaskStatus::Running || task.reason.is_some() {
        return None;
    }
    let id = &task.id;
    // Match the exact notification shape in pons_core::notify::derive.
    // In particular a delayed failure for a previous attempt stays actionable.
    let transition = match task.step.as_deref()? {
        "subtasks" => "sub-tasks running",
        "coder" => "coder running",
        "tester" => "tester running",
        "reviewer" => "reviewer running",
        _ => return None,
    };
    let run = task
        .step_runs
        .last()
        .map(|s| s.run_id.as_str())
        .or_else(|| task.attempts.last()?.run_id.as_deref())
        .unwrap_or_default();
    Some((
        transition,
        format!(
            "{id}:{}:{}:{}:{transition}:{run}",
            task.created_at,
            task.updated_at,
            task.attempt()
        ),
    ))
}

/// Remove only independently verified housekeeping from inference. The
/// transcript and its bounded replay cursor are committed together. The
/// real queue keeps its order, including pending owner input and final
/// results. No activity entry consumes the event-chain budget.
fn record_progress(root: &Path, events: &mut Vec<Notification>) -> Result<(), String> {
    if !events.iter().any(|n| n.kind == NotifyKind::TaskStatus) {
        return Ok(());
    }
    // Leave the entire batch actionable if local evidence is unavailable.
    let Ok(tasks) = crate::tasks::task_snapshot(root) else {
        return Ok(());
    };
    let mut updates = Vec::new();
    let mut seen = BTreeSet::new();
    events.retain(|n| {
        if n.kind != NotifyKind::TaskStatus {
            return true;
        }
        let key = (
            n.repo.clone(),
            n.lane.clone(),
            n.title.clone(),
            n.body.clone(),
        );
        if seen.contains(&key) {
            return false;
        }
        let Some(cursor) = running_task(root, n, &tasks) else {
            return true;
        };
        seen.insert(key);
        updates.push((cursor, n.title.clone()));
        false
    });
    if updates.is_empty() {
        return Ok(());
    }
    // A replay of already committed entries needs no write. If there is
    // unfinished transcript work, let update repair it before deduplicating.
    let state = super::read_state(&chat_dir(root), root);
    fn known(state: &super::ChatState) -> BTreeSet<&String> {
        state.task_progress.iter().collect()
    }
    if state.unflushed.is_empty() {
        let recent = known(&state);
        if updates.iter().all(|(id, _)| recent.contains(id)) {
            return Ok(());
        }
    }
    update(root, |chat| {
        let recent = known(&chat.state);
        updates.retain(|(cursor, _)| !recent.contains(cursor));
        for (cursor, text) in updates {
            chat.state.task_progress.push_back(cursor);
            chat.push(
                None,
                None,
                ChatEntryKind::Event {
                    source: TASK_PROGRESS.into(),
                    text,
                },
            );
        }
        // Never evict the start of a live batch while recording its tail.
        // Above the history budget retain only the current transition of
        // each running task from the same verified project snapshot.
        let history = &mut chat.state.task_progress;
        if history.len() > RECENT_TASKS {
            let live: BTreeSet<_> = tasks
                .values()
                .filter_map(running_transition)
                .map(|(_, cursor)| cursor)
                .collect();
            history.retain(|cursor| live.contains(cursor));
        }
        Ok(())
    })?;
    Ok(())
}

pub(super) fn completion_key(n: &Notification) -> Option<String> {
    let id = n.completion_id.as_deref().filter(|id| !id.is_empty())?;
    if n.kind != NotifyKind::AgentFinished || n.lane.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    Some(super::threads::fingerprint(
        &serde_json::json!([n.repo, n.lane, id]).to_string(),
    ))
}

/// Record the latest delivery atomically. Keep every identity in that
/// batch until the next new completion, even when a restart replays
/// the outbox between the queue write and clearing the pending file.
pub(super) fn filter_replays<T>(
    state: &mut super::ChatState,
    events: &mut Vec<T>,
    key: impl Fn(&T) -> Option<String>,
) {
    const HISTORY: usize = 256;
    let recent = &mut state.recent_completions;
    let previous: BTreeSet<_> = recent.iter().collect();
    let mut batch = BTreeSet::new();
    let mut fresh = Vec::new();
    events.retain(|event| {
        let Some(key) = key(event) else { return true };
        if !batch.insert(key.clone()) || previous.contains(&key) {
            return false;
        }
        fresh.push(key);
        true
    });
    if fresh.is_empty() {
        return;
    }
    recent.extend(fresh);
    // Preserve FIFO history as well as older receipts that were present
    // in this mixed batch. A partial replay alone never shrinks the window.
    if recent.len() > HISTORY {
        let tail = recent.split_off(recent.len() - HISTORY);
        recent.retain(|id| batch.contains(id));
        recent.extend(tail);
    }
}

/// Hand a batch of events, and failure alerts from the repo's agents
/// (#244, lines from [`failures::render`]), to the chat as one `event`
/// message. Nothing happens when the chat no longer wants them, or (with a
/// notice, once) when too many event messages came in a row. The caller
/// starts a runner.
pub fn deliver(
    root: &Path,
    events: &[Notification],
    alerts: &[String],
) -> Result<Option<ChatSent>, String> {
    let settings = settings(root);
    let mut events: Vec<Notification> = events
        .iter()
        .filter(|n| settings.wakes(n.kind))
        .cloned()
        .collect();
    let alerts = if settings.failures.enabled {
        alerts
    } else {
        &[]
    };
    if !wanted(root) {
        return Ok(None);
    }
    if events.iter().any(|n| Path::new(&n.repo) != root) {
        return Err("event does not belong to this conversation's project".into());
    }
    record_progress(root, &mut events)?;
    if events.is_empty() && alerts.is_empty() {
        return Ok(None);
    }
    let (sent, _) = update(root, |chat| {
        // Keep replay detection and the transcript/queue write under one lock.
        // Workers can reuse a lane, title and exit code across distinct runs.
        filter_replays(&mut chat.state, &mut events, completion_key);
        if events.is_empty() && alerts.is_empty() {
            return Ok(None);
        }
        if chain_paused(root, chat) {
            chat.push(
                None,
                None,
                ChatEntryKind::Notice {
                    text: format!(
                        "Pons event while wakeups are paused: {}",
                        render(&events, alerts)
                    ),
                },
            );
            return Ok(None);
        }
        let mut kinds: BTreeSet<&str> = events.iter().map(|n| n.kind.as_str()).collect();
        if !alerts.is_empty() {
            kinds.insert(failures::KIND);
        }
        let options = ChatSendOptions {
            subscription: None,
            text: render(&events, alerts),
            from: Some(EVENT_SENDER.to_owned()),
            model: None,
            effort: None,
            attachments: Vec::new(),
            event: Some(kinds.into_iter().collect::<Vec<_>>().join(",")),
            general_relay: false,
            via: None,
        };
        if options.text.trim().is_empty() {
            return Err("the message is empty".into());
        }
        let grant = super::general::check_message(root, EVENT_SENDER, &options)?;
        super::selection::select(chat, root, &options, EVENT_SENDER)
            .and_then(|_| super::send_in(chat, &options, EVENT_SENDER, Vec::new()))
            .inspect_err(|_| super::general::give_back(grant))
            .map(Some)
    })?;
    Ok(sent.map(|(id, queued)| ChatSent {
        id,
        queued,
        status: super::status(root),
    }))
}

/// Recorded with the chat state, including entries awaiting transcript repair.
/// A long tool result or notice must not move the pause out of view.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct EventChain {
    count: usize,
    noticed: bool,
}

impl EventChain {
    pub(super) fn observe(&mut self, entry: &ChatEntryKind) {
        match entry {
            ChatEntryKind::User { .. } => *self = Self::default(),
            ChatEntryKind::Event { source, .. } if source != TASK_PROGRESS => {
                self.count = self.count.saturating_add(1);
            }
            ChatEntryKind::Notice { text } if text.starts_with(PAUSED) => self.noticed = true,
            _ => {}
        }
    }
}

/// Whether too many event messages came in a row (no message from a person
/// in between): then wakeups are suspended, with one notice.
/// Check after replay filtering inside the delivery update. Concurrent
/// batches must not each spend the same last wakeup.
pub(super) fn chain_paused(root: &Path, chat: &mut super::Chat) -> bool {
    if chat.state.event_chain.is_none() {
        // Seed old chats from the same bounded history as previous versions.
        // Retry transient read failures instead of persisting an empty count.
        let Ok(entries) = read_tail(root) else {
            return false;
        };
        let mut chain = EventChain::default();
        for entry in entries.iter().chain(&chat.new) {
            chain.observe(&entry.entry);
        }
        chat.state.event_chain = Some(chain);
    }
    let EventChain {
        count: chain,
        noticed,
    } = *chat.state.event_chain.as_ref().unwrap();
    if chain >= max_chain() {
        if !noticed {
            let text = format!(
                "{PAUSED}: {chain} event messages in a row without a message from a person. \
                 Send the chat a message to resume."
            );
            chat.push(None, None, ChatEntryKind::Notice { text });
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(seq: u64, ts: i64, entry: ChatEntryKind) -> ChatEntry {
        ChatEntry {
            worker_group: None,
            seq,
            ts,
            turn: Some(1),
            line: None,
            entry,
        }
    }

    fn note(kind: NotifyKind, lane: &str) -> Notification {
        Notification {
            completion_id: None,
            kind,
            repo: "/r".into(),
            repo_name: "r".into(),
            lane: Some(lane.into()),
            title: format!("{kind} {lane}"),
            body: String::new(),
        }
    }

    #[test]
    fn batch_recheck_keeps_poll_boundaries_and_delivery_order() {
        let root = super::super::tests::temp_home().join("attribution-burst");
        let dir = chat_dir(&root);
        std::fs::create_dir_all(&dir).unwrap();
        let mut transcript = String::new();
        for i in 1..=128 {
            let item = entry(
                i,
                100,
                ChatEntryKind::Notice {
                    text: "x".repeat(1024),
                },
            );
            transcript.push_str(&serde_json::to_string(&item).unwrap());
            transcript.push('\n');
        }
        let add = |kind, window| (note(kind, "fix"), window);
        let mut batch = vec![add(NotifyKind::Landed, 7000); 128];
        batch.extend([
            add(NotifyKind::Landed, 7001),
            (note(NotifyKind::ApprovalNeeded, "other"), 7000),
            add(NotifyKind::AgentFinished, 7000),
        ]);
        let path = dir.join("transcript.jsonl");
        std::fs::write(&path, &transcript).unwrap();
        assert_eq!(external_events(&root, &batch).len(), batch.len());
        for item in [
            entry(
                129,
                1000,
                ChatEntryKind::ToolCall {
                    id: "a".into(),
                    name: "pons_land".into(),
                    input: json!({"lane":"fix"}),
                },
            ),
            entry(
                130,
                2000,
                ChatEntryKind::ToolResult {
                    id: "a".into(),
                    name: None,
                    is_error: false,
                    text: String::new(),
                    truncated: false,
                },
            ),
        ] {
            transcript.push_str(&serde_json::to_string(&item).unwrap());
            transcript.push('\n');
        }
        std::fs::write(&path, transcript).unwrap();
        let start = std::time::Instant::now();
        let expected: Vec<_> = batch
            .iter()
            .filter(|(n, window)| !caused_by_chat(&root, window - ATTRIBUTION_SLACK_MS, n))
            .map(|(n, _)| n.title.clone())
            .collect();
        let baseline = start.elapsed();
        let start = std::time::Instant::now();
        let actual = external_events(&root, &batch);
        eprintln!(
            "131-event recheck: per-event {baseline:?}, batched {:?}",
            start.elapsed()
        );
        assert_eq!(
            expected,
            ["landed fix", "approval_needed other", "agent_finished fix"]
        );
        assert_eq!(
            actual.iter().map(|n| n.title.clone()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(batch.len(), 131);
    }

    #[test]
    fn attributes_events_to_the_chats_own_tool_calls() {
        let root = Path::new("/nonexistent/repo");
        let entries = vec![
            entry(
                1,
                1_000,
                ChatEntryKind::ToolCall {
                    id: "a".into(),
                    name: "mcp__pons__pons_land".into(),
                    input: json!({ "lane": "fix" }),
                },
            ),
            entry(
                2,
                2_000,
                ChatEntryKind::ToolResult {
                    id: "a".into(),
                    name: None,
                    is_error: false,
                    text: String::new(),
                    truncated: false,
                },
            ),
            entry(
                3,
                3_000,
                ChatEntryKind::ToolCall {
                    id: "b".into(),
                    name: "mcp__pons__pons_lanes".into(),
                    input: json!({}),
                },
            ),
        ];
        let actions = actions(root, &entries);
        assert_eq!(actions.len(), 1, "pons_lanes causes nothing");
        // Landing `fix` during the window: its landing is the chat's.
        assert!(caused(&actions, 1_500, &note(NotifyKind::Landed, "fix")));
        // Another lane, or a kind landing doesn't cause, isn't.
        assert!(!caused(&actions, 1_500, &note(NotifyKind::Landed, "other")));
        assert!(!caused(
            &actions,
            1_500,
            &note(NotifyKind::AgentFinished, "fix")
        ));
        // Finished before the window: not this poll's doing.
        assert!(!caused(&actions, 2_500, &note(NotifyKind::Landed, "fix")));
    }

    #[test]
    fn renders_one_event_or_a_list() {
        let mut a = note(NotifyKind::AgentFinished, "x");
        a.body = "claude finished".into();
        assert_eq!(
            render(std::slice::from_ref(&a), &[]),
            "agent_finished x: claude finished"
        );
        let b = note(NotifyKind::Landed, "y");
        assert_eq!(
            render(&[a, b], &[]),
            "2 things happened:\n- agent_finished x: claude finished\n- landed y"
        );
    }

    #[test]
    fn legacy_chain_counts_only_events_after_the_last_person() {
        use crate::chat;
        let home = chat::tests::temp_home();
        let root = home.join("upgrade-wakeup");
        let dir = chat_dir(&root);
        std::fs::create_dir_all(&dir).unwrap();
        let event = |source: &str| ChatEntryKind::Event {
            source: source.into(),
            text: "update".into(),
        };
        let entries = [
            entry(1, 0, event("landed")),
            entry(
                2,
                0,
                ChatEntryKind::Notice {
                    text: PAUSED.into(),
                },
            ),
            entry(
                3,
                0,
                ChatEntryKind::User {
                    from: "human:owner".into(),
                    text: "resume".into(),
                    attachments: vec![],
                    via: None,
                },
            ),
            entry(4, 0, event(TASK_PROGRESS)),
            entry(5, 0, event("agent_finished")),
        ];
        chat::append_entries(&dir, &entries).unwrap();
        update(&root, |chat| {
            chat.state.last_seq = 5;
            assert!(chat.state.event_chain.is_none());
            chat.push(None, None, event("approval_needed"));
            assert!(!chain_paused(&root, chat));
            Ok(())
        })
        .unwrap();
        let chain = chat::read_state(&dir, &root).event_chain.unwrap();
        assert_eq!(chain.count, 2);
        assert!(!chain.noticed);
    }

    #[test]
    fn wakeup_limit_survives_a_large_transcript_and_reopen() {
        use crate::chat;
        let home = chat::tests::temp_home();
        let root = home.join("large-wakeup");
        std::fs::create_dir_all(root.join(".pons")).unwrap();
        std::fs::write(root.join(".pons/config.toml"), "").unwrap();
        let root = pons_platform::paths::canonicalize(&root).unwrap();
        let check = || {
            update(&root, |chat| Ok(chain_paused(&root, chat)))
                .unwrap()
                .0
        };
        assert!(!check());
        update(&root, |chat| {
            for _ in 0..MAX_EVENT_CHAIN {
                chat.push(
                    None,
                    None,
                    ChatEntryKind::Event {
                        source: "landed".into(),
                        text: "Landed docs".into(),
                    },
                );
            }
            Ok(())
        })
        .unwrap();
        assert!(check());
        // Enough activity to move every event and the pause notice beyond
        // the legacy transcript tail. None of it comes from the owner.
        update(&root, |chat| {
            for _ in 0..1200 {
                chat.push(
                    None,
                    None,
                    ChatEntryKind::Notice {
                        text: "x".repeat(1024),
                    },
                );
            }
            Ok(())
        })
        .unwrap();
        chat::open(&root, Some(5)).unwrap();
        let start = std::time::Instant::now();
        let paused = (0..12).filter(|_| check()).count();
        eprintln!("twelve wakeup checks us {}", start.elapsed().as_micros());
        assert_eq!(paused, 12);
        let entries = chat::read_entries(&chat_dir(&root));
        assert_eq!(
            entries
                .iter()
                .filter(
                    |e| matches!(&e.entry, ChatEntryKind::Notice{text} if text.starts_with(PAUSED))
                )
                .count(),
            1
        );
        chat::reset(&root).unwrap();
        assert!(!check());
    }

    #[test]
    fn concurrent_batches_share_the_last_wakeup_and_replays_are_silent() {
        use crate::chat;
        let home = chat::tests::temp_home();
        let root = home.join("last-wakeup");
        std::fs::create_dir_all(root.join(".pons")).unwrap();
        std::fs::write(root.join(".pons/config.toml"), "").unwrap();
        let root = pons_platform::paths::canonicalize(&root).unwrap();
        chat::open(&root, None).unwrap();
        let mut n = note(NotifyKind::AgentFinished, "fix");
        n.repo = root.to_string_lossy().into_owned();
        for i in 1..MAX_EVENT_CHAIN {
            n.completion_id = Some(format!("run-{i}"));
            assert!(
                deliver(&root, std::slice::from_ref(&n), &[])
                    .unwrap()
                    .is_some()
            );
        }
        let gate = std::sync::Barrier::new(8);
        let queued = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let mut worker = n.clone();
                    worker.completion_id = Some(format!("worker-{i}"));
                    let (root, gate) = (&root, &gate);
                    scope.spawn(move || {
                        gate.wait();
                        deliver(root, &[worker], &[]).unwrap().is_some()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|&ok| ok)
                .count()
        });
        assert_eq!(queued, 1);
        let entries = tail_entries(&root);
        let notices = entries
            .iter()
            .filter_map(|e| match &e.entry {
                ChatEntryKind::Notice { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(notices.iter().filter(|s| s.starts_with(PAUSED)).count(), 1);
        assert_eq!(
            notices
                .iter()
                .filter(|s| s.starts_with("Pons event while"))
                .count(),
            7
        );
        assert!(
            deliver(&root, std::slice::from_ref(&n), &[])
                .unwrap()
                .is_none()
        );
        assert_eq!(tail_entries(&root).len(), entries.len());
        chat::send(
            &root,
            &ChatSendOptions {
                text: "Resume".into(),
                from: Some("human:owner".into()),
                ..Default::default()
            },
        )
        .unwrap();
        n.completion_id = Some("new-run".into());
        assert!(deliver(&root, &[n], &[]).unwrap().is_some());
    }

    #[test]
    fn wide_worker_batch_survives_reopen_without_an_extra_wakeup() {
        use crate::chat;
        let home = chat::tests::temp_home();
        let root = home.join("wide-worker-replay");
        std::fs::create_dir_all(root.join(".pons")).unwrap();
        std::fs::write(root.join(".pons/config.toml"), "").unwrap();
        let root = pons_platform::paths::canonicalize(&root).unwrap();
        chat::open(&root, None).unwrap();
        let worker = |i: usize| {
            let mut n = note(NotifyKind::AgentFinished, "x");
            n.repo = root.to_string_lossy().into_owned();
            n.completion_id = Some(format!("run-{i}"));
            n.title = format!("result {i}");
            n
        };
        let mut batch: Vec<_> = (0..320).map(worker).collect();
        batch.push(worker(0));
        let sent = deliver(&root, &batch, &[]).unwrap().unwrap();
        assert_eq!(sent.status.queue[0].text.matches("result ").count(), 320);
        chat::open(&root, None).unwrap();
        // A crash after queueing but before clearing the private outbox
        // can replay the whole batch, possibly in a different order.
        batch.reverse();
        let repeated = deliver(&root, &batch, &[]).unwrap();
        let duplicates = repeated.map_or(0, |sent| {
            sent.status
                .queue
                .last()
                .unwrap()
                .text
                .matches("result ")
                .count()
        });
        assert_eq!(duplicates, 0);
        assert!(deliver(&root, &batch[..80], &[]).unwrap().is_none());
        let mut unknown = worker(1);
        unknown.completion_id = None;
        unknown.title = "unknown".into();
        batch.push(worker(320));
        let identified = batch.len();
        batch.push(unknown);
        let next = deliver(&root, &batch, &["urgent".into()]).unwrap().unwrap();
        assert_eq!(next.status.queue.len(), 2);
        let text = &next.status.queue[1].text;
        assert_eq!(text.matches("result ").count(), 1);
        assert!(text.contains("result 320") && text.contains("unknown") && text.contains("Urgent"));
        assert!(deliver(&root, &batch[..identified], &[]).unwrap().is_none());
        deliver(&root, &[worker(321)], &[]).unwrap().unwrap();
        assert_eq!(
            chat::read_state(&chat_dir(&root), &root)
                .recent_completions
                .len(),
            256
        );
    }

    #[test]
    fn worker_replay_is_atomic_and_preserves_other_events() {
        use crate::chat;
        let home = chat::tests::temp_home();
        let root = home.join("worker-replay");
        std::fs::create_dir_all(root.join(".pons")).unwrap();
        std::fs::write(root.join(".pons/config.toml"), "").unwrap();
        let root = pons_platform::paths::canonicalize(&root).unwrap();
        chat::open(&root, None).unwrap();
        let mut n = note(NotifyKind::AgentFinished, "x");
        n.repo = root.to_string_lossy().into_owned();
        n.completion_id = Some("r1".into());
        let burst = vec![n.clone(); 128];
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| deliver(&root, &burst, &[]).unwrap().is_some()))
                .collect();
            assert_eq!(
                threads
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .filter(|&sent| sent)
                    .count(),
                1
            );
        });
        chat::open(&root, None).unwrap();
        n.body = "updated duration".into();
        assert!(
            deliver(&root, std::slice::from_ref(&n), &[])
                .unwrap()
                .is_none()
        );
        let mut next = n.clone();
        next.completion_id = Some("r2".into());
        next.body = "failed".into();
        let mut unknown = n.clone();
        unknown.completion_id = None;
        unknown.body = "unknown".into();
        let mut approval = n.clone();
        approval.kind = NotifyKind::ApprovalNeeded;
        approval.title = "Approval needed".into();
        approval.body.clear();
        let sent = deliver(&root, &[n, next, unknown, approval], &[])
            .unwrap()
            .unwrap();
        let queue = sent.status.queue;
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].text, "agent_finished x");
        assert!(!queue[1].text.contains("updated duration"));
        for cue in ["failed", "unknown", "Approval needed"] {
            assert!(queue[1].text.contains(cue));
        }
    }

    #[test]
    fn distinct_task_burst_refreshes_between_deliveries() {
        use crate::chat;
        let home = chat::tests::temp_home();
        let root = home.join("distinct-burst");
        std::fs::create_dir_all(root.join(".pons")).unwrap();
        std::fs::write(root.join(".pons/config.toml"), "").unwrap();
        let root = pons_platform::paths::canonicalize(&root).unwrap();
        let tasks = home.join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let key = crate::agents::key(&root.to_string_lossy(), "tasks");
        let file = tasks.join(format!("{key}.json"));
        let mut rows = Vec::new();
        let mut batch = Vec::new();
        for i in 1..=128 {
            rows.push(json!({
                "id":format!("t{i}"),"goal":"Review changes","layer":1,"kind":"root","lane":"x",
                "max_attempts":2,"status":"running","step":"reviewer","created_by":"human:owner",
                "created_at":42,"updated_at":100
            }));
            let mut n = note(NotifyKind::TaskStatus, "x");
            n.repo = root.to_string_lossy().into_owned();
            n.title = format!("Task t{i} reviewer running");
            n.body = "Review changes".into();
            batch.push(n);
        }
        let save = |rows: &[serde_json::Value]| {
            std::fs::write(&file, json!({"tasks":rows}).to_string()).unwrap()
        };
        save(&rows);
        chat::open(&root, None).unwrap();
        let owner = chat::send(
            &root,
            &ChatSendOptions {
                text: "Quick update".into(),
                from: Some("human:owner".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let start = std::time::Instant::now();
        for i in 1..=128 {
            crate::tasks::task_get(&root, &format!("t{i}")).unwrap();
        }
        let reads = start.elapsed();
        let start = std::time::Instant::now();
        assert!(deliver(&root, &batch, &[]).unwrap().is_none());
        eprintln!(
            "distinct burst old reads {reads:?} full delivery {:?}",
            start.elapsed()
        );
        chat::open(&root, None).unwrap();
        assert!(deliver(&root, &batch, &[]).unwrap().is_none());
        assert_eq!(
            chat::read_entries(&chat_dir(&root))
                .iter()
                .filter(
                    |e| matches!(&e.entry,ChatEntryKind::Event{source,..} if source==TASK_PROGRESS)
                )
                .count(),
            128
        );
        // A wide project can have more live tasks than the recent history.
        // Reconnect with a partial replay first, then the full snapshot.
        let width = RECENT_TASKS + 64;
        for i in rows.len() + 1..=width {
            let mut task = rows[0].clone();
            task["id"] = json!(format!("t{i}"));
            rows.push(task);
            let mut event = batch[0].clone();
            event.title = format!("Task t{i} reviewer running");
            batch.push(event);
        }
        save(&rows);
        assert!(deliver(&root, &batch, &[]).unwrap().is_none());
        chat::open(&root, None).unwrap();
        let activity = || {
            chat::read_entries(&chat_dir(&root))
                .iter()
                .filter(|entry| matches!(&entry.entry, ChatEntryKind::Event {source, ..} if source == TASK_PROGRESS))
                .count()
        };
        assert_eq!(activity(), width);
        assert!(deliver(&root, &batch[..64], &[]).unwrap().is_none());
        assert!(deliver(&root, &batch, &[]).unwrap().is_none());
        assert_eq!(activity(), width);
        rows[0]["step_runs"] =
            json!([{"run_id":"next","started_at":101,"lane":"x","role":"reviewer"}]);
        save(&rows);
        assert!(deliver(&root, &batch, &[]).unwrap().is_none());
        assert_eq!(activity(), width + 1);
        assert_eq!(
            chat::read_state(&chat_dir(&root), &root)
                .task_progress
                .len(),
            width
        );
        rows[0]["status"] = json!("failed");
        save(&rows);
        let sent = deliver(&root, &batch, &[]).unwrap().unwrap();
        assert_eq!(sent.status.queue.len(), 2);
        assert_eq!(sent.status.queue[0].id, owner.id);
        rows.push(rows[1].clone());
        save(&rows);
        let mut ambiguous = vec![batch[1].clone()];
        record_progress(&root, &mut ambiguous).unwrap();
        assert_eq!(ambiguous.len(), 1);
    }

    #[test]
    fn routine_bursts_leave_the_owner_first_and_preserve_actionable_work() {
        use crate::chat;
        let home = chat::tests::temp_home();
        let root = home.join("routine-burst");
        let other = home.join("unrelated-thread");
        std::fs::create_dir_all(root.join(".pons")).unwrap();
        std::fs::write(root.join(".pons/config.toml"), "").unwrap();
        let root = pons_platform::paths::canonicalize(&root).unwrap();
        let tasks = home.join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let key = crate::agents::key(&root.to_string_lossy(), "tasks");
        std::fs::write(
            tasks.join(format!("{key}.json")),
            json!({"tasks":[{
                "id":"t1","goal":"Review changes","layer":1,"kind":"root","lane":"x",
                "max_attempts":2,"status":"running","step":"reviewer","created_by":"human:owner",
                "created_at":42,"updated_at":100,
                "step_runs":[{"run_id":"r1","started_at":100,"lane":"x","role":"reviewer"}]
            }]})
            .to_string(),
        )
        .unwrap();
        chat::open(&root, None).unwrap();
        chat::open(&other, None).unwrap();
        let mut n = note(NotifyKind::TaskStatus, "x");
        n.repo = root.to_string_lossy().into_owned();
        n.title = "Task t1 reviewer running".into();
        n.body = "Review changes".into();
        assert!(
            deliver(&root, &vec![n.clone(); 128], &[])
                .unwrap()
                .is_none()
        );
        // Repeat after reopening the persisted chat.
        chat::open(&root, None).unwrap();
        assert!(
            deliver(&root, std::slice::from_ref(&n), &[])
                .unwrap()
                .is_none()
        );
        let entries = chat::read_entries(&chat_dir(&root));
        assert_eq!(entries.len(), 1);
        assert!(
            matches!(&entries[0].entry,ChatEntryKind::Event{source,..} if source==TASK_PROGRESS)
        );
        assert!(chat::status(&root).queue.is_empty());
        assert!(deliver(&other, std::slice::from_ref(&n), &[]).is_err());
        assert!(chat::read_entries(&chat_dir(&other)).is_empty());
        let owner = chat::send(
            &root,
            &ChatSendOptions {
                text: "Quick update".into(),
                from: Some("human:owner".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut failed = n.clone();
        failed.title = "Task t1 failed".into();
        let mut unknown = n.clone();
        unknown.title = "Task t1 unusual transition".into();
        let mut urgent = n.clone();
        urgent.kind = NotifyKind::ApprovalNeeded;
        urgent.title = "Approval needed".into();
        let mut done = n.clone();
        done.title = "Task t1 done".into();
        let sent = deliver(&root, &[n, failed, urgent, unknown, done], &[])
            .unwrap()
            .unwrap();
        let queue = &sent.status.queue;
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].id, owner.id);
        for cue in ["failed", "Approval needed", "unusual transition", "done"] {
            assert!(queue[1].text.contains(cue));
        }
        assert!(!queue[1].text.contains("reviewer running"));
    }

    #[test]
    fn settings_switch_kinds_and_the_master() {
        let mut file = EventsFile::default();
        assert!(view(&file).wakes(NotifyKind::Landed));
        file.off.insert("landed".into());
        assert!(!view(&file).wakes(NotifyKind::Landed));
        assert!(view(&file).wakes(NotifyKind::AgentFinished));
        file.enabled = false;
        assert!(!view(&file).wakes(NotifyKind::AgentFinished));
        assert!(parse_kinds(&["bogus".into()]).is_err());
        assert_eq!(
            parse_kinds(&["all".into()]).unwrap().len(),
            NotifyKind::DERIVED.len()
        );
    }
}
