//! Owner conversation catalog. Paired devices also need per-project access.
//! Repository association is metadata, never the storage key or a permission.
use super::*;
mod checkout;
mod dispatch;
mod proposal;
pub(super) use dispatch::{delegate, project_check};
pub(super) use proposal::propose_decision;
mod inbox;
pub use inbox::DecisionReply;
mod repair;
mod returns;
mod schedule;
pub use super::preflight::Candidate;
pub use dispatch::start_worker;
pub(crate) use dispatch::{Launch, independent};
use pons_core::registry;
pub use returns::ReturnScheduler;
pub(crate) use returns::{abandon as abandon_worker, deliver as deliver_worker};
use sha2::{Digest, Sha256};
use std::fs;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Create {
        request_id: String,
        repo: Option<String>,
        message: Option<String>,
    },
    // An empty struct rejects extra targets that a unit variant would ignore.
    List {},
    InboxCatalog {},
    CheckoutProbe {
        message: Option<String>,
        selector: Option<String>,
    },
    OriginChoices {
        message: String,
    },
    PreviewRepair {},
    ApplyRepair {
        repair_cursor: String,
    },
    Waiting {
        thread_id: String,
    },
    Answer {
        thread_id: String,
        id: u64,
        receipt: String,
        allow: bool,
        answers: Option<std::collections::BTreeMap<String, String>>,
    },
    ResolveDecision {
        thread_id: String,
        id: u64,
        receipt: String,
        reply: DecisionReply,
        by: Option<String>,
        via: Option<crate::via::Via>,
    },
    Checkpoint {
        thread_id: String,
    },
    Observe {
        thread_id: String,
    },
    Hold {
        thread_id: String,
    },
    ObserveReviewed {
        thread_id: String,
        cursor: String,
    },
    ReleaseReviewed {
        thread_id: String,
        cursor: String,
    },
    ReleaseHold {
        thread_id: String,
    },
    Preflight {
        thread_id: String,
        state_root: Option<String>,
        expected_revision: Option<String>,
        candidates: Option<Vec<Candidate>>,
    },
    Snapshot {
        thread_id: String,
        cursor: Option<String>,
    },
    Send {
        #[serde(skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
        thread_id: String,
        request_id: String,
        message: String,
    },
    StopWorker {
        thread_id: String,
        worker_id: String,
    },
    Stop {
        thread_id: String,
    },
    Archive {
        thread_id: String,
    },
    Restore {
        thread_id: String,
    },
    Open {
        thread_id: String,
        since: Option<u64>,
    },
    Connect {
        thread_id: String,
        repo: String,
    },
    Rename {
        thread_id: String,
        title: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Thread {
    /// Informational provenance only. Never a permission or a delivery route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    thread_id: String,
    title: String,
    repo: Option<String>,
    created_ms: i64,
    #[serde(default)]
    archived: bool,
}

#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    github_target: Option<String>,
    thread: Thread,
    // Keep only a fingerprint of the original arguments, even after rename/connect.
    creation: Option<(String, String)>,
    // Existing histories retain their storage and all pending work in place.
    legacy_root: Option<PathBuf>,
    #[serde(default)]
    activated: bool,
    #[serde(default)]
    custom_title: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_send: Option<PendingSend>,
}

// Resolve identity before filtering by visibility, activation or repository.
// A second match cannot be ignored just because it is currently inaccessible.
fn unique_owner(records: &[Record], id: &str) -> Result<usize, String> {
    let mut matches = records
        .iter()
        .enumerate()
        .filter(|(_, r)| r.thread.thread_id == id);
    let (index, _) = matches.next().ok_or("unknown conversation")?;
    if matches.next().is_some() {
        return Err("unknown conversation".into());
    }
    Ok(index)
}

fn duplicate_ids(records: &[Record]) -> std::collections::HashSet<String> {
    let mut seen = std::collections::HashSet::new();
    records
        .iter()
        .filter(|r| !seen.insert(r.thread.thread_id.as_str()))
        .map(|r| r.thread.thread_id.clone())
        .collect()
}

// Count all owners before filtering archive state or access. An alias
// through another PONS_HOME spelling must not hide a second claim.
fn invalid_earlier_ids(records: &[Record]) -> std::collections::HashSet<&str> {
    let mut owners = std::collections::HashMap::new();
    let mut invalid = std::collections::HashSet::new();
    let general =
        pons_platform::paths::canonicalize(general::dir()).unwrap_or_else(|_| general::dir());
    for record in records {
        let Some(root) = record.legacy_root.as_deref() else {
            continue;
        };
        let id = record.thread.thread_id.as_str();
        let resolved = pons_platform::paths::canonicalize(root).unwrap_or_else(|_| root.to_owned());
        let matches = match record.thread.repo.as_deref() {
            Some(repo) => Path::new(repo) == root && resolved != general,
            None => resolved == general,
        };
        if !matches {
            invalid.insert(id);
        }
        if let Some(other) = owners.insert(resolved, id) {
            invalid.insert(other);
            invalid.insert(id);
        }
    }
    invalid
}

/// Written before committing a message that also changes catalog metadata.
/// Only the matching receipt in chat.json commits these changes. Never
/// resolve a name again after a crash or copy the message into this record.
#[derive(Serialize, Deserialize)]
struct PendingSend {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    github_target: Option<String>,
    key: String,
    digest: String,
    id: u64,
    repo: Option<String>,
    title: Option<String>,
}

/// One read of each shared store per refresh. Match the card stores' path
/// semantics even if PONS_HOME was opened through a symlink. Never cache
/// between polls, since expiry alone can change the answer.
struct WaitingRoots(std::collections::HashSet<PathBuf>);

impl WaitingRoots {
    fn read() -> Self {
        let now = now_ms();
        let mut roots: std::collections::HashSet<_> = secrets::waiting_roots(now)
            .chain(connector_requests::waiting_roots(now))
            .collect();
        let canonical: Vec<_> = roots
            .iter()
            .filter_map(|r| pons_platform::paths::canonicalize(r).ok())
            .collect();
        roots.extend(canonical);
        Self(roots)
    }

    fn contains(&self, root: &Path) -> bool {
        !self.0.is_empty()
            && (self.0.contains(root)
                || pons_platform::paths::canonicalize(root).is_ok_and(|p| self.0.contains(&p)))
    }
}

impl Record {
    fn first_title(&self, id: u64, text: &str) -> Option<String> {
        (!self.custom_title
            && id == 1
            && matches!(
                self.thread.title.as_str(),
                "New chat" | "Untitled conversation"
            ))
        .then(|| automatic_title(text))
    }

    fn finish_send(&mut self) {
        if let Some(pending) = self.pending_send.take() {
            if pending.github_target.is_some() {
                self.github_target = pending.github_target;
            }
            if pending.repo.is_some() {
                self.thread.repo = pending.repo;
            }
            if let Some(title) = pending.title {
                self.thread.title = title;
            }
            self.activated = true;
        }
    }

    // Resolve before checking access, including on a list or a duplicate
    // create. A damaged chat stays unavailable without hiding other chats.
    fn reconcile(&mut self, base: &Path) {
        let Some(pending) = &self.pending_send else {
            return;
        };
        if self.legacy_root.is_some() {
            return;
        }
        let Ok(state) = checked_state(&self.root(base)) else {
            return;
        };
        match state.thread_receipts.get(&pending.key) {
            Some((digest, id)) if digest == &pending.digest && *id == pending.id => {
                self.finish_send()
            }
            None => self.pending_send = None,
            Some(_) => {}
        }
    }

    fn summary(
        &self,
        base: &Path,
        waiting: &WaitingRoots,
        owner: bool,
        inbox_catalog: bool,
    ) -> Option<Value> {
        let mut v = json!(self.thread);
        if self.legacy_root.is_some() {
            v["legacy_route"] = json!(self.thread.repo.as_deref().unwrap_or(general::GENERAL_ID));
        }
        let root = self.root(base);
        let state = super::owned_state(&chat_dir(&root), &root).ok()?;
        if self.legacy_root.is_none() {
            v["held"] = json!(checkpoint::held(&root).ok());
        }
        // Surface ongoing work on its one validated earlier route. Keep the
        // watch instructions, projects and reply participants out of the list.
        if owner && self.legacy_root.is_some() && self.thread.repo.is_none() {
            if !state.watches.is_empty() {
                v["watches"] = json!(state.watches.len());
            }
            if !state.awaiting.is_empty() {
                v["awaiting_replies"] = json!(state.awaiting.len());
            }
        }
        v["last_seq"] = json!(state.last_seq);
        v["running"] = json!(state.running.is_some() || !state.queue.is_empty());
        let has_decisions = !decisions::open(&state).is_empty();
        // Offer inline review only in the owner Inbox. Do not load card
        // bodies or receipts into the catalog or the ordinary peer list.
        if inbox_catalog && self.legacy_root.is_none() && has_decisions {
            v["has_decisions"] = json!(true);
        }
        v["blocked"] = json!(
            !approvals::pending(&state).is_empty() || has_decisions || waiting.contains(&root)
        );
        Some(v)
    }

    fn root(&self, base: &Path) -> PathBuf {
        self.legacy_root
            .clone()
            .unwrap_or_else(|| base.join(&self.thread.thread_id))
    }
}

pub(super) fn fingerprint(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn persist(path: &Path, records: &[Record]) -> Result<(), String> {
    let bytes = serde_json::to_vec(records).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    pons_platform::private::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(tmp, path).map_err(|e| e.to_string())
}

fn registered(name: &str) -> Result<String, String> {
    let repos = registry::list().map_err(|e| e.to_string())?;
    let mut hits = repos.iter().filter(|r| r.path == name || r.name == name);
    let root = hits.next().ok_or("unknown repository")?;
    if hits.next().is_some() {
        return Err("ambiguous repository, use its registered path".into());
    }
    Ok(root.path.clone())
}

/// Generate once, locally. Drop introductory routing language and keep
/// the actual task if the person gave one after a project selection.
fn automatic_title(message: &str) -> String {
    let mut text = message.trim();
    for prefix in [
        "i want to work on ",
        "work on ",
        "connect the repository ",
        "connect repository ",
    ] {
        if text
            .get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
        {
            let rest = &text[prefix.len()..];
            text = [". ", ": ", ", ", "\n"]
                .iter()
                .filter_map(|separator| {
                    rest.split_once(separator).map(|(a, b)| (a.len(), b.trim()))
                })
                .filter(|(_, b)| !b.is_empty())
                .min_by_key(|(n, _)| *n)
                .map_or(rest, |(_, b)| b);
            break;
        }
    }
    let mut title = String::new();
    for (n, word) in text.split_whitespace().enumerate() {
        if n >= 9 || (!title.is_empty() && title.chars().count() + 1 + word.chars().count() > 64) {
            break;
        }
        if !title.is_empty() {
            title.push(' ');
        }
        title.extend(word.chars().take(64));
    }
    if title.is_empty() {
        return "Untitled conversation".into();
    }
    if title.ends_with('.') && !title.ends_with("..") && title.len() > 1 {
        title.pop();
    }
    title
}

fn requested_target(text: &str) -> Option<&str> {
    let prefixes = [
        "i want to work on ",
        "work on ",
        "connect the repository ",
        "connect the repo ",
        "connect repository ",
        "connect repo ",
        "connect ",
    ];
    let rest = prefixes.iter().find_map(|p| {
        text.get(..p.len())
            .filter(|s| s.eq_ignore_ascii_case(p))
            .map(|_| &text[p.len()..])
    })?;
    // Preserve dots inside names such as example.org. Questions and casual
    // mentions never become a binding. No account or path suffix matching.
    let github = rest.strip_prefix("https://github.com/");
    if github.is_none() && rest.split_whitespace().next()?.contains("://") {
        return None;
    }
    let rest = github.unwrap_or(rest);
    let name = rest.split([':', ',', '\n']).next().unwrap_or_default();
    let name = name
        .split_once(". ")
        .map_or(name, |(head, _)| head)
        .trim()
        .trim_end_matches(['.', '!']);
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_./ ".contains(c))
    {
        return None;
    }
    let name = name.strip_suffix('/').unwrap_or(name);
    if github.is_some() && !name.contains('/') {
        return None;
    }
    if name.contains('/')
        && (name.split('/').count() != 2
            || name.contains(' ')
            || name.split('/').any(str::is_empty))
    {
        return None;
    }
    Some(if github.is_some() {
        name.strip_suffix(".git").unwrap_or(name)
    } else {
        name
    })
}

fn origin_key(name: &str) -> String {
    fingerprint(&format!("github.com/{}", name.to_ascii_lowercase()))
}

fn requested_origin(text: &str) -> Option<String> {
    requested_target(text)
        .filter(|n| n.contains('/'))
        .map(origin_key)
}

fn checkout_origin(root: &Path) -> Option<String> {
    if !has_checkout_marker(root) {
        return None;
    }
    let config = preflight::git_text(root, "config", 256 * 1024).ok()?;
    pons_engine::github_origin(&config).map(|slug| origin_key(&slug))
}

// Recheck explicit picker replies before either creating or sending.
// The registry and the selected checkout can change while the picker is open.
fn check_named_checkout(
    path: &str,
    name: &str,
    authorized: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    if !authorized(path)
        || registered(path)? != path
        || !registry::list()
            .map_err(|_| "cannot read repository registry")?
            .iter()
            .any(|r| r.path == path && r.name.eq_ignore_ascii_case(name))
        || !has_checkout_marker(Path::new(path))
    {
        return Err("The selected checkout is unavailable or no longer matches.".into());
    }
    Ok(())
}

fn origin_choices<'a>(
    name: &str,
    repos: &'a [registry::RepoEntry],
    authorized: &dyn Fn(&str) -> bool,
) -> Result<Vec<&'a registry::RepoEntry>, String> {
    let key = origin_key(name);
    let leaf = name.rsplit('/').next().unwrap_or_default();
    let mut unresolved = false;
    let hits: Vec<_> = repos
        .iter()
        .filter(|r| authorized(&r.path))
        .filter(|r| match checkout_origin(Path::new(&r.path)) {
            Some(actual) => actual == key,
            None => {
                unresolved |=
                    r.name.eq_ignore_ascii_case(name) || r.name.eq_ignore_ascii_case(leaf);
                false
            }
        })
        .collect();
    if unresolved && !hits.is_empty() {
        return Err(
            "Another matching checkout could not be verified. Connect the intended checkout first."
                .into(),
        );
    }
    Ok(hits)
}

