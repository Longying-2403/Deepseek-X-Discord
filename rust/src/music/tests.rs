//! 点歌的队列：找歌、下载、排队、切歌、暂停、自动离开。语音和 B站都是假的，时间也是。
mod queue;
mod words;

use super::*;
use std::collections::HashMap;
use tokio::task::LocalSet;

const GUILD: u64 = 1;
const CHANNEL: u64 = 2000;
/// 点歌的人在的语音频道。
const VOICE: u64 = 500;
const OTHER: u64 = 501;
const LINK: &str = "https://www.bilibili.com/video/BV1xx411c7mD";
/// 假的视频默认的 UP主和时长。
const LABEL: &str = "（UP主：UP） [3:20]";
const NAMES: [(u64, &str); 3] = [(11, "阿明"), (12, "小雨"), (13, "阿杰")];
const RISK: &str = "B站暂时把请求拦下来了（风控），过几分钟再试";
const STUCK: &str = "⚠️ 语音一直连不上，我先离开了（队列清掉了），等一下再点";

#[derive(Default)]
struct FakeVoice {
    /// (服务器, 人) 在哪个语音频道，和它自己在哪个。
    users: RefCell<HashMap<(u64, u64), u64>>,
    bot: RefCell<HashMap<u64, u64>>,
    /// 频道里有几个人，不填就按 users 数。
    humans: Cell<Option<usize>>,
    playing: RefCell<HashMap<u64, Ended>>,
    played: RefCell<Vec<String>>,
    calls: RefCell<Vec<&'static str>>,
    refusal: RefCell<Option<Trouble>>,
    /// 进频道要等它放行。
    door: RefCell<Option<Rc<Flag>>>,
    not_ready: Cell<bool>,
    /// 接下来几次放不出来。
    broken: Cell<usize>,
}

impl FakeVoice {
    /// 正在放的这首放完了，或者放到一半出错。
    fn finish(&self, error: Option<&str>) {
        let ended = self.playing.borrow_mut().remove(&GUILD).expect("没在放歌");
        ended.send(error.map(str::to_owned)).unwrap();
    }
    fn played(&self) -> Vec<String> {
        self.played.borrow().clone()
    }
    fn here(&self) -> bool {
        self.bot.borrow().contains_key(&GUILD)
    }
}

impl Voice for Rc<FakeVoice> {
    fn user_channel(&self, guild: u64, user: u64) -> Option<u64> {
        self.users.borrow().get(&(guild, user)).copied()
    }
    fn bot_channel(&self, guild: u64) -> Option<u64> {
        self.bot.borrow().get(&guild).copied()
    }
    fn is_online(&self, guild: u64) -> bool {
        self.bot_channel(guild).is_some() && !self.not_ready.get()
    }
    fn guilds(&self) -> Vec<u64> {
        self.bot.borrow().keys().copied().collect()
    }
    fn listeners(&self, guild: u64) -> usize {
        let here = self.bot_channel(guild);
        let users = self.users.borrow();
        let inside = users
            .iter()
            .filter(|(who, at)| who.0 == guild && Some(**at) == here);
        self.humans.get().unwrap_or(inside.count())
    }
    fn channel_name(&self, channel: u64) -> String {
        format!("语音{channel}")
    }
    async fn connect(&self, guild: u64, channel: u64) -> Result<(), Trouble> {
        let door = self.door.borrow().clone();
        if let Some(door) = door {
            door.wait().await;
        }
        if let Some(trouble) = self.refusal.borrow().clone() {
            return Err(trouble);
        }
        self.bot.borrow_mut().insert(guild, channel);
        Ok(())
    }
    fn play(&self, guild: u64, file: &Path, ended: Ended) -> Result<(), Silent> {
        if self.not_ready.get() {
            return Err(Silent::NotReady);
        }
        if self.broken.get() > 0 {
            self.broken.set(self.broken.get() - 1);
            return Err(Silent::Failed("内存不够".into()));
        }
        let before = self.playing.borrow_mut().insert(guild, ended);
        assert!(before.is_none(), "上一首还在放");
        let file = file.to_str().unwrap().replace('\\', "/");
        self.played.borrow_mut().push(file);
        Ok(())
    }
    fn pause(&self, _: u64) {
        self.calls.borrow_mut().push("pause");
    }
    fn resume(&self, _: u64) {
        self.calls.borrow_mut().push("resume");
    }
    fn stop(&self, guild: u64) {
        self.calls.borrow_mut().push("stop");
        let ended = self.playing.borrow_mut().remove(&guild);
        let _ = ended.map(|ended| ended.send(None));
    }
    async fn disconnect(&self, guild: u64) {
        self.calls.borrow_mut().push("disconnect");
        self.bot.borrow_mut().remove(&guild);
        self.playing.borrow_mut().remove(&guild);
    }
}

