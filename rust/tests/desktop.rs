//! 全部连接只走回环地址。模拟小程序只回报结果，不执行任何桌面动作。
#[path = "desktop/support.rs"]
mod support;
use dsbot::desktop::Hub;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::time::Duration;
use support::{Client, Server, read, reply, sign, write};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};
const LIMIT: Duration = Duration::from_secs(5);

impl Server {
    fn run(&self, op: &'static str, target: &'static str) -> JoinHandle<(bool, String)> {
        let hub = self.hub.clone();
        tokio::spawn(async move { hub.run(op, target).await })
    }
}

async fn closed(ws: &mut Client) {
    assert!(matches!(
        timeout(LIMIT, ws.next()).await.unwrap(),
        None | Some(Err(_)) | Some(Ok(Message::Close(_)))
    ));
}

#[tokio::test]
async fn path_size_token_and_challenge_are_checked_before_replacing_agent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    assert!(Hub::new("too short").serve(listener).await.is_err());
    let server = Server::start().await;
    assert!(
        connect_async(server.url.replace("/desktop", "/elsewhere"))
            .await
            .is_err()
    );
    let hub = &server.hub;
    assert!(!hub.online());
    assert!(hub.run("open", "steam").await.1.contains("不在线"));
    let (_existing, nonce) = server.connect(json!([{"key":"a","name":"保留"}])).await;
    let (mut stale, new_nonce) = server.handshake().await;
    assert_ne!(nonce, new_nonce);
    write(
        &mut stale,
        json!({"type":"auth","mac":sign(&format!("auth\n{nonce}"))}),
    )
    .await;
    closed(&mut stale).await;
    let (mut large, _) = server.handshake().await;
    let _ = large.send(Message::text("x".repeat(256 * 1024 + 1))).await;
    closed(&mut large).await;
    assert!(hub.online());
    assert_eq!(hub.names(), ["保留"]);
}

#[tokio::test]
async fn whitelist_and_http_restrictions_hold_at_dispatch() {
    let server = Server::start().await;
    let (mut ws, nonce) = server
        .connect(json!([
            {"key":"steam","name":"Steam","aliases":["蒸汽","启动器"]},
            {"key":"chat","name":"Chat App","aliases":["通讯","启动器"]},
            {"key":"streets","name":"Straße"},
            {"key":"a".repeat(41),"name":"超长不能截短"},
            {"key":"bad\nkey"}
        ]))
        .await;
    let hub = &server.hub;
    assert_eq!(hub.names(), ["Chat App", "Steam", "Straße"]);
    assert_eq!(hub.resolve("开一下蒸汽").as_deref(), Some("steam"));
    assert_eq!(hub.resolve("STR ASSE").as_deref(), Some("streets"));
    assert_eq!(hub.resolve("CHAT").as_deref(), Some("chat"));
    assert_eq!(hub.resolve("启动器"), None);
    assert_eq!(hub.resolve("st"), None);
    assert_eq!(hub.resolve(""), None);
    assert!(hub.mentioned("steam", "给我打开sTeAm吧"));
    assert!(hub.mentioned("steam", "打开蒸 汽"));
    assert!(hub.mentioned("chat", "open Chat App"));
    assert!(hub.mentioned("streets", "打开STRASSE"));
    for text in [
        "打开SteamDeck",
        "open xSteam",
        "open steam_1",
        "请开启动器",
        "打开 ste",
    ] {
        assert!(!hub.mentioned("steam", text));
    }
    assert!(!hub.mentioned("not-listed", "打开 not-listed"));
    for (op, target) in [
        ("open", "cmd"),
        ("close", "C:\\Windows\\cmd.exe"),
        ("shell", "steam"),
        ("url", "file:///not-valid"),
        ("url", "javascript:alert(1)"),
        ("url", "https://x/a\nb"),
        ("url", "http://"),
        ("url", "http://something/ x"),
    ] {
        assert!(!hub.run(op, target).await.0);
    }
    let job = server.run("url", "https://example.com/?a=1");
    let sent = read(&mut ws).await;
    assert_eq!(sent["id"], 1);
    assert_eq!(sent["op"], "url");
    assert_eq!(
        sent["mac"],
        sign(&format!("run\n{nonce}\n1\nurl\nhttps://example.com/?a=1"))
    );
    write(&mut ws, reply(&nonce, 1, true, "完成")).await;
    assert_eq!(
        timeout(LIMIT, job).await.unwrap().unwrap(),
        (true, "完成".into())
    );
}

#[tokio::test]
async fn commands_are_serial_and_only_the_current_signed_result_is_accepted() {
    let server = Server::start().await;
    let (mut ws, nonce) = server.connect(json!([{"key":"steam"}])).await;
    let first = server.run("open", "steam");
    assert_eq!(
        read(&mut ws).await["mac"],
        sign(&format!("run\n{nonce}\n1\nopen\nsteam"))
    );
    let second = server.run("close", "steam");
    let mut tampered = reply(&nonce, 1, true, "原始");
    tampered["text"] = "被改过".into();
    write(&mut ws, tampered).await;
    write(&mut ws, reply(&nonce, 1, true, &"过".repeat(301))).await;
    write(&mut ws, reply("过期", 1, true, "错误会话")).await;
    write(&mut ws, reply(&nonce, 2, true, "未发出")).await;
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
    let good = reply(&nonce, 1, true, "成功");
    write(&mut ws, good.clone()).await;
    assert_eq!(
        timeout(LIMIT, first).await.unwrap().unwrap(),
        (true, "成功".into())
    );
    let second_request = read(&mut ws).await;
    assert_eq!(second_request["id"], 2);
    assert_eq!(second_request["op"], "close");
    write(&mut ws, good).await; // 上一条的签名仍合法，但重复回执不能完成下一条指令。
    write(&mut ws, reply(&nonce, 2, false, "没有登记进程名")).await;
    assert_eq!(
        timeout(LIMIT, second).await.unwrap().unwrap(),
        (false, "没有登记进程名".into())
    );
}

