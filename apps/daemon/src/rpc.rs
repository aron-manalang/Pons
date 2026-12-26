//! Shared routing checks for the local socket and authenticated HTTP.
use pons_api::{Envelope, Request, chat::general};
use serde::{Deserialize, Deserializer, de::IgnoredAny};

// Only inspect routing keys. Never duplicate message bodies, attachments,
// secrets or tool arguments into a second JSON tree. Null is still present.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(d)?;
    Ok(true)
}

#[derive(Deserialize)]
struct Routing {
    #[serde(
        default,
        rename = "thread_id",
        alias = "threadId",
        alias = "legacy_route",
        alias = "operation",
        deserialize_with = "present"
    )]
    misplaced_target: bool,
    params: Option<Params>,
}

#[derive(Deserialize)]
struct Params {
    #[serde(
        default,
        alias = "threadId",
        alias = "legacy_route",
        deserialize_with = "present"
    )]
    thread_id: bool,
    #[serde(default, deserialize_with = "present")]
    operation: bool,
    #[serde(default, deserialize_with = "present")]
    request_id: bool,
}

pub(super) fn decode(bytes: &[u8]) -> Result<Envelope, String> {
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let catalog = matches!(envelope.request, Request::ChatThreads { .. });
    if catalog || envelope.request.is_chat() || matches!(envelope.request, Request::ChatBriefing) {
        // Request intentionally permits unknown fields for older clients.
        // Reject misplaced targets before an ignored field selects a different chat.
        let routing: Routing = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if routing.misplaced_target
            || (catalog && envelope.repo.as_os_str() == general::GENERAL_ID)
            || routing.params.is_some_and(|p| {
                p.thread_id
                    || (p.operation && !catalog)
                    || (p.request_id
                        && (catalog || matches!(envelope.request, Request::ChatSend { .. })))
            })
        {
            return Err("use chat_threads with a single target inside params.operation".into());
        }
    }
    Ok(envelope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn conversation_targets_belong_only_to_the_operation() {
        for raw in [
            json!({"id":1,"repo":"@general","method":"chat_send","params":{"text":"a","thread_id":"t"}}),
            json!({"id":1,"repo":"/r","method":"chat_send","params":{"text":"a","request_id":"k"}}),
            json!({"id":1,"repo":"/r","method":"chat_open","params":{"threadId":null}}),
            json!({"id":1,"repo":"/r","method":"chat_log","params":{"operation":{"op":"list"}}}),
            json!({"id":1,"repo":"/r","method":"chat_status","thread_id":"t"}),
            json!({"id":1,"repo":"","method":"chat_threads","params":{"thread_id":"t","operation":{"op":"list"}}}),
            json!({"id":1,"repo":"@general","method":"chat_threads","params":{"operation":{"op":"list"}}}),
        ] {
            assert!(
                decode(raw.to_string().as_bytes())
                    .unwrap_err()
                    .contains("single target")
            );
        }
        for raw in [
            json!({"id":1,"repo":"@general","method":"chat_status","params":null}),
            json!({"id":1,"repo":"/r","method":"chat_send","params":{"text":"thread_id","extra":{"thread_id":"t"}}}),
            json!({"id":1,"repo":"","method":"chat_threads","params":{"operation":{"op":"open","thread_id":"t"}}}),
            json!({"id":1,"repo":"","method":"chat_threads","params":{"operation":{"op":"send","thread_id":"t","request_id":"k","message":"hi"}}}),
        ] {
            decode(raw.to_string().as_bytes()).unwrap();
        }
    }
}
