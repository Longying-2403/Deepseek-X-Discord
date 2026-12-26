use super::*;
use crate::{
    actions::tests::{Fake, actions},
    config::App,
};
use std::{
    io,
    sync::mpsc::{Receiver, channel},
};
use tokio::{io::AsyncReadExt, net::TcpListener};
use tokio_tungstenite::accept_async;

const TOKEN: &str = "tttttttttttttttttttttttttttttttt";

/// 本机的假 bot。打招呼、派活、收结果都和真的一样签名。
struct Bot(TcpListener);
struct Visitor {
    socket: WebSocketStream<TcpStream>,
    nonce: String,
    auth: String,
}

impl Bot {
    async fn start() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }
    fn url(&self) -> String {
        format!("ws://{}/desktop", self.0.local_addr().unwrap())
    }
    async fn greet(&self, nonce: &str) -> Visitor {
        let (tcp, _) = self.0.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        let hello = json!({"type": "hello", "nonce": nonce});
        socket.send(Message::text(hello.to_string())).await.unwrap();
        let Some(Ok(Message::Text(auth))) = socket.next().await else {
            panic!("没有回应");
        };
        let said: Value = serde_json::from_str(&auth).unwrap();
        assert_eq!(said["type"], "auth");
        assert!(signing::verified(
            &key(),
            &signing::auth(nonce),
            &said["mac"]
        ));
        Visitor {
            socket,
            nonce: nonce.to_owned(),
            auth: auth.to_string(),
        }
    }
    async fn accept(&self, nonce: &str) -> Visitor {
        let mut visitor = self.greet(nonce).await;
        visitor.say(visitor.ready()).await;
        visitor
    }
    /// 接起来就挂断。
    async fn hang_up(&self) {
        drop(self.0.accept().await);
    }
}
impl Visitor {
    async fn say(&mut self, message: Value) {
        let message = Message::text(message.to_string());
        self.socket.send(message).await.unwrap();
    }
    fn ready(&self) -> Value {
        json!({"type": "ready", "mac": signing::sign(&key(), &signing::ready(&self.auth))})
    }
    async fn read(&mut self) -> Value {
        loop {
            let message = timeout(ANSWER, self.socket.next()).await.unwrap();
            if let Message::Text(text) = message.unwrap().unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }
    fn signed(&self, id: u64, op: &str, target: &str) -> Value {
        let mac = signing::sign(&key(), &signing::run(&self.nonce, id, op, target));
        json!({"type": "run", "id": id, "op": op, "target": target, "mac": mac})
    }
    async fn result(&mut self) -> (u64, bool, String) {
        let result = self.read().await;
        let (id, ok) = (
            result["id"].as_u64().unwrap(),
            result["ok"].as_bool().unwrap(),
        );
        let text = result["text"].as_str().unwrap().to_owned();
        let body = signing::result(&self.nonce, id, ok, &text);
        assert!(result["type"] == "result" && signing::verified(&key(), &body, &result["mac"]));
        (id, ok, text)
    }
}

fn key() -> ring::hmac::Key {
    signing::key(TOKEN).unwrap()
}
fn config(servers: &[String]) -> Config {
    Config {
        servers: servers.to_vec(),
        key: key(),
        apps: actions(Fake::default()).apps,
    }
}

#[tokio::test]
async fn each_signed_order_is_done_once() {
    let bot = Bot::start().await;
    let config = config(&[bot.url()]);
    let all = Arc::new(actions(Fake::default()));
    let orders = async {
        bot.hang_up().await;
        let mut visitor = bot.accept("第一次").await;
        let apps = &serde_json::from_str::<Value>(&visitor.auth).unwrap()["apps"];
        assert_eq!(
            (&apps[1]["key"], &apps[1]["name"]),
            (&json!("steam"), &json!("Steam"))
        );
        let first = visitor.signed(1, "open", "steam");
        // 不是派活、改过内容、没有签名的都不办。编号写得大：办了哪一条，后面正常的就不会再办
        for (field, value) in [
            ("type", json!("hello")),
            ("target", json!("tool")),
            ("op", json!("close")),
            ("id", json!(10)),
            ("id", json!("9")),
            ("mac", Value::Null),
        ] {
            let mut changed = visitor.signed(9, "open", "steam");
            changed[field] = value;
            visitor.say(changed).await;
        }
        visitor.say(json!("看不懂的")).await;
        visitor.say(first.clone()).await;
        assert_eq!(visitor.result().await, (1, true, "打开了「Steam」".into()));
        visitor.say(first.clone()).await; // 录下来再发一遍
        let second = visitor.signed(2, "close", "tool");
        visitor.say(second).await;
        assert_eq!(visitor.result().await.0, 2);
        drop(visitor);
        let dropped = Instant::now();
        // 换了一次连接，上次的签名不能用
        let mut visitor = bot.accept("第二次").await;
        let waited = dropped.elapsed();
        assert!(
            waited >= AGAIN && waited < longer(AGAIN),
            "连上过一次，又从头等起"
        );
        visitor.say(first).await;
        let long = "长".repeat(400);
        let third = visitor.signed(3, "open", &long);
        visitor.say(third).await;
        let (id, ok, text) = visitor.result().await;
        assert_eq!((id, ok, text.chars().count()), (3, false, TEXT_LIMIT));
    };
    tokio::select! {
        _ = serve(&config, all.clone()) => unreachable!(),
        () = orders => (),
    }
    assert_eq!(
        *all.computer.done.lock().unwrap(),
        ["open steam://open/main"]
    );
}

#[tokio::test]
async fn the_next_address_is_used_when_the_first_is_out_of_reach() {
    let (closed, bot) = (Bot::start().await, Bot::start().await);
    let config = config(&[closed.url(), bot.url()]);
    drop(closed);
    let all = Arc::new(actions(Fake::default()));
    tokio::select! {
        _ = serve(&config, all) => unreachable!(),
        _ = bot.accept("n") => (),
    }
}

#[tokio::test]
async fn what_answers_is_checked() {
    let bot = Bot::start().await;
    let config = config(&[]);
    let refused = async {
        drop(bot.greet("n").await); // 不认它的签名
        let (tcp, _) = bot.0.accept().await.unwrap();
        let mut other = accept_async(tcp).await.unwrap();
        other.send(Message::text("[]")).await.unwrap();
        let _ = other.next().await;
        bot.hang_up().await; // 没有加密
    };
    let url = bot.url();
    let asked = async {
        for (url, expected) in [
            (url.clone(), "不认这个 token"),
            (url.clone(), "不像是 bot"),
            (url.replace("ws:", "wss:"), "连不上"),
            ("ws://".to_owned(), "连不上"),
        ] {
            let why = greet(&url, &config).await.err().unwrap();
            assert!(why.contains(expected), "{url} {why}");
        }
    };
    tokio::join!(refused, asked);
}

/// 局域网里有人录下整段对话，再冒充 bot 从头放一遍。
#[tokio::test]
async fn a_recorded_conversation_cannot_be_played_again() {
    let bot = Bot::start().await;
    let config = config(&[]);
    let url = bot.url();
    let (connected, recorded) = tokio::join!(greet(&url, &config), bot.accept("n"));
    assert!(connected.is_ok());
    let stranger = signing::key(&"x".repeat(32)).unwrap();
    let guess = signing::sign(&stranger, &signing::ready(&recorded.auth));
    for answer in [
        recorded.ready(),
        json!({"type": "ready"}),
        json!({"type": "ready", "mac": guess}),
    ] {
        let again = async { bot.greet("n").await.say(answer).await };
        let (connected, ()) = tokio::join!(greet(&url, &config), again);
        assert!(connected.err().unwrap().contains("没有证明自己是 bot"));
    }
}

#[test]
fn it_waits_longer_each_time() {
    let mut pauses = vec![AGAIN];
    for _ in 0..6 {
        pauses.push(longer(*pauses.last().unwrap()));
    }
    let seconds: Vec<_> = pauses.iter().map(Duration::as_secs).collect();
    assert_eq!(seconds, [2, 4, 8, 16, 32, 60, 60]);
}

/// 半天打不开的程序，比如在问要不要给权限：这时候 bot 问在不在，照样答应。
#[tokio::test]
async fn it_keeps_answering_while_a_program_is_opening() {
    struct Slow(std::sync::Mutex<Receiver<()>>);
    impl Computer for Slow {
        fn open(&self, _: &str) -> io::Result<()> {
            let _ = self.0.lock().unwrap().recv();
            Ok(())
        }
        fn start(&self, _: &str, _: &[String]) -> io::Result<()> {
            Ok(())
        }
        fn close(&self, _: &str) -> io::Result<(Option<i32>, String)> {
            Ok((Some(0), String::new()))
        }
    }
    let bot = Bot::start().await;
    let config = config(&[bot.url()]);
    let (opened, wait) = channel();
    let all = Arc::new(Actions {
        apps: config.apps.clone(),
        computer: Slow(wait.into()),
    });
    let orders = async {
        let mut visitor = bot.accept("n").await;
        let order = visitor.signed(1, "open", "steam");
        visitor.say(order).await;
        for _ in 0..2 {
            let ping = Message::Ping("在".into());
            visitor.socket.send(ping).await.unwrap();
            loop {
                let answer = timeout(ANSWER, visitor.socket.next()).await.unwrap();
                match answer.unwrap().unwrap() {
                    Message::Pong(_) => break,
                    other => assert!(other.is_ping(), "{other}"), // 它也在问
                }
            }
        }
        let order = visitor.signed(2, "close", "steam");
        visitor.say(order).await;
        assert_eq!(visitor.result().await.0, 2);
        opened.send(()).unwrap();
        assert_eq!(visitor.result().await, (1, true, "打开了「Steam」".into()));
    };
    tokio::select! {
        _ = serve(&config, all) => unreachable!(),
        () = orders => (),
    }
}

/// NAS 突然断电、电脑睡醒以后，连接看着还在，其实早就断了。
#[tokio::test]
async fn a_silent_bot_counts_as_gone() {
    let bot = Bot::start().await;
    let config = config(&[]);
    let url = bot.url();
    let (connected, visitor) = tokio::join!(greet(&url, &config), bot.accept("n"));
    let (socket, nonce) = connected.ok().unwrap();
    let all = Arc::new(actions(Fake::default()));
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    work(socket, &nonce, &config, &all).await;
    assert_eq!(start.elapsed().as_secs(), SILENCE.as_secs());
    // 一直在问，没有人答应。开头、20 秒、40 秒各一次，每次 12 个字节
    let mut asked = Vec::new();
    let mut tcp = visitor.socket.into_inner();
    tcp.read_to_end(&mut asked).await.unwrap();
    assert_eq!(asked.len(), 36);
    assert!(asked.chunks(12).all(|frame| frame[0] == 0x89));
}

#[test]
fn the_bot_learns_only_names() {
    // 路径、参数和进程名都留在电脑上
    let app = App {
        name: "工具".into(),
        open: "C:/私人/工具.exe".into(),
        args: vec!["--密码".into()],
        process: "工具.exe".into(),
        aliases: vec!["别名".into()],
    };
    let told = introduce("tool", &app).to_string();
    assert_eq!(told, r#"{"aliases":["别名"],"key":"tool","name":"工具"}"#);
}