#[tokio::test]
async fn reconnect_disconnect_and_shutdown_never_redeliver_actions() {
    let server = Server::start().await;
    let (mut old, _) = server.connect(json!([{"key":"a"}])).await;
    let pending = server.run("open", "a");
    assert_eq!(read(&mut old).await["id"], 1);
    let (mut new, _) = server.connect(json!([{"key":"b"}])).await;
    closed(&mut old).await;
    assert!(!timeout(LIMIT, pending).await.unwrap().unwrap().0);
    assert!(!server.hub.run("open", "a").await.0);
    let pending = server.run("open", "b");
    let msg = read(&mut new).await;
    assert_eq!(msg["id"], 2);
    assert_eq!(msg["target"], "b");
    new.close(None).await.unwrap();
    assert!(!timeout(LIMIT, pending).await.unwrap().unwrap().0);
    assert!(!server.hub.online());
    assert_eq!(server.hub.names(), ["b"]);
    let (mut active, _) = server.connect(json!([{"key":"c"}])).await;
    let pending = server.run("close", "c");
    assert_eq!(read(&mut active).await["id"], 3);
    server.server.abort();
    assert!(!timeout(LIMIT, pending).await.unwrap().unwrap().0);
    assert!(!server.hub.online());
}

#[tokio::test]
async fn authorization_is_rechecked_after_waiting_for_the_previous_action() {
    let server = Server::start().await;
    let (mut ws, nonce) = server.connect(json!([{"key":"demo"}])).await;
    let first = server.run("open", "demo");
    assert_eq!(read(&mut ws).await["id"], 1);
    let current = std::cell::Cell::new(true);
    let pending = server.hub.run_if("close", "demo", || current.get());
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    current.set(false);
    write(&mut ws, reply(&nonce, 1, true, "完成")).await;
    assert!(timeout(LIMIT, first).await.unwrap().unwrap().0);
    assert_eq!(pending.await, (false, "本轮授权已失效".into()));
    assert!(timeout(Duration::from_millis(50), ws.next()).await.is_err());
}

#[tokio::test]
async fn cancelled_request_ignores_late_result_and_keeps_session() {
    let server = Server::start().await;
    let (mut ws, nonce) = server.connect(json!([{"key":"test"}])).await;
    let first = server.run("open", "test");
    assert_eq!(read(&mut ws).await["id"], 1);
    first.abort();
    let _ = first.await;
    let last = server.run("close", "test");
    assert_eq!(read(&mut ws).await["id"], 2);
    write(&mut ws, reply(&nonce, 1, true, "迟到的回执")).await;
    write(&mut ws, reply(&nonce, 2, true, "第二次完成")).await;
    assert_eq!(
        timeout(LIMIT, last).await.unwrap().unwrap(),
        (true, "第二次完成".into())
    );
}

/// 可选的跨语言实测。使用真实的 Python WebSocket 客户端，但用回显函数代替系统操作。
#[tokio::test]
async fn python_agent_interoperates_without_opening_real_programs() {
    let Some(python) = std::env::var_os("DSBOT_TEST_PYTHON") else {
        return;
    };
    let server = Server::start().await;
    let client = r#"
import asyncio, importlib.util, os, sys
if importlib.util.find_spec("aiohttp") is None:
    sys.exit(77)
sys.path.insert(0, os.getcwd())
from desktop_agent.agent import AppEntry, Config, serve

class Echo:
    def do(self, op, target):
        return (op == "open", f"模拟 {op} {target}")

app = AppEntry("demo", "桌面测试", aliases=["示例"])
cfg = Config([sys.argv[1]], "t" * 32, {"demo": app})
asyncio.run(serve(cfg, Echo(), once=True))
"#;
    let mut command = tokio::process::Command::new(python);
    command
        .env_clear()
        .args(["-I", "-B", "-X", "utf8", "-c", client, &server.url])
        .current_dir(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap(),
        )
        .kill_on_drop(true);
    for key in ["PATH", "SYSTEMROOT", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let mut child = command.spawn().unwrap();
    let ready = timeout(Duration::from_secs(15), async {
        while !server.hub.online() {
            if let Some(status) = child.try_wait().unwrap() {
                assert_eq!(status.code(), Some(77));
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    })
    .await
    .unwrap();
    if !ready {
        return;
    }
    assert_eq!(server.hub.resolve("示例").as_deref(), Some("demo"));
    for op in ["open", "close"] {
        assert_eq!(
            server.hub.run(op, "demo").await,
            (op == "open", format!("模拟 {op} demo"))
        );
    }
    server.server.abort();
    assert!(
        timeout(LIMIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
