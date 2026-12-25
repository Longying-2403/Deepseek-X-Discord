//! 固定内网回环服务，一次只接受一个请求。凭据、消息和回包均为虚构数据。
use super::*;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

async fn fixture(reply: &'static str) -> (Rest, tokio::task::JoinHandle<String>) {
    let (rest, job) = replies(vec![reply]).await;
    (
        rest,
        tokio::spawn(async move { job.await.unwrap().remove(0) }),
    )
}

/// 按顺序各回一次，返回收到的请求。
async fn replies(all: Vec<&'static str>) -> (Rest, tokio::task::JoinHandle<Vec<String>>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut rest = Rest::new("test-secret").unwrap();
    rest.loopback = Some(server.local_addr().unwrap());
    let job = tokio::spawn(async move {
        let mut requests = Vec::new();
        for reply in all {
            requests.push(serve(&server, reply).await);
        }
        requests
    });
    (rest, job)
}

async fn serve(server: &TcpListener, reply: &str) -> String {
    {
        let (mut sock, _) = server.accept().await.unwrap();
        let mut buf = vec![];
        loop {
            let mut chunk = [0; 4096];
            let count = sock.read(&mut chunk).await.unwrap();
            if count == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..count]);
            let request = String::from_utf8_lossy(&buf);
            if let Some((head, data)) = request.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (key, val) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| val.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if data.len() >= length {
                    break;
                }
            }
        }
        sock.write_all(reply.as_bytes()).await.unwrap();
        String::from_utf8(buf).unwrap()
    }
}

