//! `pons publish`: send local landings to GitHub through pull requests.
//!
//! Runs in the caller's process, like checks: the GitHub CLI (`gh`) is called
//! here with the caller's login, and repo changes go through [`dispatch`] as
//! small requests (`PublishStatus`, `PublishBranch`, `PublishRecord`), so the
//! daemon's repo thread never waits on GitHub.
//!
//! Oldest first, a batch at a time (#165): the leading unpublished landings
//! (up to [`PublishOptions::batch`]) go to one branch and one pull request,
//! so one CI run tests them together. Wait until every check, and every
//! check the trunk's branch rules require, has passed (#196); squash-merge
//! with every landing's trailers in the message; fetch (which swaps the
//! squash commit in for all of them); then the next batch. `batch = 1` is
//! one pull request per landing.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use pons_engine::{BranchPush, PrRecord, PublishState, PublishStatus, UnpublishedLanding};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::approvals::DispatchHold;
use crate::titles::{MAX_TITLE, short_title};
use crate::{Request, decode, dispatch};

/// How `publish` runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishOptions {
    /// Keep going (polling CI) until everything is published, something
    /// fails, or `timeout_secs` passes. Without it, publish advances as far
    /// as it can without waiting and returns.
    pub wait: bool,
    pub timeout_secs: u64,
    /// Seconds between polls while waiting on CI.
    pub interval_secs: u64,
    /// The most landings one pull request carries (#165): queued landings
    /// are published together, one CI run and one squash commit for all of
    /// them. 1 is one pull request per landing.
    #[serde(default = "default_batch")]
    pub batch: usize,
}

/// [`PublishOptions::batch`]'s default.
pub const DEFAULT_BATCH: usize = 10;

fn default_batch() -> usize {
    DEFAULT_BATCH
}

impl Default for PublishOptions {
    fn default() -> Self {
        Self {
            wait: false,
            timeout_secs: 30 * 60,
            interval_secs: 10,
            batch: DEFAULT_BATCH,
        }
    }
}

/// One thing `publish` did.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishAction {
    /// The landing, or a batch's oldest landing.
    pub change_id: String,
    /// "opened_pr", "pushed_branch", "closed_pr", "checks_pending",
    /// "checks_failed", "blocked" or "merged".
    pub action: String,
    #[serde(default)]
    pub pr_url: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    /// A batch's landings (change ids, oldest first) when the pull request
    /// carries more than one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishOutcome {
    pub actions: Vec<PublishAction>,
    /// Pull requests merged in this run.
    pub merged: usize,
    /// Everything on local trunk is on the remote.
    pub done: bool,
    /// Stopped while CI is still running (run again, or use `--wait`).
    pub waiting: bool,
    /// `--wait` gave up after its timeout.
    #[serde(default)]
    pub timed_out: bool,
    /// Why publishing stopped: failed checks, a refused merge, and so on.
    #[serde(default)]
    pub failed: Option<String>,
    /// What's still unpublished, after this run.
    pub status: PublishStatus,
}

/// Show what's waiting to be published, without contacting GitHub.
pub async fn publish_status(repo: &Path) -> Result<PublishStatus, String> {
    decode(dispatch(repo, Request::PublishStatus { fetch: false }).await?)
}

/// Advance publication of local landings through pull requests.
pub async fn publish(repo: &Path, options: &PublishOptions) -> Result<PublishOutcome, String> {
    // MCP already captured the source before owner approval. Direct CLI
    // calls from a run must bind that run too, never the requested target.
    let hold = match DispatchHold::current() {
        Some(original) => original,
        None => DispatchHold::check(repo, "pons_publish", &Value::Null)?,
    };
    hold.during(publish_inner(repo, options)).await
}

fn check_hold() -> Result<(), String> {
    if let Some(hold) = DispatchHold::current() {
        hold.recheck()?;
    }
    Ok(())
}

async fn publish_inner(repo: &Path, options: &PublishOptions) -> Result<PublishOutcome, String> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(options.timeout_secs);
    let mut actions = Vec::new();
    let mut merged = 0;
    // A ceiling on steps without waiting, against loops a bug could cause.
    let mut steps = 0;
    loop {
        check_hold()?;
        steps += 1;
        let status: PublishStatus =
            decode(dispatch(repo, Request::PublishStatus { fetch: true }).await?)?;
        if let Some(e) = &status.fetch_error {
            return Err(format!("couldn't fetch before publishing: {e}"));
        }
        let finish = |status: PublishStatus,
                      actions: Vec<PublishAction>,
                      waiting: bool,
                      timed_out: bool,
                      failed: Option<String>| {
            Ok(PublishOutcome {
                actions,
                merged,
                done: status.landings.is_empty(),
                waiting,
                timed_out,
                failed,
                status,
            })
        };
        let unit = next_unit(&status, options.batch);
        let Some(landing) = unit.first() else {
            return finish(status, actions, false, false, None);
        };
        if steps > 200 {
            return Err(format!(
                "publishing made no progress on {} after 200 steps",
                landing.change_id
            ));
        }
        if let Some(pr) = &landing.pr
            && !pr.awaiting_merge
            && unit.len() > options.batch.max(1)
            && matches!(pr.state, PublishState::ChecksFailed | PublishState::Blocked)
        {
            // A failed batch, published again with a smaller --batch (e.g.
            // 1, to find the landing that broke it): replace its PR.
            actions.push(split_batch(repo, &status, &unit, pr).await?);
            continue;
        }
        match step(repo, &status, &unit).await? {
            Step::Progress(action) => actions.push(action),
            Step::Pending(action) => {
                actions.push(action);
                if !options.wait {
                    let status = publish_status(repo).await?;
                    return finish(status, actions, true, false, None);
                }
                if Instant::now() >= deadline {
                    let status = publish_status(repo).await?;
                    return finish(status, actions, true, true, None);
                }
                steps = 0;
                tokio::time::sleep(Duration::from_secs(options.interval_secs)).await;
            }
            Step::Merged(action) => {
                merged += 1;
                actions.push(action);
                // #166: watch trunk's CI after the merge.
                crate::trunk::watch_after_merge(repo);
            }
            Step::Failed(action) => {
                let why = action.detail.clone().unwrap_or_default();
                actions.push(action);
                let status = publish_status(repo).await?;
                return finish(status, actions, false, false, Some(why));
            }
        }
    }
}

/// Only `publish`'s first step, for one landing: open its pull request if
/// it's next in line (the oldest unpublished landing) and has none yet
/// (or report the one it has).
/// Merges nothing, neither this landing (its PR may still get edited, e.g.
/// cross-linked by `pons set land`) nor earlier ones the caller didn't ask
/// to publish. `Ok(None)` when an earlier landing is ahead of it.
pub(crate) async fn open_pr(repo: &Path, change_id: &str) -> Result<Option<PublishAction>, String> {
    let status: PublishStatus =
        decode(dispatch(repo, Request::PublishStatus { fetch: true }).await?)?;
    if let Some(e) = &status.fetch_error {
        return Err(format!("couldn't fetch before publishing: {e}"));
    }
    let Some(landing) = status.landings.first() else {
        return Err(format!("{change_id} isn't waiting to be published"));
    };
    if landing.change_id != change_id {
        if status.landings.iter().any(|l| l.change_id == change_id) {
            return Ok(None);
        }
        return Err(format!("{change_id} isn't waiting to be published"));
    }
    if let Some(pr) = &landing.pr {
        return Ok(Some(PublishAction {
            change_id: change_id.to_owned(),
            action: "opened_pr".into(),
            pr_url: Some(pr.url.clone()),
            detail: None,
            batch: Vec::new(),
        }));
    }
    let unit = std::slice::from_ref(landing);
    match step(repo, &status, unit).await? {
        Step::Progress(action) | Step::Pending(action) | Step::Merged(action) => Ok(Some(action)),
        Step::Failed(action) => Err(action.detail.unwrap_or_else(|| action.action.clone())),
    }
}

