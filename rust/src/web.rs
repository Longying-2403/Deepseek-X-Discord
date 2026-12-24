//! 搜索、网页和 X 帖子共用固定 API 传输；外部图片只能通过逐跳校验的下载通道。
mod links;
mod page;
mod pictures;
mod search;
mod tweet;

use crate::{files::Parser, net::Http};
pub use links::{MAX_LINKS_PER_MESSAGE, find_urls, openable, site_name, tweet_id};
pub use page::{clean_markdown, page_title, parse_extract, parse_page, tidy_markdown};
pub use pictures::parse_images;
pub use search::{
    Hit, format_hits, good_url, local_date, parse_hits, parse_results, parse_tavily_response,
};
use serde_json::Value;
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
pub use tweet::{format_tweet, tweet_photos};

#[derive(Default, Debug)]
pub struct WebError {
    pub message: String,
    pub paid: u64,
    pub transient: bool,
    pub status: Option<u16>,
    pub ours: bool,
}
impl WebError {
    fn new(message: &str) -> Self {
        Self {
            message: message.into(),
            ..Default::default()
        }
    }
    fn bad_format() -> Self {
        Self {
            status: Some(200),
            transient: true,
            ..Self::new("返回的格式不对")
        }
    }
    fn deepseek(status: u16, data: &Value) -> Self {
        let missing = status == 404 && data["error"]["type"] != "not_found_error";
        let message = match status {
            401 => "DeepSeek 的 key 不对（检查 .env 里的 DEEPSEEK_API_KEY）".into(),
            402 => "DeepSeek 的余额不够了".into(),
            403 => "被 DeepSeek 的安全策略拒绝了".into(),
            404 if missing => {
                "找不到 DeepSeek 的 Search / Fetch 接口（HTTP 404），检查 config.toml 的 base_url"
                    .into()
            }
            404 => "读不到内容（网站打不开、要登录、不让机器人看，或者不是网页）".into(),
            429 => "太频繁了，被限流".into(),
            _ if retryable(status) => format!("DeepSeek 那边出错了（HTTP {status}）"),
            _ => format!("HTTP {status}"),
        };
        Self {
            message,
            status: Some(status),
            transient: retryable(status),
            ours: missing || matches!(status, 401 | 402),
            paid: 0,
        }
    }
}
impl fmt::Display for WebError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for WebError {}

fn retryable(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}
fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

pub fn tools_base(base_url: &str) -> &str {
    let base = base_url.trim().trim_end_matches('/');
    base.strip_suffix("/v1").unwrap_or(base)
}

/// 密钥只传给受信端点，调试信息和上层错误不含请求头或 API 响应原文。
pub struct Web<'a, H: Http> {
    http: &'a H,
    deepseek_key: Option<&'a str>,
    base: String,
    tavily_key: Option<&'a str>,
    tz: &'a str,
    parser: Option<&'a Parser>,
    safe: Arc<AtomicBool>,
    meter: Option<Arc<AtomicU64>>,
}
impl<'a, H: Http> Web<'a, H> {
    pub fn new(
        http: &'a H,
        deepseek_key: Option<&'a str>,
        base_url: &str,
        tavily_key: Option<&'a str>,
        tz: &'a str,
    ) -> Self {
        let nonempty = |s: &&str| !s.trim().is_empty();
        Self {
            http,
            deepseek_key: deepseek_key.filter(nonempty),
            base: tools_base(base_url).into(),
            tavily_key: tavily_key.filter(nonempty),
            tz,
            parser: None,
            safe: Arc::new(AtomicBool::new(true)),
            meter: None,
        }
    }
    pub fn with_parser(mut self, parser: &'a Parser) -> Self {
        self.parser = Some(parser);
        self
    }

    /// 为一次执行分配独立计数器。拿到应计费的结果立刻更新，随后降级或取消也不会遗失费用。
    /// 正常返回时结果的 paid 与此计数指代同一次调用，外层只结算一次。
    pub fn metered(&self, paid: Arc<AtomicU64>) -> Self {
        let mut web = self.with_http(self.http);
        web.meter = Some(paid);
        web
    }

    pub(crate) fn http(&self) -> &H {
        self.http
    }

    /// 单轮工具可在传输层附加撤回检查。重试、备用接口和图片下载也经过同一检查。
    pub(crate) fn with_http<'b, T: Http>(&self, http: &'b T) -> Web<'b, T>
    where
        'a: 'b,
    {
        Web {
            http,
            deepseek_key: self.deepseek_key,
            base: self.base.clone(),
            tavily_key: self.tavily_key,
            tz: self.tz,
            parser: self.parser,
            safe: self.safe.clone(),
            meter: self.meter.clone(),
        }
    }

    fn billed(&self) {
        if let Some(counter) = &self.meter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn paid_search(&self) -> bool {
        self.deepseek_key.is_some()
    }
    pub fn free_search(&self) -> bool {
        self.tavily_key.is_some()
    }

    async fn deepseek(&self, path: &str, body: &Value, timeout: f64) -> Result<Value, WebError> {
        let key = self
            .deepseek_key
            .ok_or_else(|| WebError::new("没有配置 DeepSeek"))?;
        let url = format!("{}/v1/tools/{path}", self.base);
        let request = || self.http.api("POST", &url, Some(body), Some(key), timeout);
        let unavailable = |e: crate::net::FetchError| WebError {
            transient: true,
            status: e.status,
            ..WebError::new("连不上 DeepSeek")
        };
        let (mut status, mut data) = request().await.map_err(unavailable)?;
        if path == "search" && retryable(status) {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            (status, data) = request().await.map_err(unavailable)?;
        }
        if status != 200 {
            return Err(WebError::deepseek(status, &data));
        }
        Ok(data)
    }

    async fn tavily(&self, path: &str, mut body: Value) -> Result<Value, WebError> {
        let key = self
            .tavily_key
            .ok_or_else(|| WebError::new("没有配置 Tavily"))?;
        let url = format!("https://api.tavily.com/{path}");
        let send = async |payload: &Value| {
            self.http
                .api("POST", &url, Some(payload), Some(key), 30.)
                .await
                .map_err(|_| WebError {
                    transient: true,
                    ..WebError::new("连不上 Tavily")
                })
        };
        let (mut status, mut data) = send(&body).await?;
        // 仅图片请求会携带该选项。套餐明确拒绝它时只重试一次，仍需模型挑图。
        if matches!(status, 400 | 422)
            && body["safe_search"] == true
            && pictures::unsupported_safe_search(&data)
        {
            self.safe.store(false, Ordering::Relaxed);
            body.as_object_mut().unwrap().remove("safe_search");
            (status, data) = send(&body).await?;
        }
        if status == 200 {
            return Ok(data);
        }
        let message = match status {
            401 | 403 => "Tavily 的 key 不对（检查 .env 里的 TAVILY_API_KEY）".into(),
            432 | 433 => "Tavily 这个月的额度用完了".into(),
            _ => format!("Tavily 出错（HTTP {status}）"),
        };
        Err(WebError {
            message,
            status: Some(status),
            transient: status == 429 || status >= 500,
            ours: matches!(status, 401 | 403 | 432 | 433),
            paid: 0,
        })
    }
}
