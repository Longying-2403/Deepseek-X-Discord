//! 桌面小程序主动连接的 WebSocket 服务。引擎验证主人当轮私信，
//! 此处只转发白名单内的操作，程序路径与参数始终留在小程序端。
mod protocol;

use crate::textutil::is_space;
use caseless::Caseless;
use futures_util::{StreamExt, stream::FuturesUnordered};
use ring::hmac;
use serde_json::Value;
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::timeout,
};
use url::Url;

const RUN_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CONNECTIONS: usize = 16;
const OFFLINE: &str = "电脑现在不在线（关机了，或者小程序没开）";
const RECONNECTED: &str = "电脑那边重新连上了，刚才那件事没做完";
type Reply = (bool, String);

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|&c| !is_space(c))
        .default_case_fold()
        .collect()
}

/// 允许“打开 Steam 吧”和“打开Steam吧”，但不能从 SteamDeck 中取出 Steam。
fn contains_form(text: &[char], form: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let Some(first) = form.chars().next() else {
        return false;
    };
    let last = form.chars().next_back().unwrap();
    text.iter().enumerate().any(|(i, &c)| {
        if c != first || word(first) && i > 0 && word(text[i - 1]) {
            return false;
        }
        let mut rest = text[i + 1..].iter().copied().peekable();
        for expected in form.chars().skip(1) {
            while rest.next_if(|&c| is_space(c)).is_some() {}
            if rest.next() != Some(expected) {
                return false;
            }
        }
        !word(last) || !rest.next().is_some_and(word)
    })
}

struct App {
    key: String,
    name: String,
    forms: Vec<String>,
}

