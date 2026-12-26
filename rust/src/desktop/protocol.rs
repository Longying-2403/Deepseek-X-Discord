//! 和桌面小程序（desktop_agent）说话：hello、auth、ready、run、result。
use super::{App, Hub, Job, RECONNECTED, Reply, Session, signing};
use futures_util::{SinkExt, StreamExt};
use ring::hmac;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::{Instant, interval_at, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        protocol::WebSocketConfig,
    },
};

type Socket = WebSocketStream<TcpStream>;
const MESSAGE_LIMIT: usize = 256 * 1024;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const PING: Duration = Duration::from_secs(30);

fn signed_command(key: &hmac::Key, nonce: &str, id: u64, op: &str, target: &str) -> Message {
    let mac = signing::sign(key, &signing::run(nonce, id, op, target));
    Message::text(json!({"type":"run","op":op,"target":target,"id":id,"mac":mac}).to_string())
}

fn result(key: &hmac::Key, nonce: &str, id: u64, data: &Value) -> Option<Reply> {
    if data["type"] != "result" || data["id"].as_u64() != Some(id) {
        return None;
    }
    let ok = data["ok"].as_bool()?;
    let text = data["text"].as_str()?;
    if text.chars().count() > 300 {
        return None;
    }
    let body = signing::result(nonce, id, ok, text);
    signing::verified(key, &body, &data["mac"]).then(|| (ok, text.into()))
}

#[allow(clippy::result_large_err)] // tungstenite 的升级回调要求直接返回 HTTP 响应。
fn desktop_only(req: &Request, ok: Response) -> Result<Response, ErrorResponse> {
    if req.uri().path() == "/desktop" && req.uri().query().is_none() {
        Ok(ok)
    } else {
        let mut err = ErrorResponse::new(None);
        *err.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::NOT_FOUND;
        Err(err)
    }
}

/// 对上了签名，返回这次连接的 nonce、登记的程序和要回的 ready。
async fn authenticate(
    tcp: TcpStream,
    key: &hmac::Key,
) -> Option<(Socket, String, Vec<App>, Message)> {
    let config = WebSocketConfig::default()
        .read_buffer_size(8192)
        .write_buffer_size(8192)
        .max_message_size(Some(MESSAGE_LIMIT))
        .max_frame_size(Some(MESSAGE_LIMIT));
    let mut socket = accept_hdr_async_with_config(tcp, desktop_only, Some(config))
        .await
        .ok()?;
    let nonce = signing::random()?;
    socket
        .send(Message::text(
            json!({"type":"hello","nonce":nonce}).to_string(),
        ))
        .await
        .ok()?;
    let Message::Text(raw) = socket.next().await?.ok()? else {
        return None;
    };
    let data: Value = serde_json::from_str(&raw).ok()?;
    if data["type"] != "auth" || !signing::verified(key, &signing::auth(&nonce), &data["mac"]) {
        let _ = socket.close(None).await;
        return None;
    }
    let apps = data["apps"]
        .as_array()
        .into_iter()
        .flatten()
        .take(100)
        .filter_map(App::parse)
        .collect();
    // 最早的 Python 小程序不看这个签名，照样能连
    let mac = signing::sign(key, &signing::ready(&raw));
    let ready = Message::text(json!({"type":"ready","mac":mac}).to_string());
    Some((socket, nonce, apps, ready))
}

async fn send(socket: &mut Socket, msg: Message) -> bool {
    matches!(timeout(AUTH_TIMEOUT, socket.send(msg)).await, Ok(Ok(())))
}

impl Hub {
    pub(super) async fn connection(&self, tcp: TcpStream, key: &hmac::Key) {
        let greeted = timeout(AUTH_TIMEOUT, authenticate(tcp, key)).await;
        let Ok(Some((mut ws, nonce, apps, ready))) = greeted else {
            return;
        };
        let (commands, mut inbox) = mpsc::channel::<Job>(1);
        let (close, mut replaced) = oneshot::channel();
        {
            let mut state = self.0.state.lock().unwrap();
            state.session = Some(Session {
                commands,
                _close: close,
            });
            state.apps = apps;
        }
        if !send(&mut ws, ready).await {
            return;
        }
        let mut waiting: Option<(u64, oneshot::Sender<Reply>)> = None;
        let mut heartbeat = interval_at(Instant::now() + PING, PING);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ping_pending = false;
        loop {
            tokio::select! {
                biased;
                _ = &mut replaced => {
                    if let Some((_, reply)) = waiting.take() {
                        let _ = reply.send((false, RECONNECTED.into()));
                    }
                    break;
                }
                _ = heartbeat.tick() => {
                    if ping_pending || !send(&mut ws, Message::Ping(Default::default())).await {
                        return;
                    }
                    ping_pending = true;
                }
                job = inbox.recv() => {
                    let Some(job) = job else { break };
                    if job.done.is_closed() { continue }
                    let id = {
                        let mut state = self.0.state.lock().unwrap();
                        let Some(id) = state.last_id.checked_add(1) else { return };
                        state.last_id = id;
                        id
                    };
                    if !send(&mut ws, signed_command(key, &nonce, id, &job.op, &job.target)).await {
                        return;
                    }
                    waiting = Some((id, job.done));
                }
                msg = ws.next() => {
                    match msg {
                        Some(Ok(Message::Text(raw))) => {
                            if let Some((id, _)) = &waiting
                                && let Ok(data) = serde_json::from_str::<Value>(&raw)
                                && let Some(reply) = result(key, &nonce, *id, &data)
                                && let Some((_, done)) = waiting.take() {
                                let _ = done.send(reply);
                            }
                        }
                        Some(Ok(Message::Pong(_))) => ping_pending = false,
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }
        drop(inbox);
        drop(waiting);
        let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_signed_result_counts() {
        let key = signing::key(&"t".repeat(32)).unwrap();
        let mac = signing::sign(&key, &signing::result("n", 1, true, "已打开"));
        let reply = json!({"type":"result","id":1,"ok":true,"text":"已打开","mac":mac});
        assert_eq!(result(&key, "n", 1, &reply), Some((true, "已打开".into())));
        assert!(result(&key, "n", 2, &reply).is_none());
        for (field, value) in [
            ("type", json!("run")),
            ("ok", json!("True")),
            ("ok", json!(false)),
            ("text", json!("没打开")),
            ("mac", json!(null)),
        ] {
            let mut invalid = reply.clone();
            invalid[field] = value;
            assert!(result(&key, "n", 1, &invalid).is_none(), "{field}");
        }
    }
}
