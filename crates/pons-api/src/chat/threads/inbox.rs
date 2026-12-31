//! Owner controls for independent conversations. Never resolve a card by
//! project, title, or numeric ID alone.
use super::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionReply {
    Option {
        label: String,
    },
    Text {
        text: String,
    },
    Clarify {
        question: String,
        request_id: String,
    },
    Dismiss {},
}

pub(super) fn decision_receipt(thread: &Thread, card: &decisions::Decision) -> String {
    fingerprint(&json!([thread.thread_id, thread.repo, "decision", card]).to_string())
}

pub(super) fn resolve(
    root: &Path,
    thread: &Thread,
    id: u64,
    receipt: &str,
    reply: DecisionReply,
    by: Option<String>,
    via: Option<crate::via::Via>,
) -> Result<decisions::Decision, String> {
    let state = checked_state(root)?;
    let card = state
        .decisions
        .iter()
        .find(|d| {
            d.id == id
                && d.state == decisions::DecisionState::Open
                && decision_receipt(thread, d) == receipt
        })
        .ok_or("decision changed or closed")?;
    let mut answer = decisions::DecisionAnswer {
        id,
        expected_rev: Some(card.rev),
        by,
        via,
        ..Default::default()
    };
    match reply {
        DecisionReply::Dismiss {} => {
            return decisions::dismiss_exact(
                root,
                id,
                answer.by.as_deref(),
                answer.via.as_ref(),
                Some(card),
            );
        }
        DecisionReply::Clarify {
            question,
            request_id,
        } => {
            answer.clarify = Some(question);
            answer.request_id = Some(request_id);
        }
        DecisionReply::Option { label } => {
            if !card.ask.options.iter().any(|o| o.label == label) {
                return Err("unknown decision option".into());
            }
            answer.option = Some(label);
        }
        DecisionReply::Text { text } => answer.text = Some(text),
    }
    Ok(decisions::answer_exact(root, &answer, Some(card))?.decision)
}

const MAX_QUESTION_BYTES: usize = 32 * 1024;

fn receipt(thread: &Thread, card: &approvals::Approval) -> String {
    fingerprint(&json!([thread.thread_id, thread.repo, "approval", card]).to_string())
}

fn can_allow(thread: &Thread, card: &approvals::Approval, held: bool) -> bool {
    !held
        && !thread.archived
        && (card.category != approvals::QUESTION
            || card.input.to_string().len() <= MAX_QUESTION_BYTES)
}

pub(super) fn binding(thread: &Thread, card: &approvals::Approval, held: bool) -> Value {
    json!({"thread_id":thread.thread_id, "receipt":receipt(thread,card),"can_allow":can_allow(thread,card,held)})
}

pub(super) fn require_owner(actor: Option<&str>) -> Result<(), String> {
    if let Some(by) = actor
        && !by
            .parse::<pons_core::Actor>()
            .is_ok_and(|a| a.kind == pons_core::ActorKind::Human)
    {
        return Err("owner device required".into());
    }
    Ok(())
}

/// Earlier requests stay actionable only on the route that issued them.
/// Report aggregate work without disclosing the watched projects, card
/// bodies, numeric IDs or a receipt usable to answer them.
pub(super) fn earlier(root: &Path, actor: Option<&str>, thread: &Thread) -> Result<Value, String> {
    require_owner(actor)?;
    let route = match thread.repo.as_deref() {
        Some(repo) if Path::new(repo) == root => repo,
        None if general::is_general(root) => general::GENERAL_ID,
        _ => return Err("earlier conversation owner mismatch".into()),
    };
    let state = checked_state(root)?;
    let pending = approvals::pending(&state).len();
    Ok(json!({
        "thread_id":thread.thread_id, "host_now":now_ms(),
        "approvals":[], "truncated":pending > 0,
        "earlier":{
            "route":route, "pending_approvals":pending,
            "pending_decisions":decisions::open(&state).len(),
            "access_requested":WaitingRoots::read().contains(root),
            "watches":state.watches.len(), "awaiting_replies":state.awaiting.len(),
            "running":state.running.is_some(), "queued":state.queue.len()
        }
    }))
}

