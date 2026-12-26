//! 本机的假语音服务器，频道里已经有一个人在听，后来还会有人进出。
//! 握手、让大家换密钥、收声音都照 Discord 的来，加密证书也是真的，只是临时做的。
use crate::music::Flag;
use futures_util::{SinkExt, StreamExt};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::{Value, json};
use songbird::driver::opus::{Channels, Decoder};
use std::{
    cell::{Cell, RefCell},
    env, fs,
    num::NonZeroU16,
    process::Command,
    rc::Rc,
    sync::Arc,
};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    task::{LocalSet, spawn_local},
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{self, ServerConfig, pki_types::PrivatePkcs8KeyDer},
};
use voice_websocket::tungstenite::{Message, protocol::CloseFrame};

pub const BOT: u64 = 42;
/// 本来就在的人，和后来才进来的人。
const FRIENDS: [u64; 2] = [7, 8];
const MODE: &str = "aead_aes256_gcm_rtpsize";
const TRANSITION: u16 = 5;
const CERT: &str = "SSL_CERT_FILE";

/// 语音库只认系统信任的证书。临时做一张，带着它再开一次自己，只跑这一个测试。
/// 不用服务器的测试也要这样：语音库的调度器整个进程共用一个，会跟着第一个用它的测试一起结束。
pub fn run(test: impl AsyncFnOnce(Rc<Server>)) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    let Some(cert) = env::var_os(CERT).filter(|_| env::var_os("DSBOT_FAKE_VOICE").is_some()) else {
        let folder = tempfile::tempdir().unwrap();
        let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let cert = folder.path().join("cert.pem");
        fs::write(&cert, made.cert.pem()).unwrap();
        fs::write(cert.with_extension("der"), made.cert.der()).unwrap();
        fs::write(cert.with_extension("key"), made.signing_key.serialize_der()).unwrap();
        let mut again = Command::new(env::current_exe().unwrap());
        again.args(["--exact", name, "--nocapture"]);
        let output = again
            .env(CERT, &cert)
            .env("DSBOT_FAKE_VOICE", "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && said.contains("1 passed"),
            "{said}\n{errors}"
        );
        return;
    };
    let cert = std::path::PathBuf::from(cert);
    let read = |end: &str| fs::read(cert.with_extension(end)).unwrap();
    #[allow(deprecated)] // 0.23 里还没有别的写法
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions();
    let key = PrivatePkcs8KeyDer::from(read("key")).into();
    let tls = tls.unwrap().with_no_client_auth();
    let tls = tls.with_single_cert(vec![read("der").into()], key).unwrap();
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_all().build().unwrap();
    LocalSet::new().block_on(&runtime, async {
        test(Server::start(TlsAcceptor::from(Arc::new(tls))).await).await;
    });
}

enum Order {
    Say(Message),
    HangUp(u16),
}

pub struct Server {
    port: Cell<u16>,
    udp: UdpSocket,
    tls: TlsAcceptor,
    /// 服务器自己的签名钥匙，用来提议把 Bot 加进加密的群。
    key: EcdsaKeyPair,
    secret: [u8; 32],
    friends: RefCell<Vec<Friend>>,
    pub speaking: RefCell<Vec<u64>>,
    /// 每次连上时报的身份，和断线后接着用的会话。
    pub identified: RefCell<Vec<Value>>,
    pub resumed: Cell<usize>,
    /// 收到的声音，已经解开外面一层加密。
    packets: RefCell<Vec<Vec<u8>>>,
    /// 现在这条连接要做的事。
    orders: RefCell<Option<mpsc::UnboundedSender<Order>>>,
    /// Bot 对新来的人的答复。
    agreed: Rc<Flag>,
    commit: RefCell<Vec<u8>>,
}

