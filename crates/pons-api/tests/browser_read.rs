use pons_api::browser::{Document, Lease, PageItem, ReadError, Review, Run, Session, Stop};
use serde_json::{Value, json};

fn doc() -> Document {
    Document {
        target: "tab".into(),
        frame: "main".into(),
        loader: "load".into(),
        epoch: 1,
        url: "https://example.test/orders".into(),
        security_origin: "https://example.test".into(),
    }
}

fn setup() -> (Session, Lease, Review) {
    let mut s = Session::default();
    let l = s
        .hand_back(Run {
            conversation: "chat".into(),
            actor: "agent".into(),
            run: "1".into(),
        })
        .unwrap();
    let r = s.request_site(&l, &doc().url).unwrap();
    s.decide(&r, true).unwrap();
    (s, l, r)
}

fn tree() -> Vec<Value> {
    vec![
        json!({"nodeId":"1","role":{"value":"RootWebArea"},"ignored":false,"frameId":"main","properties":[],"childIds":["2"]}),
        json!({"nodeId":"2","parentId":"1","role":{"value":"none"},"ignored":true,"ignoredReasons":[{"name":"uninteresting","value":{"value":true}}],"childIds":["3","4"]}),
        json!({"nodeId":"3","parentId":"2","role":{"value":"StaticText"},"name":{"type":"computedString","value":"Ready"},"ignored":false,"properties":[]}),
        json!({"nodeId":"4","parentId":"2","role":{"value":"textbox"},"ignored":false,"properties":[],"value":{"value":"secret"},"childIds":["5"]}),
        json!({"nodeId":"5","parentId":"4","role":{"value":"StaticText"},"name":{"type":"computedString","value":"secret"},"ignored":false,"properties":[]}),
    ]
}

fn read(nodes: &[Value]) -> Result<Vec<PageItem>, ReadError> {
    let (s, l, r) = setup();
    s.finish_read(s.begin_read(&l, &r, doc())?, &doc(), nodes)
}

#[test]
fn hides_values_and_nested_text_even_when_not_masked_by_chrome() {
    let mut nodes = tree();
    assert_eq!(
        read(&nodes).unwrap(),
        [PageItem::Text("Ready".into()), PageItem::Control("input")]
    );
    for role in ["unknown", "Iframe", "generic"] {
        nodes[3]["role"]["value"] = json!(role);
        if role == "generic" {
            nodes[3]["properties"] = json!([{"name":"editable"}]);
        }
        assert_eq!(read(&nodes).unwrap(), [PageItem::Text("Ready".into())]);
    }
    nodes[1]["ignoredReasons"][0]["name"] = json!("ariaHiddenElement");
    assert!(read(&nodes).unwrap().is_empty());
}

#[test]
fn malformed_graphs_and_large_reads_fail_closed() {
    for (i, key, value) in [
        (2, "nodeId", json!("4")),
        (3, "childIds", json!(["3"])),
        (2, "parentId", json!("4")),
        (1, "childIds", json!(["3", "9"])),
        (1, "childIds", json!(["3"])),
    ] {
        let mut nodes = tree();
        nodes[i][key] = value;
        assert_eq!(read(&nodes), Err(ReadError::InvalidTree));
    }
    let mut nodes = tree();
    nodes[2]["name"]["value"] = json!("X".repeat(32769));
    assert_eq!(read(&nodes), Err(ReadError::TooLarge));
    assert_eq!(read(&vec![Value::Null; 4097]), Err(ReadError::TooLarge));
}

#[test]
fn different_frames_and_navigations_invalidate_reads() {
    let (s, l, r) = setup();
    let mut nodes = tree();
    nodes[0]["frameId"] = json!("other");
    assert_eq!(read(&nodes), Err(ReadError::InvalidTree));
    assert!(matches!(
        s.begin_read(
            &l,
            &r,
            Document {
                security_origin: "null".into(),
                ..doc()
            }
        ),
        Err(ReadError::WrongDocument)
    ));
    for current in [
        Document { epoch: 2, ..doc() },
        Document {
            loader: "new".into(),
            ..doc()
        },
        Document {
            target: "other".into(),
            ..doc()
        },
        Document {
            frame: "other".into(),
            ..doc()
        },
        Document {
            url: "https://example.test/new".into(),
            ..doc()
        },
    ] {
        let t = s.begin_read(&l, &r, doc()).unwrap();
        assert_eq!(
            s.finish_read(t, &current, &tree()),
            Err(ReadError::WrongDocument)
        );
    }
}

#[test]
fn takeover_and_reapproval_discard_inflight_text() {
    let (mut s, l, r) = setup();
    let old = s.begin_read(&l, &r, doc()).unwrap();
    let next = s.request_site(&l, &doc().url).unwrap();
    s.decide(&next, true).unwrap();
    assert_eq!(
        s.finish_read(old, &doc(), &tree()),
        Err(ReadError::Consent(Stop::StaleReview))
    );
    let pending = s.begin_read(&l, &next, doc()).unwrap();
    s.take_over();
    assert_eq!(
        s.finish_read(pending, &doc(), &tree()),
        Err(ReadError::Consent(Stop::OwnerControl))
    );
}
