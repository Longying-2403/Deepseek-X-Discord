//! 限流键只用路由模板和主要资源 ID，不能保存交互令牌、查询参数或用户消息。
use super::DiscordError;
use reqwest::header::HeaderMap;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    time::{Instant, sleep_until},
};

#[derive(Clone, PartialEq, Eq, Hash)]
struct Bucket {
    major: u64,
    name: String,
}

pub(super) struct Route {
    template: String,
    major: u64,
    auth: bool,
}

impl Route {
    pub(super) fn new(method: &str, path: &str) -> Self {
        let mut segments = path
            .split('?')
            .next()
            .unwrap_or_default()
            .trim_start_matches('/')
            .split('/');
        let head = segments.next().unwrap_or_default();
        let auth = !matches!(head, "interactions" | "webhooks");
        let mut template = format!("{method}/{head}");
        let major = match head {
            "webhooks" | "channels" | "guilds" | "interactions" => {
                segments.next().and_then(|s| s.parse().ok()).unwrap_or(0)
            }
            _ => 0,
        };
        if !auth {
            segments.next();
        }
        for segment in segments {
            template.push('/');
            if matches!(
                segment,
                "messages"
                    | "reactions"
                    | "typing"
                    | "members"
                    | "search"
                    | "guilds"
                    | "channels"
                    | "commands"
                    | "callback"
                    | "roles"
                    | "permissions"
                    | "@original"
                    | "@me"
            ) {
                template.push_str(segment);
            } else {
                template.push(':');
            }
        }
        Self {
            template,
            major,
            auth,
        }
    }
    pub(super) fn authorized(&self) -> bool {
        self.auth
    }
    pub(super) fn sends_message(&self) -> bool {
        self.template == "POST/channels/messages"
    }
    /// 发消息、加表情值得多等一会儿。交互确认和查询成员过几秒就没用了。
    fn patience(&self) -> Duration {
        let chat = self.auth && self.template.contains("/channels/messages");
        Duration::from_secs(if chat { 60 } else { 5 })
    }
    fn bucket(&self, s: &State) -> Bucket {
        Bucket {
            major: self.major,
            name: s
                .names
                .get(&self.template)
                .unwrap_or(&self.template)
                .clone(),
        }
    }
}

#[derive(Default)]
struct State {
    names: HashMap<String, String>,
    active: HashMap<Bucket, Weak<Mutex<()>>>,
    resets: HashMap<Bucket, Instant>,
    global: [Option<Instant>; 2],
}

#[derive(Default)]
pub(super) struct Limits(Mutex<State>);

impl Limits {
    /// 只让同一个桶里的请求排队，免得一个频道的附件阻塞其他频道和交互确认。
    pub(super) async fn acquire(&self, route: &Route) -> Result<OwnedMutexGuard<()>, DiscordError> {
        let lock = {
            let mut s = self.0.lock().await;
            let key = route.bucket(&s);
            if s.active.len() >= 128 {
                s.active.retain(|_, w| w.strong_count() > 0);
            }
            s.active
                .get(&key)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let lock = Arc::new(Mutex::new(()));
                    s.active.insert(key, Arc::downgrade(&lock));
                    lock
                })
        };
        let guard = lock.lock_owned().await;
        loop {
            let until = {
                let s = self.0.lock().await;
                let global = s.global[usize::from(route.auth)];
                global.max(s.resets.get(&route.bucket(&s)).copied())
            };
            let now = Instant::now();
            let Some(until) = until.filter(|end| *end > now) else {
                return Ok(guard);
            };
            // 长限流不能把早已过时的消息留在队列里，到期前的请求均本地拒绝。
            if until - now > route.patience() {
                return Err(DiscordError {
                    status: Some(429),
                    code: None,
                });
            }
            sleep_until(until).await;
        }
    }

    pub(super) async fn observe(
        &self,
        route: &Route,
        status: u16,
        headers: &HeaderMap,
        data: Option<&Value>,
    ) {
        let field = |key: &str| headers.get(key).and_then(|s| s.to_str().ok());
        let mut s = self.0.lock().await;
        if let Some(bucket) = field("x-ratelimit-bucket") {
            s.names.insert(route.template.clone(), bucket.to_owned());
        }
        // 40003 是开私信开得太快，不说要等多久。
        let flood = data.is_some_and(|v| v["code"] == 40003);
        if status != 429 && !flood && field("x-ratelimit-remaining") != Some("0") {
            return;
        }
        let global = status == 429
            && (field("x-ratelimit-global") == Some("true")
                || field("x-ratelimit-scope") == Some("global")
                || data.is_some_and(|v| v["global"] == true));
        let delay = data
            .and_then(|v| v["retry_after"].as_f64())
            .or_else(|| field("retry-after")?.parse().ok())
            .or_else(|| field("x-ratelimit-reset-after")?.parse().ok())
            .and_then(|n| Duration::try_from_secs_f64(n).ok())
            .unwrap_or(Duration::from_secs(1));
        let delay = delay.max(Duration::from_secs(if flood { 60 } else { 0 }));
        let now = Instant::now();
        let Some(until) = now.checked_add(delay) else {
            return;
        };
        if global {
            let pause = &mut s.global[usize::from(route.auth)];
            *pause = (*pause).max(Some(until));
        } else {
            let key = route.bucket(&s);
            s.resets.retain(|_, when| *when > now);
            s.resets
                .entry(key)
                .and_modify(|when| *when = (*when).max(until))
                .or_insert(until);
        }
    }
}
