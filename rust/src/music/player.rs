//! 每个服务器一个播放队列：点歌、下载、接着放下一首、没人了就离开。
use super::{
    Asker, Missed, Silent, Source, Stage, Track, Trouble, Voice, links, queue::Round, same,
};
use crate::textutil::one_line;
use regex::Regex;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::LazyLock,
    time::Duration,
};
use tokio::{
    sync::{Mutex, oneshot},
    task::JoinSet,
    time::timeout,
};

/// 放完了这么久没人点歌，离开语音频道。
const IDLE_LEAVE: f64 = 300.;
/// 语音频道里只剩它这么久，离开。
const ALONE_LEAVE: f64 = 120.;
/// 有歌要放，语音却一直在重连，这么久就先离开，队列清掉。
const STUCK_LEAVE: f64 = 60.;
/// 点的歌马上就轮到时，等它下载这么久。下好了就说“开始播放”，还没好就先说“正在下载”。
const READY_WAIT: Duration = Duration::from_secs(15);
/// 被 B站拦下来以后，这个服务器后面的歌先等这么久再接着下载。
const HOLD: f64 = 180.;
/// 按歌名找到的结果，前面的放不了就换下一个，最多试几个。
const MAX_TRIES: usize = 3;
/// 先下载队列里接下来的几首。不是全部：队列很长、视频很长时，硬盘和网速都吃不消。
const PREFETCH: usize = 2;
/// 下载好的一首放不出来，最多试几次。偶尔一次可能是临时的问题。
const PLAY_TRIES: u32 = 2;

/// 一个服务器的播放队列。
pub(super) struct Guild<A> {
    pub queue: VecDeque<Rc<Track<A>>>,
    pub current: Option<Rc<Track<A>>>,
    pub paused: bool,
    /// 放歌的提示发到哪里，就是最后一次点歌的频道。
    channel: u64,
    idle_since: Option<f64>,
    alone_since: Option<f64>,
    stuck_since: Option<f64>,
    /// 被 B站拦下来了：这之前先不下载后面的歌，和原因。
    hold: Option<(f64, String)>,
    /// 刚切过歌。切歌的回复里已经说了接下来放什么，频道里不用再说。
    pub skipped: bool,
}

pub(super) struct Inner<S: Source, V> {
    pub source: S,
    pub voice: V,
    say: Box<dyn Fn(u64, String)>,
    clock: Box<dyn Fn() -> f64>,
    pub guilds: RefCell<HashMap<u64, Guild<S::Audio>>>,
    /// 进、出语音频道一次只做一件。
    doors: RefCell<HashMap<u64, Rc<Mutex<()>>>>,
    /// 同一个服务器一首一首下载。
    turns: RefCell<HashMap<u64, Rc<Mutex<()>>>>,
    /// 正在点歌（找歌、拿信息、进频道）的数量。这期间定时检查别把它当成没事干。
    busy: RefCell<HashMap<u64, usize>>,
    tasks: RefCell<JoinSet<()>>,
    serials: Cell<u64>,
}

pub struct Player<S: Source, V>(pub(super) Rc<Inner<S, V>>);
impl<S: Source, V> Clone for Player<S, V> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

struct Busy<'a>(&'a RefCell<HashMap<u64, usize>>, u64);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut busy = self.0.borrow_mut();
        if let Some(count) = busy.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                busy.remove(&self.1);
            }
        }
    }
}

impl<S: Source + 'static, V: Voice + 'static> Player<S, V> {
    /// say 在文字频道里说一句话：自动放下一首、下载失败、离开的时候。clock 是现在的时间，单位是秒。
    pub fn new(
        source: S,
        voice: V,
        say: impl Fn(u64, String) + 'static,
        clock: impl Fn() -> f64 + 'static,
    ) -> Self {
        Self(Rc::new(Inner {
            source,
            voice,
            say: Box::new(say),
            clock: Box::new(clock),
            guilds: Default::default(),
            doors: Default::default(),
            turns: Default::default(),
            busy: Default::default(),
            tasks: Default::default(),
            serials: Cell::new(1),
        }))
    }

