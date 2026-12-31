//! Small private outbox. Its only routing hint is a conversation ID and lane.
//! The locked worker slot and the conversation's own receipt are authoritative.
use super::*;
use std::collections::{BTreeMap, VecDeque};

fn outbox() -> PathBuf {
    registry::pons_home().join("threads/worker-returns")
}

pub(super) fn observe(id: &str, thread: &str, lane: &str) -> Result<(), String> {
    fs::create_dir_all(outbox()).map_err(|e| e.to_string())?;
    pons_platform::private::write(
        &outbox().join(fingerprint(id)),
        json!([thread, lane]).to_string(),
    )
    .map_err(|e| e.to_string())
}

// The caller owns the worker slot and has not yet attempted a spawn.
// A failed route must never count against the chat's pending worker limit.
pub(super) fn reserve(
    id: &str,
    thread: &str,
    lane: &str,
    save_receipt: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    observe(id, thread, lane)?;
    let result = save_receipt();
    if result.is_err() {
        let _ = fs::remove_file(outbox().join(fingerprint(id)));
    }
    result
}

fn route(path: &Path) -> Result<(String, String), String> {
    serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

fn owner(path: &Path) -> Result<(PathBuf, String, String), String> {
    let (thread, lane) = route(path)?;
    let base = registry::pons_home().join("threads");
    let records: Vec<Record> =
        serde_json::from_slice(&fs::read(base.join("catalog.json")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let record = &records[unique_owner(&records, &thread)?];
    if record.legacy_root.is_some() || record.pending_send.is_some() {
        return Err("return owner unavailable".into());
    }
    let root = record.root(&base);
    let repo = record.thread.repo.clone().ok_or("missing checkout")?;
    if !workspace(&root) || registered(&repo)? != repo || !has_checkout_marker(Path::new(&repo)) {
        return Err("checkout unavailable".into());
    }
    Ok((root, repo, lane))
}

// Process creation conclusively failed. No run exists to return a result.
pub(crate) fn abandon(id: &str) {
    let path = outbox().join(fingerprint(id));
    let Ok((root, _, lane)) = owner(&path) else {
        return;
    };
    // The spawning caller still owns the lane slot.
    if update(&root, |chat| {
        checked_state(&root)?;
        chat.state.worker_receipts.retain(|r| r.lane != lane);
        Ok(())
    })
    .is_ok()
    {
        let _ = fs::remove_file(path);
    }
}

/// The caller holds the worker slot, so its log cannot be replaced.
pub(crate) fn deliver(run: &agents::AgentRun) -> Result<(), String> {
    if !independent(run) || run.running {
        return Ok(());
    }
    let path = outbox().join(fingerprint(&run.id));
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let (root, repo, lane) = owner(&path)?;
    if run.lane != lane {
        return Err("worker lane changed".into());
    }
    let key = worker_identity(&root, run).ok_or("invalid worker identity")?;
    let owns = |state: &ChatState| {
        state.repo == root_string(&root)
            && run.repo == repo
            && state
                .worker_receipts
                .iter()
                .any(|r| r.lane == run.lane && r.identity == key)
    };
    if !owns(&checked_state(&root)?) {
        return Err("worker receipt unavailable".into());
    }
    // Lane reuse must finish delivery before moving the old worker log.
    commit(&root, &[completion(run, key, path)], ChatLock::Wait).map(|_| ())
}

struct Completion {
    identity: String,
    path: PathBuf,
    success: bool,
    text: String,
}

fn completion(run: &agents::AgentRun, identity: String, path: PathBuf) -> Completion {
    let status = match run.exit_code {
        Some(0) => "finished".to_string(),
        Some(code) => format!("exited with code {code}"),
        None => "stopped without a confirmed exit code".to_string(),
    };
    let mut text = format!("Worker {} {status}.", run.lane);
    if let Some(answer) = agents::worker_answer(run) {
        text.push('\n');
        text.extend(answer.chars().take(4000));
        if answer.chars().nth(4000).is_some() {
            text.push('…');
        }
    }
    Completion {
        identity,
        path,
        success: run.exit_code == Some(0),
        text,
    }
}

// Hold all selected slots through this one durable update. Replay can
// remove leftover files without repeating any already committed answers.
fn commit(root: &Path, results: &[Completion], mode: ChatLock) -> Result<Option<u64>, String> {
    let (_, entries) = update_with_lock(root, mode, |chat| {
        if chat.state.repo != root_string(root) {
            return Err("worker owner changed".into());
        }
        let mut pending = Vec::new();
        for result in results {
            let receipt = chat
                .state
                .worker_receipts
                .iter_mut()
                .find(|r| r.identity == result.identity)
                .ok_or("missing receipt")?;
            if !receipt.delivered {
                receipt.delivered = true;
                pending.push((receipt.group.clone(), result));
            }
        }
        // Do not reorder interleaved requests to make a larger summary.
        for batch in pending.chunk_by(|a, b| a.0 == b.0) {
            let count = batch.len();
            let failed = batch.iter().filter(|(_, result)| !result.success).count();
            let lines: Vec<_> = batch
                .iter()
                .map(|(_, result)| result.text.as_str())
                .collect();
            let heading = match (count, failed) {
                (1, _) => String::new(),
                (_, 0) => format!("{count} workers finished successfully.\n\n"),
                (_, 1) => format!("{count} worker results · 1 needs attention.\n\n"),
                _ => format!("{count} worker results · {failed} need attention.\n\n"),
            };
            let text = heading + &lines.join("\n\n");
            chat.push(None, None, ChatEntryKind::Notice { text });
            chat.new.last_mut().unwrap().worker_group = batch[0].0.clone();
        }
        Ok(())
    })?;
    for result in results {
        fs::remove_file(&result.path).map_err(|e| e.to_string())?;
    }
    Ok(entries.last().map(|entry| entry.seq))
}

/// Round-robin by conversation, independent of directory order or run count.
/// New arrivals wait behind owners already queued. A restart rebuilds from disk.
#[derive(Default)]
pub struct ReturnScheduler {
    pending: VecDeque<String>,
    notify: Option<fn(&str, &str, u64)>,
    // Hints from validated running launches in the last round only.
    exits: Vec<PathBuf>,
    // At most one per conversation in the last round. Never cache answers.
    busy_chats: Vec<PathBuf>,
}

// A probe never creates a lock or carries it into the next poll. Missing or
// unreadable files give no hint and leave recovery to the regular poll.
fn chat_available(path: &Path) -> Option<bool> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let lock = OpenOptions::new().write(true).open(path).ok()?;
    match lock.try_lock() {
        Ok(()) => Some(true),
        Err(std::fs::TryLockError::WouldBlock) => Some(false),
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

impl ReturnScheduler {
    /// Notify the host only after committing new transcript entries.
    pub fn with_notification(notify: fn(&str, &str, u64)) -> Self {
        Self {
            notify: Some(notify),
            ..Self::default()
        }
    }

    fn next(&mut self, mut groups: BTreeMap<String, Vec<PathBuf>>) -> Vec<Vec<PathBuf>> {
        let mut selected = Vec::new();
        self.pending.retain(|id| groups.contains_key(id));
        let known: std::collections::BTreeSet<_> = self.pending.iter().cloned().collect();
        self.pending
            .extend(groups.keys().filter(|id| !known.contains(*id)).cloned());
        for _ in 0..self.pending.len().min(8) {
            let id = self.pending.pop_front().unwrap();
            selected.push(groups.remove(&id).unwrap());
            self.pending.push_back(id);
        }
        selected
    }

    pub fn watching_exits(&self) -> bool {
        !self.exits.is_empty() || !self.busy_chats.is_empty()
    }

    /// Exits and unlocked chats are hints. The regular fair poll rechecks
    /// the launch, slot and receipt before it reads any worker output.
    pub fn poll_if_exited(&mut self) {
        if self
            .exits
            .iter()
            .any(|path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0))
            || self
                .busy_chats
                .iter()
                .any(|path| chat_available(path) == Some(true))
        {
            self.poll();
        }
    }

    pub fn poll(&mut self) {
        self.exits.clear();
        self.busy_chats.clear();
        let Ok(entries) = fs::read_dir(outbox()) else {
            return;
        };
        let mut groups = BTreeMap::<String, Vec<PathBuf>>::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok((thread, _)) = route(&path) {
                groups.entry(thread).or_default().push(path);
            }
        }
        for paths in self.next(groups) {
            let _ = deliver_ready(&paths, &mut self.exits, &mut self.busy_chats, self.notify);
        }
    }
}

fn deliver_ready(
    paths: &[PathBuf],
    exits: &mut Vec<PathBuf>,
    busy_chats: &mut Vec<PathBuf>,
    notify: Option<fn(&str, &str, u64)>,
) -> Result<(), String> {
    let (root, repo, _) = owner(&paths[0])?;
    let state = checked_state(&root)?;
    let mut locks = Vec::new();
    let mut results = Vec::new();
    for receipt in state.worker_receipts.iter().take(16).rev() {
        let Some(run) = agents::observed_run(&repo, &receipt.lane, |run| {
            run.repo == repo
                && run.lane == receipt.lane
                && independent(run)
                && paths.contains(&outbox().join(fingerprint(&run.id)))
                && worker_identity(&root, run).as_ref() == Some(&receipt.identity)
        }) else {
            continue;
        };
        if run.running {
            exits.push(Path::new(&run.log).with_extension("exit"));
            continue;
        }
        let Ok((lock, current)) = agents::lock_finished(&run) else {
            continue;
        };
        let path = outbox().join(fingerprint(&current.id));
        let Ok((assigned, project, lane)) = owner(&path) else {
            continue;
        };
        if assigned != root || project != repo || lane != current.lane {
            continue;
        }
        if results.is_empty() {
            // Avoid reading potentially large logs while the owner is busy.
            // The commit still takes the real lock if this probe races a writer.
            let chat_lock = chat_dir(&root).join("lock");
            if chat_available(&chat_lock) == Some(false) {
                busy_chats.push(chat_lock);
                return Ok(());
            }
        }
        locks.push(lock);
        results.push(completion(&current, receipt.identity.clone(), path));
    }
    if !results.is_empty() {
        // One busy conversation must not stall every other return. Keep
        // its outbox files for the next fair poll and release the slots.
        if let Some(seq) = commit(&root, &results, ChatLock::Try)?
            && let Some(notify) = notify
            && let Some(thread) = root.file_name().and_then(|id| id.to_str())
        {
            notify(&repo, thread, seq);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_chat_keeps_the_return_for_a_later_poll() {
        let _guard = super::super::super::tests::general_lock();
        let root = super::super::super::tests::temp_home().join(new_session_id());
        fs::create_dir_all(&root).unwrap();
        let results = [Completion {
            identity: new_session_id(),
            path: root.join("pending"),
            text: "worker answer".into(),
            success: true,
        }];
        fs::write(&results[0].path, "").unwrap();
        update(&root, |chat| {
            chat.state.worker_receipts.push(WorkerReceipt {
                group: None,
                lane: "fixture".into(),
                identity: results[0].identity.clone(),
                delivered: false,
            });
            Ok(())
        })
        .unwrap();
        let dir = chat_dir(&root);
        let lock = OpenOptions::new()
            .write(true)
            .open(dir.join("lock"))
            .unwrap();
        lock.lock().unwrap();
        // Bound the test even if a regression changes this to a blocking lock.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(3));
                drop(lock);
            });
            assert!(commit(&root, &results, ChatLock::Try).is_err());
            assert!(results[0].path.exists());
            assert!(!checked_state(&root).unwrap().worker_receipts[0].delivered);
            assert!(read_entries(&dir).is_empty());
            tx.send(()).unwrap();
        });
        commit(&root, &results, ChatLock::Try).unwrap();
        assert!(!results[0].path.exists());
        assert!(checked_state(&root).unwrap().worker_receipts[0].delivered);
        assert_eq!(read_entries(&dir).len(), 1);
    }

    #[test]
    fn a_mixed_summary_preserves_answers_and_excludes_replayed_results() {
        let _guard = super::super::super::tests::general_lock();
        let root = super::super::super::tests::temp_home().join(new_session_id());
        let results = ["already delivered", "check passed", "check failed"].map(|text| {
            let identity = new_session_id();
            let path = root.join(&identity);
            Completion {
                identity,
                path,
                text: text.into(),
                success: text != "check failed",
            }
        });
        fs::create_dir_all(&root).unwrap();
        update(&root, |chat| {
            for (i, item) in results.iter().enumerate() {
                chat.state.worker_receipts.push(WorkerReceipt {
                    group: None,
                    lane: i.to_string(),
                    identity: item.identity.clone(),
                    delivered: i == 0,
                });
            }
            Ok(())
        })
        .unwrap();
        for expected in [Some(1), None] {
            for result in &results {
                fs::write(&result.path, "").unwrap();
            }
            let cursor = commit(&root, &results, ChatLock::Try).unwrap();
            assert_eq!(cursor, expected);
        }
        let entries = read_entries(&chat_dir(&root));
        assert_eq!(entries.len(), 1);
        let ChatEntryKind::Notice { text } = &entries[0].entry else {
            panic!("expected a summary")
        };
        assert_eq!(
            text,
            "2 worker results · 1 needs attention.\n\ncheck passed\n\ncheck failed"
        );
        assert!(checked_state(&root).unwrap().queue.is_empty());
    }

    #[test]
    fn one_poll_keeps_distinct_requests_in_launch_order_across_replay() {
        let _guard = super::super::super::tests::general_lock();
        let root = super::super::super::tests::temp_home().join(new_session_id());
        fs::create_dir_all(&root).unwrap();
        let groups = [Some("a"), Some("a"), Some("b"), Some("a"), None];
        let mut results = Vec::new();
        update(&root, |chat| {
            for (index, group) in groups.iter().enumerate() {
                let identity = new_session_id();
                chat.state.worker_receipts.push(WorkerReceipt {
                    group: group.map(str::to_owned),
                    lane: index.to_string(),
                    identity: identity.clone(),
                    delivered: false,
                });
                results.push(Completion {
                    path: root.join(&identity),
                    identity,
                    success: index != 2,
                    text: format!("part {index}"),
                });
            }
            Ok(())
        })
        .unwrap();
        for _ in 0..2 {
            for item in &results {
                fs::write(&item.path, "").unwrap();
            }
            commit(&root, &results, ChatLock::Try).unwrap();
        }
        let entries = read_entries(&chat_dir(&root));
        let rows: Vec<_> = entries
            .iter()
            .map(|e| {
                let ChatEntryKind::Notice { text } = &e.entry else {
                    panic!("expected notice")
                };
                (e.worker_group.as_deref(), text.as_str())
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    Some("a"),
                    "2 workers finished successfully.\n\npart 0\n\npart 1"
                ),
                (Some("b"), "part 2"),
                (Some("a"), "part 3"),
                (None, "part 4")
            ]
        );
    }

    #[test]
    fn newcomers_and_busy_conversations_cannot_starve_waiting_owners() {
        let groups = |start| {
            (start..19)
                .map(|n| {
                    let id = format!("{n:02}");
                    (
                        id.clone(),
                        vec![PathBuf::from(id); if n == 1 { 16 } else { 1 }],
                    )
                })
                .collect()
        };
        let mut scheduler = ReturnScheduler::default();
        let first = scheduler.next(groups(1));
        assert_eq!(first.len(), 8);
        assert_eq!(first[0].len(), 16);
        let second = scheduler.next(groups(0));
        assert_eq!(second[0][0], PathBuf::from("09"));
        let third = scheduler.next(groups(0));
        assert_eq!(third[0][0], PathBuf::from("17"));
        assert!(!third.iter().any(|g| g[0] == Path::new("00")));
        assert!(
            scheduler
                .next(groups(0))
                .iter()
                .any(|g| g[0] == Path::new("00"))
        );
        assert_eq!(scheduler.next(groups(18)).len(), 1);
    }

    #[test]
    fn unavailable_route_cannot_consume_a_worker_slot() {
        let _guard = super::super::super::tests::general_lock();
        super::super::super::tests::temp_home();
        let id = new_session_id();
        let blocked = outbox().join(fingerprint(&id));
        fs::create_dir_all(&blocked).unwrap();
        let result = reserve(&id, "thread", "lane", || panic!("saved without a route"));
        assert!(result.is_err());
        fs::remove_dir(blocked).unwrap();
    }

    #[test]
    fn failed_receipt_save_removes_only_the_new_route() {
        let _guard = super::super::super::tests::general_lock();
        super::super::super::tests::temp_home();
        let other = new_session_id();
        let id = new_session_id();
        let previous = outbox().join(fingerprint(&other));
        let pending = outbox().join(fingerprint(&id));
        reserve(&other, "thread", "existing", || Ok(())).unwrap();
        let result = reserve(&id, "thread", "new", || {
            assert!(pending.exists());
            Err("save failed".into())
        });
        assert_eq!(result.unwrap_err(), "save failed");
        assert!(!pending.exists());
        assert!(previous.exists());
        fs::remove_file(previous).unwrap();
    }

    #[test]
    fn exit_wakeup_survives_replay_and_rejects_misdirected_outbox_entry() {
        let _guard = super::super::super::tests::general_lock();
        super::super::super::tests::temp_home();
        let tmp = tempfile::tempdir().unwrap();
        let project = pons_platform::paths::canonicalize(tmp.path()).unwrap();
        fs::create_dir(project.join(".git")).unwrap();
        let repo = registry::add(&project, Some("WorkerReturnFixture"))
            .unwrap()
            .path;
        let create = || {
            serve(Operation::Create {
                request_id: new_session_id(),
                repo: Some(repo.clone()),
                message: None,
            })
            .unwrap()["thread_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let first = create();
        let other = create();
        let root = registry::pons_home().join("threads").join(&first);
        let lane = "specific";
        let id = format!("thread-v1-{}", new_session_id());
        let file = agents::agents_dir().join(format!("{}.log", agents::key(&repo, lane)));
        fs::create_dir_all(agents::agents_dir()).unwrap();
        fs::write(
            &file,
            "private stderr\n{\"type\":\"result\",\"result\":\"verified answer\"}\n",
        )
        .unwrap();
        let run: agents::AgentRun = serde_json::from_value(json!({
            "repo":repo,"lane":lane,"lane_path":"private","agent":"claude","task":"private",
            "log":file,"pid":2147483646,"ended_at":2,"exit_code":0,"started_at":1,
            "id":id,"change_id":"original"
        }))
        .unwrap();
        agents::save_run(&run).unwrap();
        update(&root, |chat| {
            chat.state.worker_receipts.push(WorkerReceipt {
                group: None,
                lane: lane.into(),
                identity: worker_identity(&root, &run).unwrap(),
                delivered: false,
            });
            Ok(())
        })
        .unwrap();
        let pending = |thread_id: &str| {
            let view = serve(Operation::Open {
                thread_id: thread_id.into(),
                since: None,
            })
            .unwrap();
            let status = &view["log"]["status"];
            assert_eq!(status["running"], false);
            status.get("worker_result_pending").cloned()
        };
        assert_eq!(pending(&first), Some(json!(true)));
        assert_eq!(pending(&other), None);
        let entries = |thread_id: &str| {
            serve(Operation::Open {
                thread_id: thread_id.into(),
                since: None,
            })
            .unwrap()["log"]["entries"]
                .to_string()
        };
        observe(&id, &other, lane).unwrap();
        assert!(deliver(&run).is_err());
        assert!(!entries(&other).contains("verified answer"));
        // Simulate a running worker and an older wrapper that writes
        // the exit marker in place. Only a complete marker should wake
        // delivery, and changing the route must still invalidate it.
        let marker = file.with_extension("exit");
        let mut live = run.clone();
        live.pid = std::process::id();
        live.running = true;
        live.ended_at = None;
        live.exit_code = None;
        agents::save_run(&live).unwrap();
        observe(&id, &first, lane).unwrap();
        let mut scheduler = ReturnScheduler::default();
        assert!(!scheduler.watching_exits());
        scheduler.poll();
        assert!(scheduler.watching_exits());
        fs::write(&marker, "").unwrap();
        scheduler.poll_if_exited();
        assert!(scheduler.watching_exits());
        assert!(!entries(&first).contains("verified answer"));
        observe(&id, &other, lane).unwrap();
        fs::write(&marker, "0").unwrap();
        scheduler.poll_if_exited();
        assert!(!entries(&other).contains("verified answer"));
        assert!(!entries(&first).contains("verified answer"));
        fs::write(&marker, "").unwrap();
        observe(&id, &first, lane).unwrap();
        scheduler.poll();
        assert!(scheduler.watching_exits());
        let lock_path = chat_dir(&root).join("lock");
        let lock = OpenOptions::new().write(true).open(&lock_path).unwrap();
        lock.lock().unwrap();
        fs::write(&marker, "0").unwrap();
        scheduler.poll_if_exited();
        assert!(scheduler.exits.is_empty());
        assert_eq!(
            scheduler.busy_chats.as_slice(),
            std::slice::from_ref(&lock_path)
        );
        assert!(scheduler.watching_exits());
        // A changed destination must not cause another scan while locked,
        // and must invalidate the return as soon as the lock is released.
        observe(&id, &other, lane).unwrap();
        scheduler.poll_if_exited();
        assert_eq!(scheduler.busy_chats, [lock_path]);
        drop(lock);
        scheduler.poll_if_exited();
        assert!(!scheduler.watching_exits());
        assert!(!entries(&other).contains("verified answer"));
        assert!(!entries(&first).contains("verified answer"));
        observe(&id, &first, lane).unwrap();
        let lock = OpenOptions::new()
            .write(true)
            .open(chat_dir(&root).join("lock"))
            .unwrap();
        lock.lock().unwrap();
        scheduler.poll();
        assert!(scheduler.watching_exits());
        drop(lock);
        scheduler.poll_if_exited();
        assert!(!scheduler.watching_exits());
        assert!(entries(&first).contains("verified answer"));
        assert_eq!(pending(&first), None);
        fs::remove_file(marker).unwrap();
        agents::save_run(&run).unwrap();
        for _ in 0..2 {
            observe(&id, &first, lane).unwrap();
            deliver(&run).unwrap();
        }
        let log = entries(&first);
        assert_eq!(log.matches("verified answer").count(), 1);
        assert!(!log.contains("private stderr"));
        assert!(checked_state(&root).unwrap().queue.is_empty());
        registry::remove(&project).unwrap();
    }
}
