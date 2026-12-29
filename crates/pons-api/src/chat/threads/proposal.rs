//! A running independent chat may ask a question. It cannot pick the
//! destination, answer a card or obtain a receipt for an owner action.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    label: String,
    description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    op: String,
    question: String,
    options: Vec<Choice>,
    recommended: String,
    reason: String,
}

fn parse(input: Value) -> Result<decisions::NewDecision, String> {
    let p: Proposal = serde_json::from_value(input).map_err(|_| "invalid decision proposal")?;
    if p.op != "propose_decision" || !(2..=4).contains(&p.options.len()) {
        return Err("expected a decision with two to four options".into());
    }
    Ok(decisions::NewDecision {
        question: p.question,
        options: p
            .options
            .into_iter()
            .map(|o| decisions::DecisionOption {
                label: o.label,
                description: Some(o.description),
            })
            .collect(),
        recommended: Some(p.recommended),
        reason: Some(p.reason),
        context: None,
    })
}

pub(in crate::chat) async fn propose_decision(
    root: &Path,
    session: &str,
    actor: &str,
    input: Value,
    cancelled: tokio::sync::watch::Receiver<bool>,
) -> Result<Value, String> {
    if !workspace(root) {
        return Err("expected independent conversation".into());
    }
    let ask = parse(input)?;
    let state = active_state(root, session).await?;
    let turn = active_turn(&state, session)?;
    let running = state.running.as_ref().ok_or("no active turn")?;
    let first = running
        .messages
        .iter()
        .min()
        .copied()
        .ok_or("missing turn input")?;
    // A queued owner message cannot turn a background event into a request.
    let entries = recent_entries(&chat_dir(root), 512, Some(first.saturating_sub(1)))
        .map_err(|_| "turn input unavailable")?;
    let owner_input = entries.iter().find(|e| {
        running.messages.contains(&e.seq)
            && matches!(&e.entry, ChatEntryKind::User { from, .. } if from.starts_with("human:"))
    }).ok_or("a decision needs a current owner message")?.seq;
    // Follow the owner reply lock order. Allow a concurrent Inbox poll to
    // finish without blocking the runtime or holding a chat lock.

    let lock = File::open(registry::pons_home().join("threads/catalog.lock"))
        .map_err(|_| "catalog unavailable")?;
    for delay in [5, 10, 20, 40, 80, 0] {
        match lock.try_lock_shared() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if delay > 0 => {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            Err(_) => return Err("catalog busy or unavailable".into()),
        }
    }
    let owner = own_record(root)?;
    if owner.thread.archived || checkpoint::held(root)? {
        return Err("conversation unavailable".into());
    }
    decisions::add_guarded(root, &[ask], Some(actor), |current, asks| {
        if *cancelled.borrow()
            || cancelled.has_changed().is_err()
            || current.repo != root_string(root)
            || active_turn(current, session)? != turn
            || !current.running.as_ref().is_some_and(|r| {
                r.started_at == running.started_at && r.messages.contains(&owner_input)
            })
            || current.ending.is_some()
            || !matches!(
                tool_policy::decide(
                    root,
                    "pons_decision_add",
                    &json!({}),
                    &current.always_allow,
                    effective_approval_mode(current)
                ),
                approvals::Decision::Allow
            )
        {
            return Err("decision unavailable for this turn".into());
        }
        let [ask] = asks else {
            return Err("expected one decision".into());
        };
        if ask.recommended.is_none()
            || ask.reason.is_none()
            || ask.options.iter().any(|o| o.description.is_none())
        {
            return Err("include consequences, a recommendation and a reason".into());
        }
        for card in &current.decisions {
            if card.state == decisions::DecisionState::Open {
                if card.ask != *ask || card.asked_by.as_deref() != Some(actor) {
                    return Err("a decision is already pending in this conversation".into());
                }
            } else if card.after >= first
                || card.closed_at.is_some_and(|at| at >= running.started_at)
            {
                return Err("this turn already asked a question".into());
            }
        }
        Ok(())
    })?;
    Ok(json!({"status":"pending"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposals_require_current_owner_input_and_cannot_reopen_a_dismissal() {
        let _guard = crate::chat::tests::general_lock();
        crate::chat::tests::temp_home();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let chat = serve(Operation::Create {
            request_id: new_session_id(),
            repo: None,
            message: Some("Review retention".into()),
        })
        .unwrap();
        let id = chat["thread_id"].as_str().unwrap().to_owned();
        let root = registry::pons_home().join("threads").join(&id);
        let owner = update(&root, |chat| {
            let owner = chat.state.queue[0].id;
            chat.state.backend = ChatBackend::Codex;
            chat.state.codex = Some(backend::codex::Durable {
                policy_session: Some("bound".into()),
                ..Default::default()
            });
            chat.state.running = Some(
                serde_json::from_value(json!({
                    "backend":"codex","turn":1,"pid":0,"started_at":now_ms(),"messages":[],
                    "session_id":"native","resumed":false
                }))
                .unwrap(),
            );
            Ok(owner)
        })
        .unwrap()
        .0;
        let (tx, rx) = tokio::sync::watch::channel(false);
        let propose = |session: &str| {
            let input = json!({
                "op":"propose_decision","question":"Retention?",
                "options":[{"label":"30 days","description":"Less storage."},
                           {"label":"90 days","description":"Longer history."}],
                "recommended":"30 days","reason":"Covers review."
            });
            runtime.block_on(propose_decision(
                &root,
                session,
                "agent:chat",
                input,
                rx.clone(),
            ))
        };
        assert!(propose("bound").is_err());
        update(&root, |chat| {
            chat.state.queue.clear();
            chat.state.running.as_mut().unwrap().messages.push(owner);
            Ok(())
        })
        .unwrap();
        assert!(propose("native").is_err());
        tx.send_replace(true);
        assert!(propose("bound").is_err());
        tx.send_replace(false);
        serve(Operation::Archive {
            thread_id: id.clone(),
        })
        .unwrap();
        assert!(propose("bound").is_err());
        serve(Operation::Restore { thread_id: id }).unwrap();
        assert!(decisions::list(&root, true).is_empty());
        assert_eq!(propose("bound").unwrap(), json!({"status":"pending"}));
        let card = decisions::list(&root, false).remove(0);
        decisions::dismiss(
            &root,
            card.id,
            Some("human:owner"),
            Some(&crate::via::Via::said(crate::via::ClientKind::Desktop)),
        )
        .unwrap();
        assert!(propose("bound").is_err());
        assert!(decisions::list(&root, false).is_empty());
        update(&root, |chat| {
            chat.state.running = None;
            Ok(())
        })
        .unwrap();
    }
}
