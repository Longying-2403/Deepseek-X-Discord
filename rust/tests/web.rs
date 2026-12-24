//! 所有 API 和下载由本地假响应提供。指定 DSBOT_TEST_PYTHON 后额外经过真实图片子进程。
use dsbot::{
    files::Parser,
    net::{FetchError, Http},
    web::{self, Web},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::VecDeque,
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Default)]
struct Fake {
    responses: RefCell<VecDeque<(u16, Value)>>,
    calls: RefCell<Vec<Value>>,
    downloads: RefCell<Vec<Value>>,
    image: Option<Vec<u8>>,
    block: Option<tokio::sync::Notify>,
}
impl Fake {
    fn new(responses: Vec<(u16, Value)>) -> Self {
        Self {
            responses: RefCell::new(responses.into()),
            ..Default::default()
        }
    }
    fn web(&self) -> Web<'_, Self> {
        Web::new(
            self,
            Some("ds"),
            "https://api.deepseek.com/v1/",
            Some("tv"),
            "UTC",
        )
    }
}
impl Http for Fake {
    async fn api(
        &self,
        method: &str,
        url: &str,
        payload: Option<&Value>,
        bearer: Option<&str>,
        timeout: f64,
    ) -> Result<(u16, Value), FetchError> {
        if url.starts_with("https://api.deepseek.com/v1/tools/") {
            assert_eq!((method, bearer), ("POST", Some("ds")));
        } else if url.starts_with("https://api.tavily.com/") {
            assert_eq!((method, bearer), ("POST", Some("tv")));
        } else {
            assert!(url.starts_with("https://api.fxtwitter.com/2/status/"));
            assert_eq!((method, bearer, payload), ("GET", None, None));
        }
        self.calls
            .borrow_mut()
            .push(json!([method, url, payload, timeout]));
        if let Some(response) = self.responses.borrow_mut().pop_front() {
            return Ok(response);
        }
        if let Some(waiting) = &self.block {
            waiting.notify_one();
            return std::future::pending().await;
        }
        panic!("unexpected api call: {url}")
    }
    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        self.downloads
            .borrow_mut()
            .push(json!([url, max_bytes, allowed_hosts]));
        self.image
            .as_ref()
            .map(|raw| (raw.clone(), "image/png".into()))
            .ok_or_else(FetchError::default)
    }
    async fn redirect_target(&self, _url: &str) -> Result<Option<String>, FetchError> {
        unreachable!()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn python_reference() -> Result<(), Box<dyn Error>> {
    let Some(path) = std::env::var_os("DSBOT_WEB_CASES") else {
        return Ok(());
    };
    let data: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let rows = |key: &str| data[key].as_array().unwrap();
    for r in rows("urls") {
        let url = r[0].as_str().unwrap();
        assert_eq!(
            json!([
                url,
                web::openable(url),
                web::tweet_id(url),
                web::site_name(url)
            ]),
            *r
        );
    }
    for r in rows("found") {
        assert_eq!(
            json!(web::find_urls(
                r[0].as_str().unwrap(),
                web::MAX_LINKS_PER_MESSAGE
            )),
            r[1]
        );
    }
    for r in rows("posts") {
        assert_eq!(json!(web::format_tweet(&r[0], "UTC")), r[1]);
        assert_eq!(json!(web::tweet_photos(&r[0])), r[2]);
    }
    for r in rows("markdown") {
        let (text, cut) = web::tidy_markdown(
            r[0].as_str().unwrap(),
            serde_json::from_value(r[1].clone())?,
        );
        assert_eq!(text, r[2]);
        assert_eq!(cut, r[3]);
        assert_eq!(web::page_title(&text), r[4]);
    }
    for r in rows("search") {
        let (hits, charged) = web::parse_hits(&r[0])?;
        let (summary, used) = web::format_hits(&hits, r[1].as_u64().unwrap() as usize, "UTC");
        assert_eq!(summary, r[2]);
        assert_eq!(used.len(), r[3]);
        assert_eq!(charged, r[4]);
    }
    for r in rows("images") {
        assert_eq!(json!(web::parse_images(&r[0])), r[1]);
    }
    for r in rows("flows") {
        let kind = r[0].as_str().unwrap();
        let pay = r[1].as_bool().unwrap();
        let http = Fake::new(serde_json::from_value(r[2].clone())?);
        let count = Arc::new(AtomicU64::new(0));
        let web = http.web().metered(count.clone());
        let result = if kind == "search" {
            json!(web.search("书店", 200, pay).await?)
        } else {
            json!(web.read(kind, 100, None, pay).await)
        };
        assert_eq!(Value::Array(http.calls.take()), r[3]);
        assert_eq!(result, r[4]);
        assert_eq!(count.load(Ordering::Relaxed), r[4]["paid"]);
    }
    let n = data
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_array().unwrap().len())
        .sum::<usize>();
    println!("{n} 组链接、X、网页、搜索、图片和计费降级一致");
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_during_fallback_keeps_paid_count() {
    for (search, first) in [
        (true, json!({"results":[{"url":"bad"}]})),
        (false, json!({"content":"![图](abc)"})),
    ] {
        let mut http = Fake::new(vec![(200, first)]);
        http.block = Some(tokio::sync::Notify::new());
        let count = Arc::new(AtomicU64::new(0));
        let web = http.web().metered(count.clone());
        let pending = async {
            if search {
                let _ = web.search("测试", 100, true).await;
            } else {
                web.read("https://example.com", 100, None, true).await;
            }
        };
        tokio::select! {
            _ = pending => panic!("expected fallback to wait"),
            _ = http.block.as_ref().unwrap().notified() => {}
        }
        assert_eq!(http.calls.borrow().len(), 2);
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_search_results_remain_billed_even_on_fallback_error() {
    let http = Fake::new(vec![
        (200, json!({"results":[null]})),
        (403, json!({"detail":"secret"})),
    ]);
    let Err(err) = http.web().search("书店", 200, true).await else {
        panic!("expected an error");
    };
    assert_eq!(err.paid, 1);
    assert!(!err.message.contains("secret"));
    assert!(err.ours);
}

#[tokio::test(flavor = "current_thread")]
async fn safe_search_retried_only_when_explicitly_unsupported() {
    let http = Fake::new(vec![
        (400, json!({"detail":"bad query"})),
        (
            422,
            json!({"detail":[{"loc":["body","safe_search"],"msg":"unsupported"}]}),
        ),
        (200, json!({})),
        (200, json!({})),
    ]);
    let web = http.web();
    assert!(web.image_urls("a").await.is_err());
    web.image_urls("b").await.unwrap();
    web.metered(Default::default())
        .image_urls("c")
        .await
        .unwrap();
    let options = http
        .calls
        .borrow()
        .iter()
        .map(|call| call[2]["safe_search"].as_bool())
        .collect::<Vec<_>>();
    assert_eq!(options, [Some(true), Some(true), None, None]);
}

#[tokio::test(flavor = "current_thread")]
async fn x_only_permits_statuses_and_media_from_the_photo_host() {
    let photo = "https://pbs.twimg.com/media/2.jpg";
    let response = |sensitive: bool| {
        json!({"status":{"text":"有照片","possibly_sensitive":sensitive,
        "media":{"photos":[{"url":"https://other.pbs.twimg.com/1.jpg"},{"url":photo},{"url":"https://pbs.twimg.com.evil.test/3.jpg"}]}}})
    };
    let http = Fake::new(vec![(200, response(true)), (200, response(false))]);
    let parser = Parser::default();
    let web = Web::new(&http, None, "", None, "UTC").with_parser(&parser);
    let url = "https://twitter.com/user/status/12345";
    assert_eq!(web.mode(), "x");
    assert!(!web.paid_fetch(url));
    assert!(!web.readable("https://x.com/user"));
    assert!(!web.readable("https://example.com"));
    assert!(!web.readable("https://x.com:8080/user/status/12345"));
    let private = web.read(url, 100, Some(600), true).await;
    assert!(private.result.detail.contains("敏感内容"));
    assert!(http.downloads.borrow().is_empty());
    let public = web.read(url, 100, Some(600), true).await;
    assert!(public.result.text.contains("有照片"));
    assert!(public.result.images.is_empty());
    assert_eq!(
        http.downloads.take(),
        [json!([photo, 8_000_000, ["pbs.twimg.com"]])]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn image_search_checks_urls_before_download_and_limits_attempts() {
    let http = Fake::new(vec![(
        200,
        json!({"images":[
            "https://127.0.0.1/internal.png","https://example.com/ok.png",
            "https://example.com/extra.png"
        ]}),
    )]);
    let parser = Parser::default();
    let found = http
        .web()
        .with_parser(&parser)
        .find("树", 1, 1024, 512)
        .await
        .unwrap();
    assert!(found.is_empty());
    assert_eq!(
        http.downloads.take(),
        [json!(["https://example.com/ok.png", 1024, null])]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn retry_search_once_on_throttling_and_clip_payload() {
    let http = Fake::new(vec![(429, json!({})), (200, json!({"results":[]}))]);
    let web = http.web();
    let (_, charge) = web
        .search_hits(&format!("  书  \n{}", "店".repeat(200)), 100)
        .await
        .unwrap();
    assert!(!charge);
    let calls = http.calls.take();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(
        calls[0][2],
        json!({"query":format!("书 {}", "店".repeat(126)),"count":50})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn image_worker_prepares_and_deduplicates_uploads_and_attaches_x_photos() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };
    let Some(python) = std::env::var_os("DSBOT_TEST_PYTHON") else {
        return;
    };
    let project = std::env::var_os("DSBOT_TEST_PROJECT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."));
    let parser = Parser::new(python, project, Duration::from_secs(30));
    let mut http = Fake::new(vec![
        (
            200,
            json!({"images":[{"url":"https://example.com/a.png","description":" 小\n图 "},"https://mirror.org/b.png"]}),
        ),
        (
            200,
            json!({"status":{"media":{"photos":[{"url":"https://pbs.twimg.com/media/a.png"}]}}}),
        ),
    ]);
    // 1 × 1 PNG。两个候选网址返回相同的字节。
    http.image=Some(STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").unwrap());
    let web = http.web().with_parser(&parser);
    let images = web.find("图", 2, 8000, 512).await.unwrap();
    assert_eq!(images.len(), 1);
    let first = &images[0];
    assert_eq!(first.host, "example.com");
    assert_eq!(first.description, "小 图");
    assert!(!first.data.is_empty());
    assert!(first.uri.starts_with("data:image/jpeg;base64,"));
    let x = web
        .read("https://x.com/story/status/1234", 100, Some(512), false)
        .await;
    assert_eq!(x.result.images, std::slice::from_ref(&first.uri));
}

#[test]
fn dates_and_markdown() {
    assert_eq!(
        web::local_date(Some("2026-10-31T20:01:00Z"), "Asia/Taipei"),
        "2026-11-01"
    );
    assert_eq!(web::local_date(Some("no date"), "UTC"), "");
    for odd in ["9999-12-31T23:30:00Z", "+262142-12-31T23:59:59Z"] {
        assert_eq!(web::local_date(Some(odd), "Asia/Taipei"), "");
    }
    assert_eq!(
        web::tidy_markdown(&"[".repeat(10000), Some(20)),
        ("[".repeat(1100), true)
    );
    assert!(web::parse_hits(&json!({"results":{}})).is_err());
}
