//! 语音连接。语音服务器在本机，加密、编码、发声音都是真的。
use super::super::tests::server::{BOT, CHANNEL, Server, run};
use super::*;
use tokio::{sync::oneshot, task::spawn_local, time::timeout};

const GUILD: u64 = 1;
const OTHER: u64 = 12;

struct Rig {
    room: Rc<Room>,
    news: mpsc::UnboundedReceiver<News>,
}
impl Rig {
    fn open() -> Self {
        let (room, inbox) = Room::open(CHANNEL);
        let (tx, news) = mpsc::unbounded_channel();
        spawn_local(
            room.clone()
                .live(BOT, GUILD, inbox, move |n| tx.send(n).unwrap()),
        );
        Self { room, news }
    }
    async fn next(&mut self) -> News {
        let next = timeout(Duration::from_secs(10), self.news.recv()).await;
        next.expect("等了太久").unwrap()
    }
    async fn expect(&mut self, all: &[News]) {
        for news in all {
            assert_eq!(self.next().await, *news);
        }
    }
    fn state(&self, channel: u64) {
        self.room
            .tell(Signal::State(Some((channel, "会话".into()))));
    }
    fn server(&self, server: &Server, token: &str) {
        self.room
            .tell(Signal::Server(Some((server.endpoint(), token.into()))));
    }
    async fn joined(server: &Server) -> Self {
        let mut rig = Self::open();
        rig.state(CHANNEL);
        rig.server(server, "第一个");
        rig.expect(&[News::Gateway(Some(CHANNEL)), News::Connected(CHANNEL)])
            .await;
        rig
    }
    fn play(&self, file: &str) -> oneshot::Receiver<Option<String>> {
        let (tx, rx) = oneshot::channel();
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        self.room.play(&folder.join(file), tx).ok().unwrap();
        rx
    }
}

/// 放一首歌，对面真的听得到。只看“头像亮了”发现不了加密不配套。
#[test]
fn a_friend_in_the_channel_hears_the_song() {
    run(async |server| {
        let mut rig = Rig::joined(&server).await;
        // 有画面的老视频也放得出声音
        for file in ["tone.m4a", "video.mp4"] {
            let ended = rig.play(file);
            assert_eq!(
                timeout(Duration::from_secs(10), ended).await.unwrap(),
                Ok(None)
            );
            let count = server.everyone_hears(1);
            assert!(count > 90, "{file}：两秒的歌只收到 {count} 段");
        }
        assert!(server.speaking.borrow().contains(&1)); // 头像亮了
        // 解不出来的说明原因
        let error = rig.play("word.docx").await.unwrap();
        assert!(error.is_some());
        rig.room.tell(Signal::Leave);
        rig.expect(&[News::Gateway(None)]).await;
        rig.room.tell(Signal::State(None));
        rig.expect(&[News::Gone]).await;
    });
}

/// 放歌途中有人进来、有人离开，大家都要换钥匙。留下的人和新来的人都接着听得到。
#[test]
fn people_who_come_and_go_do_not_silence_the_song() {
    run(async |server| {
        let rig = Rig::joined(&server).await;
        let songs = async || {
            let ended = rig.play("tone.m4a");
            assert_eq!(
                timeout(Duration::from_secs(10), ended).await.unwrap(),
                Ok(None)
            );
        };
        let settled = async || tokio::time::sleep(Duration::from_millis(300)).await;
        songs().await;
        server.everyone_hears(1);
        server.someone_joins().await;
        settled().await;
        songs().await;
        server.everyone_hears(2);
        server.someone_leaves();
        settled().await;
        songs().await;
        server.everyone_hears(1);
    });
}