type Info = Result<(String, String, f64), Trouble>;

#[derive(Default)]
struct FakeSource {
    /// 歌名搜到的网址，网址的信息。
    found: RefCell<HashMap<String, Vec<String>>>,
    infos: RefCell<HashMap<String, Info>>,
    /// 搜索、下载要等它放行。
    gates: RefCell<HashMap<String, Rc<Flag>>>,
    fail: RefCell<HashMap<String, Trouble>>,
    /// 下载前被 B站拦下来，只拦一次。
    risk: RefCell<Option<String>>,
    searches: RefCell<Vec<String>>,
    resolves: RefCell<Vec<String>>,
    downloads: RefCell<Vec<String>>,
    discarded: RefCell<Vec<String>>,
}

impl FakeSource {
    fn gate(&self, url: &str) -> Rc<Flag> {
        self.gates
            .borrow_mut()
            .entry(url.into())
            .or_default()
            .clone()
    }
    async fn pass(&self, name: &str) {
        let gate = self.gates.borrow().get(name).cloned();
        if let Some(gate) = gate {
            gate.wait().await;
        }
    }
}

impl Source for Rc<FakeSource> {
    type Audio = ();
    async fn search(&self, query: &str, _: &Asker) -> Result<Vec<String>, Trouble> {
        self.searches.borrow_mut().push(query.into());
        self.pass(query).await;
        Ok(self.found.borrow().get(query).cloned().unwrap_or_default())
    }
    async fn resolve(&self, url: &str) -> Result<Song<()>, Trouble> {
        self.resolves.borrow_mut().push(url.into());
        let info = self.infos.borrow().get(url).cloned();
        let missing = || Err(Trouble::new("这个视频不存在，或者已经被删了"));
        let (title, uploader, seconds) = info.unwrap_or_else(missing)?;
        Ok(Song {
            url: url.into(),
            title,
            uploader,
            seconds: Some(seconds),
            audio: (),
        })
    }
    async fn download(&self, track: &Track<()>) -> Result<PathBuf, Missed> {
        let url = &track.song.url;
        self.downloads.borrow_mut().push(url.clone());
        self.pass(url).await; // 取消了也停不下来，照样下完
        if self.risk.borrow_mut().take_if(|risk| risk == url).is_some() {
            return Err(Missed::Later(RISK.into()));
        }
        if let Some(trouble) = self.fail.borrow().get(url) {
            return Err(Missed::Trouble(trouble.clone()));
        }
        let name = url.rsplit('/').next().unwrap();
        let count = self.downloads.borrow().len();
        Ok(format!("/cache/{name}-{count}.m4a").into())
    }
    fn discard(&self, file: &Path) {
        let file = file.to_str().unwrap().to_owned();
        self.discarded.borrow_mut().push(file);
    }
}

#[derive(Clone)]
struct Rig {
    player: Player<Rc<FakeSource>, Rc<FakeVoice>>,
    voice: Rc<FakeVoice>,
    source: Rc<FakeSource>,
    said: Rc<RefCell<Vec<String>>>,
    clock: Rc<Cell<f64>>,
}

/// 时间会自己快进，“等 15 秒”马上就到。
fn run(test: impl AsyncFnOnce(Rig)) {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_time().start_paused(true).build().unwrap();
    LocalSet::new().block_on(&runtime, async {
        let rig = Rig::new();
        test(rig.clone()).await;
    });
}

/// 让后台的事都办完。
async fn settle() {
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
}

