//! A process-wide event feed: what the daemon did, for `GET /v1/events`.
//!
//! Events are JSON objects with a `type` (`request`, `snapshot`, `chat`,
//! `notification`) and a `ts`
//! (unix seconds). Nobody listening is the normal case, so sending never
//! blocks or fails.

use std::sync::OnceLock;

use serde_json::Value;
use tokio::sync::broadcast;

static EVENTS: OnceLock<broadcast::Sender<String>> = OnceLock::new();

fn sender() -> &'static broadcast::Sender<String> {
    EVENTS.get_or_init(|| broadcast::channel(256).0)
}

pub fn emit(mut event: Value) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    event["ts"] = ts.into();
    crate::push::observe(&event);
    crate::chat_events::observe(&event);
    let _ = sender().send(event.to_string());
}

// Keep private conversation hints off the general event feed and push paths.
#[derive(Clone)]
pub struct WorkerReturn {
    pub repo: String,
    pub thread: String,
    pub seq: u64,
}

fn worker_sender() -> &'static broadcast::Sender<WorkerReturn> {
    static RETURNS: OnceLock<broadcast::Sender<WorkerReturn>> = OnceLock::new();
    RETURNS.get_or_init(|| broadcast::channel(64).0)
}

pub fn worker_returns() -> broadcast::Receiver<WorkerReturn> {
    worker_sender().subscribe()
}

fn worker_return(repo: &str, thread: &str, seq: u64) {
    let _ = worker_sender().send(WorkerReturn {
        repo: repo.into(),
        thread: thread.into(),
        seq,
    });
}

pub fn subscribe() -> broadcast::Receiver<String> {
    sender().subscribe()
}

/// Whether anyone is listening (an open `/v1/events` stream).
pub fn has_subscribers() -> bool {
    sender().receiver_count() > 0
}

// Follow the same blocking-pool boundary as worker completions. Keep
// one owner of the pending batches and await it before the next poll.
async fn flush_notifications(
    mut chats: crate::chat_events::Batcher,
    daemon: &crate::Daemon,
    prepare: impl FnOnce(&mut crate::chat_events::Batcher) + Send + 'static,
) -> crate::chat_events::Batcher {
    let daemon = daemon.clone();
    tokio::task::spawn_blocking(move || {
        prepare(&mut chats);
        chats.flush_due(&daemon);
        chats
    })
    .await
    .expect("notification delivery panicked")
}

/// While someone listens to `/v1/events`, a phone wants pushes
/// ([`crate::push`]), or a repo's main chat wants Pons events, poll the registered repos for notifications
/// (`pons_api::NotifyWatcher`). Listeners get each one `pons notify` lets
/// through as `{"type": "notification", ...}`; chats get theirs through
/// [`crate::chat_events`]. With nobody interested the watcher is reset, so a
/// new listener never gets a backlog.
pub async fn watch_notifications(interval: std::time::Duration, daemon: crate::Daemon) {
    let mut watcher = pons_api::NotifyWatcher::new();
    let mut chats = crate::chat_events::Batcher::from_env();
    // When the previous poll started (unix ms), for attributing events to
    // the chat; `None` after a reset (the next poll only records).
    let mut prev_start: Option<i64> = None;
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let deadline = chats.deadline();
        tokio::select! {
            _ = tick.tick() => {}
            _ = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => {
                chats = flush_notifications(chats, &daemon, |_| {}).await;
                continue;
            }
        }
        let listening = has_subscribers();
        let (pending, pushing, chat_repos, interested) = tokio::task::spawn_blocking(move || {
            chats.take_observed();
            let pushing = crate::push::has_devices();
            let repos = crate::chat_events::Batcher::wanted_repos();
            let interested =
                listening || pushing || !repos.is_empty() || crate::chat_events::general_wants();
            if interested {
                chats.follow_agents(&repos);
            }
            (chats, pushing, repos, interested)
        })
        .await
        .expect("notification discovery panicked");
        if !interested {
            chats = flush_notifications(pending, &daemon, |_| {}).await;
            watcher.reset();
            prev_start = None;
            continue;
        }
        let started = now_ms();
        let all: Vec<_> = watcher
            .poll_all()
            .await
            .into_iter()
            // The file-only watcher owns completion delivery, including OS
            // notifications and General. Never emit a second, late copy here.
            .filter(|n| n.kind != pons_core::notify::NotifyKind::AgentFinished)
            .collect();
        chats = flush_notifications(pending, &daemon, move |chats| {
            if listening {
                let shown = match pons_core::notify::read_settings() {
                    Ok(settings) => settings.filter(all.clone()),
                    Err(_) => all.clone(),
                };
                for notification in shown {
                    let mut event = serde_json::to_value(&notification).unwrap_or_default();
                    event["type"] = "notification".into();
                    emit(event);
                }
            }
            if pushing {
                // `push::notify` applies the same switches.
                for notification in &all {
                    crate::push::notify(notification.clone());
                }
            }
            if let Some(window) = prev_start {
                chats.add(&chat_repos, &all, window);
            }
        })
        .await;
        prev_start = Some(started);
    }
}

