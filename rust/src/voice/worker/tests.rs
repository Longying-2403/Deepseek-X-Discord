//! 点歌的辅助进程：主程序发来一行，它办完再回一行。语音服务器在本机，歌是假的，不连 Discord 和 B站。
pub(super) mod server;

use super::*;
use server::{BOT, CHANNEL, Server, run};

const OTHER: u64 = 11;
const LINK: &str = "https://www.bilibili.com/video/BV1xx411c7mD";

/// 不碰网络的找歌、下载。歌名是网址的最后三个字，声音都是同一段。
struct Songs(Rc<Lobby>);
impl Source for Songs {
    type Audio = ();
    async fn search(&self, query: &str, asker: &Asker) -> Result<Vec<String>, Trouble> {
        let found = self.0.search(query, asker).await?;
        Ok(if found.is_empty() {
            vec![LINK.into()]
        } else {
            found
        })
    }
    async fn resolve(&self, url: &str) -> Result<Song<()>, Trouble> {
        Ok(Song {
            url: url.into(),
            title: format!("歌{}", &url[url.len() - 3..]),
            uploader: "某人".into(),
            seconds: Some(61.),
            audio: (),
        })
    }
    async fn download(&self, _: &Track<()>) -> Result<PathBuf, Missed> {
        Ok(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.m4a"))
    }
    fn discard(&self, _: &Path) {}
}

struct Rig {
    worker: Rc<Worker<Songs>>,
    server: Rc<Server>,
    lines: mpsc::UnboundedReceiver<Value>,
    /// 还没轮到看的。
    early: Vec<Value>,
    clock: Rc<Cell<f64>>,
}

/// 阿明（7）在客厅（10），8 在别的频道，9 是客厅里的别的 bot。
fn helper(test: impl AsyncFnOnce(Rig)) {
    run(async |server| {
        let (tx, lines) = mpsc::unbounded_channel();
        let send = move |line| tx.send(line).unwrap();
        let lobby = Lobby::new(BOT, &["localhost"], Box::new(send));
        let clock = Rc::new(Cell::new(0.));
        let now = clock.clone();
        let worker = Worker::new(lobby.clone(), Songs(lobby), move || now.get());
        let rig = Rig {
            worker,
            server,
            lines,
            early: Vec::new(),
            clock,
        };
        for guild in [1, 2] {
            rig.told(json!({"op": "people", "guild_id": guild,
                "people": [[7, CHANNEL, false], [8, OTHER, false], [9, CHANNEL, true]]}));
        }
        test(rig).await;
    });
}

impl Rig {
    fn told(&self, line: Value) {
        self.worker.handle(serde_json::from_value(line).unwrap());
    }
    /// 等这一种消息。中间别的先留着。
    async fn expect(&mut self, op: &str) -> Value {
        if let Some(i) = self.early.iter().position(|line| line["op"] == op) {
            return self.early.remove(i);
        }
        loop {
            let line = timeout(Duration::from_secs(10), self.lines.recv()).await;
            let line = line
                .unwrap_or_else(|_| panic!("没等到 {op}：{:?}", self.early))
                .unwrap();
            if line["op"] == op {
                return line;
            }
            self.early.push(line);
        }
    }
    fn entered(&self, guild: u64, channel: Option<u64>) {
        let channel = channel.map(|channel| channel.to_string());
        self.told(
            json!({"op": "state", "guild_id": guild, "data": {"guild_id": guild.to_string(),
            "user_id": BOT.to_string(), "channel_id": channel, "session_id": "会话"}}),
        );
    }
    fn server(&self, guild: u64, endpoint: &str) {
        self.told(json!({"op": "server", "guild_id": guild, "data": {
            "guild_id": guild.to_string(), "token": "令牌", "endpoint": endpoint}}));
    }
    /// 像主网关一样，请它进就进，请它离开就离开。
    async fn relay(&mut self) {
        let line = self.expect("gateway").await;
        let guild = line["guild_id"].as_u64().unwrap();
        self.entered(guild, line["channel_id"].as_u64());
        if !line["channel_id"].is_null() {
            self.server(guild, &self.server.endpoint());
        }
    }
    fn send(&self, user: u64, round: bool, items: &[Value]) {
        let base = json!({"user_id": user, "name": "阿明", "query": "",
            "voice": {"id": CHANNEL, "name": "客厅", "problem": null}});
        let items = items.iter().map(|item| {
            let mut whole = base.clone();
            whole
                .as_object_mut()
                .unwrap()
                .extend(item.as_object().unwrap().clone());
            whole
        });
        self.told(
            json!({"op": "request", "guild_id": 1, "channel_id": 100, "key": 5,
            "round": round, "items": items.collect::<Vec<_>>()}),
        );
    }
    /// 每个动作的结果，和整条回话。
    async fn done(&mut self) -> (Vec<String>, Value) {
        let done = self.expect("done").await;
        assert_eq!(done["key"], 5);
        let texts = serde_json::from_value(done["texts"].clone()).unwrap();
        (texts, done)
    }
    async fn board(&mut self) -> Value {
        self.told(json!({"op": "board", "guild_id": 1, "key": 6}));
        let mut done = self.expect("done").await;
        assert_eq!(done["key"], 6);
        done["board"].take()
    }
    async fn ask(&mut self, item: Value) -> String {
        self.send(7, false, &[item]);
        self.done().await.0.remove(0)
    }
    /// 第一首，要先进频道。
    async fn start(&mut self) {
        self.send(7, false, &[json!({"op": "play", "query": LINK})]);
        self.relay().await;
        let (texts, done) = self.done().await;
        assert_eq!(texts, ["开始播放：《歌7mD》（UP主：某人） [1:01]"]);
        assert_eq!(done["outside"], false);
        assert_eq!(done["added"], done["board"]["songs"][0][1]);
    }
}

#[test]
fn songs_play_one_after_another_and_the_status_is_reported() {
    helper(async |mut r| {
        r.start().await;
        let connected = r.expect("connected").await;
        assert_eq!(
            (&connected["guild_id"], &connected["channel_id"]),
            (&json!(1), &json!(10))
        );
        let status = r.expect("status").await["text"].clone();
        assert_eq!(
            status,
            "语音频道「客厅」正在放：《歌7mD》（UP主：某人） [1:01]，阿明 点的"
        );
        let next = LINK.replace("7mD", "7mE");
        let queue = json!({"op": "queue", "sep": "；"});
        r.send(7, true, &[json!({"op": "play", "query": next}), queue]);
        let (texts, done) = r.done().await;
        assert!(
            texts[0].contains("加进队列了（前面还有 1 首）"),
            "{texts:?}"
        );
        assert!(texts[1].contains("；1. 《歌7mE》"), "{texts:?}");
        assert!(done["board"].is_null(), "模型那边用不上面板");
        assert_eq!(r.board().await["queued"], 1);
        // 放完一首自动接下一首，在频道里说一声
        let said = r.expect("say").await;
        assert_eq!(said["channel_id"], 100);
        assert!(
            said["text"]
                .as_str()
                .unwrap()
                .starts_with("🎵 现在放：《歌7mE》")
        );
        assert!(r.server.everyone_hears(1) > 80);
        // 切歌、停止要在一起听的人才行
        for (user, outside) in [(8, true), (7, false)] {
            r.send(user, false, &[json!({"op": "pause"})]);
            let (texts, done) = r.done().await;
            let refused = texts == ["要在我放歌的「客厅」里才能操作"];
            assert!(refused == outside && done["outside"] == outside);
            assert_eq!(done["board"]["paused"], !outside);
            assert!(outside || texts[0].starts_with("暂停了《歌7mE》"));
        }
        assert!(
            r.ask(json!({"op": "resume"}))
                .await
                .starts_with("继续放《歌7mE》")
        );
        r.send(7, false, &[json!({"op": "stop"})]);
        r.relay().await;
        assert_eq!(r.done().await.0, ["停了，我先离开语音频道"]);
        r.expect("disconnected").await;
        while !r.expect("status").await["text"].is_null() {}
        assert!(r.worker.lobby.guilds().is_empty());
    });
}

#[test]
fn one_round_uses_the_queue_at_its_start() {
    helper(async |mut r| {
        r.start().await;
        for last in ["E", "F", "G"] {
            r.ask(json!({"op": "play", "query": format!("BV1xx411c7m{last}")}))
                .await;
        }
        let remove = |number: &str| json!({"op": "remove", "targets": [number]});
        r.send(7, true, &[remove("1"), remove("2")]);
        let (texts, _) = r.done().await;
        assert!(
            texts[0].contains("歌7mE") && texts[1].contains("歌7mF"),
            "{texts:?}"
        );
        let songs = r.board().await["songs"].take();
        let names = [&songs[0][0], &songs[1][0]].map(|v| v.as_str().unwrap());
        assert_eq!(
            names,
            ["正在放：歌7mD（阿明 点的）", "1. 歌7mG（阿明 点的）"]
        );
        assert!(
            r.ask(json!({"op": "clear"}))
                .await
                .starts_with("清掉了后面排着的 1 首")
        );
    });
}

#[test]
fn searching_goes_through_the_main_program() {
    helper(async |mut r| {
        r.start().await;
        r.send(7, false, &[json!({"op": "play", "query": "周杰伦 晴天"})]);
        let asked = r.expect("search").await;
        assert_eq!(
            asked,
            json!({"op": "search", "key": asked["key"], "guild_id": 1, "channel_id": 100,
                "user_id": 7, "query": "周杰伦 晴天"})
        );
        let video = |last: &str| LINK.replace("7mD", last);
        r.told(json!({"op": "found", "key": asked["key"], "results": [["https://example.org/x", "网页"],
            [video("7mA"), "晴天 翻唱"], [video("7mB"), "周杰伦《晴天》官方 MV"]]}));
        assert!(r.done().await.0[0].contains("歌7mB"));

        r.send(7, false, &[json!({"op": "play", "query": "没人听过的歌"})]);
        let key = r.expect("search").await["key"].clone();
        r.told(json!({"op": "found", "key": key, "results": []}));
        assert!(r.done().await.0[0].contains("歌7mD")); // 都没搜到：用 B站自己的搜索
        r.send(7, false, &[json!({"op": "play", "query": "再来一首"})]);
        let key = r.expect("search").await["key"].clone();
        r.told(json!({"op": "found", "key": key, "refused": "今天的次数用完了"}));
        assert_eq!(r.done().await.0, ["今天的次数用完了"]);
    });
}

#[test]
fn problems_are_explained_and_miscopied_links_corrected() {
    helper(async |mut r| {
        let locked = json!({"id": CHANNEL, "name": "密室", "problem": "我没有进「密室」的权限"});
        let play = |query: &str| json!({"op": "play", "query": query});
        let mut item = play(LINK);
        item["voice"] = locked;
        assert_eq!(r.ask(item).await, "我没有进「密室」的权限");
        r.send(66, false, &[play(LINK)]);
        assert!(r.done().await.0[0].contains("要先进一个语音频道"));
        assert!(r.worker.lobby.rooms.borrow().is_empty());

        r.start().await;
        let mut item = play("BV1xx411c7mX");
        item["said"] = json!("放 BV1xx411c7mD 吧");
        assert!(r.ask(item).await.contains("歌7mD"));
    });
}

#[test]
fn it_leaves_when_nobody_listens() {
    helper(async |mut r| {
        r.start().await;
        r.told(json!({"op": "person", "guild_id": 1, "user_id": 7, "channel_id": null}));
        r.worker.tick().await;
        r.clock.set(121.);
        let worker = r.worker.clone();
        let leaving = async { worker.tick().await };
        let ((), ()) = tokio::join!(leaving, async {
            r.relay().await;
        });
        assert_eq!(
            r.expect("say").await["text"],
            "👋 语音频道里没人了，我先走了"
        );
        assert!(r.worker.lobby.guilds().is_empty());
    });
}

/// 放完以后，别的语音频道里的人也能点：换过去，连好了才算。
#[test]
fn it_moves_to_the_channel_of_the_next_listener() {
    helper(async |mut r| {
        r.start().await;
        r.ask(json!({"op": "skip"})).await;
        let place = json!({"id": OTHER, "name": "小房间", "problem": null});
        r.send(
            8,
            false,
            &[json!({"op": "play", "query": LINK, "voice": place})],
        );
        r.relay().await; // 离开客厅
        r.relay().await; // 进小房间
        assert_eq!(r.expect("connected").await["channel_id"], CHANNEL);
        assert_eq!(r.expect("connected").await["channel_id"], OTHER);
        assert!(r.done().await.0[0].starts_with("开始播放：《歌7mD》"));
    });
}

/// 语音正在重连的时候也能点：先排着，不用等连好，更不会等不到就把队列清掉。
#[test]
fn songs_can_be_added_while_it_reconnects() {
    helper(async |mut r| {
        r.start().await;
        r.expect("connected").await;
        r.told(json!({"op": "server", "guild_id": 1, "data": {
            "guild_id": "1", "token": "令牌", "endpoint": null}}));
        r.expect("reconnecting").await;
        assert!(!r.worker.lobby.is_online(1));
        let next = LINK.replace("7mD", "7mE");
        let adding = r.ask(json!({"op": "play", "query": next}));
        let text = timeout(Duration::from_secs(5), adding).await.unwrap();
        assert!(text.contains("加进队列了（前面还有 1 首）"), "{text}");
        r.server(1, &r.server.endpoint());
        r.expect("connected").await;
        assert!(r.worker.lobby.is_online(1));
        assert!(
            r.expect("say").await["text"]
                .as_str()
                .unwrap()
                .contains("歌7mE")
        );
    });
}

/// 联调用的只进频道不放歌。几个服务器各连各的，别人的消息不理会。
#[test]
fn several_servers_join_on_their_own() {
    helper(async |mut r| {
        for guild in [1, 2] {
            r.told(json!({"op": "join", "guild_id": guild, "channel_id": "10"}));
            assert_eq!(r.expect("gateway").await["guild_id"], guild);
        }
        let endpoint = r.server.endpoint();
        r.server(1, &endpoint);
        r.entered(2, Some(CHANNEL));
        // 别人进了频道，和写着别的服务器的
        r.told(
            json!({"op": "state", "guild_id": 1, "data": {"guild_id": "1", "user_id": "54",
            "channel_id": "10", "session_id": "别人的"}}),
        );
        r.told(
            json!({"op": "server", "guild_id": 2, "data": {"guild_id": "1", "token": "x",
            "endpoint": endpoint}}),
        );
        sleep(Duration::from_millis(100)).await;
        assert!(r.server.identified.borrow().is_empty());
        r.entered(1, Some(CHANNEL));
        assert_eq!(r.expect("connected").await["guild_id"], 1);
        r.server(2, &endpoint);
        assert_eq!(r.expect("connected").await["guild_id"], 2);
        let identified = r.server.identified.borrow().clone();
        assert_eq!(identified[0]["user_id"], BOT.to_string());
        assert_eq!(
            (&identified[0]["server_id"], &identified[1]["server_id"]),
            (&json!("1"), &json!("2"))
        );
        assert!(identified[0]["max_dave_protocol_version"].as_u64() >= Some(1));

        r.told(json!({"op": "leave", "guild_id": 1}));
        r.relay().await;
        assert_eq!(r.expect("disconnected").await["guild_id"], 1);
        assert_eq!(r.worker.lobby.guilds(), [2]);
        r.told(json!({"op": "leave", "guild_id": 1})); // 本来就不在
        assert_eq!(r.expect("disconnected").await["guild_id"], 1);
        // 主网关重新登录：都离开，等新的快照
        r.told(json!({"op": "stale"})); // 网络悄悄断过：都重新连
        assert_eq!(r.expect("reconnecting").await["guild_id"], 2);
        r.told(json!({"op": "reset"}));
        r.relay().await;
        assert_eq!(r.expect("disconnected").await["guild_id"], 2);
        assert!(r.worker.lobby.people.borrow().is_empty());
        // 已经离开了，迟到的消息却说它还在频道里：再请它离开一次
        r.entered(2, None);
        r.entered(2, Some(CHANNEL));
        let again = r.expect("gateway").await;
        assert_eq!(
            (&again["guild_id"], &again["channel_id"]),
            (&json!(2), &Value::Null)
        );
        // 不是 Discord 的地址不连
        r.told(json!({"op": "join", "guild_id": 1, "channel_id": 10}));
        r.expect("gateway").await;
        r.server(1, "localhost.example.org:443");
        r.relay().await;
        assert_eq!(r.expect("disconnected").await["guild_id"], 1);
        // 令牌只交给语音服务器，不写进回给主程序的任何一行
        assert!(!format!("{:?}", r.early).contains("令牌"));
    });
}

#[test]
fn only_discord_voice_servers_are_accepted() {
    let known = |endpoint: &str| address(endpoint, HOSTS);
    for (endpoint, want) in [
        (
            "rotterdam1234.discord.media:443",
            "rotterdam1234.discord.media:443",
        ),
        ("wss://c-hkg08.discord.gg", "c-hkg08.discord.gg"),
        ("a.b.discord.com:2053", "a.b.discord.com:2053"),
    ] {
        assert_eq!(known(endpoint).as_deref(), Some(want));
    }
    for endpoint in [
        "example.discord.media.other.invalid",
        "discord.media",
        ".discord.media",
        "evil.com/x.discord.media",
        "a@x.discord.media",
        "x.discord.media:99999",
        "x.discord.media:443/?a=.discord.media",
        "",
    ] {
        assert_eq!(known(endpoint), None, "{endpoint}");
    }
}

/// 主程序没搜到时真的会去问 B站，搜不了就说原因。
#[test]
fn the_real_source_falls_back_to_bilibili() {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_all().build().unwrap();
    LocalSet::new().block_on(&runtime, async {
        let (tx, mut lines) = mpsc::unbounded_channel::<Value>();
        let lobby = Lobby::new(BOT, HOSTS, Box::new(move |line| tx.send(line).unwrap()));
        let songs = super::Songs {
            bili: Bili::nowhere(),
            lobby: lobby.clone(),
        };
        let asker = Asker {
            guild: 1,
            channel: 100,
            user: 7,
            name: "阿明".into(),
        };
        let answer = async {
            let key = lines.recv().await.unwrap()["key"].as_u64().unwrap();
            let waiting = lobby.asks.borrow_mut().remove(&key).unwrap();
            waiting.send(Found::default()).ok().unwrap();
        };
        let (found, ()) = tokio::join!(songs.search("晴天", &asker), answer);
        assert_eq!(found.unwrap_err().text, "连不上 B站，过一会儿再试");
    });
}