fn asker(guild: u64, user: u64) -> Asker {
    let name = NAMES.iter().find(|(id, _)| *id == user);
    Asker {
        guild,
        channel: CHANNEL,
        user,
        name: name.map_or("谁", |(_, name)| name).into(),
    }
}
fn av(number: usize) -> String {
    format!("https://www.bilibili.com/video/av{number}")
}

impl Rig {
    fn new() -> Self {
        let (voice, source): (Rc<FakeVoice>, Rc<FakeSource>) = Default::default();
        let said = Rc::new(RefCell::new(Vec::new()));
        let clock = Rc::new(Cell::new(1000.));
        for (user, _) in NAMES {
            voice.users.borrow_mut().insert((GUILD, user), VOICE);
        }
        let say = {
            let said = said.clone();
            move |channel, text| {
                assert_eq!(channel, CHANNEL);
                said.borrow_mut().push(text);
            }
        };
        let now = clock.clone();
        let player = Player::new(source.clone(), voice.clone(), say, move || now.get());
        Self {
            player,
            voice,
            source,
            said,
            clock,
        }
    }
    fn add(&self, url: impl Into<String>, title: &str) -> String {
        let url = url.into();
        let info = (title.into(), "UP".into(), 200.);
        self.source.infos.borrow_mut().insert(url.clone(), Ok(info));
        url
    }
    /// 几首歌，av 号从 first 开始。
    fn songs(&self, first: usize, count: usize) -> Vec<String> {
        (0..count)
            .map(|i| self.add(av(first + i), &format!("歌{i}")))
            .collect()
    }
    async fn play(&self, query: &str) -> String {
        self.play_as(11, query).await
    }
    async fn play_as(&self, user: u64, query: &str) -> String {
        self.player.play(&asker(GUILD, user), query, None).await
    }
    fn queue(&self) -> String {
        self.player.queue_text(GUILD, "\n")
    }
    /// 排着的歌名。
    fn waiting(&self) -> Vec<String> {
        let titles = self.player.with(GUILD, |g| {
            g.queue.iter().map(|t| t.song.title.clone()).collect()
        });
        titles.unwrap_or_default()
    }
    fn current(&self) -> String {
        let title = self
            .player
            .with(GUILD, |g| g.current.as_ref().map(|t| t.song.title.clone()));
        title.flatten().unwrap_or_default()
    }
    async fn finish(&self) {
        self.voice.finish(None);
        settle().await;
    }
    async fn tick_after(&self, seconds: f64) {
        self.clock.set(self.clock.get() + seconds);
        self.player.tick().await;
        settle().await;
    }
    fn said(&self) -> Vec<String> {
        self.said.borrow().clone()
    }
    fn downloads(&self) -> Vec<String> {
        self.source.downloads.borrow().clone()
    }
}

#[test]
fn a_link_plays_right_away() {
    run(async |r| {
        let stranger = r.play_as(99, LINK).await;
        assert_eq!(stranger, "点歌的人要先进一个语音频道，我才知道去哪里放");
        assert!(r.source.resolves.borrow().is_empty());

        let info = ("晴天".into(), "周杰伦".into(), 270.);
        r.source.infos.borrow_mut().insert(LINK.into(), Ok(info));
        let out = r
            .play(&format!("放这个 {LINK}?p=1&share_source=copy"))
            .await;
        assert_eq!(out, "开始播放：《晴天》（UP主：周杰伦） [4:30]");
        assert_eq!(*r.source.resolves.borrow(), [LINK]);
        assert_eq!(r.voice.bot_channel(GUILD), Some(VOICE));
        settle().await;
        // 结果已经告诉点歌的人了，频道里不用再说
        assert!(r.said().is_empty());
        assert_eq!(r.voice.played().len(), 1);
        assert!(r.queue().contains("正在放：《晴天》"));
        assert_eq!(
            r.player.status(GUILD).unwrap(),
            "语音频道「语音500」正在放：《晴天》（UP主：周杰伦） [4:30]，阿明 点的"
        );
    });
}