enum Step {
    /// Did something; go round again.
    Progress(PublishAction),
    /// CI is still running.
    Pending(PublishAction),
    Merged(PublishAction),
    /// Stop: needs a person.
    Failed(PublishAction),
}

/// The landings the next pull request carries, oldest first: the PR the
/// oldest landing already has (every leading landing recorded with the same
/// pull request), else up to `max` leading landings that have none.
fn next_unit(status: &PublishStatus, max: usize) -> Vec<UnpublishedLanding> {
    let Some(first) = status.landings.first() else {
        return Vec::new();
    };
    match &first.pr {
        Some(pr) => status
            .landings
            .iter()
            .take_while(|l| l.pr.as_ref().is_some_and(|p| p.number == pr.number))
            .cloned()
            .collect(),
        None => status
            .landings
            .iter()
            .take(max.max(1))
            .take_while(|l| l.pr.is_none())
            .cloned()
            .collect(),
    }
}

fn act(
    unit: &[UnpublishedLanding],
    kind: &str,
    pr: Option<&PrRecord>,
    detail: Option<String>,
) -> PublishAction {
    PublishAction {
        change_id: unit[0].change_id.clone(),
        action: kind.to_owned(),
        pr_url: pr.map(|p| p.url.clone()),
        detail,
        batch: if unit.len() > 1 {
            unit.iter().map(|l| l.change_id.clone()).collect()
        } else {
            Vec::new()
        },
    }
}

async fn step(
    repo: &Path,
    status: &PublishStatus,
    unit: &[UnpublishedLanding],
) -> Result<Step, String> {
    let last = unit.last().ok_or("nothing to publish")?;
    let Some(mut pr) = unit[0].pr.clone() else {
        // No pull request yet: push the branch and open one.
        let pushed = push_branch(repo, unit).await?;
        // An older daemon pushes only the oldest landing: publish just that.
        let unit = match unit.iter().position(|l| l.commit_id == pushed.commit_id) {
            Some(i) => &unit[..=i],
            None => {
                return Err(format!(
                    "pushed {} to {}, which isn't one of the landings being published",
                    pushed.commit_id, pushed.branch
                ));
            }
        };
        let (title, body) = unit_text(unit);
        let url = gh_create(&status.root, &status.trunk, &pushed.branch, &title, &body).await?;
        let pr = PrRecord {
            number: pr_number(&url)?,
            url,
            branch: pushed.branch,
            head_commit: pushed.commit_id,
            state: PublishState::ChecksPending,
            detail: None,
            awaiting_merge: false,
            merged_commit: None,
            updated_at: 0,
        };
        record(repo, unit, &pr).await?;
        let detail =
            (unit.len() > 1).then(|| format!("{} landings in one pull request", unit.len()));
        return Ok(Step::Progress(act(unit, "opened_pr", Some(&pr), detail)));
    };
    let action =
        |kind: &str, pr: &PrRecord, detail: Option<String>| act(unit, kind, Some(pr), detail);

    let view = gh_view(&status.root, pr.number).await?;
    if pr.awaiting_merge {
        return confirm_merge(repo, status, unit, pr, view).await;
    }
    if pr.state == PublishState::Merged && view.state == "MERGED" {
        return Ok(Step::Failed(action(
            "blocked",
            &pr,
            Some(format!(
                "pull request #{} is merged, but fetch didn't find its squash commit on {}/{}; \
                 check the merge commit kept the Pons-Change trailer{}",
                pr.number,
                status.remote.as_deref().unwrap_or("the remote"),
                status.trunk,
                if unit.len() > 1 { "s" } else { "" }
            )),
        )));
    }
    match view.state.as_str() {
        "MERGED" => {
            // Merged outside Pons (e.g. on github.com): the next fetch adopts it.
            pr.state = PublishState::Merged;
            pr.detail = None;
            record(repo, unit, &pr).await?;
            return Ok(Step::Merged(action("merged", &pr, None)));
        }
        "CLOSED" => {
            pr.state = PublishState::Blocked;
            pr.detail = Some(format!(
                "pull request #{} was closed without merging; reopen it, or remove the landing",
                pr.number
            ));
            record(repo, unit, &pr).await?;
            return Ok(Step::Failed(action("blocked", &pr, pr.detail.clone())));
        }
        _ => {}
    }
    if pr.head_commit != last.commit_id {
        // The landings were rebased (the remote moved on), or one left the
        // batch: update the branch.
        let pushed = push_branch(repo, unit).await?;
        if pushed.branch != pr.branch {
            // The branch the pull request is on no longer fits what it
            // carries (a batch shrank to one landing): start a new one.
            close_pr(
                status,
                &pr,
                "Pons republishes these landings in a new pull request.",
            )
            .await;
            check_hold()?;
            for landing in unit {
                forget(repo, landing).await?;
            }
            return Ok(Step::Progress(action(
                "closed_pr",
                &pr,
                Some("the landings it carried changed; a new pull request follows".into()),
            )));
        }
        pr.head_commit = pushed.commit_id;
        pr.state = PublishState::ChecksPending;
        pr.detail = None;
        record(repo, unit, &pr).await?;
        if unit.len() > 1 {
            // Best effort: the list of landings may have changed.
            let (_, body) = unit_text(unit);
            let _ = gh(
                &status.root,
                vec![
                    "pr".into(),
                    "edit".into(),
                    pr.number.to_string(),
                    "--body".into(),
                    body,
                ],
            )
            .await;
        }
        return Ok(Step::Progress(action(
            "pushed_branch",
            &pr,
            Some(if unit.len() > 1 {
                "the landings were rebased; their pull request was updated".into()
            } else {
                "the landing was rebased; its pull request was updated".into()
            }),
        )));
    }
    let now = unix_now();
    let checks = match view.checks(&[], now) {
        Checks::Passed if view.base != status.trunk => Checks::Blocked(format!(
            "the PR base is missing or differs from {}",
            status.trunk
        )),
        Checks::Passed if view.head != pr.head_commit => {
            Checks::Blocked("the PR head is missing or differs from the published landing".into())
        }
        // Never reuse rules across PRs or wait-loop iterations. For BLOCKED,
        // name missing checks when GitHub supplies the required list.
        Checks::Passed => match required_checks(&status.root, &status.trunk).await {
            Ok(required) => view.checks(&required, now),
            Err(reason) => Checks::Blocked(reason.into()),
        },
        result @ (Checks::Pending(_) | Checks::Blocked(_))
            if view.merge_state_status == "BLOCKED"
                && view.review_decision.as_deref().unwrap_or("").is_empty() =>
        {
            match required_checks(&status.root, &status.trunk).await {
                Ok(required) => view.checks(&required, now),
                Err(_) => result,
            }
        }
        result => result,
    };
    match checks {
        Checks::Failed(names) => {
            pr.state = PublishState::ChecksFailed;
            pr.detail = Some(format!("checks failed: {}", names.join(", ")));
            record(repo, unit, &pr).await?;
            Ok(Step::Failed(action(
                "checks_failed",
                &pr,
                Some(format!(
                    "pull request #{} failed checks: {} ({})",
                    pr.number,
                    names.join(", "),
                    pr.url
                )),
            )))
        }
        Checks::Pending(detail) => pending(repo, unit, &mut pr, detail).await,
        Checks::Blocked(why) => {
            pr.state = PublishState::Blocked;
            pr.detail = Some(why.clone());
            record(repo, unit, &pr).await?;
            Ok(Step::Failed(action(
                "blocked",
                &pr,
                Some(format!(
                    "pull request #{} can't merge: {why} ({})",
                    pr.number, pr.url
                )),
            )))
        }
        Checks::Passed => {
            let (title, body) = unit_text(unit);
            let subject = squash_subject(&title, pr.number);
            match gh_merge(&status.root, pr.number, &subject, &body, &pr.head_commit).await {
                Ok(()) => {
                    // Success may mean queued. Save before the independent
                    // read so a timeout cannot cause a second submission.
                    pr.awaiting_merge = true;
                    pr.state = PublishState::ChecksPending;
                    pr.detail = Some(AWAITING_MERGE.into());
                    record(repo, unit, &pr).await?;
                    let view = gh_view(&status.root, pr.number).await?;
                    confirm_merge(repo, status, unit, pr, view).await
                }
                // GitHub's view of the checks lagged ours (#196): wait, don't block.
                Err(e) if refused_until_checks(&e) => {
                    let detail = format!("GitHub won't merge until required checks pass: {e}");
                    pending(repo, unit, &mut pr, detail).await
                }
                Err(e) => {
                    pr.state = PublishState::Blocked;
                    pr.detail = Some(e.clone());
                    record(repo, unit, &pr).await?;
                    Ok(Step::Failed(action(
                        "blocked",
                        &pr,
                        Some(format!("merging pull request #{} failed: {e}", pr.number)),
                    )))
                }
            }
        }
    }
}

