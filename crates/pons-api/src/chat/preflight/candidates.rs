//! Compare untrusted, redacted observations without reading a state file.
//! The result can identify contradictions or suggest a read to recheck.
//! It cannot confer authority, establish absence or select a writer.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Read {
    Visible,
    Denied,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Source {
    Backend,
    LocalCopy,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Capability {
    Available,
    Denied,
    Unavailable,
    #[default]
    Unknown,
}

/// Caller observations for the same read, identity and destination.
/// Never include an identity, executable path or credentials.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct ReadPath {
    device_policy: Capability,
    repository_policy: Capability,
    execution_identity: Capability,
    required_tool: Capability,
    target_reachability: Capability,
    resource_permission: Capability,
}

/// One device's report for one module. Tags are opaque lowercase SHA-256
/// fingerprints of non-secret identifiers. Never supply raw state or tokens.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    /// Module key from this device's preflight.
    module_key: String,
    device_tag: String,
    /// Logical destination, including environment and workspace.
    target_tag: String,
    /// Module-scoped GitHub origin tag from this device’s pinned preflight.
    /// Required for read suggestions when the comparing thread is pinned.
    origin_tag: Option<String>,
    /// Full checkout HEAD if observed.
    revision: Option<String>,
    /// Effective held value from this device’s preflight. Missing or null
    /// means unknown. Only explicit false permits a read suggestion.
    held: Option<bool>,
    /// Visibility of the actual resource, independent of local state access.
    resource_read: Read,
    /// Optional evidence for a read-only path. Missing checks are unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_path: Option<ReadPath>,
    source: Source,
    /// Backend identity, including workspace, if known.
    backend_tag: Option<String>,
    lineage_tag: Option<String>,
    serial: Option<u64>,
    /// Redacted snapshot identity from a trusted observer if available.
    snapshot_tag: Option<String>,
    /// Whether a preview proposes recreating an existing resource.
    recreation: Option<bool>,
}

impl Candidate {
    /// Keep each device independent. A known refusal takes priority over
    /// probing for missing evidence elsewhere on the same device.
    fn read_gap(
        &self,
        expected: Option<&str>,
        origin: Capability,
    ) -> Option<(&'static str, Capability)> {
        use Capability::*;
        let path = self.read_path.clone().unwrap_or_default();
        let revision = match (expected, self.revision.as_deref()) {
            (None, _) => ("expected_revision", Unknown),
            (Some(_), None) => ("checkout_revision", Unknown),
            (Some(a), Some(b)) if a.eq_ignore_ascii_case(b) => ("reviewed_revision", Available),
            _ => ("reviewed_revision", Unavailable),
        };
        let checks = [
            match self.held {
                Some(true) => ("owner_release", Denied),
                None => ("hold_visibility", Unknown),
                Some(false) => ("hold_visibility", Available),
            },
            ("device_policy", path.device_policy),
            ("repository_policy", path.repository_policy),
            ("execution_identity", path.execution_identity),
            ("resource_permission", path.resource_permission),
            (
                "resource_read",
                match self.resource_read {
                    Read::Visible => Available,
                    Read::Unknown => Unknown,
                    Read::Denied => Denied,
                },
            ),
            ("checkout_origin", origin),
            revision,
            ("required_tool", path.required_tool),
            ("target_reachability", path.target_reachability),
        ];
        [Denied, Unavailable, Unknown]
            .into_iter()
            .find_map(|status| checks.iter().copied().find(|(_, value)| *value == status))
    }
}

impl std::str::FromStr for Candidate {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(value).map_err(|_| "expected a redacted preflight candidate")
    }
}

fn tag(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && value.bytes().any(|b| b != b'0')
}

