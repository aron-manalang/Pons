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
fn fixture(pipe: &mut BrowserPipe, page: &str) -> String {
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
                        "responseHeaders":[{"name":"Content-Type","value":"text/html"},{"name":"Content-Security-Policy","value":"default-src 'none'; script-src 'nonce-dGVzdA=='"}],"body":base64_encode(page.as_bytes())}})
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
    let (_temp, pipe, target) = isolated_page(PAGE);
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

fn isolated_page(page: &str) -> (tempfile::TempDir, BrowserPipe, String) {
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

    let target = fixture(&mut pipe, page);
    (temp, pipe, target)
}

#[test]
#[ignore = "requires locally installed Chrome, isolated temporary profile"]
fn wait_observes_only_approved_text_and_stops_on_takeover() {
    let page = format!(
        r#"{PAGE}<script nonce="dGVzdA==">
        setTimeout(() => document.querySelector("p").textContent = "Order shipped", 1000);
    </script>"#
    );
    let (_temp, pipe, target) = isolated_page(&page);
    let mut session = Session::default();
    let lease = session
        .hand_back(Run {
            conversation: "orders".into(),
            actor: "agent".into(),
            run: "wait".into(),
        })
        .unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    let consent = Mutex::new(session);
    let mut driver = Driver::attach(pipe, target, &lease).unwrap();
    let wait = Duration::from_secs(4);
    assert_eq!(
        driver.wait_for_text(&consent, &review, "Orders", wait),
        Err(DriverError::Read(ReadError::Consent(
            Stop::ApprovalRequired
        )))
    );
    consent.lock().unwrap().decide(&review, true).unwrap();
    for invalid in [" ", &"x".repeat(257)] {
        assert_eq!(
            driver.wait_for_text(&consent, &review, invalid, wait),
            Err(DriverError::Limit)
        );
    }
    assert_eq!(
        driver.wait_for_text(&consent, &review, "Orders", Duration::MAX),
        Err(DriverError::Limit)
    );
    assert!(
        driver
            .wait_for_text(&consent, &review, "shipped", wait)
            .unwrap()
    );
    for hidden in ["FAKE", "input", "button"] {
        assert!(
            !driver
                .wait_for_text(&consent, &review, hidden, Duration::from_millis(200))
                .unwrap()
        );
    }
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(150));
            consent.lock().unwrap().take_over();
        });
        assert_eq!(
            driver.wait_for_text(&consent, &review, "never", wait),
            Err(DriverError::Read(ReadError::Consent(Stop::OwnerControl)))
        );
    });
    assert!(start.elapsed() < Duration::from_secs(2));
    eprintln!("wait including takeover delay {:?}", start.elapsed());
    driver.close().unwrap();
}

#[test]
#[ignore = "requires locally installed Chrome, isolated temporary profile"]
fn wait_stops_on_same_origin_navigation() {
    let page = format!(
        r#"{PAGE}<script nonce="dGVzdA==">
        let step = 0;
        setInterval(() => history.replaceState(null, "", '#step' + ++step), 100);
    </script>"#
    );
    let (_temp, pipe, target) = isolated_page(&page);
    let mut session = Session::default();
    let lease = session
        .hand_back(Run {
            conversation: "orders".into(),
            actor: "agent".into(),
            run: "wait".into(),
        })
        .unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    session.decide(&review, true).unwrap();
    let consent = Mutex::new(session);
    let mut driver = Driver::attach(pipe, target, &lease).unwrap();
    assert_eq!(
        driver.wait_for_text(&consent, &review, "never", Duration::from_secs(3)),
        Err(DriverError::Read(ReadError::WrongDocument))
    );
    driver.close().unwrap();
}

fn requester() -> Run {
    Run {
        conversation: "orders".into(),
        actor: "agent".into(),
        run: "resume".into(),
    }
}