    pub(super) fn with<T>(
        &self,
        id: u64,
        work: impl FnOnce(&mut Guild<S::Audio>) -> T,
    ) -> Option<T> {
        self.0.guilds.borrow_mut().get_mut(&id).map(work)
    }
    fn now(&self) -> f64 {
        (self.0.clock)()
    }
    fn say(&self, channel: u64, text: String) {
        (self.0.say)(channel, text);
    }
    fn spawn(&self, work: impl Future<Output = ()> + 'static) {
        let mut tasks = self.0.tasks.borrow_mut();
        while tasks.try_join_next().is_some() {}
        tasks.spawn_local(work);
    }
    fn door(&self, id: u64) -> Rc<Mutex<()>> {
        self.0.doors.borrow_mut().entry(id).or_default().clone()
    }
    pub(super) fn discard(&self, track: &Track<S::Audio>) {
        if let Some(file) = track.file.borrow_mut().take() {
            self.0.source.discard(&file);
        }
    }

    /// 点一首歌，query 是歌名或者 B站链接。round 是模型同一轮里写的几个动作共用的记录。
    pub async fn play(
        &self,
        asker: &Asker,
        query: &str,
        mut round: Option<&mut Round<S::Audio>>,
    ) -> String {
        if let Some(round) = round.as_deref_mut() {
            round.tried.push((asker.user, None));
        }
        let Some(channel) = self.0.voice.user_channel(asker.guild, asker.user) else {
            return "点歌的人要先进一个语音频道，我才知道去哪里放".into();
        };
        if let Some(problem) = self.elsewhere(asker.guild, channel) {
            return problem;
        }
        let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if query.is_empty() {
            return "没说要放什么".into();
        }
        *self.0.busy.borrow_mut().entry(asker.guild).or_default() += 1;
        let _busy = Busy(&self.0.busy, asker.guild);
        let track = match self.find(asker, &query).await {
            Ok(track) => Rc::new(track),
            Err(problem) => return problem,
        };
        self.enqueue(asker, channel, track, round).await
    }

    /// 找到能放的一首。
    async fn find(&self, asker: &Asker, query: &str) -> Result<Track<S::Audio>, String> {
        let urls = match links::all_links(query).into_iter().next() {
            Some(link) => vec![link],
            None => {
                if let Some(why) = links::unsupported(query) {
                    return Err(why.into());
                }
                let found = self.0.source.search(query, asker).await;
                found.map_err(|trouble| trouble.text)?
            }
        };
        if urls.is_empty() {
            return Err(format!("在 B站没找到「{}」", one_line(query, 40)));
        }
        let mut first: Option<String> = None;
        for url in urls.iter().take(MAX_TRIES) {
            match self.0.source.resolve(url).await {
                Ok(song) => return Ok(Track::new(song, asker.user, asker.name.clone())),
                Err(Trouble { text, retry }) => {
                    first.get_or_insert(text);
                    if !retry {
                        break;
                    }
                }
            }
        }
        Err(first.unwrap_or_else(|| "没找到能放的".into()))
    }

    /// 进语音频道，排进队列。马上就轮到的等一会儿，看下载得怎么样。
    async fn enqueue(
        &self,
        asker: &Asker,
        channel: u64,
        mut track: Rc<Track<S::Audio>>,
        round: Option<&mut Round<S::Audio>>,
    ) -> String {
        let id = asker.guild;
        let ahead = {
            // 正在离开的话，等它离开完再进
            let door = self.door(id);
            let _door = door.lock().await;
            if let Some(problem) = self.elsewhere(id, channel) {
                return problem;
            }
            if let Err(trouble) = self.0.voice.connect(id, channel).await {
                return trouble.text;
            }
            let serial = self.0.serials.get();
            self.0.serials.set(serial + 1);
            Rc::get_mut(&mut track).expect("还没有别人用它").serial = serial;
            let mut guilds = self.0.guilds.borrow_mut();
            let g = guilds.entry(id).or_insert_with(|| Guild {
                queue: VecDeque::new(),
                current: None,
                paused: false,
                channel: asker.channel,
                idle_since: None,
                alone_since: None,
                stuck_since: None,
                hold: None,
                skipped: false,
            });
            g.channel = asker.channel;
            let ahead = g.queue.len() + usize::from(g.current.is_some());
            track.awaited.set(ahead == 0);
            g.queue.push_back(track.clone());
            drop(guilds);
            if let Some(round) = round {
                if let Some(last) = round.tried.last_mut() {
                    last.1 = Some(track.clone());
                }
                round.added.push(track.clone());
            }
            self.pump(id);
            ahead
        };
        let label = track.label();
        if ahead > 0 {
            return format!("加进队列了（前面还有 {ahead} 首）：{label}");
        }
        if let Some(why) = self.held_back(id, &track) {
            track.awaited.set(false);
            return format!("{why}，{label}过几分钟再开始下载");
        }
        let _ = timeout(READY_WAIT, track.finished.wait()).await;
        track.awaited.set(false);
        if track.stage.get() == Stage::Failed {
            let error = track.error.borrow();
            return if error.is_empty() {
                "下载失败了"
            } else {
                &error
            }
            .into();
        }
        let place = self.with(id, |g| {
            let playing = g.current.as_ref().is_some_and(|t| same(t, &track));
            (playing, g.queue.iter().any(|t| same(t, &track)))
        });
        match (place, track.stage.get()) {
            (Some((true, _)), _) => format!("开始播放：{label}"),
            // 等它下载的时候被切掉、删掉、停掉了
            (None | Some((_, false)), _) | (_, Stage::Cancelled) => {
                format!("{label}还没开始放就被切掉了")
            }
            (_, Stage::Ready) => format!("下载好了，等一下就开始放：{label}"),
            _ => match self.held_back(id, &track) {
                Some(why) => format!("{why}，{label}过几分钟再开始下载"),
                None => format!("正在下载{label}，下好了马上开始放"),
            },
        }
    }

