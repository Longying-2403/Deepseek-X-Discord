use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use dsbot::models::*;
use serde::Deserialize;
use serde_json::{Value, json};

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

#[derive(Deserialize)]
struct Cases {
    files: Vec<(Value, Value)>,
    pictures: Vec<(String, String)>,
    addressed: Vec<(bool, bool, bool, bool)>,
    defaults: Value,
}

#[test]
fn message_rules_and_python_examples() {
    let mut msg = IncomingMessage {
        reply_to_bot: true,
        ..IncomingMessage::default()
    };
    assert!(msg.addressed());
    msg.is_bot = true;
    msg.mentions_bot = true;
    assert!(!msg.addressed());
    assert!(!ChannelPlace::default().public);
    assert_eq!(Picture::default().filename(), "image.png");
    let usage: Usage = serde_json::from_value(json!({"hit": 17})).unwrap();
    assert_eq!(
        usage,
        Usage {
            hit: 17,
            ..Usage::default()
        }
    );

    let Some(path) = std::env::var_os("DSBOT_MODELS_CASES") else {
        return;
    };
    let cases: Cases = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(!cases.files.is_empty() && !cases.pictures.is_empty());
    assert_eq!(cases.addressed.len(), 8);
    for (data, expected) in cases.files {
        assert_eq!(json!(FileText::from_dict(&data)), expected, "{data}");
    }
    for (mime, expected) in cases.pictures {
        let picture = Picture {
            mime,
            ..Picture::default()
        };
        assert_eq!(picture.filename(), expected);
    }
    for (is_bot, mentions_bot, reply_to_bot, expected) in cases.addressed {
        let input = IncomingMessage {
            is_bot,
            mentions_bot,
            reply_to_bot,
            ..IncomingMessage::default()
        };
        assert_eq!(input.addressed(), expected);
    }
    assert_eq!(
        json!({
            "info": ChannelInfo::default(),
            "place": ChannelPlace::default(),
            "doc": DocBlock::default(),
            "image_kind": ImageAttachment::default().kind,
            "link": LinkRef::default(),
            "result": LinkResult::default(),
            "search": SearchResult::default(),
            "usage": Usage::default(),
        }),
        cases.defaults
    );
}
