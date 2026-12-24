//! Discord 请求只记录到内存，覆盖正常消息、卡片、私信及提醒的失败语义。
use dsbot::{
    discord::{
        delivery::{
            self, Assets, allowed_mentions, dispatch, open_dm, reminder_response, send, text_body,
        },
        rest::{Api, DiscordError},
    },
    engine::{
        Outgoing,
        reminders::{Destination, Dispatch, Outcome, parse_button},
    },
};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Default)]
struct Fake {
    calls: Rc<RefCell<Vec<Value>>>,
    fail: Option<DiscordError>,
    opened: Option<Value>,
}
impl Api for Fake {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        self.calls
            .borrow_mut()
            .push(json!({"method":method,"path":path,"body":body}));
        if let Some(err) = self.fail {
            return Err(err);
        }
        if path == "/users/@me/channels" {
            return Ok(self
                .opened
                .clone()
                .unwrap_or_else(|| json!({"id":"505","type":1,"recipients":[{"id":"45"}]})));
        }
        Ok(json!({"id":"786"}))
    }
    async fn upload(
        &self,
        path: &str,
        body: Value,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<Value, DiscordError> {
        self.calls
            .borrow_mut()
            .push(json!({"path":path,"body":body,"filename":filename,"bytes":bytes}));
        Ok(json!({"id":"80"}))
    }
}

fn assets() -> Assets {
    Assets {
        emojis: vec![("wave".into(), "<a:wave:11001>".into())],
        stickers: vec![("午安".into(), 524)],
    }
}

#[test]
fn allowed_mentions_are_never_inferred_from_content() {
    let body = text_body(
        6,
        "@everyone @here <@&99> <@111> <@222>",
        Some(5),
        true,
        &[111, 111, 0],
    );
    assert_eq!(
        body["allowed_mentions"],
        json!({"parse":[],"users":["111"],"roles":[],"replied_user":true})
    );
    assert_eq!(
        body["message_reference"],
        json!({"channel_id":"6","message_id":"5","fail_if_not_exists":false})
    );
    assert_eq!(body["flags"], 4);
    let body = text_body(6, "@everyone", None, true, &[]);
    assert_eq!(body["allowed_mentions"], allowed_mentions(false, &[]));
    assert!(body.get("message_reference").is_none());
    assert_eq!(
        allowed_mentions(false, &(1..150).collect::<Vec<_>>())["users"]
            .as_array()
            .unwrap()
            .len(),
        100
    );
}

#[tokio::test(flavor = "current_thread")]
async fn text_emoji_expansion_checks_length_and_reactions_are_encoded() {
    let api = Fake::default();
    let assets = assets();
    let text = |content: String| Outgoing::Text {
        text: content,
        reply_to: None,
        ping: false,
    };
    assert_eq!(
        send(&api, 123, text("你好 :Wave:".into()), &assets)
            .await
            .unwrap(),
        Some(786)
    );
    let long = format!("{}:wave:", "呀".repeat(1994));
    send(&api, 123, text(long.clone()), &assets).await.unwrap();
    for emoji in [":wave:", "👍"] {
        let result = send(
            &api,
            123,
            Outgoing::React {
                message_id: 77,
                emoji: emoji.to_owned(),
            },
            &assets,
        )
        .await
        .unwrap();
        assert_eq!(result, None);
    }
    delivery::typing(&api, 123).await.unwrap();
    let calls = api.calls.borrow();
    assert_eq!(calls[0]["body"]["content"], "你好 <a:wave:11001>");
    assert_eq!(calls[1]["body"]["content"], long);
    assert_eq!(
        calls[2]["path"],
        "/channels/123/messages/77/reactions/wave%3A11001/@me"
    );
    assert_eq!(
        calls[3]["path"],
        "/channels/123/messages/77/reactions/%F0%9F%91%8D/@me"
    );
    assert_eq!(calls[2]["method"], "PUT");
    assert_eq!(calls[4]["path"], "/channels/123/typing");
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_sticker_never_sent_and_file_has_separate_payload() {
    let api = Fake::default();
    let item = |name: &str| Outgoing::Sticker {
        name: name.into(),
        reply_to: Some(100),
        ping: true,
    };
    assert!(send(&api, 11, item("失效"), &assets()).await.is_err());
    send(&api, 11, item("午安"), &assets()).await.unwrap();
    let file = Outgoing::File {
        filename: "pic.png".into(),
        data: vec![1, 2, 3],
        reply_to: Some(100),
        ping: false,
    };
    assert_eq!(send(&api, 11, file, &assets()).await.unwrap(), Some(80));
    let calls = api.calls.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["body"]["sticker_ids"], json!(["524"]));
    assert_eq!(
        calls[0]["body"]["allowed_mentions"],
        allowed_mentions(true, &[])
    );
    assert_eq!(
        calls[1]["body"]["allowed_mentions"],
        allowed_mentions(false, &[])
    );
    assert_eq!(
        calls[1]["body"]["attachments"],
        json!([{"id":0,"filename":"pic.png"}])
    );
    assert_eq!(calls[1]["bytes"], json!([1, 2, 3]));
    assert_eq!(calls[1]["path"], "/channels/11/messages");
}