#[test]
fn the_queue_moves_on_by_itself() {
    run(async |r| {
        r.add(LINK, "晴天");
        r.add(av(170001), "稻香");
        assert!(r.play(LINK).await.starts_with("开始播放"));
        let out = r.play_as(12, "av170001").await;
        assert_eq!(out, format!("加进队列了（前面还有 1 首）：《稻香》{LABEL}"));
        settle().await;
        assert!(r.queue().contains("1. 《稻香》"));
        r.finish().await;
        assert_eq!(r.voice.played()[1], "/cache/av170001-2.m4a");
        assert_eq!(
            r.said(),
            [format!("🎵 现在放：《稻香》{LABEL}（小雨 点的）")]
        );
        // 放完的删掉
        assert_eq!(*r.source.discarded.borrow(), ["/cache/BV1xx411c7mD-1.m4a"]);
        r.finish().await;
        assert_eq!(r.queue(), "现在没在放歌");
        assert_eq!(r.player.status(GUILD), None);
    });
}

#[test]
fn skipping_twice_in_a_row_skips_two_songs() {
    run(async |r| {
        for url in r.songs(100000, 3) {
            r.play(&url).await;
        }
        settle().await;
        let out = r.player.skip(GUILD, 12, None);
        assert_eq!(out, format!("跳过了《歌0》{LABEL}，接下来放《歌1》{LABEL}"));
        // 上一首停掉的消息还没到：跳过的是歌1，不是又跳一次歌0
        let out = r.player.skip(GUILD, 11, None);
        assert_eq!(out, format!("跳过了《歌1》{LABEL}，接下来放《歌2》{LABEL}"));
        settle().await;
        let files = [
            "/cache/av100000-1.m4a",
            "/cache/av100001-2.m4a",
            "/cache/av100002-3.m4a",
        ];
        assert_eq!(r.voice.played(), files);
        assert!(r.queue().contains("正在放：《歌2》"));
        assert!(r.said().is_empty()); // 切歌的回复里已经说了接下来放什么
        let out = r.player.skip(GUILD, 11, None);
        assert_eq!(out, format!("跳过了《歌2》{LABEL}，后面没有歌了"));
    });
}

#[test]
fn controls_need_the_same_voice_channel() {
    run(async |r| {
        r.add(LINK, "晴天");
        r.play(LINK).await;
        r.voice.users.borrow_mut().insert((GUILD, 13), OTHER);
        const AWAY: &str = "要在我放歌的「语音500」里才能操作";
        // 在别的语音频道，或者不在语音频道里
        for user in [13, 99] {
            assert_eq!(r.player.skip(GUILD, user, None), AWAY);
            assert_eq!(r.player.pause(GUILD, user), AWAY);
            assert_eq!(r.player.resume(GUILD, user), AWAY);
            assert_eq!(r.player.stop(GUILD, user).await, AWAY);
            assert_eq!(r.player.clear(GUILD, user, None), AWAY);
            assert_eq!(r.player.remove(GUILD, user, &[], None), AWAY);
        }
        assert_eq!(r.player.pause(GUILD, 12), format!("暂停了《晴天》{LABEL}"));
        assert_eq!(r.player.pause(GUILD, 12), "已经暂停了");
        assert!(r.queue().contains("暂停中：《晴天》"));
        assert!(r.player.status(GUILD).unwrap().contains("暂停在"));
        assert_eq!(r.player.resume(GUILD, 11), format!("继续放《晴天》{LABEL}"));
        assert_eq!(r.player.resume(GUILD, 11), "没有暂停，正在放");
        assert_eq!(*r.voice.calls.borrow(), ["pause", "resume"]);

        let out = r.play_as(13, LINK).await;
        assert_eq!(out, "我正在「语音500」放歌，过来一起听，或者等那边放完");
        r.finish().await;
        // 放完了：可以换过去
        assert!(r.play_as(13, LINK).await.starts_with("开始播放"));
        assert_eq!(r.voice.bot_channel(GUILD), Some(OTHER));
    });
}

#[test]
fn stopping_clears_everything() {
    run(async |r| {
        let (a, b) = (r.add(LINK, "晴天"), r.add(av(200000), "稻香"));
        let gate = r.source.gate(&b); // 第二首还在下载
        r.play(&a).await;
        r.play(&b).await;
        settle().await;
        assert!(r.queue().contains("（下载中）"));
        let out = r.player.stop(GUILD, 12).await;
        assert_eq!(out, "停了，我先离开语音频道（后面排着的 1 首也清掉了）");
        assert!(!r.voice.here());
        gate.set();
        settle().await;
        assert_eq!(r.voice.played(), ["/cache/BV1xx411c7mD-1.m4a"]); // 没下完的那首不会再放
        let files = ["/cache/BV1xx411c7mD-1.m4a", "/cache/av200000-2.m4a"];
        assert_eq!(*r.source.discarded.borrow(), files);
        assert_eq!(r.player.stop(GUILD, 12).await, "我没在语音频道里");
        assert!(r.said().is_empty());
    });
}