/// Agent exits must be observed and delivered independently of repository
/// actors, failure-log ingestion, and the full notification poll. Idle chats
/// count as interested too. File reads run off the async executor.
pub async fn watch_agent_notifications(interval: std::time::Duration, daemon: crate::Daemon) {
    let mut watcher = pons_api::AgentNotifyWatcher::default();
    let mut returns = pons_api::chat::threads::ReturnScheduler::with_notification(worker_return);
    let mut chats = tokio::task::spawn_blocking(crate::chat_events::Batcher::for_agents)
        .await
        .expect("worker batch recovery panicked");
    let mut previous = now_ms();
    let mut tick = tokio::time::interval(interval.min(std::time::Duration::from_secs(1)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let deadline = chats.deadline();
        let poll = tokio::select! {
            _ = tick.tick() => true,
            // Avoid running the repository watcher or scanning the
            // entire outbox more often while a worker is just busy.
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)),
                if returns.watching_exits() => {
                returns = tokio::task::spawn_blocking(move || {
                    returns.poll_if_exited();
                    returns
                }).await.expect("worker exit check panicked");
                continue;
            }
            _ = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => false,
        };
        let daemon = daemon.clone();
        (watcher, chats, previous, returns) = tokio::task::spawn_blocking(move || {
            let started = if poll { now_ms() } else { previous };
            if poll {
                returns.poll();
                let listening = has_subscribers();
                let pushing = crate::push::has_devices();
                let repos = crate::chat_events::Batcher::wanted_repos();
                let general = crate::chat_events::general_wants();
                if !listening && !pushing && repos.is_empty() && !general {
                    watcher.reset();
                } else {
                    let all = watcher.poll();
                    if listening {
                        let shown = pons_core::notify::read_settings()
                            .map(|settings| settings.filter(all.clone()))
                            .unwrap_or_else(|_| all.clone());
                        for notification in shown {
                            let mut event = serde_json::to_value(&notification).unwrap_or_default();
                            event["type"] = "notification".into();
                            emit(event);
                        }
                    }
                    if pushing {
                        for notification in &all {
                            crate::push::notify(notification.clone());
                        }
                    }
                    chats.add(&repos, &all, previous);
                }
                chats.reconcile_workers(&watcher, &repos, started);
            }
            chats.flush_due(&daemon);
            (watcher, chats, started, returns)
        })
        .await
        .expect("agent notification watcher panicked");
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Heartbeats are status events, never periodic chat messages. Keep this
/// independent of notification subscribers: the waiting chat may be closed
/// in every client and must still hear a stall once.
pub async fn watch_progress(daemon: crate::Daemon) {
    // Chats that showed progress last tick: one more status event after
    // their work ends clears the line; idle chats get no periodic events.
    let mut shown = std::collections::BTreeSet::<std::path::PathBuf>::new();
    loop {
        let refresh = pons_api::progress::settings().refresh_secs;
        let runtime = tokio::runtime::Handle::current();
        let daemon = daemon.clone();
        let before = std::mem::take(&mut shown);
        shown = tokio::task::spawn_blocking(move || {
            let mut now_shown = std::collections::BTreeSet::new();
            let mut roots: Vec<std::path::PathBuf> = pons_api::registered_repos()
                .unwrap_or_default()
                .into_iter()
                .map(|r| r.path.into())
                .collect();
            roots.push(pons_api::chat::general::dir());
            for root in roots {
                let root = pons_platform::paths::canonicalize(&root).unwrap_or(root);
                if !pons_api::chat::chat_dir(&root).join("chat.json").exists() {
                    continue;
                }
                let polled = pons_api::progress::poll(&root).unwrap_or_else(|e| {
                    crate::log(&format!("progress for {}: {e}", root.display()));
                    Default::default()
                });
                let changed = !polled.entries.is_empty();
                for entry in polled.entries {
                    emit(serde_json::json!({ "type": "chat", "event": "entry", "repo": root, "entry": entry }));
                }
                if polled.wake {
                    daemon.ensure_chat_runner(&runtime, &root);
                }
                // Idle chats (the common case) cost one cheap check and no event.
                if polled.pending || changed || before.contains(&root) {
                    emit(serde_json::json!({
                        "type": "chat", "event": "status", "repo": root,
                        "status": pons_api::chat::status(&root),
                    }));
                }
                if polled.pending {
                    now_shown.insert(root);
                }
            }
            now_shown
        })
        .await
        .unwrap_or_default();
        tokio::time::sleep(std::time::Duration::from_secs(u64::from(refresh))).await;
    }
}

#[cfg(test)]
mod scheduling {
    use super::*;
    use pons_api::chat;
    use pons_core::notify::{Notification, NotifyKind};
    use serde_json::json;
    use std::time::{Duration, Instant};

    // A one-thread executor exposes synchronous waits even on a many-core host.
    #[tokio::test(flavor = "current_thread")]
    async fn owner_input_during_project_burst() {
        const CHILD: &str = "PONS_TEST_EVENT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let tmp = tempfile::tempdir().unwrap();
            let status = pons_testkit::command(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "events::scheduling::owner_input_during_project_burst",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PONS_HOME", tmp.path().join("home"))
                .env("PONS_CHAT_EVENT_BATCH_MS", "0")
                .current_dir(tmp.path())
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let root = std::env::current_dir().unwrap().join("project");
        let other = root.with_file_name("casual");
        std::fs::create_dir_all(root.join(".pons")).unwrap();
        std::fs::write(root.join(".pons/config.toml"), "").unwrap();
        std::fs::create_dir(&other).unwrap();
        let root = pons_platform::paths::canonicalize(&root).unwrap();
        chat::open(&root, None).unwrap();
        chat::open(&other, None).unwrap();
        let dir = chat::chat_dir(&root);
        let key = dir
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches("-main");
        let tasks = pons_core::registry::pons_home().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        std::fs::write(
            tasks.join(format!("{key}-tasks.json")),
            json!({"tasks":[{
                "id":"t1","goal":"Check project","layer":1,"kind":"root","lane":"fix",
                "max_attempts":2,"status":"running","step":"tester","created_by":"human:owner",
                "created_at":42,"updated_at":100
            }]})
            .to_string(),
        )
        .unwrap();
        let event = Notification {
            completion_id: None,
            kind: NotifyKind::TaskStatus,
            repo: root.to_string_lossy().into_owned(),
            repo_name: "project".into(),
            lane: Some("fix".into()),
            title: "Task t1 tester running".into(),
            body: "Check project".into(),
        };
        let mut chats = crate::chat_events::Batcher::from_env();
        chats.add(std::slice::from_ref(&root), &vec![event; 256], now_ms());
        // These projects become due after the burst, with a normal
        // transition and an urgent one in the same batch for each.
        let mut urgent = Vec::new();
        for kind in [
            NotifyKind::ApprovalNeeded,
            NotifyKind::ChecksFailed,
            NotifyKind::QueueFailed,
            NotifyKind::TrunkRed,
        ] {
            let path = root.with_file_name(kind.as_str());
            std::fs::create_dir(&path).unwrap();
            chat::open(&path, None).unwrap();
            let first = Notification {
                completion_id: None,
                kind: NotifyKind::Landed,
                repo: path.to_string_lossy().into_owned(),
                repo_name: kind.as_str().into(),
                lane: Some("fix".into()),
                title: "First".into(),
                body: String::new(),
            };
            let second = Notification {
                kind,
                title: format!("Second {kind}"),
                ..first.clone()
            };
            chats.add(std::slice::from_ref(&path), &[first, second], now_ms());
            urgent.push((path, kind));
        }
        assert!(chats.deadline().is_some());
        let daemon = crate::Daemon {
            repos: Default::default(),
            debounce: Duration::ZERO,
            remote: Default::default(),
            chats: Default::default(),
            shutting_down: std::sync::Arc::new(true.into()),
            shells: Default::default(),
        };
        // Hold the progress writer until the owner and urgent batches are
        // acknowledged. The timeout breaks a regression without hanging CI.
        let lock = std::fs::File::create(dir.join("lock")).unwrap();
        lock.lock().unwrap();
        let (done, ack) = std::sync::mpsc::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let writer = std::thread::spawn(move || {
            let accepted = ack.recv_timeout(Duration::from_secs(2)).is_ok();
            drop(lock);
            accepted
        });
        let delivery = flush_notifications(chats, &daemon, move |_| {
            started.send(Instant::now()).unwrap();
        });
        let verify = urgent.clone();
        let owner = async {
            let start = ready.await.unwrap();
            let sent = tokio::task::spawn_blocking(move || {
                chat::send(
                    &other,
                    &chat::ChatSendOptions {
                        text: "Hello".into(),
                        from: Some("human:owner".into()),
                        ..Default::default()
                    },
                )
                .unwrap()
            })
            .await
            .unwrap();

            eprintln!("owner ack us {}", start.elapsed().as_micros());
            assert_eq!(sent.status.queue.len(), 1);
            assert_eq!(sent.status.queue[0].text, "Hello");
            tokio::task::spawn_blocking(move || {
                for (path, kind) in &urgent {
                    while chat::status(path).queue.is_empty() {
                        assert!(start.elapsed() < Duration::from_secs(5), "missing {kind}");
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                eprintln!("urgent ack us {}", start.elapsed().as_micros());
                let _ = done.send(());
            })
            .await
            .unwrap();
        };
        let (chats, ()) = tokio::join!(biased; delivery, owner);
        assert!(chats.deadline().is_none());
        let log = chat::log(&root, None, None, None, None);
        assert!(log.status.queue.is_empty());
        assert_eq!(log.entries.len(), 1);
        for (path, kind) in verify {
            let queue = chat::status(&path).queue;
            assert_eq!(queue.len(), 1);
            assert_eq!(
                queue[0].text,
                format!("2 things happened:\n- First\n- Second {kind}")
            );
        }
        assert!(
            writer.join().unwrap(),
            "urgent work waited for project lock"
        );
    }
}
