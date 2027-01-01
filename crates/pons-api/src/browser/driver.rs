//! Read-only driver for one trusted disposable target. No arbitrary CDP
//! calls, execution contexts, or raw browser replies cross this boundary.
mod viewport;
use super::{Document, Lease, Operation, PageItem, ReadError, Review, Session};
use pons_platform::process::browser::BrowserPipe;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};
pub use viewport::OwnerFrame;

#[derive(Debug, PartialEq, Eq)]
pub enum DriverError {
    Disconnected,
    Protocol,
    Limit,
    Read(ReadError),
}

use DriverError::{Disconnected, Limit, Protocol, Read};

// Only a successful claim owns retirement. A rejected duplicate must not
// invalidate the original driver. Retire before transport cleanup on drop.
struct Attachment(Lease);

impl Drop for Attachment {
    fn drop(&mut self) {
        self.0.retire();
    }
}

pub struct Driver {
    attachment: Attachment,
    pipe: BrowserPipe,
    target: String,
    session: Option<String>,
    sequence: u64,
    epoch: u64,
    failed: bool,
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, DriverError> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Protocol)
}

fn left(deadline: Instant) -> Result<Duration, DriverError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(Limit)
}

impl Driver {
    /// Only the host selects the target, from a freshly isolated context.
    /// The connection and its lease cannot be reassigned to a new run.
    pub fn attach(pipe: BrowserPipe, target: String, lease: &Lease) -> Result<Self, DriverError> {
        if target.is_empty() || target.len() > 256 {
            return Err(Protocol);
        }
        if !lease.attach() {
            return Err(Disconnected);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut driver = Self {
            pipe,
            target,
            session: None,
            attachment: Attachment(lease.clone()),
            sequence: 0,
            epoch: 0,
            failed: false,
        };
        let result = driver.call(
            "Target.attachToTarget",
            json!({"targetId":driver.target,"flatten":true}),
            deadline,
        )?;
        driver.session = Some(field(&result, "sessionId")?.into());
        driver.call("Page.enable", json!({}), deadline)?;
        Ok(driver)
    }

    /// Hold the consent lock only for checks and projection. An owner can
    /// revoke the lease while the browser is still producing a response.
    pub fn read(
        &mut self,
        consent: &Mutex<Session>,
        review: &Review,
    ) -> Result<Vec<PageItem>, DriverError> {
        self.read_until(
            consent,
            review,
            None,
            Instant::now() + Duration::from_secs(10),
        )
        .map(|(_, items)| items)
    }

    /// Blocking host operation. Match only a single projected static text
    /// item, never raw accessibility nodes, control labels or input values.
    /// No page content or query is retained between requests.
    pub fn wait_for_text(
        &mut self,
        consent: &Mutex<Session>,
        review: &Review,
        text: &str,
        timeout: Duration,
    ) -> Result<bool, DriverError> {
        if text.len() > 256
            || text.trim().is_empty()
            || timeout.is_zero()
            || timeout > Duration::from_secs(10)
        {
            return Err(Limit);
        }
        let deadline = Instant::now() + timeout;
        let mut document = None;
        loop {
            let (after, items) = self.read_until(consent, review, document.as_ref(), deadline)?;
            let found = items
                .iter()
                .any(|item| matches!(item, PageItem::Text(value) if value.contains(text)));
            drop(items);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || found {
                self.check_read(consent, review)?;
                return Ok(found && Instant::now() < deadline);
            }
            document = Some(after);
            let interval = Duration::from_millis(100);
            std::thread::sleep(remaining.min(interval));
            if Instant::now() >= deadline {
                self.check_read(consent, review)?;
                return Ok(false);
            }
        }
    }

    fn check_read(&self, consent: &Mutex<Session>, review: &Review) -> Result<(), DriverError> {
        consent
            .lock()
            .map_err(|_| Disconnected)?
            .check(
                &self.attachment.0,
                review,
                review.origin(),
                Operation::ReadRedacted,
            )
            .map_err(|e| Read(ReadError::Consent(e)))
    }

    fn read_until(
        &mut self,
        consent: &Mutex<Session>,
        review: &Review,
        expected: Option<&Document>,
        deadline: Instant,
    ) -> Result<(Document, Vec<PageItem>), DriverError> {
        self.check_read(consent, review)?;
        let before = self.document(deadline, false)?;
        if expected.is_some_and(|previous| previous != &before) {
            return Err(Read(ReadError::WrongDocument));
        }
        let args = json!({"frameId":before.frame});
        let ticket = consent
            .lock()
            .map_err(|_| Disconnected)?
            .begin_read(&self.attachment.0, review, before)
            .map_err(Read)?;
        let result = self.call("Accessibility.getFullAXTree", args, deadline)?;
        let after = self.document(deadline, false)?;
        let nodes = result["nodes"].as_array().ok_or(Protocol)?;
        consent
            .lock()
            .map_err(|_| Disconnected)?
            .finish_read(ticket, &after, nodes)
            .map(|items| (after, items))
            .map_err(Read)
    }

    fn document(&mut self, deadline: Instant, single_frame: bool) -> Result<Document, DriverError> {
        let result = self.call("Page.getFrameTree", json!({}), deadline)?;
        if single_frame
            && result["frameTree"]
                .get("childFrames")
                .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        {
            return Err(Read(ReadError::WrongDocument));
        }
        let frame = &result["frameTree"]["frame"];
        if frame.get("parentId").is_some() || frame.get("unreachableUrl").is_some() {
            return Err(Read(ReadError::WrongDocument));
        }
        Ok(Document {
            target: self.target.clone(),
            frame: field(frame, "id")?.into(),
            loader: field(frame, "loaderId")?.into(),
            epoch: self.epoch,
            url: field(frame, "url")?.into(),
            security_origin: field(frame, "securityOrigin")?.into(),
        })
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, DriverError> {
        if self.failed || !self.attachment.0.available() {
            return Err(Disconnected);
        }
        let result = self.exchange(method, params, deadline);
        // Only the owner can retire the lease during this exclusive call.
        if !self.attachment.0.available() {
            return Err(Read(ReadError::Consent(super::Stop::OwnerControl)));
        }
        if result.is_err() {
            self.attachment.0.retire();
        }
        result
    }

    fn exchange(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, DriverError> {
        self.failed = true;
        self.sequence = self.sequence.checked_add(1).ok_or(Limit)?;
        let mut request = json!({"id":self.sequence,"method":method,"params":params});
        if let Some(session) = &self.session {
            request["sessionId"] = json!(session);
        }
        let active = || self.attachment.0.available();
        self.pipe
            .send_while(
                &serde_json::to_vec(&request).map_err(|_| Protocol)?,
                left(deadline)?,
                active,
            )
            .map_err(|_| Disconnected)?;
        let mut budget = 8 * 1024 * 1024usize;
        for _ in 0..=128 {
            let bytes = self
                .pipe
                .receive_while(left(deadline)?, active)
                .map_err(|_| Disconnected)?;
            budget = budget.checked_sub(bytes.len()).ok_or(Limit)?;
            if let Some(result) = response(&request, &bytes, &mut self.epoch)? {
                self.failed = false;
                return Ok(result);
            }
        }
        Err(Limit)
    }

    pub fn close(mut self) -> Result<(), DriverError> {
        self.attachment.0.retire();
        if !self.failed {
            let _ = self.pipe.send(
                br#"{"id":0,"method":"Browser.close"}"#,
                Duration::from_millis(250),
            );
        }
        self.pipe.close().map_err(|_| Disconnected)
    }
}

// Match the flattened target session as well as the message ID. Never
// forward Chrome error strings, which can contain URLs or page data.
fn response(request: &Value, bytes: &[u8], epoch: &mut u64) -> Result<Option<Value>, DriverError> {
    let mut message: Value = serde_json::from_slice(bytes).map_err(|_| Protocol)?;
    if message.get("sessionId") != request.get("sessionId") || message.get("error").is_some() {
        return Err(Protocol);
    }
    if message.get("id").is_some() {
        if message["id"] != request["id"]
            || message.get("method").is_some()
            || !message["result"].is_object()
        {
            return Err(Protocol);
        }
        return Ok(Some(message["result"].take()));
    }
    if !message["params"].is_object() || message.get("result").is_some() {
        return Err(Protocol);
    }
    match field(&message, "method")? {
        "Target.detachedFromTarget"
        | "Inspector.detached"
        | "Inspector.targetCrashed"
        | "Target.targetCrashed" => return Err(Disconnected),
        "Page.frameNavigated"
        | "Page.navigatedWithinDocument"
        | "Page.frameAttached"
        | "Page.frameDetached"
        | "Page.frameStartedNavigating"
        | "Page.frameStartedLoading"
        | "Page.documentOpened" => {
            *epoch = epoch.checked_add(1).ok_or(Limit)?;
        }
        _ => {}
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_matching_and_sanitized_errors() {
        let request = json!({"id":4,"sessionId":"a"});
        let parse =
            |message: Value| response(&request, &serde_json::to_vec(&message).unwrap(), &mut 0);
        assert_eq!(
            parse(json!({"id":4,"sessionId":"a","result":{}})),
            Ok(Some(json!({})))
        );
        for bad in [
            json!({"id":3,"sessionId":"a","result":{}}),
            json!({"id":4,"sessionId":"b","result":{}}),
            json!({"id":4,"result":{}}),
            json!({"id":4,"sessionId":"a","error":{"message":"private"}}),
            json!({"id":4,"sessionId":"a","method":"Page.frameNavigated","result":{}}),
            json!({"sessionId":"b","method":"Page.loadEventFired","params":{}}),
            json!({"sessionId":"a","method":"Page.frameNavigated","params":null}),
        ] {
            assert_eq!(parse(bad), Err(Protocol));
        }
        assert_eq!(response(&request, b"partial", &mut 0), Err(Protocol));
    }

    #[test]
    fn event_continuity_is_required_even_for_the_same_url() {
        let request = json!({"id":1,"sessionId":"a"});
        let mut epoch = 0;
        for name in [
            "Page.frameStartedNavigating",
            "Page.navigatedWithinDocument",
            "Page.frameNavigated",
            "Page.documentOpened",
            "Page.frameAttached",
            "Page.frameDetached",
            "Page.loadEventFired",
        ] {
            let bytes =
                serde_json::to_vec(&json!({"sessionId":"a","method":name,"params":{}})).unwrap();
            assert_eq!(response(&request, &bytes, &mut epoch), Ok(None));
        }
        assert_eq!(epoch, 6);
        assert_eq!(
            response(
                &request,
                br#"{"sessionId":"a","method":"Inspector.detached","params":{}}"#,
                &mut epoch
            ),
            Err(Disconnected)
        );
    }
}