#[tokio::test(flavor = "current_thread")]
async fn reminder_confirmation_survives_restart_and_non_owner_is_private() {
    let api = Fake::default();
    send(
        &api,
        22,
        Outgoing::Card {
            text: "@everyone".into(),
            confirm: Some(62),
        },
        &Assets::default(),
    )
    .await
    .unwrap();
    let calls = api.calls.borrow();
    let body = &calls[0]["body"];
    assert_eq!(body["allowed_mentions"], allowed_mentions(false, &[]));
    for (n, yes) in [true, false].into_iter().enumerate() {
        let button = &body["components"][0]["components"][n];
        assert_eq!(
            parse_button(button["custom_id"].as_str().unwrap()),
            Some((yes, 62))
        );
    }
    let denied = reminder_response("不是你的", false);
    assert_eq!(denied["type"], 4);
    assert_eq!(denied["data"]["flags"], 64);
    assert!(denied["data"].get("components").is_none());
    let update = reminder_response("确认", true);
    assert_eq!(update["type"], 7);
    assert_eq!(update["data"]["components"], json!([]));
    assert_eq!(
        update["data"]["allowed_mentions"],
        allowed_mentions(false, &[])
    );
}

fn reminder(destination: Destination) -> Dispatch {
    Dispatch {
        destination,
        text: "<@45> <@46> <@&8> @everyone".into(),
        mentions: vec![45, 46, 45, -1],
    }
}

#[tokio::test(flavor = "current_thread")]
async fn reminders_reject_mismatched_dm_and_only_ping_selected_users_in_channel() {
    let api = Fake::default();
    assert!(!open_dm(&api, 999).await.unwrap_err().rejected());
    let dm = open_dm(&api, 45).await.unwrap();
    let (outcome, id) = dispatch(&api, reminder(Destination::Dm(45)), Some(dm), &assets()).await;
    assert!(outcome == Outcome::Sent && id == Some(786));
    let (outcome, id) =
        dispatch(&api, reminder(Destination::Channel(8)), Some(dm), &assets()).await;
    assert!(outcome == Outcome::Sent && id == Some(786));
    let calls = api.calls.borrow();
    assert_eq!(calls[1]["body"], json!({"recipient_id":"45"}));
    assert_eq!(calls[2]["path"], "/channels/505/messages");
    assert_eq!(
        calls[2]["body"]["allowed_mentions"],
        allowed_mentions(false, &[])
    );
    assert_eq!(calls[3]["path"], "/channels/8/messages");
    assert_eq!(
        calls[3]["body"]["allowed_mentions"],
        allowed_mentions(false, &[45, 46])
    );
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_dm_success_never_permits_fallback_to_original_channel() {
    for channel in [
        json!({"id":1}),
        json!({"id":1,"type":0,"recipients":[{"id":45}]}),
        json!({"id":1,"type":1,"guild_id":1,"recipients":[{"id":45}]}),
        json!({"id":1,"type":1,"recipients":[]}),
        json!({"id":1,"type":1,"recipients":[{"id":45},{"id":47}]}),
        json!({"type":1,"recipients":[{"id":45}]}),
    ] {
        let api = Fake {
            opened: Some(channel),
            ..Default::default()
        };
        assert!(!open_dm(&api, 45).await.unwrap_err().rejected());
        assert_eq!(api.calls.borrow().len(), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn ambiguous_failure_does_not_retry_or_disclose_dm_in_original_channel() {
    for (status, expected) in [
        (None, Outcome::Uncertain),
        (Some(200), Outcome::Uncertain),
        (Some(500), Outcome::Uncertain),
        (Some(503), Outcome::Uncertain),
        (Some(403), Outcome::Rejected),
        (Some(429), Outcome::Rejected),
    ] {
        let api = Fake {
            fail: Some(DiscordError { status, code: None }),
            ..Default::default()
        };
        let (got, mid) = dispatch(&api, reminder(Destination::Dm(45)), Some(505), &assets()).await;
        assert!(got == expected && mid.is_none());
        assert_eq!(api.calls.borrow().len(), 1);
    }
}
