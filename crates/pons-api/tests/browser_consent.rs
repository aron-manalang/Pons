use pons_api::browser::{Operation::*, Run, Session, Stop::*};

const PAGE: &str = "https://Example.test:443/private?token=secret#hidden";
fn run() -> Run {
    Run {
        conversation: "chat A".into(),
        actor: "worker".into(),
        run: "run 1".into(),
    }
}

#[test]
fn review_discloses_only_the_origin_and_run() {
    let mut session = Session::default();
    let lease = session.hand_back(run()).unwrap();
    let review = session.request_site(&lease, PAGE).unwrap();
    assert_eq!(review.origin(), "https://example.test");
    assert_eq!(review.requester(), &run());
    assert!(!format!("{review:?}").contains("secret"));
    assert_eq!(
        session.check(&lease, &review, PAGE, Navigate),
        Err(ApprovalRequired)
    );
    session.decide(&review, true).unwrap();
    assert_eq!(session.decide(&review, false), Err(StaleReview));
    for op in [Navigate, ReadRedacted] {
        session
            .check(&lease, &review, "https://example.test/next", op)
            .unwrap();
        for redirect in [
            "https://other.test",
            "https://sub.example.test",
            "https://example.test:8443",
            "https://example.test.other.test",
        ] {
            assert_eq!(
                session.check(&lease, &review, redirect, op),
                Err(ApprovalRequired)
            );
        }
    }
    for op in [Input, Screenshot, Sensitive, Unknown] {
        assert_eq!(session.check(&lease, &review, PAGE, op), Err(OwnerOnly));
    }
}

#[test]
fn identical_request_cannot_replay_a_decision_or_deliver_old_results() {
    let mut s = Session::default();
    let l = s.hand_back(run()).unwrap();
    let old = s.request_site(&l, PAGE).unwrap();
    s.decide(&old, true).unwrap();
    let new = s.request_site(&l, PAGE).unwrap();
    assert_eq!(s.check(&l, &old, PAGE, ReadRedacted), Err(ApprovalRequired));
    assert_eq!(s.decide(&old, true), Err(StaleReview));
    s.decide(&new, true).unwrap();
    assert_eq!(s.check(&l, &old, PAGE, ReadRedacted), Err(StaleReview));
    s.check(&l, &new, PAGE, ReadRedacted).unwrap();
    let denied = s.request_site(&l, PAGE).unwrap();
    s.decide(&denied, false).unwrap();
    assert_eq!(s.decide(&denied, true), Err(StaleReview));
    assert_eq!(s.check(&l, &new, PAGE, Navigate), Err(ApprovalRequired));
}

#[test]
fn takeover_revokes_inflight_work_and_pending_requests() {
    let mut s = Session::default();
    let l = s.hand_back(run()).unwrap();
    let review = s.request_site(&l, PAGE).unwrap();
    s.decide(&review, true).unwrap();
    s.take_over();
    assert_eq!(s.check(&l, &review, PAGE, ReadRedacted), Err(OwnerControl));
    let next = s.hand_back(run()).unwrap();
    let pending = s.request_site(&next, PAGE).unwrap();
    assert_eq!(s.request_site(&l, PAGE).unwrap_err(), WrongRun);
    s.take_over();
    assert_eq!(s.decide(&pending, true), Err(OwnerControl));
    let fresh = s.hand_back(run()).unwrap();
    assert_eq!(s.decide(&pending, true), Err(StaleReview));
    assert_eq!(
        s.check(&fresh, &pending, PAGE, Navigate),
        Err(ApprovalRequired)
    );
    assert!(matches!(
        s.hand_back(Run {
            actor: String::new(),
            ..run()
        }),
        Err(InvalidRun)
    ));
    assert_eq!(s.request_site(&fresh, PAGE).unwrap_err(), OwnerControl);
}