impl Server {
    async fn start(tls: TlsAcceptor) -> Rc<Self> {
        let random = SystemRandom::new();
        let kind = &ECDSA_P256_SHA256_ASN1_SIGNING;
        let key = EcdsaKeyPair::generate_pkcs8(kind, &random).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(kind, key.as_ref(), &random).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Rc::new(Self {
            port: Cell::new(listener.local_addr().unwrap().port()),
            udp: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            tls,
            friends: Default::default(),
            key,
            secret: rand::random(),
            speaking: Default::default(),
            identified: Default::default(),
            resumed: Default::default(),
            packets: Default::default(),
            orders: Default::default(),
            agreed: Default::default(),
            commit: Default::default(),
        });
        spawn_local(server.clone().listen());
        let accepting = server.clone();
        spawn_local(async move {
            while let Ok((stream, _)) = listener.accept().await {
                spawn_local(accepting.clone().serve(stream));
            }
        });
        server
    }
    pub fn endpoint(&self) -> String {
        format!("localhost:{}", self.port.get())
    }
    fn order(&self, order: Order) {
        let orders = self.orders.borrow();
        orders.as_ref().unwrap().send(order).ok().unwrap();
    }
    /// 断开现在的连接，附上原因的编号。
    pub fn hang_up(&self, code: u16) {
        self.order(Order::HangUp(code));
    }

    async fn serve(self: Rc<Self>, stream: TcpStream) {
        let stream = self.tls.accept(stream).await.unwrap();
        let mut socket = voice_websocket::accept_async(stream).await.unwrap();
        let (orders, mut todo) = mpsc::unbounded_channel();
        *self.orders.borrow_mut() = Some(orders);
        loop {
            let message = tokio::select! {
                message = socket.next() => message,
                Some(order) = todo.recv() => match order {
                    Order::Say(message) => {
                        socket.send(message).await.unwrap();
                        continue;
                    }
                    Order::HangUp(code) => {
                        let frame = CloseFrame { code: code.into(), reason: "".into() };
                        let _ = socket.close(Some(frame)).await;
                        return;
                    }
                }
            };
            let answers = match message {
                Some(Ok(Message::Text(text))) => self.told(serde_json::from_str(&text).unwrap()),
                Some(Ok(Message::Binary(data))) => self.keys(&data),
                Some(Ok(_)) => continue,
                _ => return,
            };
            for answer in answers {
                let _ = socket.send(answer).await;
            }
        }
    }

    fn told(&self, message: Value) -> Vec<Message> {
        let say = |op: u8, data: Value| Message::text(json!({"op": op, "d": data}).to_string());
        let data = &message["d"];
        let hello = say(8, json!({"heartbeat_interval": 1000}));
        match message["op"].as_u64().unwrap() {
            0 => {
                self.identified.borrow_mut().push(data.clone());
                *self.friends.borrow_mut() = vec![Friend::new(FRIENDS[0], &sender(&self.key))];
                let port = self.udp.local_addr().unwrap().port();
                let ready = json!({"ssrc": 99, "ip": "127.0.0.1", "port": port, "modes": [MODE]});
                vec![hello, say(2, ready)]
            }
            1 => {
                assert_eq!(data["data"]["mode"], MODE);
                let session =
                    json!({"mode": MODE, "secret_key": self.secret, "dave_protocol_version": 1});
                let people = json!({"user_ids": [FRIENDS[0].to_string()]});
                vec![
                    say(11, people),
                    say(4, session),
                    binary(25, &sender(&self.key)),
                ]
            }
            3 => vec![say(6, data.clone())],
            5 => {
                self.speaking
                    .borrow_mut()
                    .push(data["speaking"].as_u64().unwrap());
                vec![]
            }
            7 => {
                self.resumed.set(self.resumed.get() + 1);
                vec![hello, say(9, Value::Null)]
            }
            23 => vec![say(22, data.clone())],
            _ => vec![],
        }
    }

    fn keys(&self, data: &[u8]) -> Vec<Message> {
        match data[0] {
            // Bot 交来自己的公钥：提议把它加进群，在场的人同意，再把欢迎信交给它
            26 => {
                let proposal = self.proposal(&[&[0, 1], &data[1..]].concat());
                let (commit, welcome) = self.friends.borrow_mut()[0].agree(&proposal, true);
                assert!(!commit.is_empty());
                vec![binary(
                    30,
                    &[&TRANSITION.to_be_bytes(), &welcome.unwrap()[..]].concat(),
                )]
            }
            28 => {
                *self.commit.borrow_mut() = data[1..].to_vec();
                self.agreed.set();
                vec![]
            }
            other => panic!("没见过的 {other}"),
        }
    }

