//! Replay silent events and follow-ups through the real runners with disposable providers.
use super::*;
use std::os::unix::fs::PermissionsExt;

const CLAUDE: &str = r#"#!/usr/bin/env python3
import json, sys
from pathlib import Path
home = Path(__file__).parent.parent
session = sys.argv[sys.argv.index('--resume' if '--resume' in sys.argv else '--session-id') + 1]
def emit(kind, **args):
    print(json.dumps(dict(type=kind, session_id=session, **args)), flush=True)
for line in sys.stdin:
    row = json.loads(line)
    if (home / 'focus').exists() or (home / 'guidance').exists():
        row['instructions'] = sys.argv[sys.argv.index('--append-system-prompt') + 1]
        prompt = row['message']['content']
        with (home / 'rpc.jsonl').open('a') as log:
            print(json.dumps(row), file=log)
        text = 'I recommend the Mac Mini.' if 'where should' in prompt else 'Noted.'
    elif '[Pons event] 3 things happened:' in line:
        prompt = row['message']['content']
        assert prompt.count('Agent finished in build') == 1
        assert 'Fixer failed in web' in prompt and 'Approval needed for signing' in prompt
        text = 'The web fix failed. Signing needs approval.'
    elif '[Pons event] Checks failed' in line:
        text = '  Review the failure.'
    else:
        assert '[Pons event] Landed docs' in line
        text = '  \n'
    emit('system', subtype='init', model='fixture')
    emit('user', uuid=row['uuid'], isReplay=True, message={'role':'user','content':'ack'})
    emit('assistant', message={'role':'assistant','content':[{'type':'text','text':text}]})
    emit('result', subtype='success', is_error=False, result=text, usage={'input_tokens':5,'output_tokens':1})
"#;

fn exercise(provider: &str, case: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let _reaper = pons_testkit::Reaper::new(home);
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();

    let fake = bin.join(provider);
    let script = if provider == "claude" {
        CLAUDE
    } else {
        include_str!("backend/codex/fake.py")
    };
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = if case == "guidance" {
        let root = home.join("pons/threads/test-id");
        std::fs::create_dir_all(&root).unwrap();
        root
    } else {
        let root = home.join("repo");
        assert!(
            pons_testkit::command("git")
                .arg("init")
                .arg(&root)
                .output()
                .unwrap()
                .status
                .success()
        );
        root
    };
    std::fs::write(home.join(case), "").unwrap();
    let out = pons_testkit::command(std::env::current_exe().unwrap())
        .args(["--exact", "chat::quiet::driver", "--nocapture"])
        .env("PATH", pons_testkit::path_with(&[&bin]))
        .env("HOME", home.join("home"))
        .env("CODEX_HOME", home.join("home/.codex"))
        .env("PONS_HOME", home.join("pons"))
        .env("PONS_DAEMON", "off")
        .env("PONS_SOCKET", home.join("socket"))
        .env("PONS_CODEX_EXPECT_SOCKET", home.join("socket"))
        .env("PONS_CODEX_CASE", case)
        .env("PONS_CODEX_RECORD", home.join("rpc.jsonl"))
        .env("PONS_CHAT_LIVE", "1")
        .env("PONS_CHAT_IDLE_SECS", "0.1")
        .env("PONS_QUIET_TEST_ROOT", &root)
        .env("PONS_QUIET_TEST_PROVIDER", provider)
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{provider}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn codex_silent_event() {
    exercise("codex", "quiet");
}

#[test]
fn claude_silent_event() {
    exercise("claude", "quiet");
}

#[test]
fn codex_focus_after_handoff() {
    exercise("codex", "focus");
}

#[test]
fn claude_focus_after_handoff() {
    exercise("claude", "focus");
}

#[test]
fn independent_chat_guidance() {
    exercise("claude", "guidance");
    exercise("codex", "guidance");
}

fn check_guidance(root: &Path) {
    assert!(threads::workspace(root));
    use crate::via::{ClientKind, Via};
    let ask = decisions::NewDecision {
        question: "PRIVATE_RETENTION_QUESTION".into(),
        options: ["Yes", "No"]
            .map(|label| decisions::DecisionOption {
                label: label.into(),
                description: None,
            })
            .to_vec(),
        recommended: Some("Yes".into()),
        ..Default::default()
    };
    let record =
        |path: &Path| decisions::add(path, std::slice::from_ref(&ask), Some("agent:chat")).unwrap();
    let other = root.with_file_name("other-thread");
    std::fs::create_dir_all(&other).unwrap();
    record(&other);
    // A stray marker must never opt a thread into a project briefing.
    std::fs::create_dir(root.join(".pons")).unwrap();
    assert_eq!(
        submit_turn(root, "Quick update on the tests.", None),
        "Quick update on the tests."
    );
    let cards = record(root);
    update(root, |chat| archive_session(chat, "handoff", None)).unwrap();
    assert_eq!(record(root), cards);
    let prompt = submit_turn(root, "Walk me through it.", None);
    assert!(
        prompt.contains("Open decisions in this chat at turn start: 1"),
        "{prompt}"
    );
    assert!(prompt.ends_with("Walk me through it."));
    let event = submit_turn(root, "Checks complete", Some("checks_complete"));
    assert!(!event.contains("Open decisions"));
    decisions::dismiss(
        root,
        cards[0].id,
        Some("human:owner"),
        Some(&Via::said(ClientKind::Desktop)),
    )
    .unwrap();
    assert_eq!(decisions::list(&other, false).len(), 1);
    let prompt = submit_turn(root, "Which retention period should I pick?", None);
    assert!(prompt.ends_with("Which retention period should I pick?"));
    assert!(!prompt.contains("Open decisions"));
    let rows = std::fs::read_to_string(std::env::var("PONS_CODEX_RECORD").unwrap()).unwrap();
    assert!(!rows.contains("PRIVATE_RETENTION_QUESTION"));
    let mut count = 0;
    for line in rows.lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let Some(prompt) = row["instructions"]
            .as_str()
            .or_else(|| row["params"]["developerInstructions"].as_str())
        else {
            continue;
        };
        count += 1;
        let prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
        for phrase in [
            "reversible defaults",
            "one focused question",
            "existing decision",
            "free text",
            "who acts next",
            "ordered steps",
            "expected result",
            "Each worker requires owner approval",
            "op project_check",
            "op propose_decision",
            "leave the question on the card",
        ] {
            assert!(prompt.contains(phrase), "missing {phrase}");
        }
        assert!(!prompt.contains("pons_question") && !prompt.contains("pons_edit"));
    }
    assert_eq!(count, 4);
}