pub(super) fn handle(
    root: &Path,
    op: Operation,
    actor: Option<&str>,
    thread: &Thread,
) -> Result<Value, String> {
    require_owner(actor)?;
    let state = checked_state(root)?;
    let pending = approvals::pending(&state);
    let held = checkpoint::held(root)?;
    match op {
        Operation::Waiting { thread_id } => {
            const LIMIT: usize = 16;
            let cards:Vec<_>=pending.iter().take(LIMIT).map(|a|{
                let question = a.category==approvals::QUESTION;
                let input=(question && a.input.to_string().len()<=MAX_QUESTION_BYTES).then_some(&a.input);
                json!({"id":a.id,"receipt":receipt(thread,a),"category":a.category,"tool":a.tool,
                    "summary":a.summary,"requester":a.requester,"lane":a.lane,
                    "created_at":a.created_at,"expires_at":a.expires_at,"input":input,
                    "can_allow":!held && !thread.archived && (!question || input.is_some())})
            }).collect();
            Ok(
                json!({"thread_id":thread_id,"host_now":now_ms(),"approvals":cards,"truncated":pending.len()>LIMIT}),
            )
        }
        Operation::Answer {
            thread_id,
            id,
            receipt: shown,
            allow,
            answers,
        } => {
            let card = pending
                .iter()
                .find(|a| a.id == id && receipt(thread, a) == shown)
                .ok_or("request changed or expired")?;
            if allow && !can_allow(thread, card, held) {
                return Err("request cannot be approved".into());
            }
            let result = approvals::answer_exact(
                root,
                &approvals::ApprovalAnswer {
                    id,
                    asked_at: Some(card.created_at),
                    by: actor.map(str::to_owned),
                    allow,
                    answers,
                    ..Default::default()
                },
                Some(card),
            )?;
            Ok(json!({"thread_id":thread_id,"id":id,"status":result.status}))
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decision_receipts_bind_the_displayed_thread_and_exact_card() {
        use crate::via::{ClientKind, Via};
        let _guard = crate::chat::tests::general_lock();
        crate::chat::tests::temp_home();
        let repo = tempfile::tempdir().unwrap();
        let path = registry::add(repo.path(), None).unwrap().path;
        let create = || {
            let v = serve(Operation::Create {
                request_id: new_session_id(),
                repo: Some(path.clone()),
                message: None,
            })
            .unwrap();
            let id = v["thread_id"].as_str().unwrap().to_owned();
            let root = registry::pons_home().join("threads").join(&id);
            (id, root)
        };
        let (a, root) = create();
        let (b, other) = create();
        let card = decisions::add(
            &root,
            &[decisions::NewDecision {
                question: "Retention?".into(),
                options: ["30 days", "90 days"]
                    .map(|label| decisions::DecisionOption {
                        label: label.into(),
                        description: None,
                    })
                    .to_vec(),
                ..Default::default()
            }],
            Some("agent:test"),
        )
        .unwrap()
        .remove(0);
        update(&other, |chat| {
            chat.state.last_decision = card.id;
            chat.state.decisions.push(card.clone());
            Ok(())
        })
        .unwrap();
        let shown = |id: &str| {
            serve(Operation::Open {
                thread_id: id.into(),
                since: None,
            })
            .unwrap()["log"]["status"]["decisions"][0]["thread_decision"]["receipt"]
                .clone()
        };
        let catalog = serve(Operation::InboxCatalog {}).unwrap();
        let rows = catalog["threads"].as_array().unwrap();
        for id in [&a, &b] {
            assert!(
                rows.iter()
                    .any(|r| r["thread_id"] == id.as_str() && r["has_decisions"] == true)
            );
        }
        assert!(!catalog.to_string().contains("Retention?"));
        assert!(!catalog.to_string().contains("receipt"));
        assert!(
            !serve(Operation::List {})
                .unwrap()
                .to_string()
                .contains("has_decisions")
        );
        let receipt = shown(&a);
        assert_ne!(receipt, shown(&b));
        let op = |id: &str, shown: &Value, reply| Operation::ResolveDecision {
            thread_id: id.into(),
            id: card.id,
            receipt: shown.as_str().unwrap().into(),
            reply,
            by: Some("human:owner".into()),
            via: Some(Via::said(ClientKind::Desktop)),
        };
        let starts = std::cell::Cell::new(0);
        let wake = |r: &Path| {
            assert_eq!(r, root);
            starts.set(starts.get() + 1)
        };
        let submit = |op| dispatch(op, Some(&wake), None, &|_| true);
        let dismiss = || op(&a, &receipt, DecisionReply::Dismiss {});
        assert!(serve(dismiss()).is_err());
        assert!(dispatch(dismiss(), Some(&wake), None, &|_| false).is_err());
        assert!(dispatch(dismiss(), Some(&wake), Some("agent:test"), &|_| true).is_err());
        assert!(submit(op(&b, &receipt, DecisionReply::Dismiss {})).is_err());
        for (who, client) in [
            (None, Some(Via::said(ClientKind::Desktop))),
            (Some("human:owner".into()), None),
            (
                Some("agent:test".into()),
                Some(Via::said(ClientKind::Desktop)),
            ),
        ] {
            let mut request = dismiss();
            if let Operation::ResolveDecision { by, via, .. } = &mut request {
                *by = who;
                *via = client;
            }
            assert!(submit(request).is_err());
        }
        serve(Operation::Archive {
            thread_id: a.clone(),
        })
        .unwrap();
        assert!(submit(dismiss()).is_err());
        assert!(shown(&a).is_null());
        serve(Operation::Restore {
            thread_id: a.clone(),
        })
        .unwrap();
        let explain = || {
            op(
                &a,
                &receipt,
                DecisionReply::Clarify {
                    question: "Why?".into(),
                    request_id: "question".into(),
                },
            )
        };
        submit(explain()).unwrap();
        let seq = status(&root).last_seq;
        submit(explain()).unwrap();
        assert_eq!(status(&root).last_seq, seq);
        assert_eq!(starts.get(), 0);
        let choose = || {
            op(
                &a,
                &receipt,
                DecisionReply::Option {
                    label: "30 days".into(),
                },
            )
        };
        assert_eq!(submit(choose()).unwrap()["decision"]["answer"], "30 days");
        assert!(submit(choose()).is_err());
        assert!(submit(dismiss()).is_err());
        assert_eq!(starts.get(), 1);
        assert_eq!(status(&root).queue.len(), 1);
        let stale = decisions::list(&other, false).remove(0);
        let previous = shown(&b);
        update(&other, |chat| {
            chat.state.decisions[0].ask.question = "Changed?".into();
            Ok(())
        })
        .unwrap();
        assert!(submit(op(&b, &previous, DecisionReply::Dismiss {})).is_err());
        assert!(
            decisions::dismiss_exact(
                &other,
                card.id,
                Some("human:owner"),
                Some(&Via::said(ClientKind::Desktop)),
                Some(&stale)
            )
            .is_err()
        );
        let (held, held_root) = create();
        update(&held_root, |chat| {
            chat.state.last_decision = card.id;
            chat.state.decisions.push(card.clone());
            Ok(())
        })
        .unwrap();
        let prior = shown(&held);
        serve(Operation::Hold {
            thread_id: held.clone(),
        })
        .unwrap();
        assert!(shown(&held).is_null());
        assert!(submit(op(&held, &prior, DecisionReply::Dismiss {})).is_err());
        assert_eq!(status(&held_root).decisions.len(), 1);
        submit(op(&b, &shown(&b), DecisionReply::Dismiss {})).unwrap();
        assert!(status(&other).queue.is_empty());
        assert_eq!(starts.get(), 1);
    }

    #[test]
    fn answers_require_the_displayed_card_and_current_access() {
        let _guard = crate::chat::tests::general_lock();
        crate::chat::tests::temp_home();
        let repo = tempfile::tempdir().unwrap();
        let path = registry::add(repo.path(), None).unwrap().path;
        let create = || {
            let chat = serve(Operation::Create {
                request_id: new_session_id(),
                repo: Some(path.clone()),
                message: None,
            })
            .unwrap();
            let id = chat["thread_id"].as_str().unwrap().to_owned();
            let root = registry::pons_home().join("threads").join(&id);
            (id, root)
        };
        let (a, root) = create();
        let (b, other) = create();
        let card = approvals::request(
            &root,
            &approvals::ApprovalRequest {
                category: "tool".into(),
                requester: "chat".into(),
                tool: "Fixture".into(),
                summary: "Test".into(),
                input: json!({"private":"marker"}),
                ..Default::default()
            },
        )
        .unwrap();
        update(&other, |chat| {
            chat.state.last_approval = card.id;
            chat.state.approvals.push(card.clone());
            Ok(())
        })
        .unwrap();
        let waiting = |thread_id: &String| {
            serve(Operation::Waiting {
                thread_id: thread_id.clone(),
            })
            .unwrap()
        };
        let view = waiting(&a);
        let displayed = || {
            serve(Operation::Open {
                thread_id: a.clone(),
                since: Some(u64::MAX),
            })
            .unwrap()["log"]["status"]["approvals"][0]
                .clone()
        };
        let shown = displayed();
        assert_eq!(shown["input"]["private"], "marker");
        assert_eq!(
            shown["thread_request"]["receipt"],
            view["approvals"][0]["receipt"]
        );
        assert_eq!(shown["thread_request"]["thread_id"], a);
        assert_eq!(shown["thread_request"]["can_allow"], true);
        assert!(!view.to_string().contains("marker"));
        let answer = |id: &String, allow: bool| Operation::Answer {
            thread_id: id.clone(),
            id: card.id,
            receipt: view["approvals"][0]["receipt"].as_str().unwrap().into(),
            allow,
            answers: None,
        };
        assert!(serve(answer(&b, true)).is_err());
        assert!(dispatch(answer(&a, true), None, Some("human:test"), &|_| false).is_err());
        assert!(dispatch(answer(&a, true), None, Some("agent:test"), &|_| true).is_err());
        serve(Operation::Hold {
            thread_id: a.clone(),
        })
        .unwrap();
        assert!(serve(answer(&a, true)).is_err());
        assert_eq!(waiting(&a)["approvals"][0]["can_allow"], false);
        assert_eq!(displayed()["thread_request"]["can_allow"], false);
        assert_eq!(serve(answer(&a, false)).unwrap()["status"], "denied");
        assert!(serve(answer(&a, false)).is_err());
        assert_eq!(waiting(&b)["approvals"].as_array().unwrap().len(), 1);
        update(&other, |chat| {
            chat.state.approvals[0].input = json!({"private":"changed"});
            Ok(())
        })
        .unwrap();
        let stale = approvals::ApprovalAnswer {
            id: card.id,
            allow: true,
            ..Default::default()
        };
        assert!(approvals::answer_exact(&other, &stale, Some(&card)).is_err());
        assert_eq!(waiting(&b)["approvals"].as_array().unwrap().len(), 1);
    }
}