    /// 放歌途中又进来一个人。服务器问在场的每个人同不同意，然后用其中一个人的答复。
    pub async fn someone_joins(&self) {
        let mut new = Friend::new(FRIENDS[1], &sender(&self.key));
        let people = json!({"op": 11, "d": {"user_ids": [FRIENDS[1].to_string()]}});
        self.order(Order::Say(Message::text(people.to_string())));
        let package = new.dave.create_key_package().unwrap();
        let proposal = self.proposal(&[&[0, 1], &package[..]].concat());
        self.order(Order::Say(binary(27, &[&[0], &proposal[..]].concat())));
        self.agreed.wait().await;
        // 这次用 Bot 的：前面是同意书，后面是给新人的欢迎信
        let answer = self.commit.take();
        let (commit, welcome) = answer.split_at(welcome(&answer));
        new.dave.process_welcome(welcome).unwrap();
        let mut friends = self.friends.borrow_mut();
        friends[0].agree(&proposal, false);
        friends[0].dave.process_commit(commit).unwrap();
        friends.push(new);
        self.announce(commit);
    }
    /// 他又走了。这次用另一个人的答复。
    pub fn someone_leaves(&self) {
        let left = self.friends.borrow_mut().pop().unwrap();
        let place = left.dave.own_leaf_index().unwrap().u32();
        let proposal = self.proposal(&[&[0, 3], &place.to_be_bytes()[..]].concat());
        self.order(Order::Say(binary(27, &[&[0], &proposal[..]].concat())));
        let (commit, _) = self.friends.borrow_mut()[0].agree(&proposal, true);
        self.announce(&commit);
        let gone = json!({"op": 13, "d": {"user_id": FRIENDS[1].to_string()}});
        self.order(Order::Say(Message::text(gone.to_string())));
    }
    fn announce(&self, commit: &[u8]) {
        let message = [&(TRANSITION + 1).to_be_bytes(), commit].concat();
        self.order(Order::Say(binary(29, &message)));
    }

    /// 服务器以外部发送者的身份提议加人、减人（RFC 9420 6.1、12.1.1）。
    fn proposal(&self, change: &[u8]) -> Vec<u8> {
        let epoch = match self.friends.borrow().first() {
            Some(friend) => friend.dave.epoch().unwrap().as_u64(),
            None => 0,
        };
        let content = [
            &sized(&CHANNEL.to_be_bytes())[..],
            &epoch.to_be_bytes(),
            &[2],
            &[0; 4],
            &sized(b""),
            &[2],
            change,
        ];
        let message = [&[0, 1, 0, 1], &content.concat()[..]].concat();
        let label = sized(b"MLS 1.0 FramedContentTBS");
        let signed = [label, sized(&message)];
        let signature = self
            .key
            .sign(&SystemRandom::new(), &signed.concat())
            .unwrap();
        sized(&[message, sized(signature.as_ref())].concat())
    }

    async fn listen(self: Rc<Self>) {
        let mut buffer = [0; 2000];
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &self.secret).unwrap());
        while let Ok((n, from)) = self.udp.recv_from(&mut buffer).await {
            let data = &mut buffer[..n];
            if n == 74 && data[..2] == [0, 1] {
                // 问自己的公网地址
                let mut answer = [&[0, 2], &data[2..8], &[0; 66]].concat();
                let ip = from.ip().to_string();
                answer[8..8 + ip.len()].copy_from_slice(ip.as_bytes());
                answer[72..].copy_from_slice(&from.port().to_be_bytes());
                self.udp.send_to(&answer, from).await.unwrap();
            } else if data[0] >> 6 == 2 {
                let (header, sound) = data.split_at_mut(12);
                let (sound, counter) = sound.split_at_mut(sound.len() - 4);
                let mut nonce = [0; 12];
                nonce[..4].copy_from_slice(counter);
                let nonce = Nonce::assume_unique_for_key(nonce);
                let frame = key.open_in_place(nonce, Aad::from(header), sound).unwrap();
                self.packets.borrow_mut().push(frame.to_vec());
            }
        }
    }

    /// 收到了多少段声音。
    pub fn count(&self) -> usize {
        self.packets.borrow().len()
    }
    /// 在场的每个人听到的每一段有多响，解不开的是 None。
    pub fn heard(&self) -> Vec<Vec<Option<f32>>> {
        let packets = self.packets.take();
        let mut friends = self.friends.borrow_mut();
        let hear = |friend: &mut Friend| packets.iter().map(|frame| friend.hear(frame)).collect();
        friends.iter_mut().map(hear).collect()
    }
    /// 每个人都听得到才算。返回一共有多少段。
    pub fn everyone_hears(&self, people: usize) -> usize {
        let heard = self.heard();
        assert_eq!(heard.len(), people);
        for one in &heard {
            let loud = one
                .iter()
                .flatten()
                .filter(|volume| **volume > 0.02)
                .count();
            assert!(
                loud * 10 > one.len() * 9,
                "发了 {} 段，只听到 {loud} 段",
                one.len()
            );
        }
        heard[0].len()
    }
}