// Only a direct instruction can associate an authorized checkout.
// A qualified display name alone never proves repository ownership.
fn work_target(
    text: &str,
    connected: Option<&str>,
    authorized: &dyn Fn(&str) -> bool,
) -> Result<Option<String>, String> {
    let Some(name) = requested_target(text) else {
        return Ok(None);
    };
    let repos = registry::list().map_err(|_| "cannot read repository registry")?;
    let candidates: Vec<_> = if name.contains('/') {
        let key = origin_key(name);
        if let Some(path) = connected {
            if !authorized(path)
                || !repos.iter().any(|r| r.path == path)
                || checkout_origin(Path::new(path)).as_ref() != Some(&key)
            {
                return Err("The connected checkout does not verify this GitHub target. Select the intended project in a separate chat.".into());
            }
            return Ok(Some(path.into()));
        }
        origin_choices(name, &repos, authorized)?
    } else {
        repos
            .iter()
            .filter(|r| r.name.eq_ignore_ascii_case(name) && authorized(&r.path))
            .collect()
    };
    if candidates.is_empty()
        || candidates
            .iter()
            .any(|r| Some(r.path.as_str()) == connected)
    {
        return Ok(None);
    }
    if connected.is_some() {
        return Err("This chat is already connected to another repository. Choose a different chat or keep the current connection.".into());
    }
    if candidates.len() > 1 {
        let paths = candidates
            .iter()
            .take(4)
            .map(|r| r.path.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Multiple repositories match. Connect the intended checkout first ({paths})."
        ));
    }
    let path = Path::new(&candidates[0].path);
    // Offline registrations stay in the candidate set for ambiguity checks.
    if !has_checkout_marker(path) {
        return Ok(None);
    }
    Ok(Some(candidates[0].path.clone()))
}

// Metadata only. Never follow a substituted checkout or .git symlink,
// open a worktree pointer, run git, or infer authority from this probe.
pub(super) fn has_checkout_marker(path: &Path) -> bool {
    path.is_absolute()
        && pons_platform::paths::canonicalize(path).is_ok_and(|p| p == path)
        && fs::symlink_metadata(path.join(".git")).is_ok_and(|m| m.is_dir() || m.is_file())
}

pub(super) fn checkout_status(repo: Option<&str>, expected: Option<&str>) -> &'static str {
    let Some(repo) = repo else {
        return "not_connected";
    };
    let Ok(entries) = registry::list() else {
        return "unknown";
    };
    let mut matches = entries.iter().filter(|entry| entry.path == repo);
    if matches.next().is_none() {
        return "unregistered";
    }
    if matches.next().is_some() {
        return "unknown";
    }
    if let Some(expected) = expected {
        return match checkout_origin(Path::new(repo)) {
            Some(actual) if actual == expected => "origin_matches",
            Some(_) => "origin_mismatch",
            None => "origin_unverified",
        };
    }
    if has_checkout_marker(Path::new(repo)) {
        "git_marker_present"
    } else {
        "unavailable"
    }
}

fn import(records: &mut Vec<Record>, root: PathBuf, title: String, repo: Option<String>) -> bool {
    if records
        .iter()
        .any(|r| r.legacy_root.as_ref() == Some(&root))
    {
        return false;
    }
    let dir = chat_dir(&root);
    if !dir.join("chat.json").is_file() {
        return false;
    }
    let Ok(state) = checked_state(&root) else {
        return true;
    };
    records.push(Record {
        github_target: None,
        thread: Thread {
            origin: None,
            thread_id: new_session_id(),
            title,
            repo,
            archived: false,
            created_ms: state.created_at.saturating_mul(1000),
        },
        creation: None,
        legacy_root: Some(root),
        activated: false,
        custom_title: false,
        pending_send: None,
    });
    false
}

/// Separate provider working directories and no repository briefing or lane access.
pub fn workspace(root: &Path) -> bool {
    workspace_in(&registry::pons_home(), root)
}

pub(crate) fn workspace_in(home: &Path, root: &Path) -> bool {
    root.parent() == Some(home.join("threads").as_path())
}

pub(crate) const PROMPT: &str = include_str!("threads/prompt.md");

pub fn worker_approval(root: &Path, request: crate::Request) -> Result<Value, String> {
    use crate::Request;
    if !workspace(root) || !root.is_dir() || checked_state(root)?.running.is_none() {
        return Err("no active conversation".into());
    }
    match &request {
        Request::ChatApprovalRequest { request }
            if request.tool == "pons_delegate"
                && request.requester == "chat"
                && request.lane.is_none() => {}
        Request::ChatToolPolicy { tool, .. } if tool == "pons_delegate" => {}
        Request::ChatApprovals { all } => {
            let mut cards = approvals::list(root, *all);
            cards.retain(|card| card.tool == "pons_delegate");
            return Ok(json!(cards));
        }
        Request::ChatApprovalCancel { id, .. }
            if approvals::get(root, *id).is_some_and(|a| a.tool == "pons_delegate") => {}
        _ => return Err("unsupported conversation operation".into()),
    }
    crate::execute_chat(root, request, &|_| Err("unexpected chat start".into()))
}

