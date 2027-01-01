#![cfg(target_os = "macos")]

use pons_platform::process::browser::BrowserPipe;
use std::io::ErrorKind;
use std::process::Command;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const SHORT: Duration = Duration::from_millis(150);

fn peer(script: &str) -> BrowserPipe {
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear().args(["-c", script, "fixture"]);
    BrowserPipe::spawn(cmd).unwrap()
}

#[test]
fn private_descriptors_split_coalesced_frames_and_reassemble_fragments() {
    let mut pipe = peer(
        r#"test "$1" = "--remote-debugging-pipe" || exit 2
        /bin/dd bs=1 count=4 <&3 >&4 2>/dev/null
        printf 'two\000thr' >&4
        /bin/sleep 0.03
        printf 'ee\000' >&4"#,
    );
    pipe.send(b"one", WAIT).unwrap();
    for expected in ["one", "two", "three"] {
        assert_eq!(pipe.receive(WAIT).unwrap(), expected.as_bytes());
    }
    pipe.close().unwrap();
}

#[test]
fn refuses_an_extra_debugging_channel() {
    let mut cmd = Command::new("/usr/bin/true");
    cmd.arg("--remote-debugging-port=0");
    assert!(matches!(BrowserPipe::spawn(cmd), Err(e) if e.kind()==ErrorKind::InvalidInput));
}

#[test]
fn malformed_frames_end_the_stream() {
    for (script, kind) in [
        (r#"printf '\000' >&4"#, ErrorKind::InvalidData),
        ("printf partial >&4", ErrorKind::UnexpectedEof),
        (
            r#"/bin/dd if=/dev/zero bs=65536 count=65 2>/dev/null | /usr/bin/tr '\000' x >&4"#,
            ErrorKind::InvalidData,
        ),
    ] {
        let mut pipe = peer(script);
        assert_eq!(pipe.receive(WAIT).unwrap_err().kind(), kind);
        assert_eq!(
            pipe.receive(WAIT).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
    }
    for invalid in [vec![], b"a\0b".to_vec(), vec![1; 4 * 1024 * 1024 + 1]] {
        let mut pipe = peer("exit 0");
        assert_eq!(
            pipe.send(&invalid, WAIT).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            pipe.send(b"retry", WAIT).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
    }
}

#[test]
fn stalled_reader_and_trickled_reply_share_a_deadline_per_frame() {
    for writing in [true, false] {
        let mut pipe = peer("while :; do printf x >&4; /bin/sleep 0.03; done");
        let started = Instant::now();
        let err = if writing {
            pipe.send(&vec![1; 4 * 1024 * 1024], SHORT).unwrap_err()
        } else {
            pipe.receive(SHORT).unwrap_err()
        };
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        pipe.close().unwrap();
        assert!(started.elapsed() < WAIT);
    }
}

#[test]
fn unresponsive_peer_and_its_child_cannot_hold_shutdown_open() {
    let mut pipe = peer(
        r#"trap '' TERM
        /bin/sleep 30 &
        printf 'ready\000' >&4
        wait"#,
    );
    assert_eq!(pipe.receive(WAIT).unwrap(), b"ready");
    let start = Instant::now();
    pipe.close().unwrap();
    assert!(start.elapsed() < Duration::from_secs(4));
}

#[test]
#[ignore = "requires a locally installed Chrome and a disposable profile"]
fn disposable_chrome_responds_without_a_debugging_port() {
    let temp = tempfile::tempdir().unwrap();
    let mut cmd = Command::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome");
    cmd.env_clear()
        .env("HOME", temp.path())
        .env("TMPDIR", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .current_dir(temp.path())
        .arg(format!(
            "--user-data-dir={}",
            temp.path().join("profile").display()
        ))
        .args([
            "--headless",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-sync",
            "--disable-extensions",
            "--disable-component-update",
            "--host-resolver-rules=MAP * ~NOTFOUND",
        ]);
    let mut pipe = BrowserPipe::spawn(cmd).unwrap();
    pipe.send(br#"{"id":1,"method":"Browser.getVersion"}"#, WAIT)
        .unwrap();
    let reply = String::from_utf8(pipe.receive(Duration::from_secs(12)).unwrap()).unwrap();
    assert!(reply.contains("\"protocolVersion\"") && reply.contains("\"id\":1"));
    assert!(!temp.path().join("profile/DevToolsActivePort").exists());
    let start = Instant::now();
    pipe.send(br#"{"id":2,"method":"Browser.close"}"#, WAIT)
        .unwrap();
    pipe.close().unwrap();
    eprintln!("shutdown {} ms", start.elapsed().as_millis());
    assert!(start.elapsed() < Duration::from_secs(4));
}

#[test]
fn cancellation_interrupts_both_directions_and_invalidates_the_stream() {
    for writing in [true, false] {
        let mut pipe = peer("printf partial >&4; /bin/sleep 3");
        let start = Instant::now();
        let active = || start.elapsed() < SHORT;
        let error = if writing {
            pipe.send_while(&vec![1; 4 * 1024 * 1024], WAIT, active)
                .unwrap_err()
        } else {
            pipe.receive_while(WAIT, active).unwrap_err()
        };
        assert_eq!(error.kind(), ErrorKind::ConnectionAborted);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(
            pipe.receive(WAIT).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
        assert_eq!(
            pipe.send(b"again", WAIT).unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
    }
}
