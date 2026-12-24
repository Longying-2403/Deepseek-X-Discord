//! 仅访问固定的 Discord REST v10 地址。请求体、令牌和交互 URL 均不进入错误或日志。
mod rate;
#[cfg(test)]
mod tests;

use rate::{Limits, Route};
use reqwest::{
    Client, Method, Response, Url,
    header::{AUTHORIZATION, HeaderValue},
    multipart::{Form, Part},
};
use serde_json::Value;
use std::{fmt, sync::Arc, time::Duration};

const API: &str = "https://discord.com/api/v10";
const AGENT: &str = "DiscordBot (https://github.com/Longying-2403/Deepseek-X-Discord, 3.1.0)";
const MAX_RESPONSE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiscordError {
    pub status: Option<u16>,
    pub code: Option<u64>,
}

impl DiscordError {
    /// 仅明确未收下的消息可回退。断流、响应格式错误及 5xx 均可能发生在成功投递之后。
    pub fn rejected(self) -> bool {
        matches!(self.status, Some(400 | 401 | 403 | 404 | 413 | 429))
    }

    pub(super) fn invalid() -> Self {
        Self {
            status: Some(400),
            code: None,
        }
    }
}

impl fmt::Display for DiscordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Discord 请求失败")?;
        if let Some(status) = self.status {
            write!(f, "（HTTP {status}）")?;
        }
        if let Some(code) = self.code {
            write!(f, "（错误码 {code}）")?;
        }
        Ok(())
    }
}
impl std::error::Error for DiscordError {}

/// path 是相对 /api/v10 的路径，包含开头的斜杠。仅调用方持有原始网关事件和密钥。
#[allow(async_fn_in_trait)]
pub trait Api: Clone {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError>;
    async fn upload(
        &self,
        path: &str,
        body: Value,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<Value, DiscordError>;

    /// 适配器若还会排队，须在队列出口、实际提交请求之前重新核对授权。
    async fn call_checked(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        valid: impl Fn() -> bool,
    ) -> Result<Value, DiscordError> {
        if !valid() {
            return Err(DiscordError::default());
        }
        self.call(method, path, body).await
    }
    async fn upload_checked(
        &self,
        path: &str,
        body: Value,
        filename: &str,
        bytes: Vec<u8>,
        valid: impl Fn() -> bool,
    ) -> Result<Value, DiscordError> {
        if !valid() {
            return Err(DiscordError::default());
        }
        self.upload(path, body, filename, bytes).await
    }
}

#[derive(Clone)]
pub struct Rest {
    client: Client,
    auth: HeaderValue,
    limits: Arc<Limits>,
    #[cfg(test)]
    loopback: Option<std::net::SocketAddr>,
}

fn endpoint(path: &str) -> Result<Url, DiscordError> {
    let route = path.split('?').next().unwrap_or_default();
    let Some(head) = route.strip_prefix('/').and_then(|s| s.split('/').next()) else {
        return Err(DiscordError::invalid());
    };
    if !matches!(
        head,
        "channels"
            | "guilds"
            | "users"
            | "applications"
            | "gateway"
            | "oauth2"
            | "interactions"
            | "webhooks"
            | "stickers"
            | "voice"
    ) || path.len() > 8192
        || path
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '#'))
    {
        return Err(DiscordError::invalid());
    }
    let url = Url::parse(&format!("{API}{path}")).map_err(|_| DiscordError::invalid())?;
    // 路径规范化不能将本应携带 Bot 令牌的路由变成交互或 webhook。
    if url.path().strip_prefix("/api/v10") != Some(route) {
        return Err(DiscordError::invalid());
    }
    Ok(url)
}

async fn read_json(mut response: Response) -> Option<Value> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_RESPONSE - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        Some(Value::Null)
    } else {
        serde_json::from_slice(&bytes).ok()
    }
}

impl Rest {
    pub fn new(token: &str) -> Result<Self, DiscordError> {
        if token.is_empty() || token.bytes().any(|b| !b.is_ascii_graphic()) {
            return Err(DiscordError::invalid());
        }
        let mut auth =
            HeaderValue::from_str(&format!("Bot {token}")).map_err(|_| DiscordError::invalid())?;
        auth.set_sensitive(true);
        let client = Client::builder()
            .user_agent(AGENT)
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .no_proxy()
            .build()
            .map_err(|_| DiscordError::default())?;
        Ok(Self {
            client,
            auth,
            limits: Arc::default(),
            #[cfg(test)]
            loopback: None,
        })
    }

    async fn execute(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        file: Option<Form>,
        valid: impl Fn() -> bool,
    ) -> Result<Value, DiscordError> {
        if !valid() {
            return Err(DiscordError::default());
        }
        let url = endpoint(path)?;
        #[cfg(test)]
        let url = match self.loopback {
            Some(addr) => Url::parse(&format!("http://{addr}/api/v10{path}")).unwrap(),
            None => url,
        };
        let route = Route::new(method.as_str(), path);
        let mut request = self.client.request(method, url);
        if route.authorized() {
            request = request.header(AUTHORIZATION, self.auth.clone());
        }
        if let Some(form) = file {
            request = request.multipart(form);
        } else if let Some(json) = body {
            request = request.json(&json);
        }
        // 独立的路由排队。禁止对超时或拒绝的写入进行透明重放。
        let _slot = self.limits.acquire(&route).await?;
        // 等待限流时可能收到撤回或换服。提交后继续读取回执，不再取消请求。
        if !valid() {
            return Err(DiscordError::default());
        }
        let response = request.send().await.map_err(|_| DiscordError::default())?;
        let status = response.status();
        let headers = response.headers().clone();
        let data = read_json(response).await;
        self.limits
            .observe(&route, status.as_u16(), &headers, data.as_ref())
            .await;
        if status.is_success()
            && let Some(data) = data
        {
            return Ok(data);
        }
        Err(DiscordError {
            status: Some(status.as_u16()),
            code: data.as_ref().and_then(|v| v["code"].as_u64()),
        })
    }
}

impl Api for Rest {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        self.call_checked(method, path, body, || true).await
    }
    async fn call_checked(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        valid: impl Fn() -> bool,
    ) -> Result<Value, DiscordError> {
        let method = match method {
            "GET" => Method::GET,
            "POST" => Method::POST,
            "PUT" => Method::PUT,
            "PATCH" => Method::PATCH,
            "DELETE" => Method::DELETE,
            _ => return Err(DiscordError::invalid()),
        };
        self.execute(method, path, body, None, valid).await
    }
    async fn upload(
        &self,
        path: &str,
        body: Value,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<Value, DiscordError> {
        self.upload_checked(path, body, filename, bytes, || true)
            .await
    }
    async fn upload_checked(
        &self,
        path: &str,
        body: Value,
        filename: &str,
        bytes: Vec<u8>,
        valid: impl Fn() -> bool,
    ) -> Result<Value, DiscordError> {
        if filename.is_empty()
            || filename.len() > 255
            || filename
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | '"'))
        {
            return Err(DiscordError::invalid());
        }
        let part = Part::bytes(bytes)
            .file_name(filename.to_owned())
            .mime_str("application/octet-stream")
            .map_err(|_| DiscordError::invalid())?;
        let form = Form::new()
            .text("payload_json", body.to_string())
            .part("files[0]", part);
        self.execute(Method::POST, path, None, Some(form), valid)
            .await
    }
}