const AWAITING_MERGE: &str = "merge submitted, waiting for GitHub to confirm it";

async fn confirm_merge(
    repo: &Path,
    status: &PublishStatus,
    unit: &[UnpublishedLanding],
    mut pr: PrRecord,
    view: PrView,
) -> Result<Step, String> {
    let reason = if view.head != pr.head_commit || view.base != status.trunk {
        "the submitted head or base no longer matches"
    } else {
        match view.state.as_str() {
            "OPEN" => return pending(repo, unit, &mut pr, AWAITING_MERGE.into()).await,
            "MERGED" => {
                pr.awaiting_merge = false;
                pr.state = PublishState::Merged;
                pr.detail = None;
                record(repo, unit, &pr).await?;
                if let Some(remote) = &status.remote {
                    delete_remote_branch(&status.root, remote, &pr).await;
                }
                return Ok(Step::Merged(act(unit, "merged", Some(&pr), None)));
            }
            "CLOSED" => "the pull request was closed without merging",
            _ => "GitHub did not report a recognized pull request state",
        }
    };
    // Preserve the submission even when verification fails. A smaller batch
    // must not close and replace a PR that may already have been merged.
    let detail = format!(
        "cannot confirm merge of pull request #{}: {reason}",
        pr.number
    );
    pr.state = PublishState::Blocked;
    pr.detail = Some(detail.clone());
    record(repo, unit, &pr).await?;
    Ok(Step::Failed(act(unit, "blocked", Some(&pr), Some(detail))))
}

/// Close a failed or blocked batch's pull request and forget it, so its
/// landings are published again in smaller batches.
async fn split_batch(
    repo: &Path,
    status: &PublishStatus,
    unit: &[UnpublishedLanding],
    pr: &PrRecord,
) -> Result<PublishAction, String> {
    close_pr(
        status,
        pr,
        "Pons republishes these landings in smaller pull requests.",
    )
    .await;
    check_hold()?;
    for landing in unit {
        forget(repo, landing).await?;
    }
    Ok(act(
        unit,
        "closed_pr",
        Some(pr),
        Some(format!(
            "pull request #{} ({}) is replaced by smaller ones",
            pr.number,
            pr.state.as_str()
        )),
    ))
}

/// Best effort: GitHub may have closed it already.
async fn close_pr(status: &PublishStatus, pr: &PrRecord, comment: &str) {
    let _ = gh(
        &status.root,
        vec![
            "pr".into(),
            "close".into(),
            pr.number.to_string(),
            "--comment".into(),
            comment.into(),
        ],
    )
    .await;
    if let Some(remote) = &status.remote {
        delete_remote_branch(&status.root, remote, pr).await;
    }
}

/// Keep waiting on a pull request's checks.
async fn pending(
    repo: &Path,
    unit: &[UnpublishedLanding],
    pr: &mut PrRecord,
    detail: String,
) -> Result<Step, String> {
    if pr.state != PublishState::ChecksPending || pr.detail.as_deref() != Some(&detail) {
        pr.state = PublishState::ChecksPending;
        pr.detail = Some(detail.clone());
        record(repo, unit, pr).await?;
    }
    Ok(Step::Pending(act(
        unit,
        "checks_pending",
        Some(pr),
        Some(detail),
    )))
}

/// Whether `gh pr merge` refused only because checks GitHub requires
/// haven't passed yet (gh says "the base branch policy prohibits the merge"
/// while GitHub reports the PR `BLOCKED`).
fn refused_until_checks(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("base branch policy prohibits")
        || e.contains("required status check")
        || (e.contains("status check")
            && ["expected", "in progress", "pending", "queued"]
                .iter()
                .any(|w| e.contains(w)))
}

async fn push_branch(repo: &Path, unit: &[UnpublishedLanding]) -> Result<BranchPush, String> {
    check_hold()?;
    let first = &unit[0];
    let through = unit
        .last()
        .filter(|l| l.change_id != first.change_id)
        .map(|l| l.change_id.clone());
    decode(
        dispatch(
            repo,
            Request::PublishBranch {
                change_id: first.change_id.clone(),
                through,
            },
        )
        .await?,
    )
}

/// Remember the pull request for every landing it carries.
async fn record(repo: &Path, unit: &[UnpublishedLanding], pr: &PrRecord) -> Result<(), String> {
    for landing in unit {
        dispatch(
            repo,
            Request::PublishRecord {
                change_id: landing.change_id.clone(),
                pr: Some(pr.clone()),
            },
        )
        .await?;
    }
    Ok(())
}

async fn forget(repo: &Path, landing: &UnpublishedLanding) -> Result<(), String> {
    dispatch(
        repo,
        Request::PublishRecord {
            change_id: landing.change_id.clone(),
            pr: None,
        },
    )
    .await
    .map(|_| ())
}

/// The squash commit's subject: the title and the pull request's number,
/// together no longer than a title may be.
fn squash_subject(title: &str, number: u64) -> String {
    let suffix = format!(" (#{number})");
    format!("{}{suffix}", short_title(title, MAX_TITLE - suffix.len()))
}

