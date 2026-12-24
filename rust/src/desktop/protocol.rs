//! 与 desktop_agent/agent.py 的 hello/auth、run/result 协议互通。
use super::{App, Hub, Job, RECONNECTED, Reply, Session};
use futures_util::{SinkExt, StreamExt};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{Value, json};
use std::{fmt::Write, time::Duration};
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

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(text, "{b:02x}").unwrap();
    }
    text
}

fn verified(key: &hmac::Key, body: &str, mac: &Value) -> bool {
    let Some(s) = mac
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f')))
    else {
        return false;
    };
    let mut bytes = [0u8; 32];
    for (byte, at) in bytes.iter_mut().zip((0..64).step_by(2)) {
        let Ok(b) = u8::from_str_radix(&s[at..at + 2], 16) else {
            return false;
        };
        *byte = b;
    }
    hmac::verify(key, body.as_bytes(), &bytes).is_ok()
}

fn signed_command(key: &hmac::Key, nonce: &str, id: u64, op: &str, target: &str) -> Message {
    let body = format!("run\n{nonce}\n{id}\n{op}\n{target}");
    let mac = hex(hmac::sign(key, body.as_bytes()).as_ref());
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
    // Python 的 str(bool) 使用首字母大写，不能直接使用 JSON 里的布尔值文本。
    let word = if ok { "True" } else { "False" };
    let body = format!("result\n{nonce}\n{id}\n{word}\n{text}");
    verified(key, &body, &data["mac"]).then(|| (ok, text.into()))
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

async fn authenticate(tcp: TcpStream, key: &hmac::Key) -> Option<(Socket, String, Vec<App>)> {
    let config = WebSocketConfig::default()
        .read_buffer_size(8192)
        .write_buffer_size(8192)
        .max_message_size(Some(MESSAGE_LIMIT))
        .max_frame_size(Some(MESSAGE_LIMIT));
    let mut socket = accept_hdr_async_with_config(tcp, desktop_only, Some(config))
        .await
        .ok()?;
    let mut random = [0; 16];
    SystemRandom::new().fill(&mut random).ok()?;
    let nonce = hex(&random);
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
    if data["type"] != "auth" || !verified(key, &format!("auth\n{nonce}"), &data["mac"]) {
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
    Some((socket, nonce, apps))
}

async fn send(socket: &mut Socket, msg: Message) -> bool {
    matches!(timeout(AUTH_TIMEOUT, socket.send(msg)).await, Ok(Ok(())))
}

impl Hub {
    pub(super) async fn connection(&self, tcp: TcpStream, key: &hmac::Key) {
        let Ok(Some((mut ws, nonce, apps))) = timeout(AUTH_TIMEOUT, authenticate(tcp, key)).await
        else {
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
        if !send(&mut ws, Message::text(r#"{"type":"ready"}"#)).await {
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
    fn signatures_match_python_agent() {
        // 由 desktop_agent.agent.sign 生成的虚构协议样例。
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[b't'; 32]);
        assert!(verified(
            &key,
            "auth\nhello",
            &json!("8f734e702fde3e018437cdce41845fed0f76e472603f8d214b4b6e01ca33ef3d")
        ));
        let request = signed_command(&key, "n", 1, "open", "steam");
        let data: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
        assert_eq!(
            data["mac"],
            "f0a4d372663e2d53b71913b4cb508b332ed83a74e54c9e0cc7fbc44356cc07dd"
        );
        let reply = json!({"type":"result","id":1,"ok":true,"text":"已打开","mac":"867b5c9317d84de888835635d8269ee1e57cee2739cb34b3cacd6f2d3fa37097"});
        assert_eq!(result(&key, "n", 1, &reply), Some((true, "已打开".into())));
        let mut invalid = reply;
        invalid["ok"] = json!("True");
        assert!(result(&key, "n", 1, &invalid).is_none());
        for mac in [
            json!(null),
            json!("非".repeat(32)),
            json!("A".repeat(64)),
            json!("+".repeat(64)),
        ] {
            assert!(!verified(&key, "auth\nhello", &mac));
        }
    }
}