fn submit_turn(root: &Path, text: &str, event: Option<&str>) -> String {
    send(
        root,
        &ChatSendOptions {
            text: text.into(),
            event: event.map(String::from),
            from: Some(
                if event.is_some() {
                    "pons"
                } else {
                    "human:owner"
                }
                .into(),
            ),
            ..Default::default()
        },
    )
    .unwrap();
    drain(root, &|_| {}).unwrap();
    let entries = read_entries(&chat_dir(root));
    assert!(
        matches!(
            entries.last().map(|e| &e.entry),
            Some(ChatEntryKind::TurnEnd {
                exit_code: Some(0),
                stopped: false,
                error: None,
                ..
            })
        ),
        "{entries:?}"
    );
    let rows = std::fs::read_to_string(std::env::var("PONS_CODEX_RECORD").unwrap()).unwrap();
    let prompt = rows
        .lines()
        .rev()
        .find_map(|line| {
            let v: Value = serde_json::from_str(line).unwrap();
            v["message"]["content"]
                .as_str()
                .or_else(|| v["params"]["input"][0]["text"].as_str())
                .map(String::from)
        })
        .unwrap();
    assert!(prompt.contains(text), "{prompt}");
    prompt
}

fn check_focus(root: &Path) {
    let submit = |text: &str, event: Option<&str>| submit_turn(root, text, event);
    submit("Briefly, where should we deploy? PRIVATE_MARKER", None);
    submit("Agent finished on MacBook", Some("agent_finished"));
    let initial = submit("Why there?", None);
    assert!(
        initial.contains("MacMini") && initial.contains("Brief") && !initial.contains("MacBook"),
        "{initial}"
    );
    let sleep = submit("Can I close my laptop?", None);
    assert!(
        sleep.contains("Deployment") && sleep.contains("MacMini"),
        "{sleep}"
    );
    submit("Unrelated MacBook check", Some("agent_finished"));
    update(root, |chat| archive_session(chat, "handoff", None)).unwrap();
    for question in ["Why?", "Give me a quick update."] {
        let answer = submit(question, None);
        assert!(
            answer.contains("Deployment")
                && answer.contains("MacMini")
                && answer.contains("laptop_dependency")
                && answer.contains("Brief")
                && !answer.contains("MacBook")
                && !answer.contains("PRIVATE_MARKER"),
            "{answer}"
        );
    }
    submit(
        "Use the MacBook, not the Mac Mini. Walk me through it.",
        None,
    );
    submit("Agent finished in Mac Mini", Some("agent_finished"));
    update(root, |chat| archive_session(chat, "handoff", None)).unwrap();
    let why = submit("Why there?", None);
    for hint in [
        "MacBook",
        "StepByStep",
        "Deployment",
        "no permission",
        "Why there?",
    ] {
        assert!(why.contains(hint), "{why}");
    }
    assert!(!why.contains("MacMini") && !why.contains("PRIVATE_MARKER"));
    assert!(!why.contains("laptop_dependency"));
    let quick = submit("Quick update?", None);
    assert!(
        quick.contains("Brief") && !quick.contains("StepByStep"),
        "{quick}"
    );
    update(root, |chat| archive_session(chat, "handoff", None)).unwrap();
    for question in ["Tell me more.", "Why there?"] {
        let prompt = submit(question, None);
        assert!(
            prompt.contains("Deployment")
                && prompt.contains("MacBook")
                && !prompt.contains("Brief")
                && !prompt.contains("PRIVATE_MARKER"),
            "{prompt}"
        );
    }
    reset(root).unwrap();
    assert_eq!(submit("Why there?", None), "Why there?");
}