#[test]
fn sessions_cannot_borrow_one_anothers_authority() {
    let (mut a, mut b) = (Session::default(), Session::default());
    let x = a.hand_back(run()).unwrap();
    let y = b
        .hand_back(Run {
            conversation: "chat B".into(),
            ..run()
        })
        .unwrap();
    let first = a.request_site(&x, PAGE).unwrap();
    let second = b.request_site(&y, PAGE).unwrap();
    assert_eq!(b.decide(&first, true), Err(StaleReview));
    b.decide(&second, true).unwrap();
    assert_eq!(b.request_site(&x, PAGE).unwrap_err(), WrongRun);
    assert_eq!(b.check(&x, &second, PAGE, Navigate), Err(WrongRun));
    assert_eq!(b.check(&y, &first, PAGE, Navigate), Err(StaleReview));
    b.check(&y, &second, PAGE, Navigate).unwrap();
}

#[test]
fn malformed_or_local_targets_do_not_keep_a_previous_grant() {
    let mut s = Session::default();
    let l = s.hand_back(run()).unwrap();
    for target in [
        "http://example.test",
        "file:///tmp/x",
        "javascript:void(0)",
        "data:text/plain,a",
        "https:///example.test",
        "https://@example.test",
        "https://user:secret@example.test",
        "https://example.test\\@other.test",
        "https://example.test.",
        "https://%65xample.test",
        "https://example.test:0",
        "https://example.test:",
        "https://exam\nple.test",
        "https://localhost",
        "https://a.localhost",
        "https://a.local",
        "https://127.1",
        "https://2130706433",
        "https://[::1]",
        "https://a..test",
        "https://a_b.test",
    ] {
        let old = s.request_site(&l, PAGE).unwrap();
        s.decide(&old, true).unwrap();
        assert_eq!(
            s.request_site(&l, target).unwrap_err(),
            InvalidSite,
            "{target}"
        );
        assert_eq!(s.check(&l, &old, PAGE, Navigate), Err(ApprovalRequired));
    }
    let international = s.request_site(&l, "https://bücher.test:8443").unwrap();
    assert_eq!(international.origin(), "https://xn--bcher-kva.test:8443");
}

#[test]
fn owner_card_is_scoped_and_does_not_serialize_page_details() {
    use pons_api::browser::OwnerAction::*;
    let mut s = Session::default();
    let lease = s.hand_back(run()).unwrap();
    let review = s.request_site(&lease, PAGE).unwrap();
    assert!(s.owner_card("chat B").is_none());
    let card = s.owner_card("chat A").unwrap();
    assert!(!card.approved);
    let wire = serde_json::to_string(&card).unwrap();
    for private in ["secret", "hidden", "private"] {
        assert!(!wire.contains(private));
    }
    let revision = card.revision.to_owned();
    assert!(!format!("{review:?}").contains(&revision));
    assert_eq!(s.owner_action("chat B", &revision, Allow), Err(StaleReview));
    s.owner_action("chat A", &revision, Allow).unwrap();
    assert!(s.owner_card("chat A").unwrap().approved);
    assert_eq!(s.owner_action("chat A", &revision, Deny), Err(StaleReview));
    s.check(&lease, &review, PAGE, ReadRedacted).unwrap();
    s.owner_action("chat A", &revision, TakeOver).unwrap();
    assert_eq!(
        s.check(&lease, &review, PAGE, ReadRedacted),
        Err(OwnerControl)
    );
    assert!(s.owner_card("chat A").is_none());
    let fresh = s.hand_back(run()).unwrap();
    s.request_site(&fresh, PAGE).unwrap();
    let next = s.owner_card("chat A").unwrap().revision.to_owned();
    assert_ne!(revision, next);
    assert_eq!(s.owner_action("chat A", &revision, Allow), Err(StaleReview));
    assert_eq!(
        s.owner_action("chat A", &revision, TakeOver),
        Err(StaleReview)
    );
    s.owner_action("chat A", &next, Deny).unwrap();
    assert!(s.owner_card("chat A").is_none());
    assert_eq!(s.owner_action("chat A", &next, Allow), Err(StaleReview));
}
