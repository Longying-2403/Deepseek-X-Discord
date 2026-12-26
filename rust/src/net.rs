//! API 请求和外部图片下载走独立的连接池。仅下载池接受用户提供的网址。
use reqwest::{
    Client, Method, Response,
    dns::{Addrs, Name, Resolve, Resolving},
    header,
};
use serde_json::Value;
use std::{fmt, io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, SemaphorePermit};
use url::Url;

mod policy;
#[cfg(test)]
mod tests;
pub use policy::{address_is_public, check_url, host_of};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchError {
    pub message: String,
    pub transient: bool,
    pub status: Option<u16>,
    pub timeout: bool,
    /// 能确认请求尚未送出时才标记。不能把中途断开误当成可以免费重试。
    pub not_sent: bool,
}
impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for FetchError {}

impl FetchError {
    fn reject(reason: &str) -> Self {
        Self {
            message: reason.to_owned(),
            not_sent: true,
            ..Default::default()
        }
    }
}

/// 传给 api 的是受信的固定端点，bearer 是不含前缀的令牌，timeout 以秒计。
#[allow(async_fn_in_trait)]
pub trait Http {
    async fn api(
        &self,
        method: &str,
        url: &str,
        payload: Option<&Value>,
        bearer: Option<&str>,
        timeout: f64,
    ) -> Result<(u16, Value), FetchError>;
    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError>;
    async fn redirect_target(&self, url: &str) -> Result<Option<String>, FetchError>;
    /// 用户特意传上来的文件，慢一点也等。
    async fn fetch_patiently(
        &self,
        url: &str,
        max_bytes: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        self.fetch(url, max_bytes, allowed_hosts).await
    }
}

const API_MAX_BYTES: usize = 10_000_000;
const MAX_REDIRECTS: usize = 3;
const AGENT: &str = concat!(
    "Deepseek-X-Discord/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/Longying-2403/Deepseek-X-Discord)"
);
const IMAGE_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; Deepseek-X-Discord/",
    env!("CARGO_PKG_VERSION"),
    "; +https://github.com/Longying-2403/Deepseek-X-Discord)"
);
const BROWSER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

fn public_addresses(addrs: impl Iterator<Item = SocketAddr>) -> io::Result<Addrs> {
    let addrs: Vec<_> = addrs.filter(|addr| address_is_public(addr.ip())).collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "域名没有可用的公网地址",
        ));
    }
    Ok(Box::new(addrs.into_iter()))
}

/// 将过滤后的地址直接交给连接器。保持原来的 Host 与 TLS 域名，不会再解析一次。
struct PublicResolver;
impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((name.as_str(), 0)).await?;
            Ok(public_addresses(addrs)?)
        })
    }
}

#[derive(Clone)]
pub struct HttpClient {
    api: Client,
    public: Client,
    permits: Arc<Semaphore>,
    fetch_timeout: Duration,
}

fn builder() -> reqwest::ClientBuilder {
    // 连不上时尽快放弃：还没发出去，不会计费，可以放心重试。
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
}
/// 只连公网地址，压缩过的内容原样交出来。
fn public_builder() -> reqwest::ClientBuilder {
    builder()
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .dns_resolver(Arc::new(PublicResolver))
}
/// 点歌时访问 B站用。也只连公网地址，不自动跟着跳转，20 秒没有新数据就算断了。
pub(crate) fn browser() -> Result<Client, FetchError> {
    let client = public_builder()
        .user_agent(BROWSER_AGENT)
        .read_timeout(Duration::from_secs(20));
    let failed = |_| FetchError::reject("下载连接池初始化失败");
    client.build().map_err(failed)
}

impl HttpClient {
    pub fn new() -> Result<Self, FetchError> {
        Self::with_fetch_timeout(Duration::from_secs(12))
    }

    pub fn with_fetch_timeout(fetch_timeout: Duration) -> Result<Self, FetchError> {
        if fetch_timeout.is_zero()
            || std::time::Instant::now()
                .checked_add(fetch_timeout)
                .is_none()
        {
            return Err(FetchError::reject("下载超时时间不合法"));
        }
        let api = builder()
            .user_agent(AGENT)
            .build()
            .map_err(|_| FetchError::reject("API 连接池初始化失败"))?;
        let public = public_builder()
            .pool_idle_timeout(Duration::from_secs(60))
            .user_agent(IMAGE_AGENT)
            .build()
            .map_err(|_| FetchError::reject("下载连接池初始化失败"))?;
        Ok(Self {
            api,
            public,
            permits: Arc::new(Semaphore::new(8)),
            fetch_timeout,
        })
    }
    /// 群友发的附件可能有几十 MB，比网页图片多给些时间。
    pub fn patient(&self) -> Self {
        Self {
            fetch_timeout: self.fetch_timeout.max(Duration::from_secs(60)),
            ..self.clone()
        }
    }

    async fn get(&self, url: Url, redirect_only: bool) -> Result<Response, FetchError> {
        let mut req = self
            .public
            .get(url)
            .header(header::ACCEPT_ENCODING, "identity");
        req = if redirect_only {
            req.header(header::ACCEPT, "text/html,*/*;q=0.8")
                .header(header::USER_AGENT, BROWSER_AGENT)
        } else {
            req.header(
                header::ACCEPT,
                "image/webp,image/png,image/jpeg,image/gif;q=0.9,image/*;q=0.8",
            )
        };
        req.send().await.map_err(|e| transport_error(&e, None))
    }