/// A pull request's title and body: [`pr_text`] for one landing; for a
/// batch, a list of its landings, then each landing's own text with its
/// trailers, so the squash commit carries every `Pons-Change` (#165).
pub fn unit_text(unit: &[UnpublishedLanding]) -> (String, String) {
    if let [landing] = unit {
        return pr_text(landing);
    }
    let texts: Vec<(String, String)> = unit.iter().map(pr_text).collect();
    let titles: Vec<&str> = texts.iter().map(|(t, _)| t.as_str()).collect();
    let joined = titles.join("; ");
    let title = if joined.chars().count() <= 100 {
        joined
    } else {
        let suffix = format!(" and {} more", titles.len() - 1);
        format!(
            "{}{suffix}",
            short_title(titles[0], MAX_TITLE - suffix.len())
        )
    };
    let mut body = format!(
        "{} landings, published together:\n\n{}",
        unit.len(),
        titles
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{}. {t}", i + 1))
            .collect::<Vec<_>>()
            .join("\n")
    );
    for (i, (title, text)) in texts.iter().enumerate() {
        body.push_str(&format!("\n\n{}. {title}", i + 1));
        if !text.is_empty() {
            body.push_str("\n\n");
            body.push_str(text);
        }
    }
    (title, body)
}

/// The pull request's title and body: the landing's message, whose last
/// paragraph is the Pons trailers. The squash commit gets the same body, so
/// provenance survives the merge. A first line too long for a title is cut
/// there and kept whole at the top of the body (L114).
pub fn pr_text(landing: &UnpublishedLanding) -> (String, String) {
    let message = landing.message.trim();
    let (title, rest) = match message.split_once('\n') {
        Some((title, rest)) => (title.trim().to_owned(), rest.trim().to_owned()),
        None => (message.to_owned(), String::new()),
    };
    let (title, mut body) = if title.is_empty() {
        (format!("Changes from lane {}", landing.lane), rest)
    } else {
        let short = short_title(&title, MAX_TITLE);
        if short == title {
            (title, rest)
        } else if rest.is_empty() {
            (short, title)
        } else {
            (short, format!("{title}\n\n{rest}"))
        }
    };
    // Change sets (`pons set land`): link the other repos' pull requests.
    if let Some(section) = crate::sets::pr_set_section(message, &landing.change_id) {
        body = before_trailers(&body, &section);
    }
    if let Some(issue) = linked_issue(landing) {
        body = before_trailers(&body, &format!("Closes #{issue}"));
    }
    (title, body)
}

/// Add a paragraph before the trailers, which must stay the last paragraph.
fn before_trailers(body: &str, footer: &str) -> String {
    match body.rsplit_once("\n\n") {
        Some((text, trailers)) if trailers.starts_with("Pons-") => {
            format!("{text}\n\n{footer}\n\n{trailers}")
        }
        _ if body.starts_with("Pons-") => format!("{footer}\n\n{body}"),
        _ if body.is_empty() => footer.to_owned(),
        _ => format!("{body}\n\n{footer}"),
    }
}

/// Rewrite a landing's pull request body from [`pr_text`] (e.g. once the
/// other pull requests of its change set exist).
pub(crate) async fn relink_pr(repo: &Path, change_id: &str) -> Result<(), String> {
    let status = publish_status(repo).await?;
    let landing = status
        .landings
        .iter()
        .find(|l| l.change_id == change_id)
        .ok_or_else(|| format!("{change_id} isn't waiting to be published"))?;
    let pr = landing
        .pr
        .as_ref()
        .ok_or_else(|| format!("{change_id} has no pull request yet"))?;
    // A batch's body lists all its landings.
    let unit: Vec<UnpublishedLanding> = status
        .landings
        .iter()
        .take_while(|l| l.pr.as_ref().is_some_and(|p| p.number == pr.number))
        .cloned()
        .collect();
    let (_, body) = if unit.iter().any(|l| l.change_id == change_id) {
        unit_text(&unit)
    } else {
        pr_text(landing)
    };
    gh(
        &status.root,
        vec![
            "pr".into(),
            "edit".into(),
            pr.number.to_string(),
            "--body".into(),
            body,
        ],
    )
    .await
    .map(|_| ())
}

/// The GitHub issue a landing's lane worked on (`pons lane new --issue`),
/// once it's on GitHub.
fn linked_issue(landing: &UnpublishedLanding) -> Option<u64> {
    landing.issue
}

fn pr_number(url: &str) -> Result<u64, String> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("`gh pr create` printed {url:?}, not a pull request URL"))
}

// ---------- gh ----------

/// The GitHub CLI: `$PONS_GH`, else `gh` on PATH.
fn gh_program() -> String {
    std::env::var("PONS_GH")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "gh".to_owned())
}

const PUBLISH: &str = "publishing through pull requests";

/// Who a `gh` call acts as.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GhAs {
    /// The repo's credentials: the GitHub App's installation token when the
    /// app covers the repo, else its git account's (reads, comments, issue
    /// sync, PR edits).
    Repo,
    /// The repo's git account, or gh's own login for the system setup;
    /// never the App. For `gh pr create` and `gh pr merge`, because GitHub
    /// credits a squash commit to the pull request's author (L105).
    Author,
    /// Check write access and merge with the same resolved author credentials.
    Merge,
}

/// Run `gh` in the repo (so it finds the GitHub repo from the git remote).
async fn gh(root: &Path, args: Vec<String>) -> Result<String, String> {
    gh_as(root, args, PUBLISH, GhAs::Repo).await
}

/// [`gh`] as the repo's git account, for calls that author commits on trunk.
async fn gh_author(root: &Path, args: Vec<String>) -> Result<String, String> {
    gh_as(root, args, PUBLISH, GhAs::Author).await
}

/// [`gh`], naming what needs it (`purpose`) if `gh` isn't installed.
pub(crate) async fn gh_for(
    root: &Path,
    args: Vec<String>,
    purpose: &str,
) -> Result<String, String> {
    gh_as(root, args, purpose, GhAs::Repo).await
}

