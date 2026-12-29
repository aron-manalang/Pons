#![cfg(target_os = "macos")]

use pons_api::browser::{Driver, DriverError, PageItem, ReadError, Run, Session, Stop};
use pons_api::chat::attachments::base64_encode;
use pons_platform::process::browser::BrowserPipe;
use serde_json::{Value, json};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const URL: &str = "https://example.test/orders";
const PAGE: &str = r#"<main><h1>Orders</h1><p>Ready</p>
    <input type=password value="FAKEPASS"><input autocomplete=cc-number value="FAKECARD">
    <div contenteditable=true>FAKEEDIT</div><button>FAKEBUTTON</button></main>"#;

// Only the test harness can inject a page. Fulfill the document entirely
// from memory with external DNS resolution disabled.
fn fixture(pipe: &mut BrowserPipe) -> String {
    let end = Instant::now() + Duration::from_secs(15);
    let mut send = |v: Value| {
        pipe.send(&serde_json::to_vec(&v).unwrap(), Duration::from_secs(2))
            .unwrap()
    };
    send(json!({"id":101,"method":"Target.createTarget","params":{"url":"about:blank"}}));
    let mut target = String::new();
    let mut sid = String::new();
    let mut loaded = false;
    let mut fulfilled = false;
    for _ in 0..128 {
        let m: Value = serde_json::from_slice(
            &pipe
                .receive(end.saturating_duration_since(Instant::now()))
                .unwrap(),
        )
        .unwrap();
        assert!(
            m.get("error").is_none(),
            "fixture command failed: {}",
            m["id"]
        );
        let next = match (m["id"].as_u64(), m["method"].as_str()) {
            (Some(101), _) => {
                target = m["result"]["targetId"].as_str().unwrap().into();
                json!({"id":102,"method":"Target.attachToTarget","params":{"targetId":target,"flatten":true}})
            }
            (Some(102), _) => {
                sid = m["result"]["sessionId"].as_str().unwrap().into();
                json!({"id":103,"method":"Page.enable","sessionId":sid})
            }
            (Some(103), _) => {
                json!({"id":104,"method":"Fetch.enable","sessionId":sid,"params":{"patterns":[{"urlPattern":"*"}]}})
            }
            (Some(104), _) => {
                json!({"id":105,"method":"Page.navigate","sessionId":sid,"params":{"url":URL}})
            }
            (_, Some("Fetch.requestPaused")) => {
                let params = &m["params"];
                if params["request"]["url"] != URL {
                    json!({"id":108,"sessionId":sid,"method":"Fetch.failRequest","params":{"requestId":params["requestId"],"errorReason":"BlockedByClient"}})
                } else {
                    fulfilled = true;
                    json!({"id":106,"method":"Fetch.fulfillRequest","sessionId":sid,"params":{"requestId":params["requestId"],"responseCode":200,
                        "responseHeaders":[{"name":"Content-Type","value":"text/html"},{"name":"Content-Security-Policy","value":"default-src 'none'"}],"body":base64_encode(PAGE.as_bytes())}})
                }
            }
            (_, Some("Page.loadEventFired")) if fulfilled && !loaded => {
                loaded = true;
                json!({"id":107,"method":"Target.detachFromTarget","params":{"sessionId":sid}})
            }
            (Some(107), _) => return target,
            _ => continue,
        };
        pipe.send(&serde_json::to_vec(&next).unwrap(), Duration::from_secs(2))
            .unwrap();
    }
    panic!("fixture event limit");
}

#[test]
#[ignore = "requires locally installed Chrome, isolated temporary profile"]
fn read_only_after_review_then_revoke() {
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
            "--use-mock-keychain",
            "--password-store=basic",
            "--no-proxy-server",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-networking",
            "--disable-sync",
            "--disable-extensions",
            "--disable-component-update",
            "--host-resolver-rules=MAP * ~NOTFOUND",
        ]);
    let mut pipe = BrowserPipe::spawn(cmd).unwrap();

    let target = fixture(&mut pipe);
    let mut session = Session::default();
    let lease = session
        .hand_back(Run {
            conversation: "chat".into(),
            actor: "agent".into(),
            run: "1".into(),
        })
        .unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    let consent = Mutex::new(session);
    let mut driver = Driver::attach(pipe, target, &lease).unwrap();
    assert_eq!(
        driver.read(&consent, &review),
        Err(DriverError::Read(ReadError::Consent(
            Stop::ApprovalRequired
        )))
    );
    consent.lock().unwrap().decide(&review, true).unwrap();
    let start = Instant::now();
    assert_eq!(
        driver.read(&consent, &review).unwrap(),
        [
            PageItem::Text("Orders".into()),
            PageItem::Text("Ready".into()),
            PageItem::Control("input"),
            PageItem::Control("input"),
            PageItem::Control("button")
        ]
    );
    eprintln!("approved read {:?} ", start.elapsed());
    let other = consent
        .lock()
        .unwrap()
        .request_site(&lease, "https://other.test")
        .unwrap();
    consent.lock().unwrap().decide(&other, true).unwrap();
    assert_eq!(
        driver.read(&consent, &review),
        Err(DriverError::Read(ReadError::Consent(Stop::StaleReview)))
    );
    assert_eq!(
        driver.read(&consent, &other),
        Err(DriverError::Read(ReadError::Consent(
            Stop::ApprovalRequired
        )))
    );
    consent.lock().unwrap().take_over();
    assert_eq!(
        driver.read(&consent, &review),
        Err(DriverError::Read(ReadError::Consent(Stop::OwnerControl)))
    );
    driver.close().unwrap();
}
