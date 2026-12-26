//! 连上 bot，等它派活，把结果签好名报回去。断了就再连。
use crate::{
    actions::{Actions, Computer},
    config::{App, Config},
    log, signing,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{convert::Infallible, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout, timeout_at},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Error, Message, protocol::WebSocketConfig},
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 连接、打招呼、发一条消息，各等多久。
const ANSWER: Duration = Duration::from_secs(10);
/// 隔这么久问一次 bot 还在不在。NAS 重启、电脑睡醒以后，很快就知道要重连。
const PING: Duration = Duration::from_secs(20);
/// 这么久没有动静，就是断了。
const SILENCE: Duration = Duration::from_secs(50);
/// 连不上时隔多久再试，每次加倍。
const AGAIN: Duration = Duration::from_secs(2);
const AGAIN_AT_MOST: Duration = Duration::from_secs(60);
const MESSAGE_LIMIT: usize = 256 * 1024;
/// 结果最多说这么多字，再长 bot 不收。
const TEXT_LIMIT: usize = 300;

/// 按顺序试 servers 里的地址，比如家里的、ZeroTier 的，连上一个就用它。
pub async fn serve<C: Computer>(config: &Config, actions: Arc<Actions<C>>) -> Infallible {
    let mut pause = AGAIN;
    let mut told = vec![String::new(); config.servers.len()];
    loop {
        for (url, told) in config.servers.iter().zip(&mut told) {
            match greet(url, config).await {
                Ok((socket, nonce)) => {
                    log::write(&format!("连上了 {url}"));
                    (pause, *told) = (AGAIN, String::new());
                    work(socket, &nonce, config, &actions).await;
                    log::write(&format!("和 {url} 断开了"));
                }
                // 每次都一样就不重复说
                Err(why) if *told == why => (),
                Err(why) => {
                    log::write(&format!("{url} {why}"));
                    *told = why;
                }
            }
        }
        sleep(pause).await;
        pause = longer(pause);
    }
}

fn longer(pause: Duration) -> Duration {
    (pause * 2).min(AGAIN_AT_MOST)
}

async fn greet(url: &str, config: &Config) -> Result<(Socket, String), String> {
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MESSAGE_LIMIT))
        .max_frame_size(Some(MESSAGE_LIMIT));
    let connecting = connect_async_with_config(url, Some(limits), true);
    let (mut socket, _) = timeout(ANSWER, connecting)
        .await
        .map_err(|_| "连不上：没有回应")?
        .map_err(|e| match e {
            Error::Io(e) => format!("连不上：{e}"),
            e => format!("连不上：{e}"),
        })?;
    let hello = read(&mut socket)
        .await
        .ok_or("连上了，但是没有打招呼，不像是 bot")?;
    let nonce = hello["nonce"]
        .as_str()
        .ok_or("打的招呼看不懂，不像是 bot")?;
    let apps: Vec<_> = config
        .apps
        .iter()
        .map(|(key, app)| introduce(key, app))
        .collect();
    let own = signing::random().ok_or("生成不了随机数")?;
    let mac = signing::sign(&config.key, &signing::auth(nonce));
    let auth = json!({"type": "auth", "mac": mac, "nonce": own, "apps": apps}).to_string();
    send(&mut socket, Message::text(auth.clone())).await;
    let ready = read(&mut socket)
        .await
        .ok_or("不认这个 token，和 NAS 上的 DESKTOP_TOKEN 不一样？")?;
    if !signing::verified(&config.key, &signing::ready(&auth), &ready["mac"]) {
        return Err("没有证明自己是 bot，不理它。bot 还是旧版的话，要先更新".into());
    }
    Ok((socket, nonce.to_owned()))
}

/// bot 只知道程序叫什么。路径、参数和进程名都不告诉它。
fn introduce(key: &str, app: &App) -> Value {
    json!({"key": key, "name": app.name, "aliases": app.aliases})
}

async fn read(socket: &mut Socket) -> Option<Value> {
    match timeout(ANSWER, socket.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str(&text).ok(),
        _ => None,
    }
}

async fn send(socket: &mut Socket, message: Message) -> bool {
    matches!(timeout(ANSWER, socket.send(message)).await, Ok(Ok(())))
}

/// 一直到断开。
async fn work<C: Computer>(
    mut socket: Socket,
    nonce: &str,
    config: &Config,
    actions: &Arc<Actions<C>>,
) {
    let mut last = 0;
    let mut jobs = JoinSet::new();
    let mut pings = interval(PING);
    pings.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            _ = pings.tick() => {
                if !send(&mut socket, Message::Ping("在吗".into())).await {
                    return;
                }
            }
            message = timeout_at(heard + SILENCE, socket.next()) => {
                let Ok(Some(Ok(message))) = message else { return };
                heard = Instant::now();
                let Message::Text(text) = message else { continue };
                let Ok(data) = serde_json::from_str::<Value>(&text) else { continue };
                let (Some(id), Some(op), Some(target)) =
                    (data["id"].as_u64(), data["op"].as_str(), data["target"].as_str())
                else {
                    continue;
                };
                let body = signing::run(nonce, id, op, target);
                // 编号只会变大：录下来的指令不能再用一次
                if data["type"] != "run"
                    || id <= last
                    || !signing::verified(&config.key, &body, &data["mac"])
                {
                    log::write("收到一条签名不对或者重复的指令，不办");
                    continue;
                }
                last = id;
                let (actions, op, target) = (actions.clone(), op.to_owned(), target.to_owned());
                // 打开程序可能要等，比如在问要不要给权限。别的照常收
                jobs.spawn_blocking(move || {
                    let (ok, text) = actions.run(&op, &target);
                    (id, ok, text.chars().take(TEXT_LIMIT).collect::<String>())
                });
            }
            Some(Ok((id, ok, text))) = jobs.join_next() => {
                let mac = signing::sign(&config.key, &signing::result(nonce, id, ok, &text));
                let result = json!({"type": "result", "id": id, "ok": ok, "text": text, "mac": mac});
                if !send(&mut socket, Message::text(result.to_string())).await {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