async fn gh_as(root: &Path, args: Vec<String>, purpose: &str, who: GhAs) -> Result<String, String> {
    let root = root.to_owned();
    // spawn_blocking does not inherit Tokio task locals. Carry the original
    // guard across credential resolution and the final access lookup.
    let hold = DispatchHold::current();
    let purpose = purpose.to_owned();
    let what = format!(
        "gh {}",
        args.iter().take(2).cloned().collect::<Vec<_>>().join(" ")
    );
    tokio::task::spawn_blocking(move || {
        let program = gh_program();
        // The repo's credentials for this call only (`GH_TOKEN`), never
        // gh's stored login or config, except for the system setup.
        let creds = match who {
            GhAs::Repo => pons_core::accounts::Credentials::for_root(&root)?,
            GhAs::Author | GhAs::Merge => pons_core::accounts::Credentials::author_for_root(&root)?,
        };
        let redact = |text: String| match &creds {
            Some(c) => c.redact(&text),
            None => text,
        };
        let run = |args: &[String]| {
            if let Some(guard) = &hold {
                guard.recheck()?;
            }
            let mut command = Command::new(&program);
            if who != GhAs::Repo {
                // An inherited token may itself belong to an App. Without an
                // account token, use gh's stored login, not ambient credentials.
                for key in [
                    "GH_TOKEN",
                    "GITHUB_TOKEN",
                    "GH_ENTERPRISE_TOKEN",
                    "GITHUB_ENTERPRISE_TOKEN",
                ] {
                    command.env_remove(key);
                }
            }
            command
                .args(args)
                .current_dir(&root)
                .env("GH_PROMPT_DISABLED", "1")
                .env("GH_NO_UPDATE_NOTIFIER", "1")
                .envs(creds.as_ref().map(|c| c.gh_env()).unwrap_or_default())
                .stdin(Stdio::null())
                .output()
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        format!(
                            "{purpose} needs the GitHub CLI: install `gh` \
                             (https://cli.github.com) and run `gh auth login`"
                        )
                    } else {
                        format!("running {program}: {e}")
                    }
                })
        };
        // Resolve credentials once. Never substitute the installation's
        // permissions for the account that is going to perform the merge.
        let (out, access_failed) = if who == GhAs::Merge {
            let access = run(&["api".into(), "repos/{owner}/{repo}".into()])?;
            if access.status.success() {
                verify_merge_access(&access.stdout)?;
                (run(&args)?, false)
            } else {
                (access, true)
            }
        } else {
            (run(&args)?, false)
        };
        if out.status.success() {
            return Ok(redact(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
        let stderr = redact(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        let logged_out = stderr.contains("gh auth login") || stderr.contains("not logged in");
        let rejected = stderr.contains("HTTP 401") || stderr.contains("Bad credentials");
        // Preserve login guidance without persisting preflight diagnostics.
        let stderr = if access_failed { "[redacted]" } else { &stderr };
        if let Some(c) = &creds
            && !c.is_app()
            && rejected
        {
            return Err(format!(
                "GitHub rejected git account {}'s token; sign in again with `pons account login --id {}` ({stderr})",
                c.account().display(),
                c.account().id
            ));
        }
        if logged_out && who != GhAs::Repo {
            // Never fall back to the App: its name would author trunk.
            return Err(format!(
                "`{what}` needs a GitHub login to act as: pull requests are opened and \
                 merged as the repo's git account (not the Pons GitHub App) so it authors \
                 the commits on trunk. Assign an account with a token \
                 (`pons account login`, then `pons account use <id>`) or run `gh auth login` ({stderr})"
            ));
        }
        if logged_out {
            return Err(format!(
                "the GitHub CLI isn't logged in; run `gh auth login` ({stderr})"
            ));
        }
        if access_failed {
            return Err(UNKNOWN_ACCESS.into());
        }
        Err(format!("`{what}` failed: {stderr}"))
    })
    .await
    .map_err(|e| format!("running gh: {e}"))?
}

async fn gh_create(
    root: &Path,
    base: &str,
    head: &str,
    title: &str,
    body: &str,
) -> Result<String, String> {
    let args = [
        "pr", "create", "--base", base, "--head", head, "--title", title, "--body", body,
    ];
    match gh_author(root, args.iter().map(|s| s.to_string()).collect()).await {
        Ok(out) => out
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| l.starts_with("http"))
            .map(str::to_owned)
            .ok_or_else(|| format!("`gh pr create` didn't print a URL: {out}")),
        // Opened by an earlier run that didn't get to record it.
        Err(e) if e.contains("already exists") => e
            .split_whitespace()
            .find(|w| w.starts_with("http"))
            .map(str::to_owned)
            .ok_or(e),
        Err(e) => Err(e),
    }
}

#[derive(Debug, Deserialize)]
struct PrView {
    #[serde(default, rename = "headRefOid")]
    head: String,
    #[serde(default, rename = "baseRefName")]
    base: String,
    #[serde(default)]
    mergeable: String,
    state: String,
    #[serde(default, rename = "mergeStateStatus")]
    merge_state_status: String,
    #[serde(default, rename = "reviewDecision")]
    review_decision: Option<String>,
    #[serde(default, rename = "statusCheckRollup")]
    status_check_rollup: Option<Vec<Value>>,
}

enum Checks {
    Passed,
    /// Not ready yet: what it waits on.
    Pending(String),
    Failed(Vec<String>),
    /// GitHub won't merge it and waiting won't change that.
    Blocked(String),
}

/// How long GitHub may keep a pull request `BLOCKED` after its last check
/// finished before publish stops waiting for a required check to report.
const BLOCKED_GRACE_SECS: i64 = 10 * 60;

impl PrView {
    /// Whether the pull request can be merged now. Every reported check must
    /// have passed, every check in `required` (the trunk's branch rules) must
    /// have reported, and GitHub must not report the PR `BLOCKED`: gh refuses
    /// to merge a `BLOCKED` PR ("the base branch policy prohibits the
    /// merge"), which is what a required check that hasn't been queued yet
    /// looks like (#196).
    fn checks(&self, required: &[String], now: i64) -> Checks {
        let mut pending = Vec::new();
        let mut failed = Vec::new();
        let mut seen = Vec::new();
        let mut finished: Option<i64> = None;
        let Some(rollup) = &self.status_check_rollup else {
            return Checks::Blocked("GitHub did not report the PR check rollup".into());
        };
        for check in rollup {
            let field = |k: &str| check.get(k).and_then(Value::as_str).unwrap_or("");
            // Older clients may omit the type tag. Require one unambiguous
            // shape so a name from one check cannot label another's result.
            let is_context = check.get("context").is_some();
            let (key, kind, incompatible) = if is_context {
                (
                    "context",
                    "StatusContext",
                    &["name", "status", "conclusion"][..],
                )
            } else {
                ("name", "CheckRun", &["state"][..])
            };
            let name = field(key);
            if name.trim().is_empty()
                || incompatible.iter().any(|k| check.get(*k).is_some())
                || (check.get("__typename").is_some() && field("__typename") != kind)
            {
                return Checks::Blocked("GitHub returned an invalid PR check entry".into());
            }
            let name = name.to_owned();
            if let Some(t) = ["completedAt", "startedAt"]
                .iter()
                .find_map(|k| parse_time(field(k)))
            {
                finished = Some(finished.map_or(t, |f| f.max(t)));
            }
            seen.push(name.clone());
            if is_context {
                // A commit status (StatusContext).
                match field("state") {
                    "SUCCESS" => {}
                    "PENDING" | "EXPECTED" | "" => pending.push(name),
                    _ => failed.push(name),
                }
            } else {
                // A check run (CheckRun).
                if field("status") != "COMPLETED" {
                    pending.push(name);
                    continue;
                }
                match field("conclusion") {
                    "SUCCESS" | "NEUTRAL" | "SKIPPED" => {}
                    _ => failed.push(name),
                }
            }
        }
        if !failed.is_empty() {
            return Checks::Failed(failed);
        }
        if !pending.is_empty() {
            return Checks::Pending(format!("waiting on CI: {}", pending.join(", ")));
        }
        let missing: Vec<&str> = required
            .iter()
            .filter(|r| !seen.contains(r))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Checks::Pending(format!(
                "waiting for required checks to start: {}",
                missing.join(", ")
            ));
        }
        if self.state != "OPEN" {
            return Checks::Blocked("GitHub did not confirm an open pull request".into());
        }
        match self.review_decision.as_deref().unwrap_or("") {
            "" | "APPROVED" => {}
            "REVIEW_REQUIRED" => return Checks::Blocked("it needs an approving review".into()),
            "CHANGES_REQUESTED" => return Checks::Blocked("a reviewer requested changes".into()),
            _ => return Checks::Blocked("unrecognized GitHub review decision".into()),
        }
        let stale = finished.is_some_and(|t| now - t > BLOCKED_GRACE_SECS);
        match self.merge_state_status.as_str() {
            "BLOCKED" if stale => Checks::Blocked(format!(
                "GitHub's branch rules still block the merge {} minutes after the last \
                 check finished (a required check that never runs? required conversation \
                 resolution or signed commits?)",
                BLOCKED_GRACE_SECS / 60
            )),
            "BLOCKED" => Checks::Pending(
                "GitHub's branch rules don't allow the merge yet; waiting for required checks"
                    .into(),
            ),
            // GitHub is still working out mergeability; it settles in seconds.
            "UNKNOWN" => {
                Checks::Pending("waiting for GitHub to work out whether it can merge".into())
            }
            "CLEAN" if self.mergeable == "MERGEABLE" => Checks::Passed,
            "CLEAN" if self.mergeable == "UNKNOWN" => {
                Checks::Pending("waiting for GitHub to confirm mergeability".into())
            }
            "CLEAN" => Checks::Blocked("GitHub did not confirm the PR is mergeable".into()),
            "DRAFT" => Checks::Blocked("the pull request is a draft".into()),
            "DIRTY" => Checks::Blocked("the pull request has merge conflicts".into()),
            "BEHIND" => Checks::Blocked("the pull request is behind its base".into()),
            "UNSTABLE" => Checks::Blocked("GitHub reports unstable checks".into()),
            _ => Checks::Blocked("GitHub did not confirm a clean merge state".into()),
        }
    }
}