/// 语音服务器换地方、断线、崩溃，歌都从断开的地方接着放。
#[test]
fn a_lost_connection_is_restored_and_the_song_goes_on() {
    run(async |server| {
        let mut rig = Rig::joined(&server).await;
        let mut ended = rig.play("tone.m4a");
        while server.count() < 5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        rig.room.pause();
        rig.server(&server, "第二个"); // 换了令牌
        rig.expect(&[News::Reconnecting, News::Connected(CHANNEL)])
            .await;
        rig.server(&server, "第二个"); // 一样的不用重连
        // 4015：服务器崩溃，接着用原来的会话
        server.hang_up(4015);
        while server.resumed.get() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(rig.room.is_online());
        // 4006：会话作废了，主网关什么都没说。隔一会儿重新进一次频道
        server.hang_up(4006);
        let again = [News::Reconnecting, News::Gateway(None)];
        rig.expect(&again).await;
        rig.room.tell(Signal::State(None));
        rig.expect(&[News::Gateway(Some(CHANNEL))]).await;
        rig.server(&server, "第三个"); // 这次地址先到
        rig.state(CHANNEL);
        rig.expect(&[News::Connected(CHANNEL)]).await;
        let tokens = server.identified.borrow().clone();
        let tokens: Vec<_> = tokens
            .iter()
            .map(|who| who["token"].as_str().unwrap())
            .collect();
        assert_eq!(tokens, ["第一个", "第二个", "第三个"]);
        assert!(ended.try_recv().is_err());
        server.heard();
        rig.room.resume();
        assert_eq!(
            timeout(Duration::from_secs(10), ended).await.unwrap(),
            Ok(None)
        );
        assert!(server.everyone_hears(1) > 50);
    });
}

/// 管理员把它拖到别的频道：跟过去。踢出去：就离开，不再进去。
#[test]
fn a_move_is_followed_and_a_kick_is_accepted() {
    run(async |server| {
        let mut rig = Rig::joined(&server).await;
        // 一般先说换了频道，再给新的地址。原来的连接这时候会被断开
        rig.state(OTHER);
        server.hang_up(4014);
        rig.expect(&[News::Reconnecting]).await;
        assert_eq!(rig.room.channel(), OTHER);
        rig.server(&server, "第二个");
        rig.expect(&[News::Connected(OTHER)]).await;
        // 没给新的地址：用原来的
        rig.state(CHANNEL);
        rig.expect(&[News::Reconnecting, News::Connected(CHANNEL)])
            .await;
        // 踢出去
        server.hang_up(4014);
        rig.expect(&[News::Reconnecting]).await;
        rig.room.tell(Signal::State(None));
        rig.expect(&[News::Gone]).await;
        assert!(rig.room.is_closing() && !rig.room.is_online());
        let nothing = rig.room.play(Path::new("x"), oneshot::channel().0);
        assert!(matches!(nothing, Err(Silent::NotReady)));
    });
}

/// 主网关自己也断着，“离开”和“再进”过了几秒才一起办到：不是被踢了。
#[test]
fn an_answer_that_comes_late_is_not_a_kick() {
    run(async |server| {
        let mut rig = Rig::joined(&server).await;
        server.hang_up(4006);
        rig.expect(&[News::Reconnecting, News::Gateway(None)]).await;
        rig.expect(&[News::Gateway(Some(CHANNEL))]).await; // 没有回音，不再等了
        rig.room.tell(Signal::State(None));
        rig.state(CHANNEL);
        rig.server(&server, "第二个");
        rig.expect(&[News::Connected(CHANNEL)]).await;
        rig.room.tell(Signal::State(None)); // 这次真的被踢了
        rig.expect(&[News::Gone]).await;
    });
}

/// “离开”丢了、没办到，“再进”办到了：连上以后就不再等那次离开的回音。
#[test]
fn a_lost_request_is_forgotten_once_connected() {
    run(async |server| {
        let mut rig = Rig::joined(&server).await;
        server.hang_up(4006);
        rig.expect(&[News::Reconnecting, News::Gateway(None)]).await;
        rig.expect(&[News::Gateway(Some(CHANNEL))]).await;
        rig.state(CHANNEL);
        rig.server(&server, "第二个");
        rig.expect(&[News::Connected(CHANNEL)]).await;
        rig.room.tell(Signal::State(None)); // 真的被踢了
        rig.expect(&[News::Gone]).await;
    });
}

