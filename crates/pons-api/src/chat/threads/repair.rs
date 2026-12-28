//! Owner-reviewed, lossless removal of redundant catalog entries only.
//! Caller holds catalog.lock. Never select between distinct owners.
use super::*;

const CHANGED: &str = "Conversation records changed. Review them again.";

pub(super) fn review(
    path: &Path,
    base: &Path,
    records: &mut Vec<Record>,
    actor: Option<&str>,
    authorized: &dyn Fn(&str) -> bool,
    reviewed: Option<&str>,
) -> Result<Value, String> {
    inbox::require_owner(actor)?;
    let bytes = fs::read(path).map_err(|_| CHANGED)?;
    // Reject a lossy round trip (including fields from a newer version).
    if serde_json::to_vec(&records).map_err(|_| CHANGED)? != bytes {
        return Err("This catalog needs manual review. No records changed.".into());
    }
    let mut groups = std::collections::HashMap::<_, Vec<usize>>::new();
    let mut keys = std::collections::HashMap::new();
    for (index, record) in records.iter().enumerate() {
        groups
            .entry(&record.thread.thread_id)
            .or_default()
            .push(index);
        if let Some((key, _)) = &record.creation {
            *keys.entry(key).or_insert(0usize) += 1;
        }
    }
    let mut indexes = Vec::new();
    let mut chats = 0;
    for (id, group) in groups {
        if group.len() < 2 {
            continue;
        }
        let r = &records[group[0]];
        let Some((key, _)) = &r.creation else {
            continue;
        };
        if keys[key] != group.len() || r.legacy_root.is_some() || r.pending_send.is_some() {
            continue;
        }
        let first = serde_json::to_vec(r).map_err(|_| CHANGED)?;
        let root = r.root(base);
        if !group[1..]
            .iter()
            .all(|i| serde_json::to_vec(&records[*i]).is_ok_and(|row| row == first))
            || !r.thread.repo.as_deref().is_none_or(authorized)
            || !workspace(&root)
            || root.file_name().and_then(|v| v.to_str()) != Some(id.as_str())
            || !root.is_dir()
            || root.is_symlink()
            || checked_state(&root).is_err()
        {
            continue;
        }
        chats += 1;
        indexes.extend_from_slice(&group[1..]);
    }
    if indexes.is_empty() {
        return if reviewed.is_some() {
            Err(CHANGED.into())
        } else {
            Ok(json!({"copies":0}))
        };
    }
    indexes.sort_unstable();
    let cursor = fingerprint(
        &json!([
            "consolidate-v1",
            base,
            actor,
            fingerprint(std::str::from_utf8(&bytes).map_err(|_| CHANGED)?),
            indexes
        ])
        .to_string(),
    );
    let copies = indexes.len();
    let Some(expected) = reviewed else {
        return Ok(json!({"copies":copies,"chats":chats,"cursor":cursor}));
    };
    if cursor != expected {
        return Err(CHANGED.into());
    }
    let mut index = 0;
    records.retain(|_| {
        let retain = indexes.binary_search(&index).is_err();
        index += 1;
        retain
    });
    persist(path, records)?;
    Ok(json!({"copies":copies,"chats":chats}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_copies_require_a_current_owner_review() {
        let base = crate::chat::tests::temp_home().join("threads");
        let id = new_session_id();
        let root = base.join(&id);
        fs::create_dir_all(&root).unwrap();
        open(&root, None).unwrap();
        let state = chat_dir(&root).join("chat.json");
        let original = fs::read(&state).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.json");
        let row = json!({"thread":{"thread_id":id,"repo":"/repo","title":"Private","created_ms":1},"creation":["key","args"]});
        let mut records: Vec<Record> = serde_json::from_value(json!([row, row, row])).unwrap();
        let run = |records: &mut Vec<Record>, actor: &str, allowed: bool, cursor: Option<&str>| {
            review(&path, &base, records, Some(actor), &|_| allowed, cursor)
        };
        let owner = "human:owner";
        persist(&path, &records).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(run(&mut records, "agent:codex", true, None).is_err());
        assert_eq!(run(&mut records, owner, false, None).unwrap()["copies"], 0);
        let preview = run(&mut records, owner, true, None).unwrap();
        assert_eq!(preview["copies"], 2);
        assert!(!preview.to_string().contains("Private"));
        let cursor = preview["cursor"].as_str();
        assert!(run(&mut records, "human:other", true, cursor).is_err());
        assert!(run(&mut records, owner, false, cursor).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        records[2].thread.archived = true;
        persist(&path, &records).unwrap();
        assert_eq!(run(&mut records, owner, true, None).unwrap()["copies"], 0);
        assert!(run(&mut records, owner, true, cursor).is_err());
        for r in &mut records {
            r.thread.archived = true;
        }
        persist(&path, &records).unwrap();
        assert!(run(&mut records, owner, true, cursor).is_err());
        let fresh = run(&mut records, owner, true, None).unwrap();
        let cursor = fresh["cursor"].as_str();
        run(&mut records, owner, true, cursor).unwrap();
        assert_eq!(records.len(), 1);
        assert!(records[0].thread.archived);
        assert!(run(&mut records, owner, true, cursor).is_err());
        assert_eq!(fs::read(state).unwrap(), original);
    }
}