/// Unix seconds now.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Unix seconds from GitHub's `2026-12-04T10:00:00Z`.
fn parse_time(text: &str) -> Option<i64> {
    let (date, time) = text.strip_suffix('Z')?.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time = time.split('.').next()?;
    let mut t = time.split(':').map(|p| p.parse::<i64>().ok());
    let (h, min, sec) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + min * 60 + sec)
}

/// Both sources must be readable before an automatic merge. Keep raw API
/// errors and response bodies out of persistent PR details.
async fn required_checks(root: &Path, trunk: &str) -> Result<Vec<String>, &'static str> {
    const RULES: &str = "cannot verify required checks from GitHub rulesets";
    const BRANCH: &str = "cannot verify required checks from GitHub branch protection";
    let api = |path: String| gh(root, vec!["api".into(), path]);
    let segment = branch_segment(trunk);
    let rules = api(format!("repos/{{owner}}/{{repo}}/rules/branches/{segment}"))
        .await
        .map_err(|_| RULES)?;
    let mut names = ruleset_checks(&rules).ok_or(RULES)?;
    let branch = api(format!("repos/{{owner}}/{{repo}}/branches/{segment}"))
        .await
        .map_err(|_| BRANCH)?;
    names.extend(branch_checks(&branch, trunk).ok_or(BRANCH)?);
    names.sort();
    names.dedup();
    Ok(names)
}

// A trunk like release/next is one GitHub API path parameter.
fn branch_segment(trunk: &str) -> String {
    use std::fmt::Write;
    let mut segment = String::new();
    for b in trunk.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            segment.push(b as char);
        } else {
            write!(segment, "%{b:02X}").unwrap();
        }
    }
    segment
}

fn context(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn ruleset_checks(body: &str) -> Option<Vec<String>> {
    let rules: Vec<Value> = serde_json::from_str(body).ok()?;
    let mut names = Vec::new();
    for rule in rules {
        if rule.get("type")?.as_str()? == "required_status_checks" {
            for check in rule
                .pointer("/parameters/required_status_checks")?
                .as_array()?
            {
                names.push(context(check.get("context")?)?);
            }
        }
    }
    Some(names)
}

fn branch_checks(body: &str, trunk: &str) -> Option<Vec<String>> {
    let branch: Value = serde_json::from_str(body).ok()?;
    if branch.get("name")?.as_str()? != trunk {
        return None;
    }
    branch.get("protected")?.as_bool()?;
    let mut names = Vec::new();
    if let Some(protection) = branch.get("protection").filter(|p| !p.is_null())
        && let Some(required) = protection
            .as_object()?
            .get("required_status_checks")
            .filter(|r| !r.is_null())
    {
        let fields = required.as_object()?;
        if !fields.contains_key("contexts") && !fields.contains_key("checks") {
            return None;
        }
        if let Some(contexts) = fields.get("contexts") {
            for name in contexts.as_array()? {
                names.push(context(name)?);
            }
        }
        if let Some(checks) = fields.get("checks") {
            for check in checks.as_array()? {
                names.push(context(check.get("context")?)?);
            }
        }
    }
    Some(names)
}

async fn gh_view(root: &Path, number: u64) -> Result<PrView, String> {
    let out = gh(
        root,
        vec![
            "pr".into(),
            "view".into(),
            number.to_string(),
            "--json".into(),
            "state,mergeable,mergeStateStatus,reviewDecision,statusCheckRollup,url,headRefOid,baseRefName"
                .into(),
        ],
    )
    .await?;
    serde_json::from_str(&out).map_err(|e| format!("reading `gh pr view` output: {e}"))
}

const UNKNOWN_ACCESS: &str = "cannot verify the merging account's repository write access";

fn verify_merge_access(body: &[u8]) -> Result<(), &'static str> {
    #[derive(Deserialize)]
    struct Access {
        permissions: Permissions,
        #[serde(default)]
        archived: bool,
        #[serde(default)]
        disabled: bool,
        // GitHub can omit repository settings for non-administrators.
        allow_squash_merge: Option<bool>,
    }
    #[derive(Deserialize)]
    struct Permissions {
        push: bool,
    }
    let access: Access = serde_json::from_slice(body).map_err(|_| UNKNOWN_ACCESS)?;
    if access.archived || access.disabled {
        return Err("the repository is archived or disabled");
    }
    if !access.permissions.push {
        return Err("the merging account lacks repository write access");
    }
    if access.allow_squash_merge == Some(false) {
        return Err("the repository does not allow squash merges");
    }
    Ok(())
}

async fn gh_merge(
    root: &Path,
    number: u64,
    subject: &str,
    body: &str,
    head: &str,
) -> Result<(), String> {
    gh_as(
        root,
        vec![
            "pr".into(),
            "merge".into(),
            number.to_string(),
            "--squash".into(),
            "--subject".into(),
            subject.into(),
            "--body".into(),
            body.into(),
            // Never merge something other than what Pons pushed.
            "--match-head-commit".into(),
            head.into(),
        ],
        PUBLISH,
        GhAs::Merge,
    )
    .await
    .map(|_| ())
}