// Send the two attachment responses, then disconnect without answering
// the first document read. Never open a browser or contact a site.
fn short_lived_peer() -> BrowserPipe {
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear().args([
        "-c",
        r#"
        printf '{"id":1,"result":{"sessionId":"s"}}\000{"id":2,"sessionId":"s","result":{}}\000' >&4
        /bin/sleep 0.3
    "#,
        "fixture",
    ]);
    BrowserPipe::spawn(cmd).unwrap()
}

#[test]
fn lost_transport_retires_owner_card_and_lease() {
    let mut session = Session::default();
    let lease = session.hand_back(requester()).unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    session.decide(&review, true).unwrap();
    let consent = Mutex::new(session);
    let mut driver = Driver::attach(short_lived_peer(), "fixture".into(), &lease).unwrap();
    assert_eq!(
        driver.read(&consent, &review),
        Err(DriverError::Disconnected)
    );
    let mut session = consent.lock().unwrap();
    assert!(session.owner_card("orders").is_none());
    assert_eq!(
        session.request_site(&lease, URL).unwrap_err(),
        Stop::Unavailable
    );
    assert!(matches!(
        Driver::attach(short_lived_peer(), "second".into(), &lease),
        Err(DriverError::Disconnected)
    ));
    driver.close().unwrap();
}

#[test]
fn duplicate_attachment_cannot_revoke_original_or_answer_a_dropped_review() {
    let mut session = Session::default();
    let lease = session.hand_back(requester()).unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    let driver = Driver::attach(short_lived_peer(), "fixture".into(), &lease).unwrap();
    assert!(matches!(
        Driver::attach(short_lived_peer(), "other".into(), &lease),
        Err(DriverError::Disconnected)
    ));
    assert!(session.owner_card("orders").is_some());
    drop(driver);
    assert!(session.owner_card("orders").is_none());
    assert_eq!(session.decide(&review, true), Err(Stop::Unavailable));
}

#[test]
#[ignore = "requires locally installed Chrome, isolated temporary profiles"]
fn owner_handback_needs_a_new_browser_and_review() {
    use pons_api::browser::OwnerAction;
    let (first, pipe, target) = isolated_page(PAGE);
    let mut session = Session::default();
    let lease = session.hand_back(requester()).unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    let revision = session.owner_card("orders").unwrap().revision.to_owned();
    session
        .owner_action("orders", &revision, OwnerAction::Allow)
        .unwrap();
    let consent = Mutex::new(session);
    let mut driver = Driver::attach(pipe, target, &lease).unwrap();
    assert!(!driver.read(&consent, &review).unwrap().is_empty());
    consent
        .lock()
        .unwrap()
        .owner_action("orders", &revision, OwnerAction::TakeOver)
        .unwrap();
    assert_eq!(
        driver.read(&consent, &review),
        Err(DriverError::Read(ReadError::Consent(Stop::OwnerControl)))
    );
    driver.close().unwrap();
    let (second, pipe, target) = isolated_page("<main>Second browser</main>");
    assert_ne!(first.path(), second.path());
    let fresh = consent.lock().unwrap().hand_back(requester()).unwrap();
    let next = consent.lock().unwrap().request_site(&fresh, URL).unwrap();
    let mut driver = Driver::attach(pipe, target, &fresh).unwrap();
    assert_eq!(
        consent
            .lock()
            .unwrap()
            .owner_action("orders", &revision, OwnerAction::Allow),
        Err(Stop::StaleReview)
    );
    assert_eq!(
        driver.read(&consent, &next),
        Err(DriverError::Read(ReadError::Consent(
            Stop::ApprovalRequired
        )))
    );
    consent.lock().unwrap().decide(&next, true).unwrap();
    assert_eq!(
        driver.read(&consent, &review),
        Err(DriverError::Read(ReadError::Consent(Stop::StaleReview)))
    );
    assert_eq!(
        driver.read(&consent, &next).unwrap(),
        [PageItem::Text("Second browser".into())]
    );
    driver.close().unwrap();
    assert!(consent.lock().unwrap().owner_card("orders").is_none());
}

