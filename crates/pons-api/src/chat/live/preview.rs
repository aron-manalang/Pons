//! Filter partial Claude events before the detached process journal.
//! The replay stream stays authoritative. Private files hold the current
//! and preceding prefixes, bound to an input line and journal interval.
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const LIMIT: usize = 64 * 1024;
static FILTER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub(crate) fn executable() -> Option<&'static Path> {
    FILTER.get().map(PathBuf::as_path)
}

/// Called before ponsd initializes networking or starts any worker threads.
/// Only this executable supports the internal stream filter.
pub fn daemon_entry() -> io::Result<bool> {
    let mut args = std::env::args_os().skip(1);
    if !args.next().is_some_and(|a| a == "--filter-live-prose") {
        if let Ok(path) = std::env::current_exe() {
            let _ = FILTER.set(path);
        }
        return Ok(false);
    }
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    let n = args
        .next()
        .and_then(|v| v.to_str()?.parse::<u64>().ok())
        .ok_or_else(invalid)?;
    let session = args.next().ok_or_else(invalid)?;
    let root = PathBuf::from(std::env::var_os("PONS_CHAT").ok_or_else(invalid)?);
    if !super::super::threads::workspace(&root) || args.next().is_some() {
        return Err(invalid());
    }
    let path = location(&super::chat_dir(&root), n);
    filter(
        io::stdin().lock(),
        io::stdout().lock(),
        path,
        session.to_str().ok_or_else(invalid)?,
    )?;
    Ok(true)
}

fn location(dir: &Path, n: u64) -> PathBuf {
    dir.join("live").join(format!("{n}.preview2"))
}

fn previous(path: &Path) -> PathBuf {
    path.with_extension("previous-preview2")
}

pub(super) fn cleanup(dir: &Path, n: u64) {
    let path = location(dir, n);
    let _ = std::fs::remove_file(previous(&path));
    let _ = std::fs::remove_file(path);
    // A detached filter started by an older daemon uses the original format.
    let _ = std::fs::remove_file(dir.join("live").join(format!("{n}.preview")));
}

pub(in crate::chat) fn read(
    root: &Path,
    turn: u64,
    session: &str,
    (process, lines): (u64, u64),
) -> Option<String> {
    let dir = super::chat_dir(root);
    let state = super::read_state(&dir, root);
    let running = state.running?;
    let n = running.live?;
    if n != process
        || running.turn != turn
        || running.session_id != session
        || running.stop_requested
        || !state.live.is_some_and(|p| p.n == n && p.closing.is_none())
        || super::exit_path(&dir, n).exists()
    {
        return None;
    }
    let path = location(&dir, n);
    visible(&path, running.first_line, lines)
        .or_else(|| visible(&previous(&path), running.first_line, lines))
}