#[test]
fn only_discord_routes_and_a_single_header_value() {
    for path in [
        "https://example.org",
        "//example.org",
        "/channels/../../webhooks/1",
        "/channels/1/%2e%2e/messages",
        "/users/1#secret",
        "/guilds/1\nbad",
    ] {
        assert!(endpoint(path).is_err())
    }
    assert_eq!(
        endpoint("/gateway/bot").unwrap().as_str(),
        "https://discord.com/api/v10/gateway/bot"
    );
    assert!(Rest::new("bad\r\ntoken").is_err());
    assert!(Rest::new("").is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn callbacks_do_not_receive_bot_credentials() {
    for path in [
        "/interactions/12/secret-token/callback",
        "/webhooks/42/secret-token/messages/@original",
    ] {
        let (api, job) = fixture("HTTP/1.1 204 No Content\r\n\r\n").await;
        let got = api
            .call("POST", path, Some(json!({"type":1})))
            .await
            .unwrap();
        assert_eq!(got, Value::Null);
        let request = job.await.unwrap();
        assert!(request.starts_with(&format!("POST /api/v10{path} ")));
        assert!(!request.to_lowercase().contains("authorization"));
        assert!(!request.contains("test-secret"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn multipart_upload_preserves_file_and_bot_header() {
    let (api, job) = fixture("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{\"id\":\"2\"}").await;
    let result = api
        .upload(
            "/channels/123/messages",
            json!({"content":"ok"}),
            "pic.jpg",
            b"raw-data".to_vec(),
        )
        .await
        .unwrap();
    assert_eq!(result["id"], "2");
    let sent = job.await.unwrap();
    assert!(
        sent.to_lowercase()
            .contains("authorization: bot test-secret")
    );
    assert!(sent.contains("name=\"payload_json\""));
    assert!(sent.contains("name=\"files[0]\"; filename=\"pic.jpg\""));
    assert!(sent.contains("raw-data"));
    assert!(sent.contains(r#""content":"ok""#));
}

#[tokio::test(flavor = "current_thread")]
async fn revoked_delivery_never_leaves_the_rate_limit_queue() {
    use crate::{discord::delivery, engine::Outgoing};
    use std::cell::Cell;

    let post = Route::new("POST", "/channels/123/messages");
    let react = Route::new("PUT", "/channels/123/messages/7/reactions/name/@me");
    for (route, out) in [
        (
            &post,
            Outgoing::Text {
                text: "old".into(),
                reply_to: None,
                ping: false,
            },
        ),
        (
            &post,
            Outgoing::File {
                filename: "old.png".into(),
                data: vec![1],
                reply_to: None,
                ping: false,
            },
        ),
        (
            &react,
            Outgoing::React {
                message_id: 7,
                emoji: "👍".into(),
            },
        ),
    ] {
        let (api, job) =
            fixture("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{\"id\":\"2\"}").await;
        let slot = api.limits.acquire(route).await.unwrap();
        let valid = Cell::new(true);
        let assets = delivery::Assets::default();
        let send = delivery::send_checked(&api, 123, out, &assets, &[], |_| valid.get());
        tokio::pin!(send);
        assert!(futures_util::poll!(&mut send).is_pending());
        valid.set(false);
        drop(slot);
        assert_eq!(send.await, Err(DiscordError::default()));

        // 回环服务只接收一次请求，必须留给仍有授权的下一条。
        api.call(
            "POST",
            "/channels/123/messages",
            Some(json!({"content":"new"})),
        )
        .await
        .unwrap();
        assert!(job.await.unwrap().contains(r#""content":"new""#));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn non_success_keeps_codes_but_not_tokens_or_response_text() {
    for (status, reply) in [
        (
            307,
            "HTTP/1.1 307 Redirect\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n",
        ),
        (
            403,
            "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n{\"code\":50013,\"message\":\"private text\"}",
        ),
        (500, "HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n"),
        (200, "HTTP/1.1 200 OK\r\nContent-Length: 200\r\n\r\nshort"),
        (200, "HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n"),
    ] {
        let (api, job) = fixture(reply).await;
        let err = api
            .call("POST", "/webhooks/1/secret-token", None)
            .await
            .unwrap_err();
        assert_eq!(err.status, Some(status));
        assert_eq!(err.rejected(), status == 403);
        assert_eq!(err.code, (status == 403).then_some(50013));
        let log = format!("{err:?}{err}");
        assert!(!log.contains("secret") && !log.contains("private text"));
        assert!(job.await.unwrap().starts_with("POST "));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn cloned_clients_share_dynamic_cooldowns_and_do_not_wait_for_long_ones() {
    let (api,job)=fixture("HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n{\"global\":true,\"retry_after\":95.5}").await;
    let other = api.clone();
    let err = api
        .call("POST", "/channels/12/messages", None)
        .await
        .unwrap_err();
    assert_eq!(err.status, Some(429));
    job.await.unwrap();
    let err = other.call("GET", "/guilds/45", None).await.unwrap_err();
    assert_eq!(err.status, Some(429));
    assert!(
        other
            .limits
            .acquire(&Route::new("POST", "/interactions/2/token/callback"))
            .await
            .is_ok()
    );
    let (api,job)=fixture("HTTP/1.1 204 No Content\r\nX-RateLimit-Bucket: ABC\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset-After: 98.5\r\n\r\n").await;
    api.call(
        "PUT",
        "/channels/1/messages/2/reactions/name%3A75/@me",
        None,
    )
    .await
    .unwrap();
    job.await.unwrap();
    assert!(
        api.limits
            .acquire(&Route::new(
                "PUT",
                "/channels/1/messages/3/reactions/another%3A2/@me"
            ))
            .await
            .is_err()
    );
    assert!(
        api.limits
            .acquire(&Route::new(
                "PUT",
                "/channels/2/messages/3/reactions/another%3A2/@me"
            ))
            .await
            .is_ok()
    );
}

const LIMITED: &str =
    "HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n{\"retry_after\":0.01}";
const BROKEN: &str = "HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n";
const SENT: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"id\":\"2\"}";

fn nonce(request: &str) -> String {
    let body = request.split_once("\r\n\r\n").unwrap().1;
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["enforce_nonce"], true);
    body["nonce"].as_str().unwrap().into()
}

#[tokio::test(flavor = "current_thread")]
async fn a_message_is_sent_again_with_the_same_number_after_a_limit_or_a_lost_receipt() {
    let (api, job) = replies(vec![LIMITED, BROKEN, SENT, SENT]).await;
    let say = |text: &str| Some(json!({"content":text}));
    let path = "/channels/123/messages";
    assert_eq!(api.call("POST", path, say("一")).await.unwrap()["id"], "2");
    assert_eq!(api.call("POST", path, say("二")).await.unwrap()["id"], "2");
    let requests = job.await.unwrap();
    let numbers: Vec<_> = requests.iter().map(|r| nonce(r)).collect();
    assert_eq!(numbers[0], numbers[1]);
    assert_eq!(numbers[1], numbers[2]);
    assert_ne!(numbers[2], numbers[3]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_withdrawn_message_is_not_sent_again_after_a_limit() {
    use std::cell::Cell;
    let (api, job) = replies(vec![LIMITED]).await;
    let asked = Cell::new(0);
    let valid = |state| {
        assert_eq!(state, Submission::Unsent);
        asked.set(asked.get() + 1);
        asked.get() < 3
    };
    let body = Some(json!({"content":"一"}));
    let result = api
        .call_checked("POST", "/channels/123/messages", body, valid)
        .await;
    assert_eq!(result, Err(DiscordError::default()));
    assert_eq!(job.await.unwrap().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn only_requests_that_cannot_happen_twice_are_repeated() {
    let (api, job) = replies(vec![BROKEN]).await;
    let err = api
        .call("POST", "/interactions/2/token/callback", Some(json!({})))
        .await
        .unwrap_err();
    assert_eq!(err.status, Some(502));
    assert_eq!(job.await.unwrap().len(), 1);
    let (api, job) = replies(vec![BROKEN, BROKEN, SENT]).await;
    let path = "/channels/1/messages/2/reactions/name/@me";
    assert!(api.call("PUT", path, None).await.is_ok());
    assert_eq!(job.await.unwrap().len(), 3);
}

#[tokio::test(flavor = "current_thread")]
async fn audit_check_valid_after_502() {
    use std::cell::Cell;
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut api = Rest::new("test-secret").unwrap();
    api.loopback = Some(server.local_addr().unwrap());
    let revoked = Cell::new(false);
    let body = Some(json!({"content":"模拟消息"}));
    let (result, second) = tokio::join!(
        api.call_checked("POST", "/channels/123/messages", body, |state| {
            assert_eq!(state == Submission::Uncertain, revoked.get());
            !revoked.get()
        }),
        async {
            serve(&server, BROKEN).await;
            revoked.set(true);
            tokio::time::timeout(std::time::Duration::from_secs(3), serve(&server, SENT)).await
        },
    );
    assert!(
        second.is_err() && result.is_err(),
        "502 后撤回，仍发出了第二个请求"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_later_rejection_does_not_erase_an_uncertain_delivery() {
    for later in [
        "HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n{\"retry_after\":95.5}",
    ] {
        let (api, job) = replies(vec![BROKEN, later]).await;
        let body = Some(json!({"content":"确认提醒"}));
        let err = api
            .call("POST", "/channels/123/messages", body)
            .await
            .unwrap_err();
        assert!(!err.rejected());
        assert_eq!(job.await.unwrap().len(), 2);
    }
}

#[test]
fn opening_private_channels_too_fast_is_a_rate_limit() {
    let error = |status, code| DiscordError {
        status: Some(status),
        code,
    };
    assert!(error(429, None).limited());
    assert!(error(400, Some(40003)).limited());
    assert!(!error(403, Some(50007)).limited());
}

#[tokio::test(flavor = "current_thread")]
async fn a_private_channel_flood_pauses_that_route_for_a_while() {
    let body = r#"{"code":40003,"message":"too fast"}"#;
    let reply: &'static str = Box::leak(
        format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_boxed_str(),
    );
    // 只接一次请求。第二次在本地就拦下，不会真的发出去。
    let (rest, job) = replies(vec![reply]).await;
    for _ in 0..2 {
        let to = Some(json!({"recipient_id":"11"}));
        let error = rest.call("POST", "/users/@me/channels", to).await;
        assert!(error.unwrap_err().limited());
    }
    assert_eq!(job.await.unwrap().len(), 1);
}
