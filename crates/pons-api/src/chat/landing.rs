//! Evidence of protected local landing attempts, never reusable grants.
//! Claims and receipt updates use the owning chat's existing atomic writer.
use super::{
    ChatState, approvals::Approval, new_session_id, now_ms, root_string, threads::fingerprint,
    update,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

const KEEP: usize = 16;
const FULL: &str = "Landing history is full of unverified attempts. Check their outcomes before starting another landing.";
const UNKNOWN: &str = "Landing outcome uncertain. Check the recorded change before retrying.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub(super) enum Outcome {
    Unverified,
    RecordedLocally { commit_id: String, verified_ms: i64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    attempt: String,
    conversation: String,
    target: String,
    lane: String,
    change: String,
    plan: String,
    approval_ids: Vec<u64>,
    claimed_ms: i64,
    outcome: Outcome,
}

fn valid_hash(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value.bytes().all(|b| b.is_ascii_hexdigit())
        && value.bytes().any(|b| b != b'0')
}

impl Receipt {
    pub(super) fn prepare(
        root: &Path,
        repo: &Path,
        card: &Approval,
        prior: Option<&Self>,
    ) -> Result<Self, String> {
        let input = &card.input;
        let project =
            pons_engine::find_root(repo).map_err(|_| "Cannot verify landing repository")?;
        let lane = input["lane"].as_str().ok_or("Missing landing lane")?;
        let change = input["change_id"]
            .as_str()
            .ok_or("Missing landing change")?;
        let mut next = Self {
            attempt: prior
                .map_or_else(|| fingerprint(&new_session_id()), |old| old.attempt.clone()),
            conversation: fingerprint(&root_string(root)),
            target: fingerprint(&root_string(&project)),
            lane: fingerprint(lane),
            change: fingerprint(change),
            plan: fingerprint(
                &serde_json::json!([input["version"], input["trunk_commit_id"]]).to_string(),
            ),
            approval_ids: prior.map_or_else(Vec::new, |old| old.approval_ids.clone()),
            claimed_ms: prior.map_or_else(now_ms, |old| old.claimed_ms),
            outcome: Outcome::Unverified,
        };
        if prior.is_some_and(|old| old != &next)
            || next.approval_ids.contains(&card.id)
            || next.approval_ids.len() >= 2
        {
            return Err("Landing target or plan changed. Review the operation again.".into());
        }
        next.approval_ids.push(card.id);
        Ok(next)
    }

    pub(super) fn record(&self, state: &mut ChatState, prior: Option<&Self>) -> Result<(), String> {
        let scope = fingerprint(&state.repo);
        let rows = &mut state.landing_receipts;
        if !self.valid(&scope) || !valid_history(rows, &scope) {
            return Err("Invalid landing evidence. Preserve the history for recovery.".into());
        }
        if let Some(old) = prior {
            if !old.unverified() || !self.continues(old) {
                return Err(UNKNOWN.into());
            }
            let row = rows.iter_mut().find(|r| *r == old).ok_or(UNKNOWN)?;
            *row = self.clone();
        } else {
            if rows.iter().any(|r| r.attempt == self.attempt) {
                return Err(UNKNOWN.into());
            }
            if rows.len() == KEEP {
                // A late confirmation still needs its exact row, even if
                // the owner has never saved a checkpoint. Break timestamp
                // ties by evicting the earliest claim (last in the list).
                let (index, _) = rows
                    .iter()
                    .enumerate()
                    .rev()
                    .filter_map(|(i, row)| match &row.outcome {
                        Outcome::RecordedLocally { verified_ms, .. } => Some((i, *verified_ms)),
                        Outcome::Unverified => None,
                    })
                    .min_by_key(|(_, time)| *time)
                    .ok_or(FULL)?;
                rows.remove(index);
                state.landing_history_truncated = true;
            }
            rows.insert(0, self.clone());
        }
        Ok(())
    }

    pub(super) fn check_target(&self, repo: &Path, lane: &str) -> Result<(), String> {
        let project = pons_engine::find_root(repo).map_err(|_| "Cannot verify landing target")?;
        if self.target != fingerprint(&root_string(&project)) || self.lane != fingerprint(lane) {
            return Err("Landing target changed. Review the operation again.".into());
        }
        Ok(())
    }

    pub(super) fn confirm(
        &self,
        root: &Path,
        repo: &Path,
        result: &pons_engine::LandOutcome,
    ) -> Result<(), String> {
        let project = pons_engine::find_root(repo).map_err(|_| UNKNOWN)?;
        if self.conversation != fingerprint(&root_string(root))
            || self.target != fingerprint(&root_string(&project))
            || self.change != fingerprint(&result.change_id)
            || self.lane != fingerprint(&result.lane)
            || !valid_hash(&result.commit_id)
            || !pons_core::meta::MetaStore::recorded_landing(
                &project.join(pons_core::PONS_DIR).join("pons.db"),
                &result.commit_id,
                &result.change_id,
                &result.lane,
            )
            .map_err(|_| UNKNOWN)?
        {
            return Err(UNKNOWN.into());
        }
        let mut completed = self.clone();
        completed.outcome = Outcome::RecordedLocally {
            commit_id: result.commit_id.clone(),
            verified_ms: now_ms(),
        };
        update(root, |chat| completed.record(&mut chat.state, Some(self))).map_err(|_| UNKNOWN)?;
        Ok(())
    }

    // Both histories have already passed valid_history. Only a second
    // gate and the final local confirmation can advance a pending claim.
    pub(super) fn continues(&self, pending: &Self) -> bool {
        self.attempt == pending.attempt
            && self.conversation == pending.conversation
            && self.target == pending.target
            && self.lane == pending.lane
            && self.change == pending.change
            && self.plan == pending.plan
            && self.claimed_ms == pending.claimed_ms
            && self.approval_ids.starts_with(&pending.approval_ids)
    }

    pub(super) fn unverified(&self) -> bool {
        matches!(self.outcome, Outcome::Unverified)
    }

    pub(super) fn valid(&self, scope: &str) -> bool {
        self.conversation == scope
            && match self.approval_ids.as_slice() {
                [a] => *a > 0,
                [a, b] => *a > 0 && *b > 0 && a != b,
                _ => false,
            }
            && [
                &self.attempt,
                &self.lane,
                &self.target,
                &self.change,
                &self.plan,
            ]
            .iter()
            .all(|s| s.len() == 64 && valid_hash(s))
            && match &self.outcome {
                Outcome::Unverified => true,
                Outcome::RecordedLocally { commit_id, .. } => valid_hash(commit_id),
            }
    }
}

// One row per attempt, including when the owner reviewed two gates.
// A checkpoint can span projects. Only the project summary pins the target.
pub(super) fn valid_history(rows: &[Receipt], scope: &str) -> bool {
    let mut attempts = std::collections::HashSet::new();
    rows.len() <= KEEP
        && rows
            .iter()
            .all(|r| r.valid(scope) && attempts.insert(&r.attempt))
}

/// Only the project owner's snapshot has access to this projection. Do not
/// expose receipt internals (plans, lane fingerprints, approval handles).
#[derive(Serialize)]
pub(super) struct Summary<'a> {
    retained: usize,
    pub(super) unverified: usize,
    pub(super) history_truncated: bool,
    #[serde(skip)]
    pub(super) latest: Option<&'a Outcome>,
}