#[test]
fn the_first_song_may_take_long_to_download() {
    run(async |r| {
        r.add(LINK, "晴天");
        let gate = r.source.gate(LINK);
        let out = r.play(LINK).await;
        assert_eq!(out, format!("正在下载《晴天》{LABEL}，下好了马上开始放"));
        assert_eq!(r.player.pause(GUILD, 11), "第一首还没开始放（还在下载）");
        gate.set();
        settle().await;
        assert_eq!(r.voice.played().len(), 1);
        // 之前没说开始放：现在说
        assert_eq!(
            r.said(),
            [format!("🎵 现在放：《晴天》{LABEL}（阿明 点的）")]
        );
    });
    run(async |r| {
        r.add(LINK, "晴天");
        let gate = r.source.gate(LINK);
        r.play(LINK).await;
        let out = r.player.skip(GUILD, 11, None);
        assert_eq!(out, format!("跳过了《晴天》{LABEL}，后面没有歌了"));
        gate.set();
        settle().await;
        assert!(r.voice.played().is_empty() && r.said().is_empty());
    });
    run(async |r| {
        r.add(LINK, "晴天");
        r.source.gate(LINK);
        r.play(LINK).await;
        let out = r.player.stop(GUILD, 11).await;
        assert_eq!(out, "停了，我先离开语音频道（后面排着的 1 首也清掉了）");
    });
}

#[test]
fn failed_downloads_are_explained_once() {
    run(async |r| {
        let (a, b) = (r.add(LINK, "晴天"), r.add(av(300000), "稻香"));
        let region = "这个视频在这里看不了（地区限制）";
        r.source
            .fail
            .borrow_mut()
            .insert(a.clone(), Trouble::new(region));
        assert_eq!(r.play(&a).await, region); // 马上要放的那首：直接告诉点歌的人
        settle().await;
        assert!(r.said().is_empty());
        r.source.fail.borrow_mut().clear();
        let paid = "这个视频要登录、开大会员或者付费才能看";
        r.source
            .fail
            .borrow_mut()
            .insert(b.clone(), Trouble::new(paid));
        r.play(&a).await;
        assert!(r.play(&b).await.starts_with("加进队列了"));
        settle().await;
        assert_eq!(
            r.said(),
            [format!("⚠️ 《稻香》{LABEL}下载失败（{paid}），跳过")]
        );
        assert!(!r.queue().contains("稻香"));
    });
}

#[test]
fn links_and_names_that_cannot_be_played() {
    run(async |r| {
        for (query, want) in [
            ("https://live.bilibili.com/21452505", "这是直播，直播不放"),
            (
                "放 https://youtu.be/dQw4w9WgXcQ",
                "现在只能放 B站的，YouTube 的放不了",
            ),
            ("https://music.163.com/song?id=1", "只能放 B站的视频链接"),
            ("  ", "没说要放什么"),
            ("不存在的歌", "在 B站没找到「不存在的歌」"),
        ] {
            assert_eq!(r.play(query).await, want);
        }
        let live = Err(Trouble::new("这是直播，直播不放"));
        r.source.infos.borrow_mut().insert(LINK.into(), live);
        assert_eq!(r.play("BV1xx411c7mD").await, "这是直播，直播不放");
        assert!(r.voice.played().is_empty());
        let denied = "我没有进「语音500」的权限（要给 bot「连接」权限）";
        *r.voice.refusal.borrow_mut() = Some(Trouble::new(denied));
        r.add(LINK, "晴天");
        assert_eq!(r.play(LINK).await, denied);
        assert!(r.downloads().is_empty());
        assert_eq!(r.queue(), "现在没在放歌");
    });
}

