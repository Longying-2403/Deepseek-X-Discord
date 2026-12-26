//! 仅访问固定的 Discord REST v10 地址。请求体、令牌和交互 URL 均不进入错误或日志。
mod rate;
#[cfg(test)]
mod tests;

use rate::{Limits, Route};
use reqwest::{
    Client, Method, Response, StatusCode, Url,
    header::{AUTHORIZATION, HeaderValue},
    multipart::{Form, Part},
};
use serde_json::{Value, json};
use std::{fmt, sync::Arc, time::Duration};

const API: &str = "https://discord.com/api/v10";
const AGENT: &str = concat!(
    "DiscordBot (https://github.com/Longying-2403/Deepseek-X-Discord, ",
    env!("CARGO_PKG_VERSION"),
    ")"
);
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
/// 被限流的请求肯定没办，等到时间再发。没等到回执的只重发不会办两次的那几种。
const MAX_LIMITED: u32 = 5;
const MAX_UNCERTAIN: u32 = 2;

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

    /// 没有这个东西，或者不让它看。再问也是一样。
    pub(super) fn hidden(self) -> bool {
        matches!(self.status, Some(403 | 404))
    }

    /// 只是发得太快，等一会儿再来就行。
    pub(super) fn limited(self) -> bool {
        // 40003 是开私信开得太快。
        self.status == Some(429) || self.code == Some(40003)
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

/// 本次检查被拒绝时，是否仍能确定消息没有送达。429 不会消除更早的未知结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submission {
    Unsent,
    Uncertain,
}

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
        valid: impl Fn(Submission) -> bool,
    ) -> Result<Value, DiscordError> {
        if !valid(Submission::Unsent) {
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
        valid: impl Fn(Submission) -> bool,
    ) -> Result<Value, DiscordError> {
        if !valid(Submission::Unsent) {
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
        mut body: Option<Value>,
        file: Option<(&str, Vec<u8>)>,
        valid: impl Fn(Submission) -> bool,
    ) -> Result<Value, DiscordError> {
        if !valid(Submission::Unsent) {
            return Err(DiscordError::default());
        }
        let url = endpoint(path)?;
        #[cfg(test)]
        let url = match self.loopback {
            Some(addr) => Url::parse(&format!("http://{addr}/api/v10{path}")).unwrap(),
            None => url,
        };
        let route = Route::new(method.as_str(), path);
        if route.sends_message()
            && let Some(message) = body.as_mut().and_then(Value::as_object_mut)
        {
            // 每条消息带一个编号。没等到回执时用同一个编号重发，Discord 认得出是同一条，不会发两遍。
            let nonce = format!("{:016x}", rand::random::<u64>());
            message.insert("nonce".into(), nonce.into());
            message.insert("enforce_nonce".into(), true.into());
        }
        let repeatable =
            method != Method::POST || route.sends_message() || path == "/users/@me/channels";
        let (mut limited, mut uncertain) = (0, 0);
        loop {
            let mut request = self.client.request(method.clone(), url.clone());
            if route.authorized() {
                request = request.header(AUTHORIZATION, self.auth.clone());
            }
            request = match (&file, &body) {
                (Some((name, bytes)), body) => {
                    request.multipart(form(name, bytes.clone(), body.as_ref())?)
                }
                (None, Some(json)) => request.json(json),
                (None, None) => request,
            };
            // 每个路由单独排队。等待限流时可能收到撤回或换服，提交之前再核对一次。
            let slot = match self.limits.acquire(&route).await {
                Ok(slot) => slot,
                // 本地等不及限流也只能证明这一次没发，无法断定上一次没有送达。
                Err(_) if uncertain != 0 => return Err(DiscordError::default()),
                Err(error) => return Err(error),
            };
            let state = if uncertain == 0 {
                Submission::Unsent
            } else {
                Submission::Uncertain
            };
            if !valid(state) {
                return Err(DiscordError::default());
            }
            let (status, error) = match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    let headers = response.headers().clone();
                    let data = read_json(response).await;
                    self.limits
                        .observe(&route, status.as_u16(), &headers, data.as_ref())
                        .await;
                    let code = data.as_ref().and_then(|v| v["code"].as_u64());
                    if status.is_success()
                        && let Some(data) = data
                    {
                        return Ok(data);
                    }
                    let error = DiscordError {
                        status: Some(status.as_u16()),
                        code,
                    };
                    (Some(status), error)
                }
                Err(_) => (None, DiscordError::default()),
            };
            drop(slot);
            if status == Some(StatusCode::TOO_MANY_REQUESTS) && limited < MAX_LIMITED {
                limited += 1;
                continue;
            }
            let lost = status.is_none_or(|s| s.is_server_error());
            if !lost || !repeatable || uncertain >= MAX_UNCERTAIN {
                // 已经可能送达，后续拒绝不能让提醒回退到另一个收件位置。
                if uncertain != 0 && error.rejected() {
                    return Err(DiscordError::default());
                }
                return Err(error);
            }
            tokio::time::sleep(RETRY_AFTER * (1 + 2 * uncertain)).await;
            uncertain += 1;
        }
    }
}

const RETRY_AFTER: Duration = Duration::from_secs(1);

fn form(name: &str, bytes: Vec<u8>, body: Option<&Value>) -> Result<Form, DiscordError> {
    let part = Part::bytes(bytes)
        .file_name(name.to_owned())
        .mime_str("application/octet-stream")
        .map_err(|_| DiscordError::invalid())?;
    let body = body.cloned().unwrap_or_else(|| json!({}));
    Ok(Form::new()
        .text("payload_json", body.to_string())
        .part("files[0]", part))
}

impl Api for Rest {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        self.call_checked(method, path, body, |_| true).await
    }
    async fn call_checked(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        valid: impl Fn(Submission) -> bool,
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
        self.upload_checked(path, body, filename, bytes, |_| true)
            .await
    }
    async fn upload_checked(
        &self,
        path: &str,
        body: Value,
        filename: &str,
        bytes: Vec<u8>,
        valid: impl Fn(Submission) -> bool,
    ) -> Result<Value, DiscordError> {
        if filename.is_empty()
            || filename.len() > 255
            || filename
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | '"'))
        {
            return Err(DiscordError::invalid());
        }
        let file = Some((filename, bytes));
        self.execute(Method::POST, path, Some(body), file, valid)
            .await
    }
}