pub fn recover() -> Result<Vec<PathBuf>, String> {
    let base = registry::pons_home().join("threads");
    let mut records: Vec<Record> = match fs::read(base.join("catalog.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.to_string()),
    };
    let duplicates = duplicate_ids(&records);
    records.retain(|r| !duplicates.contains(&r.thread.thread_id));
    for record in &mut records {
        record.reconcile(&base);
    }
    Ok(records
        .iter()
        .filter(|r| r.pending_send.is_none() && r.activated && r.legacy_root.is_none())
        .map(|r| r.root(&base))
        .filter(|root| workspace(root) && root.is_dir())
        .collect())
}

pub fn serve(op: Operation) -> Result<Value, String> {
    dispatch(op, None, None, &|_| true)
}

pub fn dispatch(
    op: Operation,
    run: Option<&dyn Fn(&Path)>,
    actor: Option<&str>,
    authorized: &dyn Fn(&str) -> bool,
) -> Result<Value, String> {
    // Read only authorized local metadata. No catalog reconciliation or binding.
    if let Operation::CheckoutProbe { message, selector } = &op {
        inbox::require_owner(actor)?;
        return checkout::probe(message.as_deref(), selector.as_deref(), authorized);
    }
    if let Operation::OriginChoices { message } = &op {
        inbox::require_owner(actor)?;
        let name = requested_target(message.trim())
            .filter(|target| target.contains('/'))
            .ok_or("Expected a GitHub repository request.")?;
        let repos = registry::list().map_err(|_| "cannot read repository registry")?;
        let paths = origin_choices(name, &repos, authorized)?
            .into_iter()
            .map(|r| &r.path)
            .collect::<std::collections::BTreeSet<_>>();
        return Ok(json!(paths));
    }
    let inbox_catalog = matches!(op, Operation::InboxCatalog {});
    if inbox_catalog {
        inbox::require_owner(actor)?;
    }
    let allowed =
        |r: &Record| r.pending_send.is_none() && r.thread.repo.as_deref().is_none_or(authorized);
    let base = registry::pons_home().join("threads");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(base.join("catalog.lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let path = base.join("catalog.json");
    let mut records: Vec<Record> = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("reading thread catalog: {e}"))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(e.to_string()),
    };
    // A repair must never reconcile or import anything as a side effect.
    if matches!(
        op,
        Operation::PreviewRepair {} | Operation::ApplyRepair { .. }
    ) {
        let reviewed = match &op {
            Operation::ApplyRepair { repair_cursor } => Some(repair_cursor.as_str()),
            _ => None,
        };
        return repair::review(&path, &base, &mut records, actor, authorized, reviewed);
    }
    // Never rewrite or reconcile ambiguous records. Preserve them for repair.
    let duplicates = if inbox_catalog
        || matches!(op, Operation::List {} | Operation::Create { .. })
        || records.iter().any(|r| r.pending_send.is_some())
    {
        duplicate_ids(&records)
    } else {
        Default::default()
    };
    let mut repaired = false;
    for record in &mut records {
        if record.pending_send.is_some() && !duplicates.contains(&record.thread.thread_id) {
            record.reconcile(&base);
            repaired |= record.pending_send.is_none();
        }
    }
    if repaired {
        // A read-only catalog can still serve unrelated conversations.
        // The durable proposal is safe to reconcile again on the next read.
        let _ = persist(&path, &records);
    }
    if inbox_catalog || matches!(op, Operation::List {}) {
        let before = records.len();
        let mut import_conflict = import(
            &mut records,
            pons_platform::paths::canonicalize(general::dir()).unwrap_or_else(|_| general::dir()),
            "Earlier conversations".into(),
            None,
        );
        for r in registry::list().map_err(|e| e.to_string())? {
            if import(
                &mut records,
                PathBuf::from(&r.path),
                r.name,
                Some(r.path.clone()),
            ) {
                import_conflict |= authorized(&r.path);
            }
        }
        if before != records.len() {
            persist(&path, &records)?
        }
        records.sort_by_key(|r| std::cmp::Reverse(r.thread.created_ms));
        drop(lock);
        let waiting = WaitingRoots::read();
        let invalid = invalid_earlier_ids(&records);
        let owner = inbox::require_owner(actor).is_ok();
        let mut conflict = import_conflict;
        let threads = records
            .iter()
            .filter_map(|r| {
                if duplicates.contains(&r.thread.thread_id)
                    || invalid.contains(r.thread.thread_id.as_str())
                {
                    // Report only the fact that an otherwise visible record was
                    // withheld. Never give the client a route or a receipt for it.
                    conflict |= inbox_catalog && allowed(r);
                    return None;
                }
                if !allowed(r) {
                    return None;
                }
                let row = r.summary(&base, &waiting, owner, inbox_catalog);
                conflict |= row.is_none();
                row
            })
            .collect::<Vec<_>>();
        return Ok(if inbox_catalog {
            json!({"threads":threads,"ownership_conflict":conflict})
        } else {
            Value::Array(threads)
        });
    }
    if let Operation::Create {
        request_id,
        repo,
        message,
    } = op
    {
        if request_id.trim().is_empty() || request_id.len() > 256 {
            return Err("provide a stable creation request ID".into());
        }
        let key = fingerprint(&request_id);
        let args = fingerprint(&json!([repo, message]).to_string());
        let mut retries = records.iter().filter_map(|r| {
            let (id, original) = r.creation.as_ref()?;
            (id == &key).then_some((r, original))
        });
        if let Some((r, original)) = retries.next() {
            if retries.next().is_some() || duplicates.contains(&r.thread.thread_id) || !allowed(r) {
                return Err("unknown conversation".into());
            }
            if original != &args {
                return Err("creation request already used with different arguments".into());
            }
            let result = json!(r.thread);
            if r.activated
                && let Some(start) = run
            {
                let root = r.root(&base);
                drop(lock);
                start(&root);
            }
            return Ok(result);
        }
        let repo = repo.as_deref().map(registered).transpose()?;
        if !repo.as_deref().is_none_or(authorized) {
            return Err("repository permission required".into());
        }
        let text = message.as_deref().unwrap_or("").trim();
        let repo = if let (Some(path), Some(name)) = (
            repo.as_deref(),
            requested_target(text).filter(|name| !name.contains('/')),
        ) {
            check_named_checkout(path, name, authorized)?;
            repo
        } else {
            work_target(text, repo.as_deref(), authorized)?.or(repo)
        };
        let title = automatic_title(text);
        let record = Record {
            github_target: repo.as_ref().and_then(|_| requested_origin(text)),
            thread: Thread {
                origin: request_id
                    .strip_prefix("discord:v1:")
                    .filter(|key| key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()))
                    .map(|_| "discord".to_owned()),
                thread_id: new_session_id(),
                title,
                repo,
                archived: false,
                created_ms: now_ms(),
            },
            creation: Some((key, args)),
            legacy_root: None,
            activated: run.is_some(),
            custom_title: false,
            pending_send: None,
        };
        let root = record.root(&base);
        fs::create_dir(&root).map_err(|e| e.to_string())?;
        if chat_dir(&root).exists() {
            return Err("conversation storage already exists".into());
        }
        // Publish only after the opening message and queue have committed.
        if text.is_empty() {
            open(&root, None)?;
        } else {
            send(
                &root,
                &ChatSendOptions {
                    text: text.into(),
                    from: actor.map(str::to_owned),
                    ..Default::default()
                },
            )?;
        }
        let result = json!(record.thread);
        records.push(record);
        persist(&path, &records)?;
        drop(lock);
        if let Some(start) = run
            && !text.is_empty()
        {
            start(&root)
        }
        return Ok(result);
    }
    let id = match &op {
        Operation::Waiting { thread_id }
        | Operation::Answer { thread_id, .. }
        | Operation::ResolveDecision { thread_id, .. }
        | Operation::Checkpoint { thread_id }
        | Operation::Observe { thread_id }
        | Operation::ObserveReviewed { thread_id, .. }
        | Operation::Hold { thread_id }
        | Operation::ReleaseReviewed { thread_id, .. }
        | Operation::ReleaseHold { thread_id }
        | Operation::Preflight { thread_id, .. }
        | Operation::Snapshot { thread_id, .. }
        | Operation::Send { thread_id, .. }
        | Operation::StopWorker { thread_id, .. }
        | Operation::Stop { thread_id }
        | Operation::Archive { thread_id }
        | Operation::Restore { thread_id }
        | Operation::Open { thread_id, .. }
        | Operation::Rename { thread_id, .. }
        | Operation::Connect { thread_id, .. } => thread_id,
        _ => unreachable!(),
    };
    let index = unique_owner(&records, id)?;
    let target = &records[index];
    if !allowed(target) {
        return Err("unknown conversation".into());
    }
    if target.legacy_root.is_some() && invalid_earlier_ids(&records).contains(id.as_str()) {
        return Err("ambiguous earlier conversation".into());
    }
    if let Some(root) = &target.legacy_root {
        super::owned_state(&chat_dir(root), root)?;
    }
    let record = &mut records[index];
    match op {
        Operation::ResolveDecision {
            id,
            receipt,
            reply,
            by,
            via,
            ..
        } => {
            let start = run.ok_or("decisions require the local daemon")?;
            inbox::require_owner(actor)?;
            if actor.is_some() && actor != by.as_deref() {
                return Err("decision owner mismatch".into());
            }
            let root = record.root(&base);
            if record.legacy_root.is_some()
                || record.thread.archived
                || !workspace(&root)
                || !root.is_dir()
                || checkpoint::held(&root)?
            {
                return Err("decision unavailable on this route".into());
            }
            if let Some(path) = &record.thread.repo
                && registered(path)? != *path
            {
                return Err("repository is no longer registered".into());
            }
            let wake = matches!(
                reply,
                DecisionReply::Option { .. } | DecisionReply::Text { .. }
            );
            let decision = inbox::resolve(&root, &record.thread, id, &receipt, reply, by, via)?;
            drop(lock);
            if wake {
                start(&root);
            }
            return Ok(json!({"thread_id":record.thread.thread_id,"decision":decision}));
        }
        Operation::Waiting { .. } | Operation::Answer { .. } => {
            if record.legacy_root.is_some() && matches!(op, Operation::Answer { .. }) {
                return Err("answer on the original conversation route".into());
            }
            if let Some(path) = &record.thread.repo
                && registered(path)? != *path
            {
                return Err("repository is no longer registered".into());
            }
            if let Some(root) = &record.legacy_root {
                return inbox::earlier(root, actor, &record.thread);
            }
            return inbox::handle(&record.root(&base), op, actor, &record.thread);
        }
        Operation::Checkpoint { .. }
        | Operation::Observe { .. }
        | Operation::ObserveReviewed { .. }
        | Operation::Hold { .. }
        | Operation::ReleaseReviewed { .. }
        | Operation::ReleaseHold { .. } => {
            let root = record.root(&base);
            let repo = record.thread.repo.as_deref();
            if actor.is_some() && record.legacy_root.is_some() {
                return Err("legacy decisions require the original project route".into());
            }
            use checkpoint::Action;
            let action = match op {
                Operation::Checkpoint { .. } => Action::Read,
                Operation::Observe { .. } => Action::Observe,
                Operation::ObserveReviewed { ref cursor, .. } => Action::ObserveReviewed(cursor),
                Operation::Hold { .. } => Action::Hold,
                Operation::ReleaseReviewed { ref cursor, .. } => Action::Release(Some(cursor)),
                Operation::ReleaseHold { .. } => Action::Release(None),
                _ => unreachable!(),
            };
            let mut evidence =
                checkpoint::project(&root, repo, record.github_target.as_deref(), action)?;
            evidence["thread_id"] = json!(record.thread.thread_id);
            // A live hint outside the evidence and review cursors. A missing
            // checkout or hold must not prevent inspection of the checkpoint.
            if let Some(repo) = repo
                && record.legacy_root.is_none()
                && !record.thread.archived
                && inbox::require_owner(actor).is_ok()
            {
                evidence["worker_mode"] = json!(Launch::preview_mode(
                    Path::new(repo),
                    &record.thread.thread_id
                ));
            }
            return Ok(evidence);
        }
        Operation::Preflight {
            state_root,
            expected_revision,
            candidates,
            ..
        } => {
            let root = record.root(&base);
            let repo = record.thread.repo.clone();
            drop(lock);
            if let Some(path) = &repo
                && registered(path)? != *path
            {
                return Err("repository is no longer registered".into());
            }
            let project = repo.as_deref().map(Path::new);
            if let Some(expected) = &record.github_target
                && project.and_then(checkout_origin).as_ref() != Some(expected)
            {
                return Err("connected GitHub target changed or unavailable".into());
            }
            let (held, checks) = preflight::hold_checks(&root, project);
            let mut report = preflight::scoped(
                project,
                state_root.as_deref(),
                expected_revision.as_deref(),
                held,
            )?;
            report["hold_checks"] = checks;
            preflight::reconcile(
                &mut report,
                state_root.as_deref(),
                expected_revision.as_deref(),
                candidates.as_deref(),
                record.github_target.as_deref(),
            )?;
            return Ok(report);
        }
        Operation::StopWorker { worker_id, .. } => {
            let thread = record.thread.clone();
            let root = record.root(&base);
            // Stopping a process must not block the entire catalog.
            drop(lock);
            return stop_worker(&thread, &root, &worker_id, authorized);
        }
        Operation::Snapshot { cursor, .. } => {
            let thread = record.thread.clone();
            let root = record.root(&base);
            drop(lock);
            return snapshot(
                &thread,
                &root,
                record.github_target.as_deref(),
                cursor.as_deref(),
                None,
            );
        }
        Operation::Send {
            cursor,
            selector,
            repo: chosen,
            message,
            request_id,
            ..
        } => {
            let start = run.ok_or("sending requires the local daemon")?;
            if record.thread.archived || record.legacy_root.is_some() {
                return Err(
                    "restore this thread or use the original project route for legacy work".into(),
                );
            }
            let text = message.trim();
            if text.is_empty() || request_id.trim().is_empty() || request_id.len() > 256 {
                return Err("provide a message and stable request ID".into());
            }
            let root = record.root(&base);
            if !workspace(&root) || !root.is_dir() {
                return Err("conversation workspace missing".into());
            }
            let options = ChatSendOptions {
                text: text.to_owned(),
                ..Default::default()
            };
            let from = actor
                .map(str::to_owned)
                .unwrap_or_else(|| pons_core::Actor::human(pons_platform::user_name()).to_string());
            let key = fingerprint(&request_id);
            let digest = if let Some(key) = &selector {
                inbox::require_owner(actor)?;
                let expected = chosen.as_deref().ok_or("Expected a connected path.")?;
                if record.thread.repo.as_deref() != Some(expected) || !authorized(expected) {
                    return Err("Unexpected paired checkout.".into());
                }
                fingerprint(&json!(["paired", expected, key, text]).to_string())
            } else {
                fingerprint(text)
            };
            let (id, _) = update(&root, |chat| {
                // The catalog lock serializes owner holds and releases with
                // this send. Check even a retry before waking the runner.
                if let Some(expected) = &cursor
                    && *expected != send_cursor(&root, &records[index].thread.thread_id)?
                {
                    return Err("The conversation hold changed. Review it before sending.".into());
                }
                if let Some((original, id)) = chat.state.thread_receipts.get(&key) {
                    if original != &digest
                        || chosen
                            .as_ref()
                            .is_some_and(|path| records[index].thread.repo.as_ref() != Some(path))
                    {
                        return Err("message request ID already used".into());
                    }
                    return Ok(*id);
                }
                // A stale paired composer cannot override a newer hold. A
                // committed retry above only recovers its original receipt.
                if selector.is_some() && checkpoint::held(&root)? {
                    return Err("Paired replies are on hold on the owning computer.".into());
                }
                let record = &mut records[index];
                if let Some(expected) = &record.github_target
                    && (selector.is_some() || requested_target(text).is_some())
                    && record
                        .thread
                        .repo
                        .as_deref()
                        .and_then(|p| checkout_origin(Path::new(p)))
                        .as_ref()
                        != Some(expected)
                {
                    return Err("The connected GitHub target changed or is unavailable. Start a new chat to use another checkout.".into());
                }
                let repo = if let Some(key) = &selector {
                    let path = chosen.as_deref().ok_or("Expected a connected path.")?;
                    checkout::verify(path, key)?;
                    if let Some(name) = requested_target(text)
                        && !name.contains('/')
                    {
                        check_named_checkout(path, name, authorized)?;
                    }
                    work_target(text, Some(path), authorized)?
                } else if let Some(path) = chosen.as_deref() {
                    // An explicit choice must never fall back to another match.
                    if record.thread.repo.as_deref().is_some_and(|old| old != path) {
                        return Err("This conversation already uses another checkout.".into());
                    }
                    let name = requested_target(text).ok_or("Expected a project request.")?;
                    if name.contains('/') {
                        // Re-read the chosen origin even if the picker just checked it.
                        work_target(text, Some(path), authorized)?
                    } else {
                        check_named_checkout(path, name, authorized)?;
                        Some(path.to_owned())
                    }
                } else {
                    work_target(text, record.thread.repo.as_deref(), authorized)?
                };
                selection::select(chat, &root, &options, &from)?;
                let (id, _) = send_in(chat, &options, &from, vec![])?;
                let title = record.first_title(id, text);
                if !record.activated || repo.is_some() || title.is_some() {
                    record.pending_send = Some(PendingSend {
                        github_target: repo.as_ref().and_then(|_| requested_origin(text)),
                        key: key.clone(),
                        digest: digest.clone(),
                        id,
                        repo,
                        title,
                    });
                    persist(&path, &records)?;
                }
                chat.state.thread_receipts.insert(key, (digest, id));
                Ok(id)
            })?;
            let record = &mut records[index];
            // Older catalogs may already have a receipt without a staged title.
            let fallback = record.first_title(id, text);
            if record.pending_send.is_some() || !record.activated || fallback.is_some() {
                if let Some(title) = fallback {
                    record.thread.title = title;
                }
                record.finish_send();
                record.activated = true;
                persist(&path, &records)?;
            }
            drop(lock);
            start(&root);
            if selector.is_some() {
                return Ok(
                    json!({"message_id":id,"thread_id":records[index].thread.thread_id,"request_id":request_id}),
                );
            }
            return Ok(json!({"message_id":id}));
        }
        Operation::Stop { .. } => {
            if record.legacy_root.is_some() {
                return Err("use the original route for legacy work".into());
            }
            let root = record.root(&base);
            drop(lock);
            return Ok(json!(stop(&root, false, false)?));
        }
        Operation::Archive { .. } => record.thread.archived = true,
        Operation::Restore { .. } => record.thread.archived = false,
        Operation::Open { since, .. } => {
            if actor.is_some() && record.legacy_root.is_some() {
                return Err("open the original route for legacy history".into());
            }
            let root = record.root(&base);
            let thread = record.thread.clone();
            drop(lock);
            let log = log(&root, since, None, None, None);
            let mut result = json!({"thread":thread,"log":log});
            if record.legacy_root.is_none() {
                result["thread"]["held"] = json!(checkpoint::held(&root).ok());
                if !record.thread.archived
                    && result["thread"]["held"] == false
                    && let Ok(cursor) = send_cursor(&root, &record.thread.thread_id)
                {
                    result["send_cursor"] = json!(cursor);
                }
            }
            // A tool can arrive after the provider echoed the batch but
            // before the reader saw it. There is no turn or preview yet.
            if record.legacy_root.is_none()
                && log.status.backend == ChatBackend::Claude
                && log.status.live
                && (log.status.turn.is_some() || log.status.queue.iter().any(|m| m.sent.is_some()))
            {
                live::hint_growth(&chat_dir(&root));
            }
            if record.legacy_root.is_none()
                && let (Some(turn), Some(session)) =
                    (log.status.turn, log.status.session_id.as_deref())
                && let Some(text) = (match log.status.backend {
                    ChatBackend::Codex => {
                        backend::codex::preview::read(&chat_dir(&root), turn, session)
                    }
                    ChatBackend::Claude if log.status.live => log
                        .status
                        .live_cursor
                        .and_then(|cursor| live::preview::read(&root, turn, session, cursor)),
                    _ => None,
                })
            {
                result["log"]["status"]["prose_preview"] = json!({"turn":turn,"text":text});
            }
            if record.legacy_root.is_none()
                && log.status.repo == root_string(&root)
                && !thread.archived
                && !log.status.decisions.is_empty()
                && checkpoint::held(&root) == Ok(false)
            {
                for (i, card) in log.status.decisions.iter().enumerate() {
                    result["log"]["status"]["decisions"][i]["thread_decision"] = json!({"thread_id":thread.thread_id,"receipt":inbox::decision_receipt(&thread,card)});
                }
            }
            if record.legacy_root.is_none()
                && !log.status.approvals.is_empty()
                && log.status.repo == root_string(&root)
            {
                // Bind actions to the very same snapshot as the displayed input.
                // No extra call, or lookup by the project's current thread.
                let held = checkpoint::held(&root).unwrap_or(true);
                for (i, card) in log.status.approvals.iter().enumerate() {
                    result["log"]["status"]["approvals"][i]["thread_request"] =
                        inbox::binding(&thread, card, held);
                }
            }
            return Ok(result);
        }
        Operation::Connect { repo, .. } => {
            if record.legacy_root.is_some() {
                return Err("cannot rebind a legacy workspace".into());
            }
            let path = registered(&repo)?;
            if !authorized(&path) {
                return Err("repository permission required".into());
            }
            if record.thread.repo.as_ref().is_some_and(|old| old != &path) {
                return Err("already connected to a different repository".into());
            }
            record.thread.repo = Some(path);
        }
        Operation::Rename { title, .. } => {
            if title.trim().is_empty() || title.len() > 1024 {
                return Err("invalid title".into());
            }
            record.thread.title = title;
            record.custom_title = true;
        }
        _ => unreachable!(),
    }
    let result = json!(record.thread);
    persist(&path, &records)?;
    Ok(result)
}

