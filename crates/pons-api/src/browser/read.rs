//! Trusted driver boundary for Accessibility.getFullAXTree. Never expose
//! raw nodes, document identifiers, or CDP replies on the agent interface.
use super::{Lease, Operation, Review, Session, Stop};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Derived by the driver from Page.getFrameTree, never from the page or
/// agent. Advance epoch on navigation (including same-document), detach,
/// target replacement, and any interruption to the event stream.
#[derive(PartialEq, Eq)]
pub struct Document {
    pub target: String,
    pub frame: String,
    pub loader: String,
    pub epoch: u64,
    pub url: String,
    pub security_origin: String,
}

/// One outstanding read. No serialization, debug dump or reuse.
pub struct ReadTicket {
    lease: Lease,
    review: Review,
    document: Document,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    Consent(Stop),
    WrongDocument,
    InvalidTree,
    TooLarge,
}

/// Text is untrusted page content. Controls reveal only a fixed role.
#[derive(Debug, PartialEq, Eq)]
pub enum PageItem {
    Text(String),
    Control(&'static str),
}

impl Session {
    pub fn begin_read(
        &self,
        lease: &Lease,
        review: &Review,
        document: Document,
    ) -> Result<ReadTicket, ReadError> {
        self.validate_document(lease, review, &document)?;
        Ok(ReadTicket {
            lease: lease.clone(),
            review: review.clone(),
            document,
        })
    }

    pub(super) fn validate_document(
        &self,
        lease: &Lease,
        review: &Review,
        document: &Document,
    ) -> Result<(), ReadError> {
        self.check(lease, review, &document.url, Operation::ReadRedacted)
            .map_err(ReadError::Consent)?;
        if [&document.target, &document.frame, &document.loader]
            .iter()
            .any(|s| s.trim().is_empty())
            || document.security_origin != review.origin()
        {
            return Err(ReadError::WrongDocument);
        }
        Ok(())
    }

    /// Consume only the matching CDP request's response, under the same
    /// dispatch lock as takeover. Recheck before projecting any page data.
    pub fn finish_read(
        &self,
        ticket: ReadTicket,
        current: &Document,
        nodes: &[Value],
    ) -> Result<Vec<PageItem>, ReadError> {
        self.check(
            &ticket.lease,
            &ticket.review,
            &current.url,
            Operation::ReadRedacted,
        )
        .map_err(ReadError::Consent)?;
        if ticket.document != *current {
            return Err(ReadError::WrongDocument);
        }
        project(&current.frame, nodes)
    }
}

fn id(value: &Value) -> Result<&str, ReadError> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or(ReadError::InvalidTree)
}

// Validate the entire graph, including suppressed branches. A child cannot
// be shared between a protected subtree and an otherwise visible container.
fn project(frame: &str, nodes: &[Value]) -> Result<Vec<PageItem>, ReadError> {
    use ReadError::{InvalidTree, TooLarge};
    if nodes.len() > 4096 {
        return Err(TooLarge);
    }
    let mut index = HashMap::new();
    let mut root = None;
    let mut edges = 0;
    for n in nodes {
        let key = id(&n["nodeId"])?;
        if index.insert(key, n).is_some() {
            return Err(InvalidTree);
        }
        if n.get("parentId").is_none()
            && (root.replace(key).is_some()
                || n["role"]["value"] != "RootWebArea"
                || n["frameId"] != frame
                || n["ignored"] != false)
        {
            return Err(InvalidTree);
        }
        if let Some(children) = n.get("childIds") {
            edges += children.as_array().ok_or(InvalidTree)?.len();
            if edges >= nodes.len() {
                return Err(InvalidTree);
            }
        }
    }
    let mut stack = vec![(root.ok_or(InvalidTree)?, true)];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut bytes = 0;
    while let Some((key, mut visible)) = stack.pop() {
        if !seen.insert(key) {
            return Err(InvalidTree);
        }
        let n = index[key];
        let role = n["role"]["value"].as_str().ok_or(InvalidTree)?;
        if n.get("frameId").is_some_and(|v| v != frame) {
            return Err(ReadError::WrongDocument);
        }
        let ignored = n["ignored"].as_bool().ok_or(InvalidTree)?;
        let props: &[Value] = match n.get("properties") {
            Some(Value::Array(items)) => items,
            None if ignored => &[],
            _ => return Err(InvalidTree),
        };
        if props.len() > 128 {
            return Err(TooLarge);
        }
        let editable = props.iter().any(|p| {
            matches!(
                p["name"].as_str(),
                None | Some(
                    "editable" | "settable" | "protected" | "hidden" | "multiline" | "autocomplete"
                )
            )
        });
        if visible && !ignored {
            match role {
                "StaticText" if !editable && n["name"]["type"] == "computedString" => {
                    let text = n["name"]["value"].as_str().ok_or(InvalidTree)?;
                    bytes += text.len();
                    if bytes > 32 * 1024 {
                        return Err(TooLarge);
                    }
                    out.push(PageItem::Text(text.to_owned()));
                }
                "button" => out.push(PageItem::Control("button")),
                "link" => out.push(PageItem::Control("link")),
                "textbox" | "searchbox" | "combobox" | "spinbutton" => {
                    out.push(PageItem::Control("input"))
                }
                _ => {}
            }
        }
        // No labels, values, URLs, descriptions, or descendants of inputs,
        // widgets, embedded documents, or unknown roles. Chromium includes
        // ignored structural wrappers above ordinary document content.
        let structural = ignored
            && role == "none"
            && n["ignoredReasons"].as_array().is_some_and(|reasons| {
                reasons.len() == 1
                    && reasons[0]["name"] == "uninteresting"
                    && reasons[0]["value"]["value"] == true
            });
        visible &= !editable
            && (structural
                || (!ignored
                    && matches!(
                        role,
                        "RootWebArea"
                            | "main"
                            | "generic"
                            | "paragraph"
                            | "heading"
                            | "article"
                            | "section"
                            | "list"
                            | "listitem"
                            | "banner"
                            | "navigation"
                            | "contentinfo"
                            | "strong"
                            | "emphasis"
                    )));
        if let Some(children) = n["childIds"].as_array() {
            for child in children.iter().rev() {
                let child = id(child)?;
                if index.get(child).ok_or(InvalidTree)?["parentId"] != key {
                    return Err(InvalidTree);
                }
                stack.push((child, visible));
            }
        }
    }
    if seen.len() != nodes.len() {
        return Err(InvalidTree);
    }
    Ok(out)
}