async fn delete_remote_branch(root: &Path, remote: &str, pr: &PrRecord) {
    // Do not delete another push that raced the merge or close.
    let branch = format!("refs/heads/{}", pr.branch);
    let lease = format!("--force-with-lease={branch}:{}", pr.head_commit);
    let hold = DispatchHold::current();
    let (root, remote) = (root.to_owned(), remote.to_owned());
    let _ = tokio::task::spawn_blocking(move || {
        let creds = pons_core::accounts::Credentials::for_root(&root)
            .ok()
            .flatten();
        if let Some(guard) = hold
            && guard.recheck().is_err()
        {
            return;
        }
        let _ = pons_core::accounts::git_command(creds.as_ref())
            .args(["push", "--quiet", &lease, &remote, "--delete", &branch])
            .current_dir(root)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status();
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    mod auth;
    #[cfg(unix)]
    mod flow;

    #[test]
    fn required_checks_distinguish_empty_from_unreadable() {
        assert_eq!(branch_segment("release/next#1%"), "release%2Fnext%231%25");
        assert_eq!(ruleset_checks("[]"), Some(vec![]));
        for bad in [
            "{}",
            "[null]",
            r#"[{"type":"required_status_checks"}]"#,
            r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":""}]}}]"#,
        ] {
            assert_eq!(ruleset_checks(bad), None);
        }
        let branch = r#"{"name":"main","protected":true,"protection":{"required_status_checks":{"contexts":["CI"],"checks":[{"context":"deploy"}]}}}"#;
        assert_eq!(
            branch_checks(branch, "main"),
            Some(vec!["CI".into(), "deploy".into()])
        );
        assert_eq!(branch_checks(branch, "other"), None);
        assert_eq!(branch_checks(r#"{"name":"main"}"#, "main"), None);
        assert_eq!(
            branch_checks(r#"{"name":"main","protected":false}"#, "main"),
            Some(vec![])
        );
    }

    #[test]
    fn merge_access_requires_explicit_push_permission() {
        for body in [
            r#"{}"#,
            r#"{"permissions":{"admin":true}}"#,
            r#"{"permissions":{"push":1}}"#,
            r#"{"permissions":{"push":true},"disabled":true}"#,
        ] {
            assert!(verify_merge_access(body.as_bytes()).is_err());
        }
        assert!(verify_merge_access(br#"{"permissions":{"push":true}}"#).is_ok());
    }

    fn landing(message: &str) -> UnpublishedLanding {
        UnpublishedLanding {
            change_id: "abc".into(),
            lane: "l".into(),
            commit_id: "c".into(),
            intent: "x".into(),
            message: message.into(),
            state: PublishState::Unpublished,
            pr: None,
            issue: None,
        }
    }

    #[test]
    fn pr_text_keeps_trailers_last() {
        let (title, body) = pr_text(&landing(
            "Add login\n\nMore detail.\n\nPons-Change: abc\nPons-Lane: l\nPons-Actor: agent:claude",
        ));
        assert_eq!(title, "Add login");
        assert_eq!(
            body,
            "More detail.\n\nPons-Change: abc\nPons-Lane: l\nPons-Actor: agent:claude"
        );
    }

    #[test]
    fn a_long_intent_is_cut_in_the_title_and_whole_in_the_body() {
        let intent = format!("{}end", "word ".repeat(100));
        let trailers = "Pons-Change: abc\nPons-Lane: l";
        let l = landing(&format!("{intent}\n\n{trailers}"));
        let (title, body) = pr_text(&l);
        assert!(title.chars().count() <= MAX_TITLE);
        assert!(title.ends_with("word…"));
        assert_eq!(body, format!("{intent}\n\n{trailers}"));
        assert_eq!(pr_text(&landing(&intent)).1, intent);

        let subject = squash_subject(&title, 1234);
        assert!(subject.chars().count() <= MAX_TITLE);
        assert!(subject.ends_with("word… (#1234)"));
        assert_eq!(squash_subject("Add login", 7), "Add login (#7)");

        let (batch, body) = unit_text(&[l, queued("b", None)]);
        assert!(batch.chars().count() <= MAX_TITLE);
        assert!(batch.ends_with("word… and 1 more"));
        assert!(body.contains(&intent));
    }

    #[test]
    fn pr_text_closes_the_linked_issue() {
        let mut l = landing("Add login\n\nMore detail.\n\nPons-Change: abc\nPons-Lane: l");
        l.issue = Some(42);
        let (_, body) = pr_text(&l);
        assert_eq!(
            body,
            "More detail.\n\nCloses #42\n\nPons-Change: abc\nPons-Lane: l"
        );
    }

    fn view(rollup: Value, merge: &str) -> PrView {
        PrView {
            base: "main".into(),
            head: "abc".into(),
            mergeable: "MERGEABLE".into(),
            state: "OPEN".into(),
            merge_state_status: merge.into(),
            review_decision: None,
            status_check_rollup: serde_json::from_value(rollup).unwrap(),
        }
    }

    fn run(name: &str, status: &str, conclusion: &str) -> Value {
        serde_json::json!({"__typename": "CheckRun", "name": name, "status": status,
                           "conclusion": conclusion, "completedAt": "2026-12-04T10:00:00Z"})
    }

    const T: i64 = 1_796_378_400; // 2026-12-04T10:00:00Z

    #[test]
    fn require_explicit_check_evidence() {
        let mut pr =
            serde_json::json!({"state":"OPEN","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN"});
        for key in [None, Some(Value::Null)] {
            if let Some(value) = key {
                pr["statusCheckRollup"] = value;
            }
            let parsed: PrView = serde_json::from_value(pr.clone()).unwrap();
            assert!(matches!(parsed.checks(&[], T), Checks::Blocked(_)));
        }
        let required = &["check".to_owned()];
        for check in [
            serde_json::json!({"status":"COMPLETED","conclusion":"SUCCESS"}),
            serde_json::json!({"context":"check","state":"SUCCESS","__typename":null}),
            serde_json::json!({"name":"check","state":"ERROR","status":"COMPLETED","conclusion":"SUCCESS"}),
        ] {
            assert!(matches!(
                view(serde_json::json!([check]), "CLEAN").checks(required, T),
                Checks::Blocked(_)
            ));
        }
        for check in [
            serde_json::json!({"context":"check","state":"SUCCESS"}),
            serde_json::json!({"name":"check","status":"COMPLETED","conclusion":"SUCCESS"}),
        ] {
            assert!(matches!(
                view(serde_json::json!([check]), "CLEAN").checks(required, T),
                Checks::Passed
            ));
        }
    }

    #[test]
    fn check_rollups() {
        let none: &[String] = &[];
        assert!(matches!(
            view(
                serde_json::json!([run("ci", "COMPLETED", "SUCCESS")]),
                "CLEAN"
            )
            .checks(none, T),
            Checks::Passed
        ));
        assert!(matches!(
            view(serde_json::json!([run("ci", "IN_PROGRESS", "")]), "BLOCKED").checks(none, T),
            Checks::Pending(d) if d == "waiting on CI: ci"
        ));
        assert!(matches!(
            view(
                serde_json::json!([run("ci", "COMPLETED", "SUCCESS"), run("lint", "COMPLETED", "FAILURE")]),
                "BLOCKED"
            )
            .checks(none, T),
            Checks::Failed(n) if n == ["lint"]
        ));
        assert!(matches!(
            view(serde_json::json!([{"__typename": "StatusContext", "context": "ci/x", "state": "ERROR"}]), "").checks(none, T),
            Checks::Failed(n) if n == ["ci/x"]
        ));
        assert!(matches!(
            view(serde_json::json!([]), "UNKNOWN").checks(none, T),
            Checks::Pending(_)
        ));
        // Old successful checks do not make an unknown merge state safe.
        assert!(matches!(
            view(
                serde_json::json!([run("ci", "COMPLETED", "SUCCESS")]),
                "UNKNOWN"
            )
            .checks(none, T + BLOCKED_GRACE_SECS + 1),
            Checks::Pending(_)
        ));
        assert!(matches!(
            view(serde_json::json!([]), "CLEAN").checks(none, T),
            Checks::Passed
        ));
        assert_eq!(
            pr_number("https://github.com/o/r/pull/12\n".trim()).unwrap(),
            12
        );
    }

    /// #196: Pons's own check run had passed, the workflow's required check
    /// wasn't queued yet, and publish merged (GitHub refused, and the landing
    /// was marked blocked).
    #[test]
    fn a_required_check_that_hasnt_started_keeps_publish_waiting() {
        let ours = serde_json::json!([run("pons test (mac)", "COMPLETED", "SUCCESS")]);
        let required = ["quick checks".to_owned()];
        assert!(matches!(
            view(ours.clone(), "BLOCKED").checks(&required, T + 5),
            Checks::Pending(d) if d == "waiting for required checks to start: quick checks"
        ));
        // Even when GitHub reports CLEAN (its view can lag), never merge
        // before a required check reports.
        assert!(matches!(
            view(ours.clone(), "CLEAN").checks(&required, T + 5),
            Checks::Pending(_)
        ));
        // The required list unknown: BLOCKED alone means wait...
        assert!(matches!(
            view(ours.clone(), "BLOCKED").checks(&[], T + 5),
            Checks::Pending(d) if d.contains("branch rules")
        ));
        // ...but not forever once every check is long done.
        assert!(matches!(
            view(ours.clone(), "BLOCKED").checks(&[], T + BLOCKED_GRACE_SECS + 1),
            Checks::Blocked(_)
        ));
        // A missing review is for a person, right away.
        let mut needs_review = view(ours.clone(), "BLOCKED");
        needs_review.review_decision = Some("REVIEW_REQUIRED".into());
        assert!(matches!(
            needs_review.checks(&[], T + 5),
            Checks::Blocked(d) if d.contains("approving review")
        ));
        // Once the required check ran and passed: merge.
        let both = serde_json::json!([
            run("pons test (mac)", "COMPLETED", "SUCCESS"),
            run("quick checks", "COMPLETED", "SUCCESS")
        ]);
        assert!(matches!(
            view(both.clone(), "CLEAN").checks(&required, T + 5),
            Checks::Passed
        ));
        // Queued, or running: wait.
        let queued = serde_json::json!([
            run("pons test (mac)", "COMPLETED", "SUCCESS"),
            {"__typename": "CheckRun", "name": "quick checks", "status": "QUEUED", "conclusion": ""}
        ]);
        assert!(matches!(
            view(queued, "BLOCKED").checks(&required, T + 5),
            Checks::Pending(d) if d == "waiting on CI: quick checks"
        ));
    }

    #[test]
    fn merge_refusals_for_pending_checks_mean_wait() {
        assert!(refused_until_checks(
            "`gh pr merge` failed: X Pull request #194 is not mergeable: the base branch policy prohibits the merge."
        ));
        assert!(refused_until_checks(
            "GraphQL: Required status check \"quick checks\" is expected. (mergePullRequest)"
        ));
        assert!(refused_until_checks(
            "3 of 4 required status checks are in progress."
        ));
        assert!(!refused_until_checks(
            "GraphQL: Head branch was modified. Review and try the merge again."
        ));
        assert!(!refused_until_checks(
            "Pull request is not mergeable: the merge commit cannot be cleanly created"
        ));
    }

    #[test]
    fn github_times() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-04T10:00:00Z"), Some(T));
        assert_eq!(parse_time("2026-12-04T10:00:00.123Z"), Some(T));
        assert_eq!(parse_time("2000-03-01T00:00:01Z"), Some(951_868_801));
        assert_eq!(parse_time(""), None);
        assert_eq!(
            parse_time("0001-01-01T00:00:00Z").map(|t| t < 0),
            Some(true)
        );
    }

    fn queued(id: &str, pr: Option<u64>) -> UnpublishedLanding {
        let mut l = landing(&format!(
            "Do {id}\n\nWhy {id}.\n\nPons-Change: {id}\nPons-Lane: {id}"
        ));
        l.change_id = id.into();
        l.lane = id.into();
        l.pr = pr.map(|number| PrRecord {
            number,
            url: format!("https://github.com/o/r/pull/{number}"),
            branch: "b".into(),
            head_commit: "h".into(),
            state: PublishState::ChecksPending,
            detail: None,
            awaiting_merge: false,
            merged_commit: None,
            updated_at: 0,
        });
        l
    }

    fn status_of(landings: Vec<UnpublishedLanding>) -> PublishStatus {
        PublishStatus {
            land_via: pons_core::config::LandVia::Pr,
            authority: pons_core::config::Authority::Git,
            remote: Some("origin".into()),
            trunk: "main".into(),
            root: "/r".into(),
            landings,
            fetch_error: None,
        }
    }

    #[test]
    fn batches_take_the_leading_landings_without_a_pull_request() {
        let ids = |unit: Vec<UnpublishedLanding>| {
            unit.into_iter().map(|l| l.change_id).collect::<Vec<_>>()
        };
        let s = status_of(vec![
            queued("a", None),
            queued("b", None),
            queued("c", None),
        ]);
        assert_eq!(ids(next_unit(&s, 10)), ["a", "b", "c"]);
        assert_eq!(ids(next_unit(&s, 2)), ["a", "b"]);
        assert_eq!(ids(next_unit(&s, 1)), ["a"]);
        assert_eq!(ids(next_unit(&s, 0)), ["a"]);
        // A later landing with its own pull request (`pons set land`) ends the batch.
        let s = status_of(vec![
            queued("a", None),
            queued("b", Some(4)),
            queued("c", None),
        ]);
        assert_eq!(ids(next_unit(&s, 10)), ["a"]);
        // An open batch is exactly the landings recorded with its pull request.
        let s = status_of(vec![
            queued("a", Some(3)),
            queued("b", Some(3)),
            queued("c", None),
        ]);
        assert_eq!(ids(next_unit(&s, 10)), ["a", "b"]);
        assert!(next_unit(&status_of(Vec::new()), 10).is_empty());
    }

    #[test]
    fn a_batch_body_carries_every_landing_and_its_trailers() {
        let mut b = queued("b", None);
        b.issue = Some(42);
        let (title, body) = unit_text(&[queued("a", None), b]);
        assert_eq!(title, "Do a; Do b");
        assert_eq!(
            body,
            "2 landings, published together:\n\n1. Do a\n2. Do b\n\n\
             1. Do a\n\nWhy a.\n\nPons-Change: a\nPons-Lane: a\n\n\
             2. Do b\n\nWhy b.\n\nCloses #42\n\nPons-Change: b\nPons-Lane: b"
        );
        // One landing: exactly its own text, as before.
        assert_eq!(unit_text(&[queued("a", None)]), pr_text(&queued("a", None)));
        let long: Vec<_> = (0..12)
            .map(|i| queued(&format!("landing-number-{i}"), None))
            .collect();
        assert_eq!(unit_text(&long).0, "Do landing-number-0 and 11 more");
    }
}