#[test]
fn the_next_result_is_tried_when_one_cannot_be_played() {
    run(async |r| {
        let found: Vec<_> = (400000..400004).map(av).collect();
        r.source
            .found
            .borrow_mut()
            .insert("晴天".into(), found.clone());
        r.add(&*found[1], "晴天");
        assert!(r.play("晴天").await.starts_with("开始播放：《晴天》"));
        assert_eq!(*r.source.resolves.borrow(), found[..2]);
        let out = r.play("BV1yy411c7mD").await;
        assert_eq!(out, "这个视频不存在，或者已经被删了");
        assert_eq!(*r.source.searches.borrow(), ["晴天"]); // 贴链接不用搜

        // 都不行就说第一个的原因，最多试三个
        r.source.resolves.borrow_mut().clear();
        r.source
            .found
            .borrow_mut()
            .insert("稻香".into(), (1..5).map(av).collect());
        assert_eq!(r.play("稻香").await, "这个视频不存在，或者已经被删了");
        assert_eq!(r.source.resolves.borrow().len(), 3);

        // 被风控了就别再一个个去试
        r.source.resolves.borrow_mut().clear();
        r.source
            .infos
            .borrow_mut()
            .insert(av(1), Err(Trouble::stop(RISK)));
        assert_eq!(r.play("稻香").await, RISK);
        assert_eq!(r.source.resolves.borrow().len(), 1);
    });
}

#[test]
fn a_voice_connection_that_is_not_ready_is_tried_again() {
    run(async |r| {
        r.add(LINK, "晴天");
        r.voice.not_ready.set(true);
        let out = r.play(LINK).await;
        assert_eq!(out, format!("下载好了，等一下就开始放：《晴天》{LABEL}"));
        r.voice.not_ready.set(false);
        r.tick_after(1.).await;
        assert_eq!(r.voice.played().len(), 1);
        assert_eq!(
            r.said(),
            [format!("🎵 现在放：《晴天》{LABEL}（阿明 点的）")]
        );
    });
    // 一直连不上：先离开
    run(async |r| {
        r.add(LINK, "晴天");
        r.voice.not_ready.set(true);
        r.play(LINK).await;
        r.tick_after(0.).await;
        assert!(r.voice.here());
        r.tick_after(60.).await;
        assert!(!r.voice.here());
        assert_eq!(r.said(), [STUCK]);
    });
}

/// 放到一半语音断了：连上了接着放，一直连不上就离开，不会一直说“正在放”。
#[test]
fn a_song_does_not_hang_on_a_dead_connection() {
    run(async |r| {
        r.play(&r.songs(830000, 1)[0]).await; // 后面没有别的歌
        settle().await;
        for seconds in [0., 59.] {
            r.voice.not_ready.set(true);
            r.tick_after(1.).await;
            r.tick_after(59.).await;
            r.voice.not_ready.set(false); // 连上了：重新算
            r.tick_after(seconds).await;
        }
        assert!(r.voice.here() && r.said().is_empty());
        r.voice.not_ready.set(true);
        r.tick_after(1.).await;
        r.tick_after(60.).await;
        assert!(!r.voice.here());
        assert_eq!(r.said(), [STUCK]);
        assert_eq!(r.queue(), "现在没在放歌");
    });
}

#[test]
fn a_short_interruption_does_not_make_it_leave_later() {
    run(async |r| {
        let urls = r.songs(860000, 3);
        let gate = r.source.gate(&urls[2]); // 很长的视频，还在下载
        for url in &urls {
            r.play(url).await;
        }
        settle().await;
        r.voice.not_ready.set(true); // 歌0 放完的那一下语音刚好在重连
        r.finish().await;
        r.player.skip(GUILD, 11, None); // 歌1 被切掉，歌2 还在下载
        r.voice.not_ready.set(false); // 一秒后语音好了
        r.tick_after(65.).await;
        assert!(r.voice.here() && r.said().is_empty());
        gate.set();
        settle().await;
        assert!(
            r.voice
                .played()
                .last()
                .unwrap()
                .starts_with("/cache/av860002")
        );
    });
}

