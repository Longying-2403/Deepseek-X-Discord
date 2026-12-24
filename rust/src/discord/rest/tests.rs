//! 固定内网回环服务，一次只接受一个请求。凭据、消息和回包均为虚构数据。
use super::*;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

async fn fixture(reply: &'static str) -> (Rest, tokio::task::JoinHandle<String>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut rest = Rest::new("test-secret").unwrap();
    rest.loopback = Some(server.local_addr().unwrap());
    let job = tokio::spawn(async move {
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
    });
    (rest, job)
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
    assert!(sent.contains(r#"{"content":"ok"}"#));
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
        let send = delivery::send_checked(&api, 123, out, &assets, &[], || valid.get());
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
        assert!(job.await.unwrap().contains(r#"{"content":"new"}"#));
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
async fn cloned_clients_share_dynamic_cooldowns_and_do_not_resend_messages() {
    let (api,job)=fixture("HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n{\"global\":true,\"retry_after\":45.5}").await;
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