impl App {
    fn parse(item: &Value) -> Option<Self> {
        let key = item["key"].as_str()?;
        // 截短后可能指向另一个程序，超长的 key 不可执行。
        if key.chars().count() > 40
            || key.chars().any(char::is_control)
            || normalize(key).is_empty()
        {
            return None;
        }
        let name: String = item["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(key)
            .chars()
            .take(40)
            .filter(|c| !c.is_control())
            .collect();
        let mut forms = vec![normalize(key), normalize(&name)];
        forms.extend(
            item["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(10)
                .map(|s| normalize(&s.chars().take(40).collect::<String>())),
        );
        Some(Self {
            key: key.to_owned(),
            name,
            forms,
        })
    }
}

fn valid_url(target: &str) -> bool {
    if target.len() > 8192 {
        return false;
    }
    let Some((scheme, _)) = target.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && !target
            .chars()
            .any(|c| is_space(c) || c.is_control() || c == '\\')
        && Url::parse(target).is_ok_and(|u| u.host().is_some())
}

struct Job {
    op: String,
    target: String,
    done: oneshot::Sender<Reply>,
}

struct Session {
    commands: mpsc::Sender<Job>,
    // 换机时关闭旧连接，即使有旧的 run() 仍持有该连接的发送端。
    _close: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    apps: Vec<App>,
    session: Option<Session>,
    last_id: u64,
}

struct Shared {
    key: Option<hmac::Key>,
    state: Mutex<State>,
    serial: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct Hub(Arc<Shared>);

impl Hub {
    pub fn new(token: &str) -> Self {
        let token = token.trim_matches(is_space);
        let key = (token.chars().count() >= 16)
            .then(|| hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes()));
        Self(Arc::new(Shared {
            key,
            state: Mutex::default(),
            serial: tokio::sync::Mutex::new(()),
        }))
    }

    /// 所有连接都随 serve 一起释放。取消服务不会遗留可接单的后台任务。
    pub async fn serve(&self, listener: TcpListener) -> io::Result<()> {
        let key = self.0.key.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "桌面密钥至少需要 16 个字符")
        })?;
        let mut clients = FuturesUnordered::new();
        loop {
            tokio::select! {
                result = listener.accept(), if clients.len() < MAX_CONNECTIONS => match result {
                    Ok((tcp, _)) => clients.push(self.connection(tcp, key)),
                    // 对方半途断开、文件句柄一时用完：歇一下接着等，不能带着整个 bot 退出。
                    Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
                },
                Some(_) = clients.next(), if !clients.is_empty() => {}
            }
        }
    }

    pub fn online(&self) -> bool {
        self.0
            .state
            .lock()
            .unwrap()
            .session
            .as_ref()
            .is_some_and(|s| !s.commands.is_closed())
    }

    /// 断开后仍保留上次认证通过的显示名，避免系统提示词频繁变化。
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .0
            .state
            .lock()
            .unwrap()
            .apps
            .iter()
            .map(|a| a.name.clone())
            .collect();
        names.sort_by_cached_key(|name| {
            (
                name.chars().default_case_fold().collect::<String>(),
                name.clone(),
            )
        });
        names.dedup();
        names
    }

    /// 优先精确匹配。部分匹配时必须只有一个候选。
    pub fn resolve(&self, wanted: &str) -> Option<String> {
        self.resolve_app(wanted, true)
    }

    /// 实际授权只接受唯一的完整名称、程序键或别名。
    pub(crate) fn resolve_exact(&self, wanted: &str) -> Option<String> {
        self.resolve_app(wanted, false)
    }

    fn resolve_app(&self, wanted: &str, partial: bool) -> Option<String> {
        let wanted = normalize(wanted);
        if wanted.is_empty() {
            return None;
        }
        let state = self.0.state.lock().unwrap();
        let mut exact = state.apps.iter().filter(|a| a.forms.contains(&wanted));
        if let Some(app) = exact.next() {
            return exact.next().is_none().then(|| app.key.clone());
        }
        if !partial {
            return None;
        }
        let mut partial = state.apps.iter().filter(|a| {
            a.forms
                .iter()
                .any(|f| f.chars().count() >= 2 && (f.contains(&wanted) || wanted.contains(f)))
        });
        let app = partial.next()?;
        partial.next().is_none().then(|| app.key.clone())
    }

    /// 模型解析出的名称不能代替主人原文中的授权。重名的别名不算明确指定。
    pub fn mentioned(&self, key: &str, text: &str) -> bool {
        let text: Vec<_> = text.chars().default_case_fold().collect();
        let state = self.0.state.lock().unwrap();
        let Some(app) = state.apps.iter().find(|a| a.key == key) else {
            return false;
        };
        app.forms.iter().any(|form| {
            contains_form(&text, form)
                && !state
                    .apps
                    .iter()
                    .any(|a| a.key != key && a.forms.contains(form))
        })
    }

    /// 开关操作只允许 resolve 返回的完整 key。等待期间换机也不会把旧指令转交新连接。
    pub async fn run(&self, op: &str, target: &str) -> Reply {
        self.run_if(op, target, || true).await
    }

    /// 排队期间主人可能已撤回原消息或关闭操作权限，发给连接之前再核对一次。
    pub async fn run_if(&self, op: &str, target: &str, valid: impl FnOnce() -> bool) -> Reply {
        match op {
            "url" if !valid_url(target) => return (false, "只打开 http / https 网址".into()),
            "open" | "close" | "url" => {}
            _ => return (false, "不认识的操作".into()),
        }
        let commands = {
            let state = self.0.state.lock().unwrap();
            let Some(session) = state.session.as_ref().filter(|s| !s.commands.is_closed()) else {
                return (false, OFFLINE.into());
            };
            if op != "url" {
                let key = normalize(target);
                let mut matched = state.apps.iter().filter(|a| a.forms.contains(&key));
                if matched.next().is_none_or(|a| a.key != target) || matched.next().is_some() {
                    return (false, "没有找到唯一的白名单程序".into());
                }
            }
            session.commands.clone()
        };
        let _turn = self.0.serial.lock().await;
        let (done, reply) = oneshot::channel();
        let job = Job {
            op: op.into(),
            target: target.into(),
            done,
        };
        match timeout(RUN_TIMEOUT, async {
            let slot = commands.reserve().await.ok()?;
            if !valid() {
                return Some((false, "本轮授权已失效".into()));
            }
            slot.send(job);
            reply.await.ok()
        })
        .await
        {
            Ok(Some(result)) => result,
            Ok(None) => (false, "电脑断开了，没收到结果".into()),
            Err(_) => (false, "电脑那边一直没回，不知道办成了没有".into()),
        }
    }
}