#[test]
fn a_song_that_will_not_start_is_tried_twice() {
    run(async |r| {
        for url in r.songs(820000, 3) {
            r.play(&url).await;
        }
        settle().await;
        r.voice.broken.set(3);
        r.finish().await;
        // 第一次放不出来：先留着，不马上跳过，也不连着跳过整个队列
        assert!(r.said().is_empty());
        r.tick_after(1.).await;
        assert_eq!(r.said(), [format!("⚠️ 《歌1》{LABEL}放不出来，跳过")]);
        assert!(r.queue().contains("1. 《歌2》"));
        r.tick_after(1.).await;
        assert!(
            r.voice
                .played()
                .last()
                .unwrap()
                .starts_with("/cache/av820002")
        );
        assert_eq!(r.said().len(), 2);
        assert!(r.said()[1].starts_with("🎵 现在放：《歌2》"));
    });
    run(async |r| {
        for url in r.songs(850000, 2) {
            r.play(&url).await;
        }
        settle().await;
        r.voice.finish(Some("解码出错"));
        settle().await;
        assert_eq!(
            r.said()[0],
            format!("⚠️ 《歌0》{LABEL}放到一半出错了，跳过")
        );
        assert!(r.said()[1].starts_with("🎵 现在放：《歌1》"));
    });
}

#[test]
fn it_leaves_when_nobody_needs_it() {
    run(async |r| {
        r.add(LINK, "晴天");
        r.play(LINK).await;
        r.finish().await;
        r.tick_after(299.).await;
        assert!(r.voice.here());
        r.tick_after(2.).await;
        assert!(!r.voice.here() && r.said().is_empty());
    });
    run(async |r| {
        r.add(LINK, "晴天");
        r.play(LINK).await;
        r.voice.humans.set(Some(0));
        r.tick_after(0.).await;
        r.tick_after(60.).await;
        r.voice.humans.set(Some(1)); // 有人回来了：重新算
        r.tick_after(60.).await;
        r.voice.humans.set(Some(0));
        r.tick_after(0.).await;
        assert!(r.voice.here());
        r.tick_after(120.).await;
        assert!(!r.voice.here());
        assert_eq!(r.said(), ["👋 语音频道里没人了，我先走了"]);
    });
    // 在语音频道里，却没有在放歌的记录
    run(async |r| {
        r.voice.bot.borrow_mut().insert(GUILD, VOICE);
        r.tick_after(0.).await;
        assert_eq!(*r.voice.calls.borrow(), ["disconnect"]);
    });
}

#[test]
fn being_kicked_out_is_said_once() {
    run(async |r| {
        for url in r.songs(700000, 2) {
            r.play(&url).await;
        }
        settle().await;
        r.voice.bot.borrow_mut().clear(); // 被管理员踢出语音频道，正在放的那首跟着停了
        r.finish().await;
        assert!(r.said().is_empty()); // 不会对队列里每一首都说一句“放不出来”
        r.tick_after(1.).await;
        assert_eq!(r.said(), ["⚠️ 语音连接断了，播放队列清掉了"]);
        assert_eq!(r.queue(), "现在没在放歌");
        assert_eq!(r.voice.played().len(), 1);
    });
}

/// 只先下载接下来的两首，一首一首来。别的服务器不用等。
#[test]
fn only_the_next_two_are_downloaded() {
    run(async |r| {
        let urls = r.songs(800000, 6);
        for url in &urls {
            r.play(url).await;
        }
        settle().await;
        assert_eq!(r.downloads(), urls[..3]);
        assert!(r.queue().contains("4. 《歌4》"));
        r.finish().await;
        assert_eq!(r.downloads(), urls[..4]); // 往前走了一首：再下载一首
        assert!(r.voice.played()[1].starts_with("/cache/av800001"));
    });
    run(async |r| {
        let urls = r.songs(810000, 4);
        let elsewhere = GUILD + 1;
        r.voice.users.borrow_mut().insert((elsewhere, 21), 900);
        let gate = r.source.gate(&urls[1]); // 这个服务器的第二首下载很慢
        for url in &urls[..3] {
            r.play(url).await;
        }
        settle().await;
        assert_eq!(r.downloads(), urls[..2]);
        let out = r.player.play(&asker(elsewhere, 21), &urls[3], None).await;
        assert!(out.starts_with("开始播放"), "{out}");
        gate.set();
        settle().await;
        let order = [0, 1, 3, 2].map(|i| urls[i].clone());
        assert_eq!(r.downloads(), order);
    });
}