/// 频道的编号，也是加密的群的编号。
pub const CHANNEL: u64 = 10;

/// 在语音频道里听歌的人。
struct Friend {
    dave: davey::DaveSession,
    opus: Decoder,
}
impl Friend {
    fn new(id: u64, sender: &[u8]) -> Self {
        let version = NonZeroU16::new(davey::DAVE_PROTOCOL_VERSION).unwrap();
        let mut dave = davey::DaveSession::new(version, id, CHANNEL, None).unwrap();
        dave.set_external_sender(sender).unwrap();
        dave.create_key_package().unwrap();
        let opus = Decoder::new(48000, Channels::Stereo).unwrap();
        Self { dave, opus }
    }
    /// 同意服务器的提议，写好同意书和给新人的欢迎信。used：服务器用的是不是他这一份。
    fn agree(&mut self, proposals: &[u8], used: bool) -> (Vec<u8>, Option<Vec<u8>>) {
        let append = davey::ProposalsOperationType::APPEND;
        let done = self
            .dave
            .process_proposals(append, proposals, None)
            .unwrap()
            .unwrap();
        if used {
            self.dave.process_commit(&done.commit).unwrap();
        }
        (done.commit, done.welcome)
    }
    fn hear(&mut self, frame: &[u8]) -> Option<f32> {
        let sound = self
            .dave
            .decrypt(BOT, davey::MediaType::AUDIO, frame)
            .ok()?;
        let mut samples = [0f32; 1920];
        let count = 2 * self.opus.decode_float(&sound, &mut samples, false).ok()?;
        let power: f32 = samples[..count].iter().map(|s| s * s).sum();
        Some((power / count as f32).sqrt())
    }
}

fn binary(op: u8, data: &[u8]) -> Message {
    Message::binary([&[op], data].concat())
}
/// 服务器的公钥和名字（RFC 9420 12.1.8.1）。
fn sender(key: &EcdsaKeyPair) -> Vec<u8> {
    let public = sized(key.public_key().as_ref());
    [&public[..], &[0, 1], &sized(b"voice-server")].concat()
}
/// 欢迎信从哪里开始：开头是加密方式的编号 2，后面两段加起来正好到最后。
fn welcome(answer: &[u8]) -> usize {
    let part = |at: usize| {
        let first = *answer.get(at)?;
        let size = 1 << (first >> 6);
        let rest = answer.get(at + 1..at + size)?;
        let length = rest
            .iter()
            .fold(usize::from(first & 0x3f), |n, b| n << 8 | usize::from(*b));
        Some(at + size + length)
    };
    let fits = |at: &usize| {
        answer[*at..].starts_with(&[0, 2]) && part(at + 2).and_then(part) == Some(answer.len())
    };
    (0..answer.len()).find(fits).expect("Bot 没有写欢迎信")
}
/// MLS 的变长长度前缀（RFC 9420 2.1.2）。
fn sized(data: &[u8]) -> Vec<u8> {
    let length = data.len();
    let prefix = match length {
        0..0x40 => vec![length as u8],
        0x40..0x4000 => (length as u16 | 0x4000).to_be_bytes().to_vec(),
        _ => (length as u32 | 0x8000_0000).to_be_bytes().to_vec(),
    };
    [&prefix, data].concat()
}