    /// 刚被 B站拦下来，这首还没开始下载：返回原因。
    pub(super) fn held_back(&self, id: u64, track: &Track<S::Audio>) -> Option<String> {
        let hold = self.with(id, |g| g.hold.as_ref().map(|(_, why)| why.clone()));
        hold.flatten().filter(|_| !track.fetching.get())
    }

    fn elsewhere(&self, id: u64, channel: u64) -> Option<String> {
        let here = self
            .0
            .voice
            .bot_channel(id)
            .filter(|here| *here != channel)?;
        let playing = self.with(id, |g| g.current.is_some() || !g.queue.is_empty());
        playing.filter(|playing| *playing)?;
        let name = self.0.voice.channel_name(here);
        Some(format!("我正在「{name}」放歌，过来一起听，或者等那边放完"))
    }
    /// 它在语音频道里，这个人却不在那里。
    pub fn apart(&self, id: u64, user: u64) -> bool {
        let here = self.0.voice.bot_channel(id);
        here.is_some() && self.0.voice.user_channel(id, user) != here
    }

    /// 切歌、暂停、停止、删歌要在它放歌的那个语音频道里。不行就返回原因。
    pub(super) fn outsider(&self, id: u64, user: u64) -> Option<String> {
        let Some(here) = self.0.voice.bot_channel(id) else {
            return Some("我没在语音频道里".into());
        };
        self.apart(id, user).then(|| {
            let name = self.0.voice.channel_name(here);
            format!("要在我放歌的「{name}」里才能操作")
        })
    }

    /// 队列里接下来的几首交给后台下载。
    pub(super) fn pump(&self, id: u64) {
        let now = self.now();
        let next = self.with(id, |g| {
            if g.hold.as_ref().is_some_and(|(until, _)| now < *until) {
                return Vec::new();
            }
            let next = g.queue.iter().take(PREFETCH);
            let next = next.filter(|t| !t.fetching.get() && t.stage.get() == Stage::Waiting);
            next.cloned().collect()
        });
        for track in next.unwrap_or_default() {
            track.fetching.set(true);
            self.spawn(self.clone().fetch(id, track));
        }
    }

    /// 后台下载一首。下好了、而且轮到它了，就开始放。
    async fn fetch(self, id: u64, track: Rc<Track<S::Audio>>) {
        let turn = self.0.turns.borrow_mut().entry(id).or_default().clone();
        let result = {
            let _turn = turn.lock().await;
            let now = self.now();
            let held = self.with(id, |g| {
                g.hold.as_ref().is_some_and(|(until, _)| now < *until)
            });
            if track.cancelled.is_set() {
                Err(Missed::Trouble(Trouble::new("取消了")))
            } else if held == Some(true) {
                // 等的时候前面那首被 B站拦下来了：先别下载，等够了按顺序接着来
                track.fetching.set(false);
                return;
            } else {
                self.0.source.download(&track).await
            }
        };
        match result {
            Ok(file) => {
                *track.file.borrow_mut() = Some(file);
                track.stage.set(Stage::Ready);
            }
            Err(Missed::Later(why)) => {
                track.fetching.set(false);
                self.hold(id, &why);
                return;
            }
            Err(Missed::Trouble(trouble)) => {
                let cancelled = track.cancelled.is_set();
                track.stage.set(if cancelled {
                    Stage::Cancelled
                } else {
                    Stage::Failed
                });
                *track.error.borrow_mut() = trouble.text;
            }
        }
        track.finished.set();
        let queued = self.with(id, |g| g.queue.iter().any(|t| same(t, &track)));
        if queued != Some(true) {
            self.discard(&track); // 下载的时候被切掉、停掉了
            return;
        }
        if track.stage.get() != Stage::Ready {
            self.with(id, |g| g.queue.retain(|t| !same(t, &track)));
            if track.stage.get() == Stage::Failed {
                let error = track.error.borrow().clone();
                crate::info!("服务器 {id}：{} 下载失败：{error}", track.song.url);
                if !track.awaited.get() {
                    self.tell(id, format!("⚠️ {}下载失败（{error}），跳过", track.label()));
                }
            }
        }
        if self.with(id, |g| g.current.is_none()) == Some(true) {
            self.start_next(id);
        } else {
            self.pump(id);
        }
    }