#[test]
fn risk_control_pauses_downloads_instead_of_skipping() {
    run(async |r| {
        let urls = r.songs(870000, 4);
        *r.source.risk.borrow_mut() = Some(urls[1].clone());
        for url in &urls {
            r.play(url).await;
        }
        settle().await;
        assert_eq!(r.downloads(), urls[..2]); // 排在后面等着下载的那首也先不下载
        let notice = "⚠️ B站暂时把请求拦下来了（风控），后面的歌过几分钟再接着下载";
        assert_eq!(r.said(), [notice]); // 只说一次，不跳过
        assert_eq!(r.queue().lines().count(), 4);
        r.finish().await;
        r.tick_after(179.).await;
        assert_eq!(r.voice.played().len(), 1);
        r.tick_after(1.).await;
        assert_eq!(r.voice.played().len(), 2); // 等够了：按顺序接着下载，接着放
        assert_eq!(
            r.said()[1..],
            [format!("🎵 现在放：《歌1》{LABEL}（阿明 点的）")]
        );
        assert!(r.queue().contains("1. 《歌2》"));
        assert_eq!(r.downloads(), [&urls[..2], &urls[1..]].concat());
    });
    run(async |r| {
        let urls = r.songs(880000, 3);
        *r.source.risk.borrow_mut() = Some(urls[1].clone());
        for url in &urls[..2] {
            r.play(url).await;
        }
        settle().await;
        let out = r.player.skip(GUILD, 12, None);
        let held = "B站暂时把请求拦下来了（风控）";
        assert_eq!(
            out,
            format!("跳过了《歌0》{LABEL}，{held}，下一首《歌1》{LABEL}过几分钟再开始下载")
        );
        r.player.skip(GUILD, 11, None);
        let out = r.play(&urls[2]).await; // 不用等，直接说
        assert_eq!(out, format!("{held}，《歌2》{LABEL}过几分钟再开始下载"));
    });
}

/// 等够了就能接着下载，不用等到下一次定时检查。又被拦下来也不再说一遍。
#[test]
fn a_new_song_after_the_pause_is_tried_at_once() {
    run(async |r| {
        let urls = r.songs(890000, 4);
        *r.source.risk.borrow_mut() = Some(urls[1].clone());
        r.play(&urls[0]).await;
        r.play(&urls[1]).await;
        settle().await;
        assert_eq!(r.said().len(), 1);
        r.clock.set(r.clock.get() + 181.);
        r.player.clear(GUILD, 11, None);
        r.player.skip(GUILD, 11, None);
        assert!(r.play(&urls[2]).await.starts_with("开始播放"));
        *r.source.risk.borrow_mut() = Some(urls[3].clone());
        r.play(&urls[3]).await;
        settle().await;
        assert_eq!(r.said().len(), 1);
        assert_eq!(r.waiting(), ["歌3"]);
    });
}

/// 有人正在点歌的时候，定时检查和离开都不会把它带走。
#[test]
fn it_stays_while_someone_is_asking() {
    run(async |r| {
        r.voice.bot.borrow_mut().insert(GUILD, VOICE);
        let gate = r.source.gate("晴天");
        let url = r.add(LINK, "晴天");
        r.source.found.borrow_mut().insert("晴天".into(), vec![url]);
        let checking = async {
            settle().await;
            r.player.tick().await;
            assert!(r.voice.here());
            gate.set();
        };
        let (out, ()) = tokio::join!(r.play("晴天"), checking);
        assert!(out.starts_with("开始播放"), "{out}");

        // 有人叫它停下，同时又有人的歌正要进频道
        let door = Rc::new(Flag::default());
        *r.voice.door.borrow_mut() = Some(door.clone());
        let next = r.add(av(1), "稻香");
        let stopping = async {
            settle().await;
            let opening = async {
                settle().await;
                door.set();
            };
            tokio::join!(r.player.stop(GUILD, 12), opening).0
        };
        let (out, stopped) = tokio::join!(r.play(&next), stopping);
        assert_eq!(stopped, "停了，我先离开语音频道");
        assert!(out.starts_with("开始播放：《稻香》"), "{out}");
        assert!(r.voice.here());
    });
}