pub(super) fn compare(
    rows: &[Candidate],
    module: &str,
    expected: Option<&str>,
    origin: Option<&str>,
) -> Result<Value, String> {
    if !(1..=16).contains(&rows.len()) {
        return Err("compare between one and sixteen devices".into());
    }
    let mut devices = BTreeSet::new();
    let mut backends = BTreeSet::new();
    let mut lineages = BTreeSet::new();
    let mut serials = BTreeMap::new();
    let mut snapshots = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    let mut gaps = BTreeSet::new();
    let mut reads = Vec::new();
    let mut paths = Vec::new();
    let mut read_gaps = Vec::new();
    // With no local pin, none of the reports can settle a disagreement.
    // Never use the first device as a tie-breaker or let an untagged
    // device bypass a conflict between the others.
    let ambiguous_origin = origin.is_none()
        && rows
            .iter()
            .filter_map(|r| r.origin_tag.as_deref())
            .collect::<BTreeSet<_>>()
            .len()
            > 1;
    if ambiguous_origin {
        conflicts.insert("origin_mismatch");
    }
    for (index, row) in rows.iter().enumerate() {
        if row.module_key != module || row.target_tag != rows[0].target_tag {
            return Err("compare one module and destination at a time".into());
        }
        if !tag(&row.device_tag)
            || !tag(&row.target_tag)
            || [
                &row.origin_tag,
                &row.backend_tag,
                &row.lineage_tag,
                &row.snapshot_tag,
            ]
            .into_iter()
            .flatten()
            .any(|s| !tag(s))
            || row
                .revision
                .as_deref()
                .is_some_and(|s| !super::valid_revision(s))
            || row.serial.is_some_and(|n| n > 9_007_199_254_740_991)
            || !devices.insert(&row.device_tag)
        {
            return Err("invalid or duplicate device observation".into());
        }
        if let Some(id) = &row.backend_tag {
            backends.insert(id);
        }
        if let Some(id) = &row.lineage_tag {
            lineages.insert(id);
            if let Some(serial) = row.serial
                && serials
                    .insert(id, serial)
                    .is_some_and(|previous| previous != serial)
            {
                conflicts.insert("serial_difference");
            }
        }
        if let (Some(lineage), Some(serial), Some(snapshot)) =
            (&row.lineage_tag, row.serial, &row.snapshot_tag)
            && snapshots
                .insert((lineage, serial), snapshot)
                .is_some_and(|prior| prior != snapshot)
        {
            conflicts.insert("divergent_snapshot");
        }
        if row.backend_tag.is_none() || row.source == Source::Unknown {
            gaps.insert("state_provenance");
        }
        if row.lineage_tag.is_none() || row.serial.is_none() || row.snapshot_tag.is_none() {
            gaps.insert("state_identity");
        }
        if row.recreation == Some(true) {
            conflicts.insert("suspected_recreation");
        }
        if row.recreation.is_none() {
            gaps.insert("preview");
        }
        let identity = match (origin, row.origin_tag.as_deref()) {
            (None, _) if ambiguous_origin => Capability::Unknown,
            (Some(_), None) => Capability::Unknown,
            (Some(pin), Some(tag)) if pin != tag => {
                conflicts.insert("origin_mismatch");
                Capability::Unavailable
            }
            _ => Capability::Available,
        };
        let gap = row.read_gap(expected, identity);
        if let Some((capability, status)) = gap {
            read_gaps.push(json!({"index":index,"capability":capability,"status":status}));
        } else {
            paths.push(index);
        }
        if row.resource_read != Read::Visible {
            gaps.insert(if row.resource_read == Read::Denied {
                "resource_read_denied"
            } else {
                "resource_read_unknown"
            });
        } else if row.held == Some(false)
            && identity == Capability::Available
            && !matches!(gap, Some((_, Capability::Denied | Capability::Unavailable)))
            && expected
                .zip(row.revision.as_deref())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            reads.push(index);
        }
    }
    if backends.len() > 1 {
        conflicts.insert("backend_conflict");
    }
    if lineages.len() > 1 {
        conflicts.insert("lineage_conflict");
    }
    if !rows
        .iter()
        .any(|row| row.source == Source::Backend && row.backend_tag.is_some())
    {
        gaps.insert("backend_observation");
    }
    if expected.is_none() {
        gaps.insert("expected_revision");
    } else if reads.is_empty() {
        gaps.insert("matching_read_path");
    }
    Ok(json!({
        "source":"caller_observations",
        "device_count":rows.len(),
        "read_indexes_to_recheck":reads,
        "complete_read_indexes_to_recheck":paths,
        "read_gaps":read_gaps,
        "conflicts":conflicts,
        "missing":gaps,
        "authority":"unverified",
        "changes_allowed":false
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_path() -> ReadPath {
        use Capability::Available;
        ReadPath {
            device_policy: Available,
            repository_policy: Available,
            execution_identity: Available,
            required_tool: Available,
            target_reachability: Available,
            resource_permission: Available,
        }
    }

    fn device(tag: &str) -> Candidate {
        Candidate {
            module_key: "a".repeat(64),
            device_tag: tag.repeat(64),
            target_tag: "b".repeat(64),
            revision: Some("c".repeat(40)),
            held: Some(false),
            origin_tag: None,
            resource_read: Read::Visible,
            read_path: None,
            source: Source::Backend,
            backend_tag: Some("d".repeat(64)),
            lineage_tag: Some("e".repeat(64)),
            serial: Some(1042),
            snapshot_tag: Some("f".repeat(64)),
            recreation: Some(false),
        }
    }

    fn check(rows: &[Candidate]) -> Result<Value, String> {
        compare(rows, &"a".repeat(64), Some(&"c".repeat(40)), None)
    }

    #[test]
    fn higher_serial_and_restricted_identity_do_not_establish_authority() {
        let mut newer = device("2");
        newer.serial = Some(1099);
        newer.source = Source::LocalCopy;
        newer.resource_read = Read::Denied;
        newer.recreation = Some(true);
        let result = check(&[newer, device("1")]).unwrap();
        assert_eq!(result["read_indexes_to_recheck"], json!([1]));
        assert_eq!(result["missing"], json!(["resource_read_denied"]));
        assert_eq!(
            result["conflicts"],
            json!(["serial_difference", "suspected_recreation"])
        );
        assert_eq!(result["changes_allowed"], false);
        for marker in ["1099", "1042", &"e".repeat(64), &"f".repeat(64)] {
            assert!(!result.to_string().contains(marker));
        }
    }

    #[test]
    fn equal_files_and_claimed_access_never_grant_permission() {
        let result = check(&[device("1"), device("2")]).unwrap();
        assert_eq!(result["authority"], "unverified");
        assert_eq!(result["changes_allowed"], false);
        assert_eq!(result["conflicts"], json!([]));
        let mut copy = device("2");
        copy.backend_tag = Some("1".repeat(64));
        copy.lineage_tag = Some("2".repeat(64));
        let result = check(&[device("1"), copy]).unwrap();
        assert_eq!(
            result["conflicts"],
            json!(["backend_conflict", "lineage_conflict"])
        );
        let mut fork = device("2");
        fork.snapshot_tag = Some("a".repeat(64));
        assert_eq!(
            check(&[device("1"), fork]).unwrap()["conflicts"],
            json!(["divergent_snapshot"])
        );
    }

    #[test]
    fn incomplete_evidence_cannot_fill_gaps_on_other_devices() {
        let mut a = device("1");
        a.resource_read = Read::Unknown;
        a.source = Source::Unknown;
        a.backend_tag = None;
        a.snapshot_tag = None;
        a.recreation = None;
        let mut b = device("2");
        b.source = Source::LocalCopy;
        b.revision = None;
        b.serial = Some(4);
        let result = check(&[a, b]).unwrap();
        assert_eq!(result["read_indexes_to_recheck"], json!([]));
        assert_eq!(result["conflicts"], json!(["serial_difference"]));
        assert_eq!(
            result["missing"],
            json!([
                "backend_observation",
                "matching_read_path",
                "preview",
                "resource_read_unknown",
                "state_identity",
                "state_provenance"
            ])
        );
    }

    #[test]
    fn missing_capabilities_never_combine_across_devices() {
        use Capability::*;
        let full = complete_path();
        let mut a = device("1");
        let mut b = device("2");
        let mut c = device("3");
        a.read_path = Some(ReadPath {
            required_tool: Unavailable,
            ..full.clone()
        });
        b.read_path = Some(ReadPath {
            execution_identity: Unknown,
            ..full.clone()
        });
        c.read_path = Some(ReadPath {
            repository_policy: Denied,
            ..Default::default()
        });
        let report = check(&[a.clone(), b.clone(), c.clone()]).unwrap();
        assert_eq!(report["read_indexes_to_recheck"], json!([1]));
        assert_eq!(report["complete_read_indexes_to_recheck"], json!([]));
        assert_eq!(
            report["read_gaps"],
            json!([
                {"index":0,"capability":"required_tool","status":"unavailable"},
                {"index":1,"capability":"execution_identity","status":"unknown"},
                {"index":2,"capability":"repository_policy","status":"denied"}
            ])
        );
        b.read_path = Some(full);
        let report = check(&[c, b, a]).unwrap();
        assert_eq!(report["complete_read_indexes_to_recheck"], json!([1]));
        assert_eq!(report["changes_allowed"], false);
        let mut raw = json!(device("4"));
        raw["read_path"] = json!({"token":"private"});
        assert!(serde_json::from_value::<Candidate>(raw).is_err());
    }

    #[test]
    fn device_holds_gate_both_lists_even_with_a_complete_read_path() {
        let mut clear = device("1");
        clear.read_path = Some(complete_path());
        let mut held = clear.clone();
        held.device_tag = "2".repeat(64);
        held.held = Some(true);
        held.recreation = Some(true);
        let mut raw = json!(clear);
        raw["device_tag"] = json!("3".repeat(64));
        raw["held"] = json!("false");
        assert!(serde_json::from_value::<Candidate>(raw.clone()).is_err());
        raw["held"] = Value::Null;
        let unknown: Candidate = serde_json::from_value(raw.clone()).unwrap();
        raw.as_object_mut().unwrap().remove("held");
        assert_eq!(serde_json::from_value::<Candidate>(raw).unwrap(), unknown);
        let report = check(&[held.clone(), clear, unknown.clone()]).unwrap();
        assert_eq!(report["read_indexes_to_recheck"], json!([1]));
        assert_eq!(report["complete_read_indexes_to_recheck"], json!([1]));
        assert_eq!(report["conflicts"], json!(["suspected_recreation"]));
        assert_eq!(
            report["read_gaps"],
            json!([
                {"index":0,"capability":"owner_release","status":"denied"},
                {"index":2,"capability":"hold_visibility","status":"unknown"}
            ])
        );
        let stopped = check(&[unknown, held]).unwrap();
        assert_eq!(stopped["read_indexes_to_recheck"], json!([]));
        assert_eq!(stopped["complete_read_indexes_to_recheck"], json!([]));
        assert_eq!(stopped["missing"], json!(["matching_read_path"]));
    }

    #[test]
    fn unpinned_comparison_cannot_pick_an_origin_by_order_or_omission() {
        let mut first = device("1");
        first.read_path = Some(complete_path());
        let mut missing = first.clone();
        missing.device_tag = "3".repeat(64);
        first.origin_tag = Some("a".repeat(64));
        let mut second = first.clone();
        second.device_tag = "2".repeat(64);
        let mut rows = [first, second, missing];
        let compatible = check(&rows[..2]).unwrap();
        assert_eq!(
            compatible["complete_read_indexes_to_recheck"],
            json!([0, 1])
        );
        rows[1].origin_tag = Some("b".repeat(64));
        for _ in 0..rows.len() {
            rows.rotate_left(1);
            let report = check(&rows).unwrap();
            assert_eq!(report["conflicts"], json!(["origin_mismatch"]));
            assert_eq!(report["read_indexes_to_recheck"], json!([]));
            assert_eq!(report["complete_read_indexes_to_recheck"], json!([]));
            assert_eq!(report["missing"], json!(["matching_read_path"]));
            for i in 0..rows.len() {
                assert_eq!(
                    report["read_gaps"][i],
                    json!({"index":i,"capability":"checkout_origin","status":"unknown"})
                );
            }
        }
        rows[0].resource_read = Read::Denied;
        assert_eq!(check(&rows).unwrap()["read_gaps"][0]["status"], "denied");
    }

    #[test]
    fn equal_heads_do_not_prove_the_same_pinned_origin() {
        let pin = "a".repeat(64);
        let mut local = json!({"scope":"repository","held":false});
        let head = "c".repeat(40);
        let observe = |report: &mut Value, selector, rows: Option<&[Candidate]>| {
            super::super::reconcile(report, selector, Some(&head), rows, Some(&pin))
        };
        observe(&mut local, None, None).unwrap();
        let mut other = local.clone();
        observe(&mut other, Some("other"), None).unwrap();
        assert_ne!(local["origin_tag"], other["origin_tag"]);
        let mut row = device("1");
        row.module_key = local["module_key"].as_str().unwrap().to_owned();
        let mut unknown = row.clone();
        unknown.device_tag = "2".repeat(64);
        row.origin_tag = Some(local["origin_tag"].as_str().unwrap().to_owned());
        let mut wrong = row.clone();
        wrong.device_tag = "3".repeat(64);
        wrong.origin_tag = Some(other["origin_tag"].as_str().unwrap().to_owned());
        let mut rows = [row, unknown, wrong];
        observe(&mut local, None, Some(&rows)).unwrap();
        let comparison = &local["comparison"];
        assert_eq!(comparison["read_indexes_to_recheck"], json!([0]));
        assert_eq!(comparison["conflicts"], json!(["origin_mismatch"]));
        assert_eq!(comparison["read_gaps"][1]["status"], "unknown");
        assert_eq!(comparison["read_gaps"][2]["status"], "unavailable");
        assert!(!local.to_string().contains(&pin));
        assert!(
            !local
                .to_string()
                .contains(rows[2].origin_tag.as_ref().unwrap())
        );
        rows[2].origin_tag = Some("private-marker".into());
        assert!(
            !observe(&mut local, None, Some(&rows))
                .unwrap_err()
                .contains("private-marker")
        );
    }

    #[test]
    fn local_holds_suppress_suggestions_without_hiding_conflicts() {
        let mut row = device("1");
        row.module_key = crate::chat::threads::fingerprint("pons-module-v1/");
        row.recreation = Some(true);
        row.read_path = Some(complete_path());
        let rows = [row];
        for (held, reason) in [
            (Some(true), "owner_release"),
            (None, "hold_visibility"),
            (Some(false), "verified_target_read"),
        ] {
            let mut report = json!({"scope":"repository","held":held,"missing_capability":reason});
            super::super::reconcile(&mut report, None, Some(&"c".repeat(40)), Some(&rows), None)
                .unwrap();
            let comparison = &report["comparison"];
            assert_eq!(comparison["conflicts"], json!(["suspected_recreation"]));
            let expected = if held == Some(false) {
                json!([0])
            } else {
                json!([])
            };
            assert_eq!(comparison["read_indexes_to_recheck"], expected);
            assert_eq!(comparison["complete_read_indexes_to_recheck"], expected);
            if held != Some(false) {
                assert_eq!(comparison["blocked_by"], reason);
            }
        }
    }

    #[test]
    fn another_lineage_cannot_hide_a_serial_conflict() {
        let mut b = device("2");
        b.serial = Some(9);
        let mut c = device("3");
        c.lineage_tag = Some("1".repeat(64));
        assert_eq!(
            check(&[device("1"), c, b]).unwrap()["conflicts"],
            json!(["lineage_conflict", "serial_difference"])
        );
    }

    #[test]
    fn reject_mixed_scopes_duplicate_devices_and_free_text() {
        let mut other = device("2");
        other.module_key = "c".repeat(64);
        assert!(check(&[device("1"), other]).is_err());
        let mut other = device("2");
        other.target_tag = "a".repeat(64);
        assert!(check(&[device("1"), other]).is_err());
        assert!(check(&[device("1"), device("1")]).is_err());
        assert!(check(&[]).is_err());
        assert!(check(&vec![device("1"); 17]).is_err());
        let mut invalid = device("1");
        invalid.lineage_tag = Some("private-marker".into());
        assert!(!check(&[invalid]).unwrap_err().contains("private-marker"));
        let mut raw = json!(device("1"));
        raw["outputs"] = json!({"unexpected":true});
        assert!(serde_json::from_value::<Candidate>(raw).is_err());
    }
}
