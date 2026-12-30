//! Owner-only discovery on one host. A selector identifies the question,
//! never a device, a grant, a checkout choice or a command to execute.
use super::*;

fn name_key(name: &str) -> String {
    fingerprint(&format!("checkout-name:{}", name.to_ascii_lowercase()))
}

fn selector(text: &str) -> Result<String, String> {
    let name = requested_target(text.trim()).ok_or("Expected a project request.")?;
    let full = name_key(name);
    Ok(match name.rsplit_once('/') {
        Some((_, leaf)) => format!("v1.github.{}.{}.{full}", origin_key(name), name_key(leaf)),
        None => format!("v1.name.{full}"),
    })
}

enum Query<'a> {
    Name(&'a str),
    Github {
        origin: &'a str,
        leaf: &'a str,
        full: &'a str,
    },
}

fn parse(value: &str) -> Result<Query<'_>, String> {
    let invalid = "Invalid checkout selector.";
    if value.len() > 204 {
        return Err(invalid.into());
    }
    let tag = |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match value.split('.').collect::<Vec<_>>().as_slice() {
        ["v1", "name", full] if tag(full) => Ok(Query::Name(full)),
        ["v1", "github", origin, leaf, full] if tag(origin) && tag(leaf) && tag(full) => {
            Ok(Query::Github { origin, leaf, full })
        }
        _ => Err(invalid.into()),
    }
}

/// A guarded follow-up can only address the already connected path.
/// Read the selected checkout again under the send lock, never another copy.
pub(super) fn verify(path: &str, key: &str) -> Result<(), String> {
    let query = parse(key)?;
    let repos = registry::list().map_err(|_| "cannot read repository registry")?;
    let mut entries = repos.iter().filter(|r| r.path == path);
    let repo = entries.next().ok_or("Checkout is no longer registered.")?;
    let root = Path::new(path);
    let matches = match query {
        Query::Name(full) => name_key(&repo.name) == full && has_checkout_marker(root),
        Query::Github { origin, .. } => checkout_origin(root).as_deref() == Some(origin),
    };
    if !matches || entries.next().is_some() {
        return Err("Checkout changed or unavailable. Compare again.".into());
    }
    Ok(())
}

pub(super) fn probe(
    message: Option<&str>,
    supplied: Option<&str>,
    authorized: &dyn Fn(&str) -> bool,
) -> Result<Value, String> {
    let local;
    let key = match (message, supplied) {
        (Some(text), None) => {
            local = selector(text)?;
            &local
        }
        (None, Some(key)) => key,
        _ => return Err("Provide either a project request or a checkout selector.".into()),
    };
    let query = parse(key)?;
    let mut paths = std::collections::BTreeSet::new();
    let mut unavailable = 0;
    for repo in registry::list().map_err(|_| "cannot read repository registry")? {
        if !authorized(&repo.path) {
            continue;
        }
        let root = Path::new(&repo.path);
        let name = name_key(&repo.name);
        // Keep offline registrations visible as uncertainty. A known
        // different GitHub account is never a candidate, even by name.
        match query {
            Query::Name(full) => {
                if name != full {
                    continue;
                }
                if !has_checkout_marker(root) {
                    unavailable += 1;
                    continue;
                }
            }
            Query::Github { origin, leaf, full } => match checkout_origin(root) {
                Some(actual) if actual == origin => {}
                Some(_) => continue,
                None => {
                    if name == leaf || name == full {
                        unavailable += 1;
                    }
                    continue;
                }
            },
        }
        paths.insert(repo.path);
        if paths.len() > 32 {
            return Err("Too many matching checkouts. Select a registered path.".into());
        }
    }
    Ok(json!({"selector":key, "paths":paths, "unavailable":unavailable}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_only_identifies_the_explicit_project() {
        let key = selector("Work on Team/Atlas. Private instructions").unwrap();
        assert_eq!(
            selector("connect https://github.com/team/atlas.git").unwrap(),
            key
        );
        assert!(matches!(parse(&key), Ok(Query::Github { .. })));
        assert_ne!(selector("Work on other/atlas").unwrap(), key);
        assert_ne!(selector("Work on Atlas").unwrap(), key);
        assert!(selector("What is Atlas?").is_err());
        for bad in [
            "",
            "team/atlas",
            &key.to_uppercase(),
            &format!("{key}.more"),
            &key[..key.len() - 1],
        ] {
            assert!(parse(bad).is_err());
        }
        assert!(probe(Some("Work on Atlas"), Some(&key), &|_| true).is_err());
        assert!(probe(None, None, &|_| true).is_err());
        let op = Operation::CheckoutProbe {
            message: None,
            selector: Some(key),
        };
        assert!(dispatch(op, None, Some("agent:codex@gpt-6"), &|_| true).is_err());
    }
}