/// 正在连的时候又有变化：分得清断的是原来那条，还是刚连上的这条。
#[test]
fn changes_while_connecting_are_not_missed() {
    run(async |server| {
        let (room, _inbox) = Room::open(CHANNEL);
        let (mut visit, news) = (Visit::new(BOT, GUILD), |_| ());
        let hear = |visit: &mut Visit, signal| assert!(!visit.hear(&room, signal, &news));
        let place = |channel| Signal::State(Some((channel, "会话".into())));
        let address = |token: &str| Signal::Server(Some((server.endpoint(), token.into())));
        hear(&mut visit, place(CHANNEL));
        hear(&mut visit, address("第一个"));
        hear(&mut visit, Signal::Lost("原来那条".into()));
        assert!(visit.joining.is_some());
        while server.identified.borrow().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await; // 握手办完了，还没来得及看结果
        hear(&mut visit, Signal::Lost("刚连上就断".into()));
        assert!(visit.joining.is_none() && visit.used.is_none());
        assert_eq!(visit.failures, 1);
        hear(&mut visit, Signal::Lost("又说一遍".into()));
        assert_eq!(visit.failures, 1);
        // 正在连的时候被拖走：不再等原来的频道
        hear(&mut visit, place(CHANNEL));
        assert!(visit.joining.is_some());
        hear(&mut visit, place(OTHER));
        assert!(visit.joining.is_none() && visit.until.is_some());
        // 上一次的“离开”现在才办到：原来的地址不能再用，等新的
        visit.owed = 1;
        hear(&mut visit, Signal::State(None));
        hear(&mut visit, place(OTHER));
        assert!(visit.joining.is_none());
    });
}

/// 换频道：先离开，等确认了再进新的。
#[test]
fn switching_channels_leaves_first() {
    run(async |server| {
        let mut rig = Rig::joined(&server).await;
        rig.room.tell(Signal::Go(OTHER));
        assert!(rig.room.channel() == OTHER && !rig.room.is_online());
        rig.expect(&[News::Gateway(None)]).await;
        rig.state(CHANNEL); // 迟到的旧消息
        rig.room.tell(Signal::State(None));
        rig.expect(&[News::Gateway(Some(OTHER))]).await;
        rig.state(OTHER);
        rig.server(&server, "第二个");
        rig.expect(&[News::Connected(OTHER)]).await;
        // 语音服务器没了：等新的
        rig.room.tell(Signal::Server(None));
        rig.expect(&[News::Reconnecting]).await;
        rig.server(&server, "第三个");
        rig.expect(&[News::Connected(OTHER)]).await;
    });
}

/// 没有回音就重新来，一次比一次等得久。离开时没人确认也不会一直等。
#[test]
fn silence_is_not_waited_for_forever() {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_all().start_paused(true).build().unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, async {
        let start = Instant::now();
        let mut rig = Rig::open();
        rig.expect(&[News::Gateway(Some(CHANNEL))]).await;
        let mut next = async || rig.news.recv().await.unwrap();
        assert_eq!(next().await, News::Gateway(None));
        assert_eq!(start.elapsed().as_secs(), 15);
        assert_eq!(next().await, News::Gateway(Some(CHANNEL)));
        assert_eq!(start.elapsed().as_secs(), 18);
        rig.room.tell(Signal::Leave);
        rig.expect(&[News::Gateway(None), News::Gone]).await;
        assert_eq!(start.elapsed().as_secs(), 21);
    });
}

/// 每次一连上马上又断，也算一直连不上。撑过一阵子才重新数。
#[test]
fn a_connection_must_last_to_count_as_restored() {
    run(async |_| {
        tokio::time::pause();
        let (room, _inbox) = Room::open(CHANNEL);
        let mut visit = Visit::new(BOT, GUILD);
        let mut waits = Vec::new();
        for lasted in [0, 1, 29, 30, 5] {
            visit.since = Some(Instant::now());
            tokio::time::advance(Duration::from_secs(lasted)).await;
            visit.lost(&room, "断了", &|_| ());
            let wait = visit.until.unwrap() - Instant::now();
            waits.push(wait.as_secs());
        }
        assert_eq!(waits, [2, 5, 10, 2, 5]);
    });
}

/// 语音服务器一直连不上：每次多等一会儿再试。
#[test]
fn a_dead_voice_server_is_tried_less_and_less_often() {
    run(async |_| {
        tokio::time::pause();
        let mut rig = Rig::open();
        let mut waits = Vec::new();
        for _ in 0..3 {
            assert_eq!(rig.news.recv().await.unwrap(), News::Gateway(Some(CHANNEL)));
            let start = Instant::now();
            rig.state(CHANNEL);
            let nowhere = ("localhost:1".to_owned(), "令牌".to_owned());
            rig.room.tell(Signal::Server(Some(nowhere)));
            assert_eq!(rig.news.recv().await.unwrap(), News::Gateway(None));
            waits.push(start.elapsed().as_secs_f32());
            rig.room.tell(Signal::State(None));
        }
        assert!(
            waits[0] >= 2. && waits[1] >= 5. && waits[2] >= 10.,
            "{waits:?}"
        );
        assert!(waits[2] < 30., "{waits:?}");
    });
}
