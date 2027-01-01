//! Local owner renderer only. Never send raw pixels to an agent or log them.
use super::{Driver, DriverError, Limit, Protocol, Read, field};
use crate::browser::{Lease, Operation, ReadError, Review, Session, Stop};
use crate::chat::attachments::{base64_decode, base64_encode};
use image::{ImageFormat, ImageReader, Limits, RgbaImage};
use serde_json::json;
use std::io::Cursor;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A single viewport snapshot, with no wire representation or debug dump.
pub struct OwnerFrame {
    lease: Lease,
    review: Review,
    image: RgbaImage,
}

impl OwnerFrame {
    /// Authenticate the local owner separately. Check again when presenting
    /// a queued frame, including after switching chats or replacing a review.
    pub fn pixels<'a>(
        &'a self,
        session: &'a Session,
        conversation: &str,
        revision: &str,
    ) -> Result<&'a RgbaImage, Stop> {
        session.check(
            &self.lease,
            &self.review,
            self.review.origin(),
            Operation::ReadRedacted,
        )?;
        approved(session, conversation, revision)?;
        Ok(&self.image)
    }
}

fn approved<'a>(
    session: &'a Session,
    conversation: &str,
    revision: &str,
) -> Result<&'a Review, Stop> {
    let card = session.owner_card(conversation).ok_or(Stop::StaleReview)?;
    if card.revision != revision {
        return Err(Stop::StaleReview);
    }
    session
        .agent
        .as_ref()
        .and_then(|a| a.approved.as_ref())
        .ok_or(Stop::ApprovalRequired)
}

fn decode(data: &str) -> Result<RgbaImage, DriverError> {
    if data.len() > 3 * 1024 * 1024 {
        return Err(Limit);
    }
    let bytes = base64_decode(data).ok_or(Protocol)?;
    if base64_encode(&bytes) != data {
        return Err(Protocol);
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(2560);
    limits.max_image_height = Some(1600);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader.decode().map_err(|_| Protocol)?.into_rgba8())
}

impl Driver {
    /// Caller must authenticate the local owner. The card revision alone
    /// grants no authority. This path is independent of agent screenshots.
    pub fn owner_frame(
        &mut self,
        consent: &Mutex<Session>,
        conversation: &str,
        revision: &str,
    ) -> Result<OwnerFrame, DriverError> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let review = {
            let session = consent.lock().map_err(|_| DriverError::Disconnected)?;
            approved(&session, conversation, revision)
                .map_err(|e| Read(ReadError::Consent(e)))?
                .clone()
        };
        self.check_read(consent, &review)?;
        let before = self.document(deadline, true)?;
        consent
            .lock()
            .map_err(|_| DriverError::Disconnected)?
            .validate_document(&self.attachment.0, &review, &before)
            .map_err(Read)?;
        let result = self.call(
            "Page.captureScreenshot",
            json!({"format":"png","captureBeyondViewport":false}),
            deadline,
        )?;
        if self.document(deadline, true)? != before {
            return Err(Read(ReadError::WrongDocument));
        }
        let image = decode(field(&result, "data")?)?;
        self.check_read(consent, &review)?;
        super::left(deadline)?;
        Ok(OwnerFrame {
            lease: self.attachment.0.clone(),
            review,
            image,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_and_oversized_frames() {
        assert!(decode("YWJj").is_err());
        assert!(decode(&"x".repeat(3 * 1024 * 1024 + 1)).is_err());
        for width in [2, 2561] {
            let mut bytes = Cursor::new(Vec::new());
            RgbaImage::new(width, 1)
                .write_to(&mut bytes, ImageFormat::Png)
                .unwrap();
            let data = base64_encode(bytes.get_ref());
            assert_eq!(decode(&data).is_ok(), width == 2);
            assert!(decode(&(data + "=")).is_err());
        }
    }
}
