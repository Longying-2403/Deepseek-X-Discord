use super::*;
use serde_json::json;
use std::cell::RefCell;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[test]
fn resolver_returns_only_checked_targets() {
    let local: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let global: SocketAddr = "8.8.8.8:0".parse().unwrap();
    let private_v6: SocketAddr = "[::ffff:10.0.0.1]:0".parse().unwrap();
    assert!(public_addresses([local, private_v6].into_iter()).is_err());
    let filtered = public_addresses([local, global, private_v6].into_iter()).unwrap();
    assert_eq!(filtered.collect::<Vec<_>>(), [global]);
}

/// 不替换生产连接器。直接在单次下载的边界返回预设响应，逐跳检查实际传入的 URL。
#[derive(Default)]
struct Script {
    seen: RefCell<Vec<String>>,
    redirects: Vec<&'static str>,
}
impl Download for Script {
    async fn hop(&self, url: Url, _limit: usize) -> Result<Hop, FetchError> {
        let mut seen = self.seen.borrow_mut();
        let i = seen.len();
        seen.push(url.into());
        Ok(match self.redirects.get(i) {
            Some(path) => Hop::Redirect((*path).into()),
            None => Hop::Complete(vec![7], "image/png".into()),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn approved_redirects_are_scoped_and_bounded() {
    let visitor = Script {
        redirects: vec!["../img", "//sub.example.com/asset", "/ok"],
        ..Default::default()
    };
    let result = download(
        &visitor,
        "https://example.com/a/b.png",
        1,
        Some(&["example.com"]),
    )
    .await
    .unwrap();
    assert_eq!(result, (vec![7], "image/png".into()));
    assert_eq!(
        *visitor.seen.borrow(),
        [
            "https://example.com/a/b.png",
            "https://example.com/img",
            "https://sub.example.com/asset",
            "https://sub.example.com/ok"
        ]
    );
    let visitor = Script {
        redirects: vec!["/again"; 5],
        ..Default::default()
    };
    assert!(
        download(&visitor, "https://example.com/", 1, None)
            .await
            .is_err()
    );
    assert_eq!(visitor.seen.borrow().len(), 4);
}

#[tokio::test(flavor = "current_thread")]
async fn blocked_redirect_does_not_open_a_connection() {
    for location in [
        "http://192.168.1.2/",
        "//[::1]/",
        "https://127.1/img",
        "//0x08080808/",
        "///example.org/",
        "https://docs.local/",
        "file:///etc/passwd",
        "//name:secret@example.com/",
        "https:\\\\example.org\\file",
        "//example.com:8080/file",
    ] {
        let visitor = Script {
            redirects: vec!["/still-public", location],
            ..Default::default()
        };
        assert!(
            download(&visitor, "https://example.com/pic", 10, None)
                .await
                .is_err()
        );
        assert_eq!(visitor.seen.borrow().len(), 2, "{location}");
    }
    let visitor = Script {
        redirects: vec!["//example.com/img"],
        ..Default::default()
    };
    assert!(
        download(
            &visitor,
            "https://pbs.twimg.com/photo",
            10,
            Some(&["pbs.twimg.com"])
        )
        .await
        .is_err()
    );
    assert_eq!(visitor.seen.borrow().len(), 1);
}

// API 使用回环端口，不经过机器上的代理。测试不改变公共下载池的 DNS 规则。
fn local() -> HttpClient {
    let mut client = HttpClient::new().unwrap();
    client.api = builder().no_proxy().build().unwrap();
    client
}

async fn serve(reply: &'static str, hold: bool) -> (String, tokio::task::JoinHandle<String>) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/test?signature=fake-private",
        server.local_addr().unwrap()
    );
    let job = tokio::spawn(async move {
        let (mut socket, _) = server.accept().await.unwrap();
        let mut data = Vec::new();
        loop {
            let mut buf = [0u8; 1024];
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            let request = String::from_utf8_lossy(&data);
            if let Some((headers, body)) = request.split_once("\r\n\r\n") {
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or_default();
                if body.len() >= length {
                    break;
                }
            }
        }
        socket.write_all(reply.as_bytes()).await.unwrap();
        if hold {
            std::future::pending::<()>().await;
        }
        String::from_utf8(data).unwrap()
    });
    (url, job)
}

#[tokio::test(flavor = "current_thread")]
async fn api_posts_json_and_returns_redirect_without_forwarding_bearer() {
    let client = local();
    let (url, job) = serve(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: /other\r\nContent-Length: 2\r\n\r\n{}",
        false,
    )
    .await;
    let got = client
        .api(
            "POST",
            &url,
            Some(&json!({"model":"fake"})),
            Some("dummy"),
            5.,
        )
        .await
        .unwrap();
    assert_eq!(got, (307, json!({})));
    let request = job.await.unwrap();
    assert!(request.starts_with("POST /test?signature=fake-private"));
    assert!(
        request
            .to_lowercase()
            .contains("authorization: bearer dummy")
    );
    assert!(request.ends_with(r#"{"model":"fake"}"#));
}

#[tokio::test(flavor = "current_thread")]
async fn already_accepted_response_keeps_status_on_cutoff_and_oversize() {
    let client = local();
    for reply in [
        "HTTP/1.1 200 OK\r\nContent-Length: 10000001\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n{}",
    ] {
        let (url, job) = serve(reply, false).await;
        let err = client
            .api("GET", &url, None, Some("fake-bearer"), 5.)
            .await
            .unwrap_err();
        assert_eq!(err.status, Some(200));
        assert!(!err.not_sent);
        assert!(!format!("{err:?}").contains("fake-"));
        job.await.unwrap();
    }
    let (url, job) = serve(
        "HTTP/1.1 429 Slow\r\nContent-Length: 10\r\n\r\ntrunc",
        false,
    )
    .await;
    let err = client.api("GET", &url, None, None, 5.).await.unwrap_err();
    assert_eq!(err.status, Some(429));
    job.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn streaming_limit_also_applies_without_content_length() {
    let (url, job) = serve(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
        false,
    )
    .await;
    let resp = local().api.get(url).send().await.unwrap();
    assert_eq!(body(resp, 5).await.unwrap_err().message, "返回的内容太大");
    job.await.unwrap();
    assert_eq!(decode(b"{\"n\":4}"), json!({"n":4}));
    let data = "甲".repeat(800);
    assert_eq!(decode(data.as_bytes()), json!("甲".repeat(500)));
}

#[tokio::test(flavor = "current_thread")]
async fn body_timeout_is_not_an_unsent_request() {
    let client = local();
    let (url, job) = serve("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n{", true).await;
    let err = client.api("GET", &url, None, None, 1.).await.unwrap_err();
    job.abort();
    assert!(err.timeout && err.transient && !err.not_sent);
    assert_eq!(err.status, Some(200));
}

#[tokio::test(flavor = "current_thread")]
async fn local_validation_error_is_not_billed() {
    let client = local();
    let err = client
        .api("POST", "not a url", None, None, 5.)
        .await
        .unwrap_err();
    assert!(err.not_sent && !err.transient && !err.timeout);
    let err = client
        .api("POST", "https://example.com", None, None, f64::NAN)
        .await
        .unwrap_err();
    assert!(err.not_sent);
}