    fn tell(&self, id: u64, text: String) {
        if let Some(channel) = self.with(id, |g| g.channel) {
            self.say(channel, text);
        }
    }

    /// 被 B站拦下来了：这个服务器后面的歌先别下载，过几分钟再接着来。只说一次。
    fn hold(&self, id: u64, reason: &str) {
        // 原因后面的“过几分钟再试”换个说法
        static AGAIN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("，过(?:几分钟|一会儿)再(?:点一次)?试.*$").unwrap());
        let why = AGAIN.replace(reason, "").into_owned();
        let until = self.now() + HOLD;
        let first = self.with(id, |g| g.hold.replace((until, why.clone())).is_none());
        if first.is_some() {
            crate::info!("服务器 {id}：{reason}，后面的歌过几分钟再下载");
        }
        if first == Some(true) {
            self.tell(id, format!("⚠️ {why}，后面的歌过几分钟再接着下载"));
        }
    }

    /// 放队列里的下一首。还没下载完就先等着，下载完会再来这里。
    pub(super) fn start_next(&self, id: u64) {
        let state = self.with(id, |g| {
            g.current = None;
            g.paused = false;
            !std::mem::take(&mut g.skipped)
        });
        let Some(announce) = state else {
            return;
        };
        self.pump(id);
        while let Some(head) = self.with(id, |g| g.queue.front().cloned()).flatten() {
            match head.stage.get() {
                Stage::Waiting => return,
                Stage::Ready => (),
                Stage::Failed | Stage::Cancelled => {
                    self.with(id, |g| g.queue.pop_front());
                    continue;
                }
            }
            if self.0.voice.bot_channel(id).is_none() {
                return; // 语音断了：队列先留着，定时检查时清掉，只说一次
            }
            let (ended, ending) = oneshot::channel();
            let file = head.file.borrow().clone().unwrap_or_default();
            match self.0.voice.play(id, &file, ended) {
                Ok(()) => (),
                Err(Silent::NotReady) => return, // 留着，定时检查时再放
                Err(Silent::Failed(why)) => {
                    crate::warning!("服务器 {id}：放不出来 {}：{why}", head.song.url);
                    head.failures.set(head.failures.get() + 1);
                    if head.failures.get() < PLAY_TRIES {
                        return;
                    }
                    self.with(id, |g| g.queue.pop_front());
                    self.discard(&head);
                    if head.awaited.get() {
                        head.stage.set(Stage::Failed);
                        *head.error.borrow_mut() = "放不出来，再点一次试试".into();
                    } else {
                        self.tell(id, format!("⚠️ {}放不出来，跳过", head.label()));
                    }
                    self.pump(id);
                    continue;
                }
            }
            self.with(id, |g| {
                g.queue.pop_front();
                g.current = Some(head.clone());
                g.idle_since = None;
            });
            if announce && !head.awaited.get() {
                let text = format!("🎵 现在放：{}（{} 点的）", head.label(), head.name);
                self.tell(id, text);
            }
            self.pump(id); // 队列往前走了：接着下载后面的
            let player = self.clone();
            self.spawn(async move {
                let error = ending.await.unwrap_or_default();
                player.ended(id, &head, error);
            });
            return;
        }
        let now = self.now();
        self.with(id, |g| g.idle_since = Some(now));
    }

    fn ended(&self, id: u64, track: &Rc<Track<S::Audio>>, error: Option<String>) {
        self.discard(track);
        let current = self.with(id, |g| g.current.as_ref().is_some_and(|t| same(t, track)));
        if current != Some(true) {
            return; // 已经切掉、停掉了
        }
        if let Some(error) = error {
            crate::warning!("服务器 {id}：放 {} 的时候出错：{error}", track.song.url);
            self.tell(id, format!("⚠️ {}放到一半出错了，跳过", track.label()));
        }
        self.start_next(id);
    }

    pub(super) async fn leave(&self, id: u64) {
        let gone = self.0.guilds.borrow_mut().remove(&id);
        if let Some(g) = gone {
            for track in &g.queue {
                track.cancelled.set(); // 还在下载的停下来，由 fetch 收尾
                self.discard(track);
            }
            if let Some(track) = g.current {
                self.0.voice.stop(id);
                self.discard(&track);
            }
        }
        let door = self.door(id);
        let _door = door.lock().await;
        // 等锁的时候又有人点了歌，已经进了语音频道：别把它踢出去
        if !self.0.guilds.borrow().contains_key(&id) {
            self.0.voice.disconnect(id).await;
        }
    }

    /// 定时检查：断线了清掉队列。频道里没人，或者放完很久没人点歌，就离开。
    pub async fn tick(&self) {
        let now = self.now();
        let idle = |id: &u64| {
            let locked = self
                .0
                .doors
                .borrow()
                .get(id)
                .is_some_and(|d| d.try_lock().is_err());
            !locked && !self.0.busy.borrow().contains_key(id)
        };
        let known = |id: &u64| self.0.guilds.borrow().contains_key(id);
        // 没在放歌却还在语音频道里，比如上次离开时出错了
        for id in self.0.voice.guilds() {
            if !known(&id) && idle(&id) {
                self.leave(id).await;
            }
        }
        let all: Vec<u64> = self.0.guilds.borrow().keys().copied().collect();
        for id in all {
            if known(&id) && idle(&id) {
                self.check(id, now).await;
            }
        }
    }

    async fn check(&self, id: u64, now: f64) {
        let part = |text: &str| {
            let channel = self.with(id, |g| g.channel);
            let text = text.to_owned();
            async move {
                self.leave(id).await;
                if let Some(channel) = channel {
                    self.say(channel, text);
                }
            }
        };
        if self.0.voice.bot_channel(id).is_none() {
            if self.with(id, |g| g.current.is_some() || !g.queue.is_empty()) == Some(true) {
                crate::info!("服务器 {id}：语音连接断了，清掉播放队列");
                part("⚠️ 语音连接断了，播放队列清掉了").await;
            } else {
                self.leave(id).await;
            }
            return;
        }
        let alone = self.0.voice.listeners(id) == 0;
        let since = self.with(id, |g| {
            g.alone_since = alone.then(|| g.alone_since.unwrap_or(now));
            g.alone_since
        });
        if since
            .flatten()
            .is_some_and(|since| now - since >= ALONE_LEAVE)
        {
            part("👋 语音频道里没人了，我先走了").await;
            return;
        }
        // 正在放的停在半路，或者下好了放不出去
        let online = self.0.voice.is_online(id);
        let since = self.with(id, |g| {
            let ready = |t: &Rc<Track<_>>| t.stage.get() == Stage::Ready;
            let waiting = g.current.is_some() || g.queue.front().is_some_and(ready);
            g.stuck_since = (waiting && !online).then(|| g.stuck_since.unwrap_or(now));
            g.stuck_since
        });
        if since
            .flatten()
            .is_some_and(|since| now - since >= STUCK_LEAVE)
        {
            crate::info!("服务器 {id}：语音一直连不上，先离开");
            part("⚠️ 语音一直连不上，我先离开了（队列清掉了），等一下再点").await;
            return;
        }
        let waited = self.with(id, |g| g.hold.take_if(|(until, _)| now >= *until).is_some());
        if waited == Some(true) {
            self.pump(id);
        }
        let head = self.with(id, |g| {
            let head = g.queue.front().map(|t| t.stage.get());
            (g.current.is_some(), head)
        });
        match head {
            Some((false, Some(stage))) => {
                self.with(id, |g| g.idle_since = None);
                if stage == Stage::Ready {
                    self.start_next(id); // 上次没放出来，再试一次
                }
            }
            Some((false, None)) => {
                let since = self.with(id, |g| *g.idle_since.get_or_insert(now));
                if since.is_some_and(|since| now - since >= IDLE_LEAVE) {
                    self.leave(id).await; // 放完了很久没人点歌：安静地离开
                }
            }
            _ => (),
        }
    }
}