/// Bound to a single launch, even when another worker later reuses the lane.
/// The enclosing chat file owns the receipt across provider session changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WorkerReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(default = "legacy_receipt")]
    pub(super) delivered: bool,
    lane: String,
    identity: String,
}

// Older launches had no outbox and must not occupy pending slots forever.
fn legacy_receipt() -> bool {
    true
}

fn worker_identity(root: &Path, run: &agents::AgentRun) -> Option<String> {
    if workspace(root) {
        return dispatch::receipt(root, run);
    }
    if independent(run) {
        return None;
    }
    let change = run.change_id.as_deref()?;
    if change.is_empty()
        || run.repo != root_string(root)
        || run.id.is_empty()
        || run.lane.is_empty()
    {
        return None;
    }
    Some(fingerprint(
        &json!([run.repo, run.lane, change, run.id]).to_string(),
    ))
}

/// Intersect a watcher sample with the chat's bounded launch receipts.
/// An attachment to the same repository never transfers worker ownership.
pub(crate) fn running_receipts(root: &Path, runs: &[agents::AgentRun]) -> Vec<String> {
    let Ok(state) = checked_state(root) else {
        return Vec::new();
    };
    state
        .worker_receipts
        .iter()
        .take(17)
        .filter(|receipt| {
            runs.iter().any(|run| {
                run.running
                    && run.lane == receipt.lane
                    && worker_identity(root, run).as_ref() == Some(&receipt.identity)
            })
        })
        .map(|receipt| receipt.identity.clone())
        .collect()
}

/// Only the exact current lane slot qualifies for offline recovery. Never
/// search history, substitute another run or parse the worker's output.
pub(crate) fn finished_receipts(root: &Path, observed: &[String]) -> Vec<agents::AgentRun> {
    let Ok(state) = checked_state(root) else {
        return Vec::new();
    };
    state
        .worker_receipts
        .iter()
        .take(17)
        .filter(|receipt| observed.contains(&receipt.identity))
        .filter_map(|receipt| {
            agents::observed_run(&state.repo, &receipt.lane, |run| {
                run.lane == receipt.lane
                    && worker_identity(root, run).as_ref() == Some(&receipt.identity)
            })
        })
        .filter(|run| !run.running)
        .collect()
}

fn active_turn(state: &ChatState, session: &str) -> Result<u64, String> {
    tool_policy::require_session(state, session)?;
    let turn = state.running.as_ref().ok_or("no active turn")?;
    if turn.stop_requested
        || turn.spawn_error.is_some()
        || turn.backend != state.backend
        || (turn.backend == ChatBackend::Claude && turn.session_id != session)
    {
        return Err("turn no longer active".into());
    }
    Ok(turn.turn)
}

// The live provider may call MCP immediately after echoing the user
// message, before the daemon has consumed that echo. Only the exact
// already-sent batch can cross this boundary. Never wait for a future send.
async fn active_state(root: &Path, session: &str) -> Result<ChatState, String> {
    let mut state = checked_state(root)?;
    tool_policy::require_session(&state, session)?;
    if state.running.is_some() || state.backend != ChatBackend::Claude {
        active_turn(&state, session)?;
        return Ok(state);
    }
    let pending = state
        .live
        .as_ref()
        .filter(|p| p.session_id == session && p.closing.is_none())
        .ok_or("no active turn")?;
    let [batch] = pending.sent.as_slice() else {
        return Err("no unambiguous live input".into());
    };
    if batch.messages.is_empty() || batch.uuid.is_empty() {
        return Err("invalid live input".into());
    }
    let process = pending.n;
    let messages = batch.messages.clone();
    let uuid = batch.uuid.clone();
    let next = state.turns.checked_add(1).ok_or("invalid turn")?;
    // A long backoff can leave an already committed replay unseen for
    // most of the remaining budget. Keep the fast first polls and cap
    // the gap, without extending the deadline for a slow state read.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    let mut delay = Duration::from_millis(5);
    loop {
        tokio::time::sleep_until((tokio::time::Instant::now() + delay).min(deadline)).await;
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        delay = (delay * 2).min(Duration::from_millis(20));
        state = checked_state(root)?;
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tool_policy::require_session(&state, session)?;
        let live = state
            .live
            .as_ref()
            .filter(|p| {
                state.backend == ChatBackend::Claude
                    && p.n == process
                    && p.session_id == session
                    && p.closing.is_none()
            })
            .ok_or("live process changed")?;
        if let Some(turn) = &state.running {
            if active_turn(&state, session)? == next
                && turn.live == Some(process)
                && turn.messages.starts_with(&messages)
                && !live.sent.iter().any(|b| b.uuid == uuid)
            {
                return Ok(state);
            }
            return Err("live turn changed".into());
        }
        if !live
            .sent
            .iter()
            .any(|b| b.uuid == uuid && b.messages == messages)
        {
            return Err("live input changed".into());
        }
    }
    Err("live acknowledgement timed out".into())
}

fn remember_worker(state: &mut ChatState, run: &agents::AgentRun, identity: String) {
    let receipts = &mut state.worker_receipts;
    receipts.retain(|item| item.lane != run.lane);
    receipts.insert(
        0,
        WorkerReceipt {
            group: None,
            delivered: true,
            lane: run.lane.clone(),
            identity,
        },
    );
    receipts.truncate(17);
}

fn send_cursor(root: &Path, id: &str) -> Result<String, String> {
    let generation = checkpoint::dispatch_generation(root)?;
    Ok(fingerprint(&json!(["send-v1", id, generation]).to_string()))
}

fn owner_key(root: &Path, owner: &str) -> Result<String, String> {
    let generation = checkpoint::dispatch_generation(root)?;
    Ok(fingerprint(
        &json!([root_string(root), owner, generation]).to_string(),
    ))
}

pub(super) fn queue_owner(root: &Path, session: &str) -> Result<String, String> {
    if workspace(root) {
        return Err("independent chat cannot queue project work".into());
    }
    update(root, |chat| {
        active_turn(&chat.state, session)?;
        if chat.state.repo != root_string(root) {
            return Err("conversation owner mismatch".into());
        }
        owner_key(
            root,
            chat.state.worker_owner.get_or_insert_with(new_session_id),
        )
    })
    .map(|(owner, _)| owner)
}

/// Read the atomically committed state without acquiring the chat lock
/// inside a queue transaction. A missing or replaced chat cannot adopt work.
pub(crate) fn queue_owner_active(root: &Path, owner: &str) -> bool {
    let state = read_state(&chat_dir(root), root);
    !owner.is_empty()
        && !workspace(root)
        && state.repo == root_string(root)
        && state
            .worker_owner
            .as_deref()
            .is_some_and(|id| owner_key(root, id).as_deref() == Ok(owner))
}

/// Called after the queue lock is released, including in a restarted worker.
pub(crate) fn queued_worker_started(root: &Path, owner: &str, run: &agents::AgentRun) {
    let Some(identity) = worker_identity(root, run) else {
        return;
    };
    let _ = update(root, |chat| {
        if owner.is_empty()
            || workspace(root)
            || chat.state.repo != root_string(root)
            || chat
                .state
                .worker_owner
                .as_deref()
                .is_none_or(|id| owner_key(root, id).as_deref() != Ok(owner))
        {
            return Err("queue owner changed".into());
        }
        remember_worker(&mut chat.state, run, identity);
        Ok(())
    });
}

