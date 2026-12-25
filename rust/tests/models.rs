use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use dsbot::models::*;
use serde_json::{Value, json};

mod reference;

#[test]
fn attachment_download_is_lazy_and_not_part_of_equality() {
    let file = FileAttachment {
        filename: "hello.txt".into(),
        ..FileAttachment::default()
    };
    let live = FileAttachment {
        fetch: Some(Arc::new(|| Box::pin(async { Ok(vec![1, 2]) }))),
        ..file.clone()
    };
    assert!(file == live);
    let mut download = live.fetch.as_ref().unwrap()();
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(Ok(bytes)) = download.as_mut().poll(&mut context) else {
        panic!("测试附件应能直接读取")
    };
    assert_eq!(bytes, [1, 2]);
}

#[test]
fn files_keep_only_embedded_images() {
    let doc = FileText::from_dict(&json!({
        "images": ["https://example.org/", "data:image/png;base64,AQ==", false],
        "transient": 0, "truncated": true
    }));
    assert_eq!(doc.images, ["data:image/png;base64,AQ=="]);
    assert!(doc.truncated && !doc.transient);
    assert_eq!(FileText::from_dict(&Value::Null).error, "解析失败");
}

#[test]
fn only_people_who_mention_or_reply_to_the_bot_address_it() {
    let mut msg = IncomingMessage {
        reply_to_bot: true,
        ..IncomingMessage::default()
    };
    assert!(msg.addressed());
    msg.is_bot = true;
    msg.mentions_bot = true;
    assert!(!msg.addressed());
}

#[test]
fn models_match_the_reference() {
    let data = reference::load("models");
    let files = reference::recompute(&data["files"], |row| {
        json!([row[0], FileText::from_dict(&row[0])])
    });
    let pictures = reference::recompute(&data["pictures"], |row| {
        let picture = Picture {
            mime: row[0].as_str().unwrap().into(),
            ..Picture::default()
        };
        json!([row[0], picture.filename()])
    });
    let addressed = reference::recompute(&data["addressed"], |row| {
        let input = IncomingMessage {
            is_bot: row[0] == true,
            mentions_bot: row[1] == true,
            reply_to_bot: row[2] == true,
            ..IncomingMessage::default()
        };
        json!([row[0], row[1], row[2], input.addressed()])
    });
    let defaults = json!({
        "info": ChannelInfo::default(),
        "place": ChannelPlace::default(),
        "doc": DocBlock::default(),
        "image_kind": ImageAttachment::default().kind,
        "link": LinkRef::default(),
        "result": LinkResult::default(),
        "search": SearchResult::default(),
        "usage": Usage::default(),
    });
    assert_eq!(Picture::default().filename(), "image.png");
    let usage: Usage = serde_json::from_value(json!({"hit": 17})).unwrap();
    assert_eq!((usage.hit, usage.miss, usage.estimated), (17, 0, false));
    reference::settle(
        "models",
        json!({"files": files, "pictures": pictures, "addressed": addressed, "defaults": defaults}),
    );
}
