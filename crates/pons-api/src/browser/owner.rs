//! Owner-only view. The revision is a stale-response guard, never proof of
//! identity. Authenticate the owner independently before exposing either API.
use super::{Session, Stop};
use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub(super) struct Revision(String);

impl std::fmt::Debug for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[private]")
    }
}

impl Revision {
    pub(super) fn new() -> Result<Self, Stop> {
        let mut bytes = [0; 16];
        pons_platform::random(&mut bytes).map_err(|_| Stop::Unavailable)?;
        Ok(Self(format!("{:032x}", u128::from_le_bytes(bytes))))
    }
}

#[derive(Serialize)]
pub struct OwnerCard<'a> {
    pub conversation: &'a str,
    pub actor: &'a str,
    pub run: &'a str,
    pub origin: &'a str,
    pub revision: &'a str,
    pub approved: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerAction {
    Allow,
    Deny,
    TakeOver,
}

impl Session {
    pub fn owner_card(&self, conversation: &str) -> Option<OwnerCard<'_>> {
        let agent = self.agent.as_ref()?;
        if !agent.lease.available() {
            return None;
        }
        let review = agent.pending.as_ref().or(agent.approved.as_ref())?;
        let run = review.requester();
        (run.conversation == conversation).then_some(OwnerCard {
            conversation: &run.conversation,
            actor: &run.actor,
            run: &run.run,
            origin: review.origin(),
            revision: &review.revision.0,
            approved: agent.approved.is_some(),
        })
    }

    pub fn owner_action(
        &mut self,
        conversation: &str,
        revision: &str,
        action: OwnerAction,
    ) -> Result<(), Stop> {
        let card = self.owner_card(conversation).ok_or(Stop::StaleReview)?;
        if card.revision != revision {
            return Err(Stop::StaleReview);
        }
        match action {
            OwnerAction::TakeOver => {
                self.take_over();
                Ok(())
            }
            OwnerAction::Allow | OwnerAction::Deny => {
                let pending = self
                    .agent
                    .as_ref()
                    .and_then(|a| a.pending.clone())
                    .ok_or(Stop::StaleReview)?;
                self.decide(&pending, matches!(action, OwnerAction::Allow))
            }
        }
    }
}