#[test]
fn driver() {
    let Some(root) = std::env::var_os("PONS_QUIET_TEST_ROOT") else {
        return;
    };
    assert!(crate::agent_guard::active());
    let root = Path::new(&root);
    let provider = std::env::var("PONS_QUIET_TEST_PROVIDER").unwrap();
    update(root, |chat| {
        chat.state.backend = if provider == "codex" {
            ChatBackend::Codex
        } else {
            ChatBackend::Claude
        };
        chat.state.subscription = Some(provider);
        chat.state.approval_mode = Some(ApprovalMode::Ask);
        Ok(())
    })
    .unwrap();
    match std::env::var("PONS_CODEX_CASE").unwrap().as_str() {
        "focus" => return check_focus(root),
        "guidance" => return check_guidance(root),
        _ => {}
    }
    let sent = send(
        root,
        &ChatSendOptions {
            text: "Landed docs".into(),
            event: Some("landed".into()),
            ..Default::default()
        },
    )
    .unwrap();
    drain(root, &|v| assert_ne!(v["entry"]["kind"], "assistant")).unwrap();
    let log = open(root, None).unwrap();
    let rows = serde_json::to_value(&log.entries).unwrap();
    let kinds: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["event", "turn_start", "turn_end"], "{rows}");
    assert_eq!(rows[1]["messages"], json!([sent.id]));
    assert_eq!(rows[2]["exit_code"], 0, "{rows}");
    assert!(
        rows[2]["error"].is_null() && rows[2]["result"].is_null(),
        "{rows}"
    );
    assert!(rows[2]["usage"]["output_tokens"].as_u64().unwrap() > 0);
    assert!(log.status.queue.is_empty());

    // A later actionable event in the same conversation must still speak.
    send(
        root,
        &ChatSendOptions {
            text: "Checks failed".into(),
            event: Some("checks_failed".into()),
            ..Default::default()
        },
    )
    .unwrap();
    drain(root, &|_| {}).unwrap();
    let reopened = open(root, None).unwrap();
    let replies: Vec<_> = reopened
        .entries
        .iter()
        .filter_map(|e| match &e.entry {
            ChatEntryKind::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(replies, ["  Review the failure."], "{:?}", reopened.entries);

    // A single mixed batch must reach the runner intact. Replaying the
    // identified results after reopening must not start a second turn.
    use pons_core::notify::{Notification, NotifyKind};
    let worker = Notification {
        repo: root.to_string_lossy().into_owned(),
        repo_name: "repo".into(),
        lane: Some("build".into()),
        completion_id: Some("build-1".into()),
        kind: NotifyKind::AgentFinished,
        title: "Agent finished in build".into(),
        body: "claude finished".into(),
    };
    let failed = Notification {
        lane: Some("web".into()),
        completion_id: Some("web-1".into()),
        title: "Fixer failed in web".into(),
        body: "codex exited with 2".into(),
        ..worker.clone()
    };
    let approval = Notification {
        lane: Some("signing".into()),
        completion_id: None,
        kind: NotifyKind::ApprovalNeeded,
        title: "Approval needed for signing".into(),
        body: String::new(),
        ..worker.clone()
    };
    // Reopen after a noisy status poll. Only verified transitions belong
    // in activity. Neither their first delivery nor replay needs a runner.
    std::fs::create_dir_all(root.join(".pons")).unwrap();
    std::fs::write(root.join(".pons/config.toml"), "").unwrap();
    let tasks = pons_core::registry::pons_home().join("tasks");
    std::fs::create_dir_all(&tasks).unwrap();
    let project = pons_platform::paths::canonicalize(root).unwrap();
    let key = crate::agents::key(&project.to_string_lossy(), "tasks");
    let rows = ["t1", "t2"].map(|id| {
        json!({
            "id":id, "goal":"Run diagnostics", "layer":1, "kind":"root", "lane":"build",
            "max_attempts":2, "status":"running", "step":"tester", "created_by":"human:owner",
            "created_at":42, "updated_at":100
        })
    });
    std::fs::write(
        tasks.join(format!("{key}.json")),
        json!({"tasks":rows}).to_string(),
    )
    .unwrap();
    let progress = |id: &str| Notification {
        kind: NotifyKind::TaskStatus,
        completion_id: None,
        title: format!("Task {id} tester running"),
        body: "Run diagnostics".into(),
        ..worker.clone()
    };
    let burst = vec![progress("t1"); 128];
    let before = reopened.entries.len();
    for _ in 0..2 {
        assert!(events::deliver(root, &burst, &[]).unwrap().is_none());
        let quiet = open(root, None).unwrap();
        assert!(quiet.status.queue.is_empty());
        assert_eq!(quiet.entries.len(), before + 1);
        assert!(
            matches!(&quiet.entries[before].entry, ChatEntryKind::Event { source, text }
            if source == "task_progress" && text == "Task t1 tester running")
        );
    }

    // A fresh transition alongside a failure and approval stays out of
    // the provider prompt, even when interleaved with duplicate results.
    let second = progress("t2");
    let mixed = [
        worker.clone(),
        second.clone(),
        worker.clone(),
        progress("t1"),
        failed.clone(),
        approval,
        second.clone(),
    ];
    let sent = events::deliver(root, &mixed, &[]).unwrap().unwrap();
    drain(root, &|_| {}).unwrap();
    let log = open(root, None).unwrap();
    assert!(log.status.queue.is_empty());
    let rows = serde_json::to_value(&log.entries).unwrap();
    assert_eq!(log.entries.len(), before + 6);
    assert_eq!(rows[before + 1]["source"], "task_progress");
    assert_eq!(rows[before + 1]["text"], "Task t2 tester running");
    let batch: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["seq"].as_u64().unwrap() >= sent.id)
        .collect();
    assert_eq!(batch.len(), 4, "{batch:?}");
    assert_eq!(batch[0]["source"], "agent_finished,approval_needed");
    let message = batch[0]["text"].as_str().unwrap();
    assert!(!message.contains("tester running"));
    for fact in [
        "Agent finished in build",
        "Fixer failed in web",
        "Approval needed for signing",
    ] {
        assert_eq!(message.matches(fact).count(), 1, "{message}");
    }
    assert_eq!(batch[1]["messages"], json!([sent.id]));
    assert_eq!(
        batch[2]["text"],
        "The web fix failed. Signing needs approval."
    );
    assert_eq!(batch[3]["exit_code"], 0);
    assert!(
        events::deliver(root, &[worker, second, failed], &[])
            .unwrap()
            .is_none()
    );
    assert_eq!(open(root, None).unwrap().entries.len(), log.entries.len());
}

#[test]
fn blank_error_still_reports_failure() {
    let result = backend::claude::outcome(
        &StreamParser::default(),
        r#"{"type":"result","is_error":true,"result":"  "}"#,
        Some(0),
        None,
        None,
    );
    assert!(result.answer.is_none());
    assert_eq!(
        result.error.as_deref(),
        Some("Claude Code reported an error")
    );
}
