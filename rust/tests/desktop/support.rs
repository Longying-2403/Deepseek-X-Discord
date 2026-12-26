//! 全部连接只走回环地址。模拟小程序只回报结果，不执行任何桌面动作。
use dsbot::desktop::Hub;
use futures_util::{SinkExt, StreamExt};
use ring::hmac;
use serde_json::{Value, json};
use std::{fmt::Write, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

pub const TOKEN: &str = "tttttttttttttttttttttttttttttttt";
const LIMIT: Duration = Duration::from_secs(5);
pub type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub fn sign(value: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, TOKEN.as_bytes());
    let mut hex = String::new();
    for byte in hmac::sign(&key, value.as_bytes()).as_ref() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

pub struct Server {
    pub hub: Hub,
    pub url: String,
    pub server: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Server {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/desktop", listener.local_addr().unwrap());
        let hub = Hub::new(TOKEN);
        let h = hub.clone();
        let server = tokio::spawn(async move { h.serve(listener).await.unwrap() });
        Self { hub, url, server }
    }
    pub async fn handshake(&self) -> (Client, String) {
        let (mut ws, _) = connect_async(&self.url).await.unwrap();
        let hello = read(&mut ws).await;
        assert_eq!(hello["type"], "hello");
        let nonce = hello["nonce"].as_str().unwrap();
        assert_eq!(nonce.len(), 32);
        (ws, nonce.into())
    }
    pub async fn connect(&self, apps: Value) -> (Client, String) {
        let (mut ws, nonce) = self.handshake().await;
        let mac = sign(&format!("auth\n{nonce}"));
        let auth = json!({"type":"auth","mac":mac,"nonce":"小程序出的","apps":apps});
        write(&mut ws, auth.clone()).await;
        // bot 也要证明自己，签的是刚才那一整段
        let ready = json!({"type":"ready","mac":sign(&format!("ready\n{auth}"))});
        assert_eq!(read(&mut ws).await, ready);
        assert!(self.hub.online());
        (ws, nonce)
    }
}

pub async fn read(ws: &mut Client) -> Value {
    let msg = timeout(LIMIT, ws.next()).await.unwrap().unwrap().unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}
pub async fn write(ws: &mut Client, msg: Value) {
    ws.send(Message::text(msg.to_string())).await.unwrap()
}
pub fn reply(nonce: &str, id: u64, ok: bool, text: &str) -> Value {
    let word = if ok { "True" } else { "False" };
    json!({"type":"result","id":id,"ok":ok,"text":text,"mac":sign(&format!("result\n{nonce}\n{id}\n{word}\n{text}"))})
}
