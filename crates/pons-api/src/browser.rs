//! Process-local browser consent for one disposable browser context.
//!
//! The daemon owns the session and the mapping from an authenticated
//! conversation/run to its lease. Neither leases nor owner decisions are
//! agent-supplied wire data. No profile access or agent tools here.

#[cfg(target_os = "macos")]
mod driver;
#[cfg(target_os = "macos")]
pub use driver::{Driver, DriverError, OwnerFrame};
mod owner;
pub use owner::{OwnerAction, OwnerCard};
mod read;
pub use read::{Document, PageItem, ReadError, ReadTicket};

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use url::{Host, Url};

/// A capability held by the daemon for exactly one run. Never serialize it.
#[derive(Clone)]
pub struct Lease(Arc<AtomicU8>);

impl Lease {
    const FRESH: u8 = 0;
    const RETIRED: u8 = 2;

    #[cfg(target_os = "macos")]
    fn attach(&self) -> bool {
        const ATTACHED: u8 = 1;
        self.0
            .compare_exchange(Self::FRESH, ATTACHED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn retire(&self) {
        self.0.store(Self::RETIRED, Ordering::Release);
    }

    fn available(&self) -> bool {
        self.0.load(Ordering::Acquire) != Self::RETIRED
    }
}

/// Identity for owner review, supplied by the authenticated dispatcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub conversation: String,
    pub actor: String,
    pub run: String,
}

/// Only the origin and requesting run are suitable for the owner prompt.
/// Keep the decision bound to the original request even for repeated URLs.
#[derive(Clone, Debug)]
pub struct Review {
    id: Arc<()>,
    revision: owner::Revision,
    origin: String,
    requester: Run,
}

impl Review {
    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn requester(&self) -> &Run {
        &self.requester
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    Unavailable,
    InvalidRun,
    OwnerControl,
    WrongRun,
    InvalidSite,
    ApprovalRequired,
    StaleReview,
    OwnerOnly,
}

/// Classification is the trusted driver's responsibility. Until a separate
/// input policy exists even ordinary clicks and form fills stay owner-only.
#[derive(Clone, Copy)]
pub enum Operation {
    Navigate,
    ReadRedacted,
    Input,
    Screenshot,
    Sensitive,
    Unknown,
}

struct Agent {
    requester: Run,
    lease: Lease,
    pending: Option<Review>,
    approved: Option<Review>,
}

/// One active run and at most one approved origin. Starts under owner control.
#[derive(Default)]
pub struct Session {
    agent: Option<Agent>,
}

impl Session {
    /// Owner path only. Bind a fresh disposable context after the previous
    /// browser has stopped. No owner profile or extension state may carry over.
    pub fn hand_back(&mut self, requester: Run) -> Result<Lease, Stop> {
        self.take_over();
        if [&requester.conversation, &requester.actor, &requester.run]
            .iter()
            .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
        {
            return Err(Stop::InvalidRun);
        }
        let lease = Lease(Arc::new(AtomicU8::new(Lease::FRESH)));
        self.agent = Some(Agent {
            requester,
            lease: lease.clone(),
            pending: None,
            approved: None,
        });
        Ok(lease)
    }

    /// Invalidate queued actions, pending decisions and in-flight results
    /// before giving the owner control or ending a run.
    pub fn take_over(&mut self) {
        if let Some(agent) = self.agent.take() {
            agent.lease.retire();
        }
    }

    fn bound(&self, lease: &Lease) -> Result<&Agent, Stop> {
        let agent = self.agent.as_ref().ok_or(Stop::OwnerControl)?;
        if !Arc::ptr_eq(&agent.lease.0, &lease.0) {
            return Err(Stop::WrongRun);
        }
        if !lease.available() {
            return Err(Stop::Unavailable);
        }
        Ok(agent)
    }

    /// Replacing a request suspends access even if the owner later declines.
    pub fn request_site(&mut self, lease: &Lease, target: &str) -> Result<Review, Stop> {
        self.bound(lease)?;
        let agent = self.agent.as_mut().ok_or(Stop::OwnerControl)?;
        agent.pending = None;
        agent.approved = None;
        let review = Review {
            id: Arc::new(()),
            revision: owner::Revision::new()?,
            origin: site(target)?,
            requester: agent.requester.clone(),
        };
        agent.pending = Some(review.clone());
        Ok(review)
    }

    /// Owner path only. A stale reply cannot consume the current request.
    pub fn decide(&mut self, review: &Review, allow: bool) -> Result<(), Stop> {
        let agent = self.agent.as_mut().ok_or(Stop::OwnerControl)?;
        if !agent.lease.available() {
            return Err(Stop::Unavailable);
        }
        let current = agent.pending.as_ref().ok_or(Stop::StaleReview)?;
        if !Arc::ptr_eq(&current.id, &review.id) {
            return Err(Stop::StaleReview);
        }
        agent.approved = allow.then(|| current.clone());
        agent.pending = None;
        Ok(())
    }

    /// Recheck the actual destination on every redirect and the committed
    /// frame before each read. The caller must serialize dispatch with
    /// takeover and check again before returning any redacted result.
    pub fn check(
        &self,
        lease: &Lease,
        review: &Review,
        target: &str,
        op: Operation,
    ) -> Result<(), Stop> {
        let agent = self.bound(lease)?;
        match op {
            Operation::Navigate | Operation::ReadRedacted => {}
            Operation::Input
            | Operation::Sensitive
            | Operation::Screenshot
            | Operation::Unknown => return Err(Stop::OwnerOnly),
        }
        let approved = agent.approved.as_ref().ok_or(Stop::ApprovalRequired)?;
        if !Arc::ptr_eq(&approved.id, &review.id) {
            return Err(Stop::StaleReview);
        }
        if approved.origin != site(target)? {
            return Err(Stop::ApprovalRequired);
        }
        Ok(())
    }
}

// Only canonical HTTPS DNS origins. This is a consent check, not DNS or
// network isolation. The driver must independently restrict network access.
fn site(target: &str) -> Result<String, Stop> {
    if !target
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        || target
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err(Stop::InvalidSite);
    }
    let authority = target[8..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() || authority.contains(['@', '%']) || authority.ends_with(':') {
        return Err(Stop::InvalidSite);
    }
    let url = Url::parse(target).map_err(|_| Stop::InvalidSite)?;
    let Some(Host::Domain(host)) = url.host() else {
        return Err(Stop::InvalidSite);
    };
    if !host.contains('.')
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.len() > 253
        || url.port() == Some(0)
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(Stop::InvalidSite);
    }
    Ok(url.origin().ascii_serialization())
}