// The filter can be ahead of the journal reader. A preview belongs only
// to snapshots between the preceding assistant commit and its own.
fn visible(path: &Path, first: u64, lines: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut number = || {
        let mut bytes = [0; 8];
        file.read_exact(&mut bytes).ok()?;
        Some(u64::from_le_bytes(bytes))
    };
    if number()? != first || lines < number()? || lines >= number()? {
        return None;
    }
    let mut text = String::new();
    file.take(LIMIT as u64).read_to_string(&mut text).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

struct Block {
    path: PathBuf,
    file: Option<File>,
    index: Option<u64>,
    remaining: usize,
}

impl Block {
    fn clear(&mut self) {
        self.index = None;
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
    }
    fn finish(&mut self, through: u64) {
        let old = previous(&self.path);
        let _ = std::fs::remove_file(&old);
        if let Some(mut file) = self.file.take()
            && file.seek(SeekFrom::Start(16)).is_ok()
            && file.write_all(&through.to_le_bytes()).is_ok()
        {
            drop(file);
            let _ = std::fs::rename(&self.path, old);
        }
        self.clear();
    }
    fn append(&mut self, first: u64, required: u64, text: &str) -> io::Result<()> {
        if text.is_empty() || self.remaining == 0 {
            return Ok(());
        }
        if self.file.is_none() {
            let mut file = pons_platform::private::create(&self.path)?;
            file.write_all(&first.to_le_bytes())?;
            file.write_all(&required.to_le_bytes())?;
            file.write_all(&u64::MAX.to_le_bytes())?;
            self.file = Some(file);
        }
        let end = text.floor_char_boundary(text.len().min(self.remaining));
        self.file
            .as_mut()
            .unwrap()
            .write_all(&text.as_bytes()[..end])?;
        self.remaining = if end == text.len() {
            self.remaining - end
        } else {
            0
        };
        Ok(())
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        self.clear();
        let _ = std::fs::remove_file(previous(&self.path));
    }
}

fn filter(
    mut input: impl BufRead,
    mut output: impl Write,
    path: PathBuf,
    session: &str,
) -> io::Result<()> {
    let mut block = Block {
        path,
        file: None,
        index: None,
        remaining: 0,
    };
    let mut line = Vec::new();
    let mut first = None;
    let mut written = 0u64;
    let mut required = 0;
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if let Ok(msg) = serde_json::from_slice::<Value>(&line) {
            let main = msg["parent_tool_use_id"].is_null();
            if msg["type"] == "stream_event" {
                // Discard nested traffic, reasoning, tool input and all
                // unsupported events. None belongs in either output.
                if main
                    && msg["session_id"] == session
                    && let Some(start) = first
                {
                    let event = &msg["event"];
                    let index = event["index"].as_u64();
                    match event["type"].as_str() {
                        Some("message_start") => block.clear(),
                        Some("content_block_start") => {
                            block.clear();
                            if event["content_block"]["type"] == "text" && index.is_some() {
                                block.index = index;
                                block.remaining = LIMIT;
                                let text =
                                    event["content_block"]["text"].as_str().unwrap_or_default();
                                if block.append(start, required, text).is_err() {
                                    block.clear();
                                }
                            }
                        }
                        Some("content_block_delta")
                            if index.is_some()
                                && index == block.index
                                && event["delta"]["type"] == "text_delta" =>
                        {
                            if let Some(text) = event["delta"]["text"].as_str()
                                && block.append(start, required, text).is_err()
                            {
                                block.clear();
                            }
                        }
                        Some("content_block_stop") if index == block.index => block.index = None,
                        _ => {}
                    }
                }
                continue;
            }
            if main {
                match msg["type"].as_str() {
                    Some("user") if msg["isReplay"] == true && msg["session_id"] == session => {
                        first.get_or_insert(written);
                    }
                    Some("assistant") => {
                        required = written + 1;
                        block.finish(required);
                    }
                    Some("result") => {
                        block.clear();
                        first = None;
                        required = 0;
                        let _ = std::fs::remove_file(previous(&block.path));
                    }
                    _ => {}
                }
            }
        }
        output.write_all(&line)?;
        output.flush()?;
        written += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Journal {
        path: PathBuf,
        lines: Vec<u8>,
        samples: Vec<Option<Vec<u8>>>,
    }
    impl Write for Journal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.lines.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.samples.push(std::fs::read(&self.path).ok());
            Ok(())
        }
    }
    #[test]
    fn only_acknowledged_top_level_text_survives_until_its_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("live.preview");
        let mut output = Journal {
            path: path.clone(),
            ..Default::default()
        };
        let event = |e: Value| json!({"type":"stream_event","session_id":"s","parent_tool_use_id":null,"event":e});
        let start = event(
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        );
        let delta = |text: &str| {
            event(
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            )
        };
        let ack = json!({"type":"user","session_id":"s","isReplay":true});
        let marker = json!({"type":"system"});
        let mut other = delta("wrong");
        other["session_id"] = json!("other");
        let mut nested = delta("nested");
        nested["parent_tool_use_id"] = json!("other");
        let mut wrong_block = delta("tool");
        wrong_block["event"]["index"] = json!(1);
        let mut reasoning = delta("private");
        reasoning["event"]["delta"]["type"] = json!("thinking_delta");
        let messages = [
            start.clone(),
            delta("early"),
            marker.clone(),
            ack.clone(),
            start.clone(),
            delta("read"),
            nested,
            other,
            reasoning,
            wrong_block,
            delta("able"),
            marker.clone(),
            event(json!({"type":"content_block_stop","index":0})),
            delta("late"),
            marker.clone(),
            json!({"type":"assistant"}),
            json!({"type":"user","message":{"content":[{"type":"tool_result"}]}}),
            start.clone(),
            delta("next"),
            marker.clone(),
            json!({"type":"result"}),
            start.clone(),
            delta("orphan"),
            marker.clone(),
            ack,
            start,
            delta(&"x".repeat(LIMIT - 1)),
            delta("🦀"),
            delta("y"),
            marker,
        ];
        let mut input = Vec::new();
        for message in messages {
            writeln!(input, "{message}").unwrap();
        }
        filter(input.as_slice(), &mut output, path.clone(), "s").unwrap();
        assert!(!path.exists());
        let mut expected = 1u64.to_le_bytes().to_vec();
        expected.extend_from_slice(&0u64.to_le_bytes());
        expected.extend_from_slice(&u64::MAX.to_le_bytes());
        expected.extend_from_slice(b"readable");
        assert_eq!(output.samples[2], Some(expected.clone()));
        assert_eq!(output.samples[3], Some(expected));
        for i in [0, 1, 4, 5, 7, 8, 9] {
            assert!(output.samples[i].is_none());
        }
        let next = output.samples[6].as_ref().unwrap();
        assert_eq!(&next[8..16], &5u64.to_le_bytes());
        assert_eq!(&next[24..], b"next");
        let last = output.samples[10].as_ref().unwrap();
        assert_eq!(&last[..8], &9u64.to_le_bytes());
        assert_eq!(&last[8..16], &0u64.to_le_bytes());
        assert_eq!(last.len(), 24 + LIMIT - 1);
        let log = String::from_utf8(output.lines).unwrap();
        assert!(!log.contains("stream_event"));
        assert_eq!(log.lines().count(), 11);
    }

    #[test]
    fn a_tool_boundary_keeps_each_preview_with_its_own_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("1.preview2");
        let mut block = Block {
            path: path.clone(),
            file: None,
            index: Some(0),
            remaining: LIMIT,
        };
        block.append(1, 0, "before").unwrap();
        block.finish(4);
        block.append(1, 4, "after").unwrap();
        assert_eq!(visible(&previous(&path), 1, 3).as_deref(), Some("before"));
        assert_eq!(visible(&path, 1, 3), None);
        assert_eq!(visible(&previous(&path), 1, 4), None);
        assert_eq!(visible(&path, 1, 4).as_deref(), Some("after"));
        assert_eq!(visible(&path, 2, 4), None);
        block.finish(7);
        assert_eq!(visible(&previous(&path), 1, 3), None);
        drop(block);
        assert!(!path.exists() && !previous(&path).exists());
    }

    #[test]
    fn preview_failure_does_not_discard_canonical_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("absent/preview");
        let input=br#"{"type":"user","isReplay":true,"session_id":"s"}
{"type":"stream_event","session_id":"s","event":{"index":0,"type":"content_block_start","content_block":{"type":"text","text":"partial"}}}
{"type":"assistant"}
diagnostic
{"type":"result"}
"#;
        let mut out = Vec::new();
        filter(input.as_slice(), &mut out, path, "s").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("assistant") && text.contains("diagnostic") && text.contains("result")
        );
        assert!(!text.contains("partial"));
    }
}