#[test]
fn takeover_interrupts_a_stalled_document_reply() {
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear().args(["-c", r#"
        printf '{"id":1,"result":{"sessionId":"s"}}\000{"id":2,"sessionId":"s","result":{}}\000{"id":3,' >&4
        /bin/sleep 2
    "#, "fixture"]);
    let mut session = Session::default();
    let lease = session.hand_back(requester()).unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    session.decide(&review, true).unwrap();
    let consent = Mutex::new(session);
    let mut driver =
        Driver::attach(BrowserPipe::spawn(cmd).unwrap(), "fixture".into(), &lease).unwrap();
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(125));
            consent.lock().unwrap().take_over();
        });
        assert_eq!(
            driver.read(&consent, &review),
            Err(DriverError::Read(ReadError::Consent(Stop::OwnerControl)))
        );
    });
    let elapsed = start.elapsed();
    eprintln!("blocked read including 125 ms before takeover: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(1));
    assert!(consent.lock().unwrap().owner_card("orders").is_none());
    driver.close().unwrap();
}

#[test]
#[ignore = "requires locally installed Chrome, isolated temporary profile"]
fn owner_viewport_tracks_page_and_expires_with_review() {
    let (_temp, pipe, target) = isolated_page(r#"<body bgcolor="red"><main>Orders</main></body>"#);
    let mut session = Session::default();
    let lease = session.hand_back(requester()).unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    let revision = session.owner_card("orders").unwrap().revision.to_owned();
    let consent = Mutex::new(session);
    let mut driver = Driver::attach(pipe, target, &lease).unwrap();
    assert!(driver.owner_frame(&consent, "orders", &revision).is_err());
    consent.lock().unwrap().decide(&review, true).unwrap();
    assert!(driver.owner_frame(&consent, "other", &revision).is_err());
    assert!(driver.owner_frame(&consent, "orders", "stale").is_err());
    let start = Instant::now();
    let frame = driver.owner_frame(&consent, "orders", &revision).unwrap();
    {
        let session = consent.lock().unwrap();
        let pixels = frame.pixels(&session, "orders", &revision).unwrap();
        eprintln!(
            "owner viewport {:?} in {:?}",
            pixels.dimensions(),
            start.elapsed()
        );
        assert_eq!(
            pixels.get_pixel(pixels.width() / 2, pixels.height() / 2).0,
            [255, 0, 0, 255]
        );
        assert!(frame.pixels(&session, "other", &revision).is_err());
        assert_eq!(
            session.check(
                &lease,
                &review,
                URL,
                pons_api::browser::Operation::Screenshot
            ),
            Err(Stop::OwnerOnly)
        );
    }
    let next = {
        let mut session = consent.lock().unwrap();
        let replacement = session.request_site(&lease, URL).unwrap();
        session.decide(&replacement, true).unwrap();
        session.owner_card("orders").unwrap().revision.to_owned()
    };
    assert!(
        frame
            .pixels(&consent.lock().unwrap(), "orders", &next)
            .is_err()
    );
    assert!(driver.owner_frame(&consent, "orders", &revision).is_err());
    let fresh = driver.owner_frame(&consent, "orders", &next).unwrap();
    consent.lock().unwrap().take_over();
    assert!(
        fresh
            .pixels(&consent.lock().unwrap(), "orders", &next)
            .is_err()
    );
    driver.close().unwrap();
}

#[test]
#[ignore = "requires locally installed Chrome, isolated temporary profile"]
fn owner_preview_rejects_embedded_frames() {
    let (_temp, pipe, target) = isolated_page("<iframe srcdoc='secret'></iframe>");
    let mut session = Session::default();
    let lease = session.hand_back(requester()).unwrap();
    let review = session.request_site(&lease, URL).unwrap();
    session.decide(&review, true).unwrap();
    let revision = session.owner_card("orders").unwrap().revision.to_owned();
    let mut driver = Driver::attach(pipe, target, &lease).unwrap();
    assert!(matches!(
        driver.owner_frame(&Mutex::new(session), "orders", &revision),
        Err(DriverError::Read(ReadError::WrongDocument))
    ));
    driver.close().unwrap();
}