pub(super) fn worker_launch(
    root: PathBuf,
    session: String,
) -> Option<impl FnOnce(&agents::AgentRun)> {
    // Independent threads have no dispatch authority. A project path alone
    // must never let their snapshot inherit project workers.
    if workspace(&root) {
        return None;
    }
    let state = read_state(&chat_dir(&root), &root);
    let turn = active_turn(&state, &session).ok()?;
    Some(move |run: &agents::AgentRun| {
        let Some(identity) = worker_identity(&root, run) else {
            return;
        };
        // Failure to attach status must not turn a successful launch into
        // a failed tool response that invites a second execution.
        let _ = update(&root, |chat| {
            if chat.state.repo != root_string(&root) || active_turn(&chat.state, &session)? != turn
            {
                return Err("worker launch owner changed".into());
            }
            remember_worker(&mut chat.state, run, identity);
            Ok(())
        });
    })
}

/// A model may only inspect the currently running chat. Resolve the
/// thread from the trusted launch directory, never from model input.
pub(super) async fn live_snapshot(
    root: &Path,
    binding: &str,
    cursor: Option<&str>,
) -> Result<Value, String> {
    if !workspace(root) {
        return Err("not an independent chat".into());
    }
    let state = active_state(root, binding).await?;
    let turn = active_turn(&state, binding)?;
    let record = own_record(root)?;
    snapshot(
        &record.thread,
        root,
        record.github_target.as_deref(),
        cursor,
        Some((binding, Some(turn))),
    )
}

pub(super) fn own_snapshot(
    root: &Path,
    binding: &str,
    cursor: Option<&str>,
) -> Result<Value, String> {
    let record = own_record(root)?;
    snapshot(
        &record.thread,
        root,
        record.github_target.as_deref(),
        cursor,
        Some((binding, None)),
    )
}

fn own_record(root: &Path) -> Result<Record, String> {
    if !workspace(root) || root.file_name().is_none() {
        return Err("not an independent chat".into());
    }
    let base = registry::pons_home().join("threads");
    let mut records: Vec<Record> = serde_json::from_slice(
        &fs::read(base.join("catalog.json")).map_err(|_| "conversation catalog unavailable")?,
    )
    .map_err(|_| "conversation catalog unreadable")?;
    let id = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid conversation")?;
    let index = unique_owner(&records, id)?;
    let mut record = records.swap_remove(index);
    if record.legacy_root.is_some() || record.root(&base) != root {
        return Err("conversation unavailable".into());
    }
    record.reconcile(&base);
    if record.pending_send.is_some() {
        return Err("conversation metadata unavailable".into());
    }
    Ok(record)
}

fn stop_worker(
    thread: &Thread,
    root: &Path,
    worker_id: &str,
    authorized: &dyn Fn(&str) -> bool,
) -> Result<Value, String> {
    const UNAVAILABLE: &str = "Worker unavailable. Refresh this conversation’s status.";
    let repo = thread
        .repo
        .as_deref()
        .filter(|r| Path::new(r) == root || workspace(root))
        .ok_or(UNAVAILABLE)?;
    let permitted = || authorized(repo) && registered(repo).as_deref() == Ok(repo);
    if !permitted() || worker_id.len() != 64 || !worker_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UNAVAILABLE.into());
    }
    let receipt = || {
        checked_state(root)
            .ok()?
            .worker_receipts
            .into_iter()
            .take(16)
            .find(|r| r.identity == worker_id)
    };
    let owner = receipt().ok_or(UNAVAILABLE)?;
    let run = agents::observed_run(repo, &owner.lane, |run| {
        run.repo == repo
            && run.lane == owner.lane
            && worker_identity(root, run).as_deref() == Some(worker_id)
    })
    .ok_or(UNAVAILABLE)?;
    let stopped = agents::stop_observed(&run, || {
        permitted() && receipt().is_some_and(|r| r.lane == owner.lane)
    })
    .map_err(|_| "Could not confirm the worker stopped. Refresh this conversation’s status.")?;
    Ok(json!({"thread_id":thread.thread_id,"worker_id":worker_id,
        "running":stopped.running,"exit_code":stopped.exit_code,"ended_at":stopped.ended_at}))
}

fn bound_status(thread: &str, turn: u64, mut visible: Value, cursor: Option<&str>) -> Value {
    // Keep timestamps out of the comparison and scope reuse to this turn.
    let next = fingerprint(&json!([thread, turn, visible]).to_string());
    if cursor == Some(next.as_str()) {
        visible = json!({"unchanged":true});
    }
    visible["cursor"] = json!(next);
    visible["observed_at_ms"] = json!(now_ms());
    visible
}

/// Aggregate only receipt-matched runs. A stopped process without a
/// recorded exit code supplies no evidence of success or failure.
#[derive(Default)]
struct WorkerCounts {
    running: usize,
    succeeded: usize,
    failed: usize,
    unconfirmed: usize,
}

impl WorkerCounts {
    fn observe(&mut self, running: bool, exit_code: Option<i32>) {
        match (running, exit_code) {
            (true, _) => self.running += 1,
            (false, Some(0)) => self.succeeded += 1,
            (false, Some(_)) => self.failed += 1,
            (false, None) => self.unconfirmed += 1,
        }
    }

    fn status(&self, receipts: usize) -> Value {
        if self.running + self.succeeded + self.failed + self.unconfirmed == 0 {
            return json!("unknown");
        }
        self.summary(receipts)
    }

    fn summary(&self, receipts: usize) -> Value {
        let finished = self.succeeded + self.failed + self.unconfirmed;
        let observed = self.running + finished;
        json!({"running":self.running, "finished":finished, "succeeded":self.succeeded,
            "failed":self.failed, "unconfirmed":self.unconfirmed, "partial":observed < receipts})
    }
}