/// Attempts are stored in claim order. Parallel landings can finish in
/// another order, so use confirmation time for the last verified result.
pub(super) fn summary(state: &ChatState) -> Result<Summary<'_>, String> {
    let scope = fingerprint(&state.repo);
    let rows = &state.landing_receipts;
    if !valid_history(rows, &scope) || rows.iter().any(|r| r.target != scope) {
        return Err("Cannot verify project landing evidence".into());
    }
    let latest = rows
        .iter()
        .rev()
        .filter_map(|r| match &r.outcome {
            Outcome::RecordedLocally { verified_ms, .. } => Some((*verified_ms, &r.outcome)),
            Outcome::Unverified => None,
        })
        .max_by_key(|(time, _)| *time)
        .map(|(_, result)| result);
    Ok(Summary {
        retained: rows.len(),
        unverified: rows.iter().filter(|r| r.unverified()).count(),
        history_truncated: state.landing_history_truncated,
        latest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(id: u64) -> Receipt {
        Receipt {
            attempt: fingerprint(&id.to_string()),
            conversation: fingerprint("origin"),
            target: fingerprint("target"),
            lane: fingerprint("lane"),
            change: fingerprint("change"),
            plan: fingerprint("plan"),
            approval_ids: vec![id],
            claimed_ms: 1,
            outcome: Outcome::Unverified,
        }
    }

    #[test]
    fn each_gate_updates_only_its_own_attempt_and_history_is_bounded() {
        let mut state = ChatState {
            repo: "origin".into(),
            ..Default::default()
        };
        let first = receipt(1);
        first.record(&mut state, None).unwrap();
        assert!(first.record(&mut state, None).is_err());
        let mut second = first.clone();
        second.approval_ids.push(2);
        second.record(&mut state, Some(&first)).unwrap();
        assert_eq!(state.landing_receipts, vec![second.clone()]);
        assert!(first.record(&mut state, Some(&first)).is_err());
        let mut wrong = second.clone();
        wrong.conversation = fingerprint("another");
        assert!(wrong.record(&mut state, Some(&second)).is_err());
        for id in 3..=17 {
            receipt(id).record(&mut state, None).unwrap();
        }
        let full = state.landing_receipts.clone();
        assert!(receipt(18).record(&mut state, None).is_err());
        assert_eq!(state.landing_receipts, full);
        assert!(!state.landing_history_truncated);
        let mut confirmed = second.clone();
        confirmed.outcome = Outcome::RecordedLocally {
            commit_id: "a".repeat(40),
            verified_ms: 10,
        };
        assert!(receipt(3).record(&mut state, Some(&second)).is_err());
        confirmed.record(&mut state, Some(&second)).unwrap();
        assert!(second.record(&mut state, Some(&confirmed)).is_err());
        receipt(18).record(&mut state, None).unwrap();
        assert!(state.landing_history_truncated);
        assert_eq!(state.landing_receipts.len(), KEEP);
        assert_eq!(state.landing_receipts[0], receipt(18));
        assert!(second.record(&mut state, Some(&second)).is_err());
    }

    #[test]
    fn rotation_preserves_pending_and_recent_confirmations_in_claim_order() {
        let mut state = ChatState {
            repo: "origin".into(),
            ..Default::default()
        };
        for id in 1..=16 {
            receipt(id).record(&mut state, None).unwrap();
        }
        for (id, verified_ms) in [(5, 7), (6, 7), (2, 10)] {
            let pending = receipt(id);
            let mut done = pending.clone();
            done.outcome = Outcome::RecordedLocally {
                commit_id: "a".repeat(40),
                verified_ms,
            };
            done.record(&mut state, Some(&pending)).unwrap();
        }
        receipt(17).record(&mut state, None).unwrap();
        let rows = &state.landing_receipts;
        assert_eq!(rows.len(), KEEP);
        assert_eq!(rows.last(), Some(&receipt(1)));
        assert_eq!(
            rows.iter().map(|r| r.approval_ids[0]).collect::<Vec<_>>(),
            (1..=17).rev().filter(|id| *id != 5).collect::<Vec<_>>()
        );
        let mut gate = receipt(1);
        gate.approval_ids.push(18);
        gate.record(&mut state, Some(&receipt(1))).unwrap();
        assert_eq!(state.landing_receipts.last(), Some(&gate));
        state.landing_receipts.push(receipt(19));
        let malformed = state.landing_receipts.clone();
        assert!(receipt(20).record(&mut state, None).is_err());
        assert_eq!(state.landing_receipts, malformed);
    }

    #[test]
    fn summary_uses_completion_order_and_retains_uncertainty() {
        let mut state = ChatState {
            repo: "origin".into(),
            ..Default::default()
        };
        let mut first = receipt(1);
        first.target = first.conversation.clone();
        let mut second = receipt(2);
        second.target = first.target.clone();
        let mut third = receipt(3);
        third.target = first.target.clone();
        first.outcome = Outcome::RecordedLocally {
            commit_id: "a".repeat(40),
            verified_ms: 10,
        };
        second.outcome = Outcome::RecordedLocally {
            commit_id: "b".repeat(40),
            verified_ms: 9,
        };
        state.landing_receipts = vec![third, second, first.clone()];
        let view = summary(&state).unwrap();
        assert_eq!(view.latest, Some(&first.outcome));
        assert_eq!(view.unverified, 1);
        assert_eq!(
            serde_json::to_value(view).unwrap(),
            serde_json::json!({
                "retained":3,"unverified":1,"history_truncated":false
            })
        );
        state.landing_receipts.push(first);
        assert!(summary(&state).is_err());
        state.landing_receipts.pop();
        state.landing_receipts[0].target = fingerprint("elsewhere");
        assert!(summary(&state).is_err());
        state.landing_receipts[0] = receipt(4);
        state.landing_receipts[0].target = fingerprint("origin");
        state.landing_receipts[0].conversation = fingerprint("different");
        assert!(summary(&state).is_err());
    }

    #[test]
    fn pending_attempt_requires_the_same_plan_and_prior_gates() {
        let first = receipt(1);
        let mut both = first.clone();
        both.approval_ids.push(2);
        assert!(both.continues(&first));
        assert!(!first.continues(&both));
        let mut confirmed = both.clone();
        confirmed.outcome = Outcome::RecordedLocally {
            commit_id: "a".repeat(40),
            verified_ms: 10,
        };
        assert!(confirmed.continues(&both));
        assert!(confirmed.continues(&first));
        for field in [
            "attempt",
            "conversation",
            "target",
            "lane",
            "change",
            "plan",
            "claimed_ms",
            "approval_ids",
        ] {
            let mut changed = serde_json::to_value(&confirmed).unwrap();
            changed[field] = match field {
                "claimed_ms" => serde_json::json!(2),
                "approval_ids" => serde_json::json!([2, 1]),
                _ => serde_json::json!(fingerprint("different")),
            };
            assert!(
                !serde_json::from_value::<Receipt>(changed)
                    .unwrap()
                    .continues(&first),
                "{field}"
            );
        }
    }

    #[test]
    fn checkpoint_requires_bounded_unique_attempts_and_distinct_gates() {
        let scope = fingerprint("origin");
        let mut rows: Vec<_> = (1..=KEEP as u64).map(receipt).collect();
        rows[0].approval_ids.push(20);
        assert!(valid_history(&rows, &scope));
        rows.push(receipt(21));
        assert!(!valid_history(&rows, &scope));
        rows.pop();
        for gates in [vec![0], vec![1, 1], vec![0, 1], vec![1, 0]] {
            rows[0].approval_ids = gates;
            assert!(!valid_history(&rows, &scope));
        }
        rows[0] = receipt(2);
        rows[0].outcome = Outcome::RecordedLocally {
            commit_id: "a".repeat(40),
            verified_ms: 10,
        };
        assert!(!valid_history(&rows, &scope));
    }

    #[test]
    fn checkpoint_rejects_misbound_or_free_text_evidence() {
        let mut r = receipt(1);
        assert!(r.valid(&fingerprint("origin")));
        assert!(!r.valid(&fingerprint("another")));
        r.outcome = Outcome::RecordedLocally {
            commit_id: "unexpected-text".into(),
            verified_ms: 1,
        };
        assert!(!r.valid(&fingerprint("origin")));
    }
}