    async fn slot(&self) -> Result<SemaphorePermit<'_>, FetchError> {
        self.permits
            .acquire()
            .await
            .map_err(|_| FetchError::reject("下载连接池已关闭"))
    }
}

fn transport_error(error: &reqwest::Error, status: Option<u16>) -> FetchError {
    // 绝不拼接 reqwest 错误原文，其中可能含有签名网址或访问令牌。
    let timeout = error.is_timeout();
    FetchError {
        message: if timeout {
            "请求超时"
        } else if status.is_some() {
            "响应读取中断"
        } else {
            "网络请求失败"
        }
        .into(),
        not_sent: status.is_none() && (error.is_builder() || error.is_connect()),
        transient: !error.is_builder(),
        status: status.or_else(|| error.status().map(|s| s.as_u16())),
        timeout,
    }
}

fn timed_out(_: tokio::time::error::Elapsed) -> FetchError {
    FetchError {
        message: "下载超时".into(),
        timeout: true,
        transient: true,
        ..Default::default()
    }
}

pub(crate) async fn body(mut resp: Response, limit: usize) -> Result<Vec<u8>, FetchError> {
    let status = Some(resp.status().as_u16());
    let large = || FetchError {
        message: "返回的内容太大".into(),
        status,
        ..Default::default()
    };
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        return Err(large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| transport_error(&e, status))?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn decode(raw: &[u8]) -> Value {
    let text = String::from_utf8_lossy(raw);
    serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.chars().take(500).collect()))
}

fn redirect(resp: &Response) -> Result<Option<&str>, FetchError> {
    if !matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let target = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FetchError {
            message: "没有有效的跳转地址".into(),
            status: Some(resp.status().as_u16()),
            ..Default::default()
        })?;
    Ok(Some(target))
}

enum Hop {
    Redirect(String),
    Complete(Vec<u8>, String),
}

trait Download {
    async fn hop(&self, url: Url, max_bytes: usize) -> Result<Hop, FetchError>;
}

impl Download for HttpClient {
    async fn hop(&self, url: Url, max_bytes: usize) -> Result<Hop, FetchError> {
        let resp = self.get(url, false).await?;
        if let Some(location) = redirect(&resp)? {
            return Ok(Hop::Redirect(location.into()));
        }
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(FetchError {
                message: format!("HTTP {status}"),
                status: Some(status),
                transient: status == 429 || status >= 500,
                ..Default::default()
            });
        }
        let mime = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        Ok(Hop::Complete(body(resp, max_bytes).await?, mime))
    }
}

async fn download(
    transport: &impl Download,
    url: &str,
    limit: usize,
    allowed: Option<&[&str]>,
) -> Result<(Vec<u8>, String), FetchError> {
    let mut current = policy::parsed(url, allowed)?;
    for hop in 0..=MAX_REDIRECTS {
        match transport.hop(current.clone(), limit).await? {
            Hop::Complete(bytes, mime) => return Ok((bytes, mime)),
            Hop::Redirect(_) if hop == MAX_REDIRECTS => break,
            Hop::Redirect(location) => current = policy::next(&current, &location, allowed)?,
        }
    }
    Err(FetchError {
        message: "跳转太多次".into(),
        ..Default::default()
    })
}

impl Http for HttpClient {
    async fn fetch_patiently(
        &self,
        url: &str,
        max_bytes: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        self.patient().fetch(url, max_bytes, allowed_hosts).await
    }
    async fn api(
        &self,
        method: &str,
        url: &str,
        payload: Option<&Value>,
        bearer: Option<&str>,
        timeout: f64,
    ) -> Result<(u16, Value), FetchError> {
        let method = match method {
            "GET" => Method::GET,
            "POST" => Method::POST,
            _ => return Err(FetchError::reject("不支持的 API 请求方法")),
        };
        let timeout = Duration::try_from_secs_f64(timeout)
            .ok()
            .filter(|dt| !dt.is_zero() && std::time::Instant::now().checked_add(*dt).is_some())
            .ok_or_else(|| FetchError::reject("API 超时时间不合法"))?;
        let url = Url::parse(url).map_err(|_| FetchError::reject("API 网址格式不对"))?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(FetchError::reject("API 网址格式不对"));
        }
        let mut req = self.api.request(method, url).timeout(timeout);
        if let Some(value) = payload {
            req = req.json(value);
        }
        if let Some(key) = bearer {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(|e| transport_error(&e, None))?;
        let status = resp.status().as_u16();
        let bytes = body(resp, API_MAX_BYTES).await?;
        Ok((status, decode(&bytes)))
    }
    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        // 同一笔时间预算覆盖连接池排队、DNS、全部跳转以及读取响应体。
        tokio::time::timeout(self.fetch_timeout, async {
            let _slot = self.slot().await?;
            download(self, url, max_bytes, allowed_hosts).await
        })
        .await
        .map_err(timed_out)?
    }
    async fn redirect_target(&self, url: &str) -> Result<Option<String>, FetchError> {
        let current = policy::parsed(url, None)?;
        tokio::time::timeout(self.fetch_timeout, async {
            let _slot = self.slot().await?;
            let resp = self.get(current.clone(), true).await?;
            redirect(&resp)?
                .map(|v| policy::next(&current, v, None).map(String::from))
                .transpose()
        })
        .await
        .map_err(timed_out)?
    }
}