fn snapshot(
    thread: &Thread,
    root: &Path,
    github_target: Option<&str>,
    cursor: Option<&str>,
    binding: Option<(&str, Option<u64>)>,
) -> Result<Value, String> {
    let state = checked_state(root)?;
    let bound_turn = binding
        .map(|(session, expected)| {
            let turn = active_turn(&state, session)?;
            if expected.is_some_and(|n| n != turn) {
                return Err("live turn changed".to_string());
            }
            Ok(turn)
        })
        .transpose()?;
    let approvals = approvals::pending(&state);
    let decisions = decisions::open(&state);
    let held = checkpoint::held(root)?;
    // A linked checkout alone grants neither worker nor landing visibility.
    let project = thread
        .repo
        .as_deref()
        .filter(|repo| binding.is_none() && *repo == state.repo && !workspace(root));
    let landings = project.map(|_| landing::summary(&state)).transpose()?;
    let blocked = held
        || landings.as_ref().is_some_and(|l| l.unverified > 0)
        || !approvals.is_empty()
        || !decisions.is_empty()
        || WaitingRoots::read().contains(root);
    // Historical receipts can outlive a lane. Only a missing pending
    // return prevents us from reporting an otherwise idle conversation.
    let mut unseen_pending = state
        .worker_receipts
        .iter()
        .filter(|r| !r.delivered)
        .count();
    let mut workers = Vec::new();
    let mut counts = WorkerCounts::default();
    let owned = thread.repo.as_deref().filter(|repo| {
        workspace(root)
            && registered(repo).as_deref() == Ok(*repo)
            && has_checkout_marker(Path::new(repo))
    });
    if let Some(repo) = project.or(owned) {
        // Do not enumerate unrelated lanes, even in the same repository.
        for receipt in state.worker_receipts.iter().take(16) {
            if let Some(run) = agents::observed_run(repo, &receipt.lane, |run| {
                run.repo == repo
                    && run.lane == receipt.lane
                    && worker_identity(root, run).as_ref() == Some(&receipt.identity)
            }) {
                counts.observe(run.running, run.exit_code);
                if !receipt.delivered {
                    unseen_pending -= 1;
                }
                if bound_turn.is_some() {
                    continue;
                }
                workers.push(
                    json!({"worker_id":receipt.identity,"lane":receipt.lane,"running":run.running,
                    "exit_code":run.exit_code,"ended_at":run.ended_at}),
                );
            }
        }
    }
    let phase = if blocked {
        "blocked"
    } else if state.running.is_some() || counts.running > 0 {
        "running"
    } else if !state.queue.is_empty() {
        "queued"
    } else if unseen_pending > 0 {
        "unknown"
    } else {
        "idle"
    };
    let checkout = checkout_status(thread.repo.as_deref(), github_target);
    if let Some(turn) = bound_turn {
        // Never build owner-only rows, approval IDs or project identifiers
        // for a model. Only the redacted projection contributes to its cursor.
        let visible = json!({"source":"chat_state","phase":phase,"held":held,
            "queued":state.queue.len(),"pending_approvals":approvals.len(),
            "pending_decisions":decisions.len(),"connected":thread.repo.is_some(),"checkout":checkout,
            "worker_status":counts.status(state.worker_receipts.len())});
        return Ok(bound_status(&thread.thread_id, turn, visible, cursor));
    }
    let mut view = json!({"thread_id":thread.thread_id,"checkout":checkout,"project":thread.repo.as_deref().map(fingerprint),
        "held":held,"source":"chat_state","phase":phase,"archived":thread.archived,
        "turn":state.running.as_ref().map(|t|t.turn),"last_seq":state.last_seq,
        "queued":state.queue.len(),"decisions_rev":state.decisions_rev,
        "decision_ids":decisions.iter().take(16).map(|d|d.id).collect::<Vec<_>>(),
        "approval_ids":approvals.iter().take(16).map(|a|a.id).collect::<Vec<_>>(),
        "worker_status":counts.summary(state.worker_receipts.len()),
        "workers":workers,"truncated":state.worker_receipts.len()>16||decisions.len()>16||approvals.len()>16,
        "checks":"unknown","last_verified_result":null});
    if let Some(summary) = landings {
        if summary.history_truncated {
            view["truncated"] = json!(true);
        }
        if let Some(outcome @ landing::Outcome::RecordedLocally { commit_id, .. }) = summary.latest
        {
            // Read only the owner's existing cache. Do not run git, contact
            // a provider or substitute a different commit's CI status.
            if let Some((health, checked_at)) = checkpoint::cached_ci(root, commit_id) {
                view["checks"] = json!(health);
                view["check_evidence"] = json!({
                    "source": "trunk_cache", "commit_id": commit_id,
                    "checked_at_secs": checked_at, "scope": "last_verified_result"
                });
            }
            view["last_verified_result"] = json!(outcome);
            view["last_verified_result"]["kind"] = json!("local_landing");
        }
        view["landing_summary"] = json!(summary);
    }
    let next = fingerprint(&view.to_string());
    if cursor == Some(next.as_str()) {
        view = json!({"thread_id":thread.thread_id,"unchanged":true});
    }
    view["cursor"] = json!(next);
    view["observed_at_ms"] = json!(now_ms());
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worker_counts_keep_missing_receipts_and_unknown_exits_distinct() {
        let mut counts = WorkerCounts::default();
        assert_eq!(counts.status(1), json!("unknown"));
        counts.observe(true, Some(0));
        counts.observe(false, Some(0));
        counts.observe(false, Some(9));
        counts.observe(false, None);
        assert_eq!(
            counts.status(5),
            json!({"running":1,"finished":3,"succeeded":1,
            "failed":1,"unconfirmed":1,"partial":true})
        );
        assert_eq!(counts.status(4)["partial"], false);
    }

    #[test]
    fn early_mcp_call_waits_only_for_its_dispatched_batch() {
        let _guard = super::super::tests::general_lock();
        let root = super::super::tests::temp_home().join(new_session_id());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        for case in [
            "accepted",
            "delayed",
            "late",
            "message",
            "process",
            "session",
            "stopped",
            "cancelled",
            "turn",
        ] {
            update(&root, |chat| {
                chat.state.backend = ChatBackend::Claude;
                chat.state.session_id = Some("bound".into());
                chat.state.turns = 0;
                chat.state.running = None;
                chat.state.live = Some(
                    serde_json::from_value(json!({
                        "n":1,"pid":2147483646,"started_at":1,"session_id":"bound",
                        "resumed":false,"idle_since":0,"sent":[{"uuid":"batch","messages":[11]}]
                    }))
                    .unwrap(),
                );
                Ok(())
            })
            .unwrap();
            let result = rt.block_on(async {
                let start = tokio::time::Instant::now();
                let (result, ()) = tokio::join!(biased; active_state(&root, "bound"), async {
                    if case == "delayed" {
                        tokio::time::sleep(Duration::from_millis(335)).await;
                    } else if case == "late" {
                        tokio::time::sleep(Duration::from_millis(610)).await;
                    }
                    update(&root, |chat| {
                        let live = chat.state.live.as_mut().unwrap();
                        live.sent.clear();
                        if case == "cancelled" { return Ok(()); }
                        if case == "process" { live.n += 1; }
                        if case == "session" { chat.state.session_id = Some("other".into()); }
                        chat.state.turns = if case == "turn" { 2 } else { 1 };
                        chat.state.running = Some(serde_json::from_value(json!({
                            "turn":chat.state.turns,"pid":2147483646,"started_at":1,
                            "messages":[if case == "message" {12} else {11}],
                            "session_id":"bound","resumed":false,"live":live.n,
                            "stop_requested":case == "stopped"
                        })).unwrap());
                        Ok(())
                    }).unwrap();
                });
                if case == "delayed" {
                    assert!(
                        start.elapsed() <= Duration::from_millis(360),
                        "{:?}",
                        start.elapsed()
                    );
                } else if case == "late" {
                    assert_eq!(
                        result.as_ref().err().unwrap(),
                        "live acknowledgement timed out"
                    );
                }
                result
            });
            assert_eq!(
                result.is_ok(),
                matches!(case, "accepted" | "delayed"),
                "{case} {:?}",
                result.err()
            );
        }
        update(&root, |chat| {
            chat.state.running = None;
            chat.state.live = None;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn status_cursor_is_bound_to_the_turn_and_visible_state() {
        let view = json!({"held":false});
        let first = bound_status("a", 1, view.clone(), None);
        let cursor = first["cursor"].as_str();
        let same = bound_status("a", 1, view.clone(), cursor);
        assert_eq!(same["unchanged"], true);
        assert!(same.get("held").is_none());
        assert!(same["observed_at_ms"].is_number());
        for changed in [
            bound_status("b", 1, view.clone(), cursor),
            bound_status("a", 2, view, cursor),
            bound_status("a", 1, json!({"held":true}), cursor),
        ] {
            assert_ne!(first["cursor"], changed["cursor"]);
            assert!(changed["held"].is_boolean());
        }
    }

    #[test]
    fn resolved_cards_remain_in_history_without_blocking_the_conversation() {
        let _guard = super::super::tests::general_lock();
        let home = super::super::tests::temp_home();
        let created = serve(Operation::Create {
            request_id: new_session_id(),
            repo: None,
            message: None,
        })
        .unwrap();
        let id = created["thread_id"].as_str().unwrap().to_owned();
        let root = home.join("threads").join(&id);
        let card = secrets::ask(
            &shell::Target::Main(root.clone()),
            "FIXTURE_TOKEN",
            "private reason",
            None,
            Some("agent:fixture"),
        )
        .unwrap()
        .request;
        let check = |blocked: bool| {
            let list = serve(Operation::List {}).unwrap();
            let row = list
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["thread_id"] == id)
                .unwrap();
            assert_eq!(row["blocked"], blocked);
            assert!(!row.to_string().contains("private reason"));
            let snapshot = serve(Operation::Snapshot {
                thread_id: id.clone(),
                cursor: None,
            })
            .unwrap();
            assert_eq!(snapshot["phase"] == "blocked", blocked);
        };
        check(true);
        secrets::decline(&root, card.id, Some("human:fixture")).unwrap();
        assert!(
            secrets::for_chat(&root, None)
                .iter()
                .any(|r| r.id == card.id && r.status == secrets::RequestStatus::Declined)
        );
        check(false);
    }

    #[test]
    fn concurrent_retries_and_same_repo_isolation() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let repo = tempfile::tempdir().unwrap();
        let path = registry::add(repo.path(), None).unwrap().path;
        let create = Operation::Create {
            request_id: new_session_id(),
            repo: None,
            message: Some("private-alpha".into()),
        };
        let retry = create.clone();
        let other = std::thread::spawn(move || serve(retry).unwrap());
        let a = serve(create.clone()).unwrap();
        assert_eq!(a, other.join().unwrap());
        let thread_id = a["thread_id"].as_str().unwrap().to_owned();
        serve(Operation::Connect {
            thread_id: thread_id.clone(),
            repo: path.clone(),
        })
        .unwrap();
        let title = "Chat: exact title ";
        serve(Operation::Rename {
            thread_id: thread_id.clone(),
            title: title.into(),
        })
        .unwrap();
        assert_eq!(serve(create.clone()).unwrap()["title"], title);
        let mut conflict = create;
        if let Operation::Create { message, .. } = &mut conflict {
            *message = Some("another opening".into());
        }
        assert!(serve(conflict).is_err());
        let b = serve(Operation::Create {
            request_id: new_session_id(),
            repo: Some(path),
            message: Some("private-beta".into()),
        })
        .unwrap();
        assert_ne!(a["thread_id"], b["thread_id"]);
        let evidence = serve(Operation::Hold {
            thread_id: thread_id.clone(),
        })
        .unwrap();
        assert_eq!(evidence["thread_id"], thread_id);
        assert_eq!(evidence["current"]["held"], true);
        let rows = serve(Operation::List {}).unwrap();
        for expected in [&a, &b] {
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["thread_id"] == expected["thread_id"])
                .unwrap();
            assert_eq!(row["held"], expected["thread_id"] == thread_id);
            assert_eq!(row["blocked"], false);
        }
        for (id, yes, no) in [
            (thread_id, "private-alpha", "private-beta"),
            (
                b["thread_id"].as_str().unwrap().into(),
                "private-beta",
                "private-alpha",
            ),
        ] {
            let view = serve(Operation::Open {
                thread_id: id,
                since: None,
            })
            .unwrap();
            assert_eq!(view["log"]["entries"].as_array().unwrap().len(), 1);
            assert!(view["log"].to_string().contains(yes));
            assert!(!view.to_string().contains(no));
        }
        assert!(
            serve(Operation::Open {
                thread_id: "../general".into(),
                since: None
            })
            .is_err()
        );
        registry::remove(repo.path()).unwrap();
    }

    #[test]
    fn guarded_sends_require_the_current_conversation_and_hold_generation() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let create = || {
            serve(Operation::Create {
                request_id: new_session_id(),
                repo: None,
                message: None,
            })
            .unwrap()["thread_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let id = create();
        let open = |id: &str| {
            serve(Operation::Open {
                thread_id: id.into(),
                since: None,
            })
            .unwrap()
        };
        let cursor = |id: &str| open(id)["send_cursor"].as_str().unwrap().to_owned();
        let request_id = new_session_id();
        let send = |cursor| {
            dispatch(
                Operation::Send {
                    cursor,
                    selector: None,
                    repo: None,
                    thread_id: id.clone(),
                    request_id: request_id.clone(),
                    message: "Check status".into(),
                },
                Some(&|_| {}),
                None,
                &|_| true,
            )
        };
        let old = cursor(&id);
        assert!(send(Some(cursor(&create()))).is_err());
        serve(Operation::Hold {
            thread_id: id.clone(),
        })
        .unwrap();
        assert!(open(&id).get("send_cursor").is_none());
        assert!(send(Some(old.clone())).is_err());
        serve(Operation::ReleaseHold {
            thread_id: id.clone(),
        })
        .unwrap();
        assert!(send(Some(old)).is_err());
        assert!(open(&id)["log"]["entries"].as_array().unwrap().is_empty());
        let fresh = cursor(&id);
        let receipt = send(Some(fresh.clone())).unwrap();
        assert_eq!(send(Some(fresh)).unwrap(), receipt);
        assert_eq!(send(None).unwrap(), receipt);
        assert_eq!(open(&id)["log"]["entries"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn origin_survives_reopen_without_disclosing_a_channel_or_grant() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let key = fingerprint("private channel");
        let op = Operation::Create {
            request_id: format!("discord:v1:{key}"),
            repo: None,
            message: None,
        };
        let a = serve(op.clone()).unwrap();
        assert_eq!(a["origin"], "discord");
        assert!(a["repo"].is_null());
        assert_eq!(serve(op).unwrap(), a);
        let view = serve(Operation::Open {
            thread_id: a["thread_id"].as_str().unwrap().into(),
            since: None,
        })
        .unwrap();
        assert_eq!(view["thread"]["origin"], "discord");
        assert!(!view.to_string().contains(&key));
        let b = serve(Operation::Create {
            request_id: new_session_id(),
            repo: None,
            message: Some("Discord".into()),
        })
        .unwrap();
        assert!(b.get("origin").is_none());
    }

    #[test]
    fn generated_titles_preserve_the_task_and_manual_names_are_separate() {
        assert_eq!(automatic_title(""), "Untitled conversation");
        assert_eq!(
            automatic_title("Work on example.org. Review the docs."),
            "Review the docs"
        );
        assert_eq!(automatic_title("What is Pons?"), "What is Pons?");
        assert_eq!(automatic_title("Chat: travel ideas"), "Chat: travel ideas");
        assert_eq!(automatic_title(&"界".repeat(100)).chars().count(), 64);
    }

    #[test]
    fn first_send_recovers_only_committed_scope_before_access_checks() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let dir = tempfile::tempdir().unwrap();
        let checkout = pons_platform::paths::canonicalize(dir.path()).unwrap();
        fs::create_dir(checkout.join(".git")).unwrap();
        let repo = registry::add(&checkout, Some("RecoveryFixture"))
            .unwrap()
            .path;
        let blank = || {
            serve(Operation::Create {
                request_id: new_session_id(),
                message: None,
                repo: None,
            })
            .unwrap()["thread_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let sibling = blank();
        let thread_id = blank();
        let base = registry::pons_home().join("threads");
        let root = base.join(&thread_id);
        let path = base.join("catalog.json");
        let read = || -> Vec<Record> { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() };
        let mut staged = read();
        let request_id = new_session_id();
        let message = "Work on RecoveryFixture. Preserve the target.";
        let open = Operation::Open {
            thread_id: thread_id.clone(),
            since: None,
        };
        staged.last_mut().unwrap().pending_send = Some(PendingSend {
            github_target: None,
            key: fingerprint(&request_id),
            digest: fingerprint(message),
            id: 1,
            repo: Some(repo.clone()),
            title: Some(automatic_title(message)),
        });
        // Crash before saving chat.json.
        persist(&path, &staged).unwrap();
        assert!(!recover().unwrap().contains(&root));
        assert!(serve(open.clone()).unwrap()["thread"]["repo"].is_null());
        assert!(read().last().unwrap().pending_send.is_none());
        let send = Operation::Send {
            cursor: None,
            selector: None,
            repo: None,
            thread_id,
            request_id,
            message: message.into(),
        };
        let enqueue = || dispatch(send.clone(), Some(&|_| {}), None, &|_| true).unwrap();
        let receipt = enqueue();
        // Crash after saving chat.json but before publishing the new scope.
        persist(&path, &staged).unwrap();
        assert!(recover().unwrap().contains(&root));
        assert!(dispatch(open.clone(), None, None, &|_| false).is_err());
        assert!(read().last().unwrap().pending_send.is_none());
        assert_eq!(receipt, enqueue());
        let view = serve(open.clone()).unwrap();
        assert_eq!(view["thread"]["repo"], repo);
        assert_eq!(view["thread"]["title"], "Preserve the target");
        assert_eq!(view["log"]["entries"].as_array().unwrap().len(), 1);
        let good = read();
        staged
            .last_mut()
            .unwrap()
            .pending_send
            .as_mut()
            .unwrap()
            .digest = fingerprint("different");
        persist(&path, &staged).unwrap();
        assert!(!recover().unwrap().contains(&root));
        assert!(serve(open).is_err());
        assert!(
            serve(Operation::Open {
                thread_id: sibling,
                since: None
            })
            .is_ok()
        );
        persist(&path, &good).unwrap();
        registry::remove(&checkout).unwrap();
    }

    #[test]
    fn checkout_probe_is_current_and_limited_to_the_exact_registration() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let dir = tempfile::tempdir().unwrap();
        let root = pons_platform::paths::canonicalize(dir.path()).unwrap();
        let repo = registry::add(&root, Some("MarkerFixture")).unwrap().path;
        let status = || checkout_status(Some(&repo), None);
        assert_eq!(checkout_status(None, None), "not_connected");
        assert_eq!(status(), "unavailable");
        let marker = root.join(".git");
        fs::write(&marker, "gitdir: never-open-this").unwrap();
        assert_eq!(status(), "git_marker_present");
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        assert_eq!(status(), "git_marker_present");
        let expected = origin_key("example/project");
        let pinned = || checkout_status(Some(&repo), Some(&expected));
        assert_eq!(pinned(), "origin_unverified");
        for (owner, result) in [("example", "origin_matches"), ("other", "origin_mismatch")] {
            fs::write(
                marker.join("config"),
                format!("[remote \"origin\"]\nurl = https://github.com/{owner}/project.git"),
            )
            .unwrap();
            assert_eq!(pinned(), result);
            assert_eq!(status(), "git_marker_present");
        }
        registry::remove(&root).unwrap();
        assert_eq!(pinned(), "unregistered");
        assert_eq!(status(), "unregistered");
    }

    #[test]
    fn qualified_target_requires_one_authorized_github_origin() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let register = |dir: &Path, owner: &str| {
            let root = fs::canonicalize(dir).unwrap();
            fs::create_dir(root.join(".git")).unwrap();
            fs::write(
                root.join(".git/config"),
                format!("[remote \"origin\"]\nurl = git@github.com:{owner}/Fixture98.git\n"),
            )
            .unwrap();
            registry::add(&root, Some("Fixture98")).unwrap().path
        };
        let first = register(a.path(), "alpha");
        let other = register(b.path(), "beta");
        for msg in [
            "Work on ALPHA/Fixture98: test",
            "connect https://github.com/alpha/Fixture98.git",
        ] {
            assert_eq!(
                work_target(msg, None, &|_| true).unwrap().as_ref(),
                Some(&first)
            );
            assert!(work_target(msg, Some(&other), &|_| true).is_err());
            assert_eq!(work_target(msg, None, &|p| p == other).unwrap(), None);
        }
        let msg = "Work on alpha/Fixture98";
        let probe = Operation::CheckoutProbe {
            message: Some(msg.into()),
            selector: None,
        };
        let seen = serve(probe.clone()).unwrap();
        assert_eq!(seen["paths"], json!([first]));
        let filtered = dispatch(probe, None, None, &|p| p == other).unwrap();
        assert_eq!(filtered["paths"], json!([]));
        assert_eq!(filtered["unavailable"], 0);
        let choices = Operation::OriginChoices {
            message: msg.into(),
        };
        assert_eq!(serve(choices.clone()).unwrap(), json!([first]));
        assert_eq!(
            dispatch(choices.clone(), None, None, &|p| p == other).unwrap(),
            json!([])
        );
        assert!(dispatch(choices.clone(), None, Some("agent:codex@gpt-6"), &|_| true).is_err());
        let config = b.path().join(".git/config");
        fs::write(
            &config,
            "[remote \"origin\"]\nurl = https://github.com/alpha/Fixture98",
        )
        .unwrap();
        assert_eq!(
            serve(choices).unwrap(),
            json!(std::collections::BTreeSet::from([&first, &other]))
        );
        assert!(work_target(msg, None, &|_| true).is_err());
        assert_eq!(
            work_target(msg, Some(&first), &|_| true).unwrap(),
            Some(first)
        );
        for extra in [
            "url = https://github.com/beta/Fixture98",
            "pushurl = other",
            "[include]\npath = unknown",
            "[url \"x\"]\ninsteadOf = https://github.com/",
        ] {
            fs::write(
                &config,
                format!("[remote \"origin\"]\nurl = https://github.com/alpha/Fixture98\n{extra}"),
            )
            .unwrap();
            assert!(checkout_origin(b.path()).is_none());
        }
        registry::remove(a.path()).unwrap();
        registry::remove(b.path()).unwrap();
    }

    #[test]
    fn explicit_work_uses_only_unique_authorized_checkouts() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let a_path = fs::canonicalize(a.path()).unwrap();
        let b_path = fs::canonicalize(b.path()).unwrap();
        fs::create_dir(a_path.join(".git")).unwrap();
        let path = registry::add(&a_path, Some("UniqueFixture")).unwrap().path;
        let msg = "Work on uniquefixture: inspect the diff";
        for input in [
            "I want to work on UniqueFixture. Improve the chat layout.",
            "CONNECT THE REPO uniquefixture",
            "work on UniqueFixture!",
        ] {
            assert_eq!(
                work_target(input, None, &|_| true).unwrap().as_deref(),
                Some(path.as_str())
            );
        }
        for input in [
            "What is UniqueFixture?",
            "Work on UniqueFixture Cloud.",
            "Work on UniqueFixture?",
        ] {
            assert_eq!(work_target(input, None, &|_| true).unwrap(), None);
        }
        // Sending into an existing blank thread follows the same resolution
        // as opening a new one. A retry must not dispatch the message twice.
        let blank = serve(Operation::Create {
            request_id: new_session_id(),
            message: None,
            repo: None,
        })
        .unwrap();
        let id = blank["thread_id"].as_str().unwrap().to_owned();
        let send = Operation::Send {
            cursor: None,
            selector: None,
            repo: None,
            thread_id: id.clone(),
            request_id: new_session_id(),
            message: "I want to work on UniqueFixture. Improve the chat layout.".into(),
        };
        let enqueue = || dispatch(send.clone(), Some(&|_| {}), None, &|_| true).unwrap();
        assert_eq!(enqueue(), enqueue());
        let opened = serve(Operation::Open {
            thread_id: id,
            since: None,
        })
        .unwrap();
        assert_eq!(opened["thread"]["repo"], path);
        assert_eq!(opened["thread"]["title"], "Improve the chat layout");
        assert_eq!(opened["log"]["entries"].as_array().unwrap().len(), 1);
        for text in [
            "Tell me about UniqueFixture",
            "work on other/UniqueFixture",
            "work on UniqueFixture and another project",
        ] {
            assert_eq!(work_target(text, None, &|_| true).unwrap(), None);
        }
        assert_eq!(work_target(msg, None, &|_| false).unwrap(), None);
        let op = Operation::Create {
            request_id: new_session_id(),
            repo: None,
            message: Some(msg.into()),
        };
        let response = serve(op.clone()).unwrap();
        assert_eq!(response["repo"], path);
        let offline = registry::add(&b_path, Some("UniqueFixture")).unwrap().path;
        assert_eq!(serve(op).unwrap(), response);
        assert!(work_target(msg, None, &|_| true).is_err());
        assert_eq!(work_target(msg, None, &|p| p == offline).unwrap(), None);
        assert_eq!(
            work_target(msg, None, &|p| p == path).unwrap(),
            Some(path.clone())
        );
        assert_eq!(work_target(msg, Some(&path), &|_| true).unwrap(), None);
        assert!(work_target(msg, Some("/other"), &|_| true).is_err());
        let blank = serve(Operation::Create {
            request_id: new_session_id(),
            message: None,
            repo: None,
        })
        .unwrap();
        let thread_id = blank["thread_id"].as_str().unwrap().to_string();
        let request_id = new_session_id();
        let submit = |repo: Option<&str>, text: &str, allow: bool| {
            dispatch(
                Operation::Send {
                    cursor: None,
                    selector: None,
                    thread_id: thread_id.clone(),
                    request_id: request_id.clone(),
                    message: text.into(),
                    repo: repo.map(str::to_owned),
                },
                Some(&|_| {}),
                None,
                &|_| allow,
            )
        };
        assert!(
            submit(None, msg, true)
                .unwrap_err()
                .contains("Multiple repositories")
        );
        let handoff = |path: &str, text: &str| {
            serve(Operation::Create {
                request_id: new_session_id(),
                message: Some(text.to_owned()),
                repo: Some(path.to_owned()),
            })
        };
        let before = serve(Operation::List {}).unwrap();
        assert!(handoff(&offline, msg).unwrap_err().contains("unavailable"));
        assert!(
            handoff(&path, "Work on Another")
                .unwrap_err()
                .contains("no longer matches")
        );
        assert_eq!(serve(Operation::List {}).unwrap(), before);
        assert!(submit(Some(&offline), msg, true).is_err());
        assert!(submit(Some(&path), msg, false).is_err());
        assert!(submit(Some(&path), "Work on other/UniqueFixture", true).is_err());
        assert!(submit(Some(&path), "Work on Another", true).is_err());
        let open = || {
            serve(Operation::Open {
                thread_id: thread_id.clone(),
                since: None,
            })
            .unwrap()
        };
        assert!(open()["thread"]["repo"].is_null());
        let receipt = submit(Some(&path), msg, true).unwrap();
        assert_eq!(submit(Some(&path), msg, true).unwrap(), receipt);
        assert_eq!(submit(None, msg, true).unwrap(), receipt);
        assert!(submit(Some(&offline), msg, true).is_err());
        assert_eq!(open()["thread"]["repo"], path);
        assert_eq!(open()["log"]["entries"].as_array().unwrap().len(), 1);
        registry::remove(&a_path).unwrap();
        registry::remove(&b_path).unwrap();
    }

    #[test]
    fn inbox_catalog_requires_an_owner_and_no_target() {
        assert!(
            dispatch(
                Operation::InboxCatalog {},
                None,
                Some("agent:codex@gpt-6"),
                &|_| true
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<Operation>(json!({"op":"inbox_catalog","thread_id":"a"}))
                .is_err()
        );
    }

    #[test]
    fn inbox_conflict_is_visible_only_with_access_and_does_not_expose_records() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let original = serve(Operation::List {}).unwrap();
        let path = registry::pons_home().join("threads/catalog.json");
        let saved = fs::read(&path).unwrap_or_else(|_| b"[]".to_vec());
        let mut rows: Vec<Record> = serde_json::from_slice(&saved).unwrap();
        let id = new_session_id();
        for archived in [true, false] {
            rows.push(
                serde_json::from_value(json!({"thread":{"thread_id":id,
                "title":"private conflict","created_ms":1,"repo":"/hidden","archived":archived}}))
                .unwrap(),
            );
        }
        persist(&path, &rows).unwrap();
        let before = fs::read(&path).unwrap();
        let report = serve(Operation::InboxCatalog {}).unwrap();
        let restricted = dispatch(Operation::InboxCatalog {}, None, None, &|repo| {
            repo != "/hidden"
        })
        .unwrap();
        let after = fs::read(&path).unwrap();
        fs::write(&path, saved).unwrap();
        assert_eq!(before, after);
        assert_eq!(report["ownership_conflict"], true);
        assert_eq!(restricted["ownership_conflict"], false);
        assert_eq!(
            report["threads"].as_array().unwrap().len(),
            original.as_array().unwrap().len()
        );
        assert!(!report.to_string().contains(&id));
        assert!(!report.to_string().contains("private conflict"));
    }

    #[test]
    fn duplicate_owners_cannot_be_disambiguated_by_access_or_activity() {
        let record = |id: &str, active: bool| -> Record {
            serde_json::from_value(
                json!({"thread":{"thread_id":id,"created_ms":1,"title":"Example",
                "repo":if active { "/project" } else { "/other" }}, "activated":active}),
            )
            .unwrap()
        };
        let rows = [record("a", true), record("b", true), record("a", false)];
        assert!(unique_owner(&rows, "a").is_err());
        assert!(unique_owner(&rows, "missing").is_err());
        assert_eq!(unique_owner(&rows, "b").unwrap(), 1);
        let duplicates = duplicate_ids(&rows);
        assert_eq!(duplicates.len(), 1);
        assert!(duplicates.contains("a"));
    }

    #[test]
    fn earlier_routes_require_one_matching_owner_even_when_archived() {
        let record = |id: &str, root: &str, repo: Option<&str>| -> Record {
            serde_json::from_value(json!({
                "thread":{"thread_id":id,"created_ms":1,"title":"Old","repo":repo,"archived":id=="b"},
                "legacy_root":root
            })).unwrap()
        };
        let records = [
            record("a", "/one", Some("/one")),
            record("b", "/one", Some("/one")),
            record("c", "/two", Some("/other")),
            record("d", "/three", None),
            record("e", "/four", Some("/four")),
        ];
        assert_eq!(
            invalid_earlier_ids(&records),
            std::collections::HashSet::from(["a", "b", "c", "d"])
        );
    }

    #[test]
    fn earlier_state_cannot_change_owner_after_import() {
        super::super::tests::temp_home();
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let dir = chat_dir(&root);
        fs::create_dir_all(&dir).unwrap();
        let mut records = Vec::new();
        let import_here = |rows: &mut Vec<Record>| {
            import(
                rows,
                root.clone(),
                "Earlier".into(),
                Some(root_string(&root)),
            )
        };
        let file = dir.join("chat.json");
        write_state(&dir, &empty_state(&root)).unwrap();
        assert!(!import_here(&mut records));
        let summary = || records[0].summary(&root, &WaitingRoots::read(), true, true);
        assert!(summary().is_some());
        for bad in [
            serde_json::to_vec(&empty_state(&root.join("other"))).unwrap(),
            b"{".to_vec(),
        ] {
            fs::write(&file, &bad).unwrap();
            assert!(import_here(&mut Vec::new()));
            assert!(summary().is_none());
            assert!(update(&root, |_| Ok(())).is_err());
            assert_eq!(fs::read(&file).unwrap(), bad);
        }
        write_state(&dir, &empty_state(&root)).unwrap();
        assert!(summary().is_some());
    }

    #[test]
    fn watch_counts_stay_with_the_earlier_owner() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let root = general::ensure().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let project = fs::canonicalize(temp.path()).unwrap();
        super::super::tests::register(&project, "watch-discovery");
        let before = general::watches().len();
        let watch = general::watch(
            &root,
            &["watch-discovery".into()],
            "private-watch-instructions",
            Some("human:fixture"),
        )
        .unwrap();
        let list = |actor| {
            let rows = dispatch(Operation::List {}, None, actor, &|_| true).unwrap();
            let rows = rows.as_array().unwrap();
            assert!(
                rows.iter()
                    .filter(|r| r["legacy_route"] != general::GENERAL_ID)
                    .all(|r| r.get("watches").is_none() && r.get("awaiting_replies").is_none())
            );
            rows.iter()
                .find(|r| r["legacy_route"] == general::GENERAL_ID)
                .unwrap()
                .clone()
        };
        let row = list(None);
        assert_eq!(row["watches"], before + 1);
        assert!(!row.to_string().contains("private-watch-instructions"));
        assert_eq!(list(Some("human:phone"))["watches"], before + 1);
        assert!(list(Some("agent:fixture")).get("watches").is_none());
        general::unwatch(&root, Some(watch.id), &[], false).unwrap();
        let after = list(None);
        assert_eq!(after["thread_id"], row["thread_id"]);
        assert_eq!(after["watches"].as_u64().unwrap_or(0), before as u64);
    }

    #[test]
    fn discovery_keeps_the_legacy_queue_and_files_in_place() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let path = registry::add(&root, None).unwrap().path;
        send(
            &root,
            &ChatSendOptions {
                text: "earlier project".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let file = chat_dir(&root).join("chat.json");
        let before = fs::read(&file).unwrap();
        let find = || {
            serve(Operation::List {})
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["repo"] == path)
                .unwrap()["thread_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let thread_id = find();
        assert_eq!(find(), thread_id);
        let waiting = Operation::Waiting {
            thread_id: thread_id.clone(),
        };
        let status = serve(waiting.clone()).unwrap();
        assert_eq!(status["earlier"]["route"], path);
        assert_eq!(status["earlier"]["queued"], 1);
        assert_eq!(status["approvals"], json!([]));
        assert!(!status.to_string().contains("earlier project"));
        assert!(dispatch(waiting.clone(), None, Some("human:test"), &|_| false).is_err());
        assert!(dispatch(waiting.clone(), None, Some("agent:test"), &|_| true).is_err());
        assert!(
            serve(Operation::Answer {
                thread_id: thread_id.clone(),
                id: 1,
                receipt: "a".repeat(64),
                allow: false,
                answers: None
            })
            .is_err()
        );
        let view = serve(Operation::Open {
            thread_id,
            since: None,
        })
        .unwrap();
        assert_eq!(view["log"]["status"]["queued"], 1);
        assert!(
            view["log"]["entries"]
                .to_string()
                .contains("earlier project")
        );
        assert_eq!(before, fs::read(file).unwrap());
        registry::remove(&root).unwrap();
        assert!(serve(waiting).is_err());
    }

    #[test]
    fn only_the_exact_dispatch_survives_a_reopen_and_lane_reuse_is_private() {
        let _guard = super::super::tests::general_lock();
        let root = super::super::tests::temp_home().join(new_session_id());
        let repo = root_string(&root);
        let thread = Thread {
            origin: None,
            thread_id: new_session_id(),
            title: "Example".into(),
            repo: Some(repo.clone()),
            archived: false,
            created_ms: 0,
        };
        update(&root, |chat| {
            chat.state.session_id = Some("bound".into());
            chat.state.session_lanes.push("shared".into());
            chat.state.running = Some(
                serde_json::from_value(json!({"turn":1,"pid":1,
                "started_at":1,"messages":[1],"session_id":"bound","resumed":false}))
                .unwrap(),
            );
            Ok(())
        })
        .unwrap();
        let mut run: agents::AgentRun = serde_json::from_value(json!({
            "repo":repo,"lane":"shared","lane_path":"private","agent":"claude","task":"private",
            "log":root.join("worker.log"),"pid":std::process::id(),"started_at":1,
            "id":"original","change_id":"change-a"
        }))
        .unwrap();
        fs::create_dir_all(agents::agents_dir()).unwrap();
        agents::save_run(&run).unwrap();
        let workers = || snapshot(&thread, &root, None, None, None).unwrap()["workers"].clone();
        let launch = || worker_launch(root.clone(), "bound".into()).unwrap();
        assert!(worker_launch(root.clone(), "other".into()).is_none());
        assert_eq!(workers(), json!([]));
        let owner = queue_owner(&root, "bound").unwrap();
        assert!(queue_owner(&root, "other").is_err());
        let stale = launch();
        update(&root, |chat| {
            chat.state.running.as_mut().unwrap().turn += 1;
            Ok(())
        })
        .unwrap();
        stale(&run);
        assert_eq!(workers(), json!([]));
        launch()(&run);
        launch()(&run);
        update(&root, |chat| {
            chat.state.running = None;
            chat.state.session_id = None;
            chat.state.session_lanes.clear();
            Ok(())
        })
        .unwrap();
        fs::create_dir_all(&root).unwrap();
        registry::add(&root, None).unwrap();
        let mut watcher = crate::AgentNotifyWatcher::default();
        watcher.poll();
        let active = agents::observed_run(&repo, "shared", |_| true).unwrap();
        let observed = running_receipts(&root, &[active]);
        assert_eq!(observed.len(), 1);
        assert_eq!(watcher.running_chats().get(&repo), Some(&observed));
        assert!(finished_receipts(&root, &observed).is_empty());
        let live = snapshot(&thread, &root, None, None, None).unwrap();
        assert_eq!(live["phase"], "running");
        assert_eq!(live["worker_status"]["running"], 1);
        let result = workers();
        assert_eq!(result.as_array().unwrap().len(), 1);
        assert_eq!(result[0]["running"], true);
        assert_eq!(result[0]["lane"], "shared");
        assert!(!result.to_string().contains("private"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("worker.exit"), "3").unwrap();
        assert_eq!(workers()[0]["exit_code"], 3);
        let done = snapshot(&thread, &root, None, live["cursor"].as_str(), None).unwrap();
        assert_eq!(done["worker_status"]["failed"], 1);
        assert_eq!(done["phase"], "idle");
        assert!(finished_receipts(&root, &[]).is_empty());
        assert_eq!(finished_receipts(&root, &observed)[0].exit_code, Some(3));
        let id = result[0]["worker_id"].as_str().unwrap();
        let mut restarted = crate::AgentNotifyWatcher::default();
        assert!(restarted.poll().is_empty());
        assert!(restarted.offline_results(&root, &[]).is_empty());
        let recovered = restarted.offline_results(&root, &observed);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].completion_id.as_deref(), Some("original"));
        let calls = std::cell::Cell::new(0);
        let revoked = |_: &str| {
            calls.set(calls.get() + 1);
            calls.get() == 1
        };
        assert!(stop_worker(&thread, &root, id, &revoked).is_err());
        assert_eq!(calls.get(), 2);
        assert!(stop_worker(&thread, &root, "shared", &|_| true).is_err());
        assert!(stop_worker(&thread, &root, &fingerprint("wrong"), &|_| true).is_err());
        let linked = registry::pons_home().join("threads").join("linked");
        assert!(stop_worker(&thread, &linked, id, &|_| true).is_err());
        assert!(
            agents::observed_run(&repo, "shared", |_| true)
                .unwrap()
                .usage
                .is_none()
        );
        run.id = "replacement".into();
        agents::save_run(&run).unwrap();
        assert!(finished_receipts(&root, &observed).is_empty());
        assert_eq!(workers(), json!([]));
        assert!(stop_worker(&thread, &root, id, &|_| true).is_err());
        let missing = snapshot(&thread, &root, None, done["cursor"].as_str(), None).unwrap();
        assert_eq!(missing["worker_status"]["partial"], true);
        assert_eq!(missing["phase"], "idle");
        update(&root, |chat| {
            chat.state.worker_receipts[0].delivered = false;
            Ok(())
        })
        .unwrap();
        let pending = snapshot(&thread, &root, None, missing["cursor"].as_str(), None).unwrap();
        assert_eq!(pending["phase"], "unknown");
        assert_eq!(pending["workers"], json!([]));
        registry::remove(&root).unwrap();
        assert!(queue_owner_active(&root, &owner));
        queued_worker_started(&root, "other", &run);
        assert_eq!(workers(), json!([]));
        queued_worker_started(&root, &owner, &run);
        assert_eq!(workers().as_array().unwrap().len(), 1);
        checkpoint::hold(&root, None).unwrap();
        assert!(!queue_owner_active(&root, &owner));
        checkpoint::release_hold(&root, None).unwrap();
        assert!(!queue_owner_active(&root, &owner));
        run.id = "original".into();
        run.change_id = Some("change-b".into());
        agents::save_run(&run).unwrap();
        assert_eq!(workers(), json!([]));
        fs::remove_file(
            agents::agents_dir().join(format!("{}.json", agents::key(&repo, "shared"))),
        )
        .unwrap();
    }

    #[test]
    fn snapshot_is_scoped_and_independent_of_transcript_length() {
        let _guard = super::super::tests::general_lock();
        super::super::tests::temp_home();
        let thread = serve(Operation::Create {
            request_id: new_session_id(),
            repo: None,
            message: Some("private-marker".into()),
        })
        .unwrap();
        let id = thread["thread_id"].as_str().unwrap().to_owned();
        let query = |cursor| {
            serve(Operation::Snapshot {
                thread_id: id.clone(),
                cursor,
            })
            .unwrap()
        };
        let first = query(None);
        assert_eq!(first["phase"], "queued");
        assert!(first["project"].is_null());
        assert!(!first.to_string().contains("private-marker"));
        let root = registry::pons_home().join("threads").join(&id);
        let path = chat_dir(&root).join("transcript.jsonl");
        fs::rename(&path, path.with_extension("hidden")).unwrap();
        let cursor = first["cursor"].as_str().unwrap().to_owned();
        assert_eq!(query(Some(cursor.clone()))["unchanged"], true);
        serve(Operation::Archive {
            thread_id: id.clone(),
        })
        .unwrap();
        assert_ne!(first["cursor"], query(Some(cursor))["cursor"]);
    }
}
