//! 一个服务器的语音连接：进频道、被管理员拖走时跟过去、断线重连、离开。
//! 语音服务器的握手、端到端加密、编码和发声音都由 songbird 做，这里只管什么时候连、连哪里。
use crate::music::{Ended, Silent};
use futures_util::FutureExt;
use songbird::{
    Config, ConnectionInfo, CoreEvent, Driver, Event, EventContext, EventHandler, TrackEvent,
    driver::{Connect, retry::Retry},
    events::context_data::DisconnectReason,
    input::File,
    tracks::{PlayMode, TrackHandle},
};
use std::{
    cell::{Cell, RefCell},
    num::{NonZeroU8, NonZeroU64},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Mutex,
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc},
    time::{Instant, sleep_until},
};

/// 让主网关进频道以后，等它确认、等语音服务器地址，最多等多久。
const ANSWER: Duration = Duration::from_secs(15);
/// 离开以后等主网关确认，免得下一次进频道收到上一次的离开。
const GOODBYE: Duration = Duration::from_secs(3);
/// 被拖到别的频道后，新的语音服务器地址一般马上就来。没等到就用原来的。
const SETTLE: Duration = Duration::from_secs(1);
/// 断了以后，隔多少秒重新进一次频道。被踢、被拖走时主网关会先说，不用等到这时候。
const AGAIN: [u64; 5] = [2, 5, 10, 20, 30];
/// 连上以后撑过这么久才算真的好了，再断从头数起。
const STEADY: Duration = Duration::from_secs(30);

pub(super) enum Signal {
    /// 主网关说它现在在哪个语音频道、会话编号是什么。None 是已经不在了。
    State(Option<(u64, String)>),
    /// 语音服务器的地址和令牌。None 是原来那台不能用了，等新的。
    Server(Option<(String, String)>),
    /// 语音连接断了，songbird 自己也没接上。
    Lost(String),
    /// 去另一个频道。
    Go(u64),
    Leave,
}

/// 连接的样子变了就告诉外面。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum News {
    /// 请主网关进这个频道，None 是离开。
    Gateway(Option<u64>),
    Connected(u64),
    Reconnecting,
    Gone,
}

pub(super) struct Room {
    /// 要去的，或者已经在的语音频道。
    channel: Cell<u64>,
    online: Cell<bool>,
    closing: Cell<bool>,
    driver: RefCell<Driver>,
    song: RefCell<Option<TrackHandle>>,
    signals: mpsc::UnboundedSender<Signal>,
    changed: Notify,
}

impl Room {
    /// 进频道。返回以后 signals 交给 live 一直处理到离开。
    pub fn open(channel: u64) -> (Rc<Self>, mpsc::UnboundedReceiver<Signal>) {
        let (signals, inbox) = mpsc::unbounded_channel();
        // 短暂的断线 songbird 自己接上。一直接不上就重新进一次频道，换新的地址和令牌
        let retry = Retry {
            retry_limit: NonZeroU8::new(2),
            ..Default::default()
        };
        let mut driver = Driver::new(Config::default().driver_retry(retry));
        let lost = Lost(signals.clone());
        driver.add_global_event(Event::Core(CoreEvent::DriverDisconnect), lost);
        let room = Self {
            channel: Cell::new(channel),
            online: Cell::new(false),
            closing: Cell::new(false),
            driver: RefCell::new(driver),
            song: RefCell::new(None),
            signals,
            changed: Notify::new(),
        };
        (Rc::new(room), inbox)
    }

    pub fn channel(&self) -> u64 {
        self.channel.get()
    }
    pub fn is_online(&self) -> bool {
        self.online.get()
    }
    pub fn is_closing(&self) -> bool {
        self.closing.get()
    }
    pub fn tell(&self, signal: Signal) {
        match signal {
            Signal::Leave => {
                self.closing.set(true);
                self.stop();
            }
            // 马上改掉，不等处理到这一条，免得别处以为已经在新的频道里连好了
            Signal::Go(channel) => {
                self.channel.set(channel);
                self.online.set(false);
            }
            _ => (),
        }
        let _ = self.signals.send(signal);
    }
    /// 等到连好了、换了频道或者离开了。
    pub async fn change(&self) {
        self.changed.notified().await;
    }

    pub fn play(&self, file: &Path, ended: Ended) -> Result<(), Silent> {
        if self.closing.get() || !self.online.get() {
            return Err(Silent::NotReady); // 先留在队列里：连好了再放，断了由定时检查清掉
        }
        let song = self
            .driver
            .borrow_mut()
            .play_only_input(File::new(PathBuf::from(file)).into());
        let done = Done(Mutex::new(Some(ended)));
        song.add_event(Event::Track(TrackEvent::End), done)
            .map_err(|e| Silent::Failed(e.to_string()))?;
        *self.song.borrow_mut() = Some(song);
        Ok(())
    }
    pub fn pause(&self) {
        self.control(TrackHandle::pause);
    }
    pub fn resume(&self) {
        self.control(TrackHandle::play);
    }
    pub fn stop(&self) {
        self.control(TrackHandle::stop);
        self.song.take();
    }
    /// 刚好放完了就没什么可控制的。
    fn control(&self, action: impl Fn(&TrackHandle) -> songbird::tracks::TrackResult<()>) {
        if let Some(song) = &*self.song.borrow() {
            let _ = action(song);
        }
    }

    fn set_online(&self, online: bool, news: &impl Fn(News)) {
        if self.online.replace(online) != online {
            news(if online {
                News::Connected(self.channel.get())
            } else {
                News::Reconnecting
            });
            self.changed.notify_waiters();
        }
    }

    /// 从请主网关进频道开始，一直管到离开。
    pub async fn live(
        self: Rc<Self>,
        bot: u64,
        guild: u64,
        mut inbox: mpsc::UnboundedReceiver<Signal>,
        news: impl Fn(News),
    ) {
        let mut visit = Visit::new(bot, guild);
        news(News::Gateway(Some(self.channel.get())));
        let kicked = loop {
            let until = visit.until;
            tokio::select! {
                biased;
                signal = inbox.recv() => match signal {
                    None | Some(Signal::Leave) => break false,
                    Some(signal) => if visit.hear(&self, signal, &news) { break true },
                },
                result = visit.joined() => match result {
                    Ok(()) => {
                        (visit.since, visit.until) = (Some(Instant::now()), None);
                        visit.owed = 0;
                        self.set_online(true, &news);
                    }
                    Err(why) => visit.lost(&self, &why, &news),
                },
                () = at(until) => visit.hurry(&self, &news),
            }
        };
        self.closing.set(true);
        self.online.set(false);
        self.stop();
        self.driver.borrow_mut().leave();
        if !kicked && !visit.leaving {
            news(News::Gateway(None));
            visit.leaving = true;
        }
        let until = Instant::now() + GOODBYE;
        while visit.leaving && !kicked {
            tokio::select! {
                signal = inbox.recv() => {
                    visit.leaving = !matches!(signal, None | Some(Signal::State(None)));
                }
                () = sleep_until(until) => break,
            }
        }
        news(News::Gone);
        self.changed.notify_waiters();
    }
}

async fn at(time: Option<Instant>) {
    match time {
        Some(time) => sleep_until(time).await,
        None => std::future::pending().await,
    }
}

/// 现在连到哪一步了。
struct Visit {
    bot: u64,
    guild: u64,
    /// 主网关给的会话编号，语音服务器的地址和令牌。哪个先到都可以。
    session: Option<String>,
    server: Option<(String, String)>,
    /// 正在用的，或者正在连的是哪一套。
    used: Option<ConnectionInfo>,
    joining: Option<Connect>,
    /// 已经请主网关离开，等它确认以后重新进。
    leaving: bool,
    /// 请它离开过几次还没有回音。主网关自己也断着的时候，要等它连好了才一起办。
    owed: usize,
    /// 到这时候还没有动静，就进行下一步。
    until: Option<Instant>,
    /// 什么时候连上的，和连着断了几次。
    since: Option<Instant>,
    failures: usize,
}

impl Visit {
    fn new(bot: u64, guild: u64) -> Self {
        Self {
            bot,
            guild,
            session: None,
            server: None,
            used: None,
            joining: None,
            leaving: false,
            owed: 0,
            until: Some(Instant::now() + ANSWER),
            since: None,
            failures: 0,
        }
    }
    async fn joined(&mut self) -> Result<(), String> {
        match &mut self.joining {
            Some(joining) => {
                let result = joining.await;
                self.joining = None;
                result.map_err(|e| e.to_string())
            }
            None => std::future::pending().await,
        }
    }

    /// 返回 true：已经不在语音频道里了。
    fn hear(&mut self, room: &Room, signal: Signal, news: &impl Fn(News)) -> bool {
        match signal {
            Signal::State(None) if self.leaving => {
                self.owed = self.owed.saturating_sub(1);
                self.enter(room, news);
            }
            // 刚才请它离开，没等到回音就又请它进去了。现在才办到，不是被踢了：接着等进去的回音和新的地址
            Signal::State(None) if self.owed > 0 => {
                self.owed -= 1;
                room.set_online(false, news);
                (self.used, self.joining) = (None, None);
                (self.session, self.server) = (None, None);
                self.until = Some(Instant::now() + ANSWER);
            }
            Signal::State(None) => return true,
            Signal::Go(channel) => {
                room.channel.set(channel);
                if !self.leaving {
                    self.rejoin(room, news);
                }
            }
            _ if self.leaving => (),
            Signal::State(Some((channel, session))) => {
                self.session = Some(session);
                if channel != room.channel.replace(channel) {
                    // 管理员把它拖到了别的语音频道：跟过去接着放
                    room.set_online(false, news);
                    (self.used, self.joining) = (None, None);
                    self.until = Some(Instant::now() + SETTLE);
                } else {
                    self.connect(room, news);
                }
            }
            Signal::Server(server) => {
                self.server = server;
                if self.server.is_some() {
                    self.connect(room, news);
                } else {
                    room.set_online(false, news);
                    (self.used, self.joining) = (None, None);
                    room.driver.borrow_mut().leave();
                    self.until = Some(Instant::now() + ANSWER);
                }
            }
            Signal::Lost(why) => {
                // 还在连新的，断的就是原来那条。新的已经连上了，只是还没来得及看，那断的是它
                let joining = self.joining.as_mut();
                let pending = joining.is_some_and(|joining| joining.now_or_never().is_none());
                // used 是空的：已经知道断了
                if !pending && self.used.is_some() {
                    self.lost(room, &why, news);
                }
            }
            Signal::Leave => (),
        }
        false
    }

    fn connect(&mut self, room: &Room, news: &impl Fn(News)) {
        let (Some(session), Some((endpoint, token))) = (&self.session, &self.server) else {
            return;
        };
        let [bot, guild, channel] = [self.bot, self.guild, room.channel.get()].map(NonZeroU64::new);
        let (Some(bot), Some(guild), Some(channel)) = (bot, guild, channel) else {
            return;
        };
        let info = ConnectionInfo {
            channel_id: channel.into(),
            endpoint: endpoint.clone(),
            guild_id: guild.into(),
            session_id: session.clone(),
            token: token.clone(),
            user_id: bot.into(),
        };
        if self.used.as_ref() == Some(&info) {
            return;
        }
        room.set_online(false, news);
        self.until = None; // 连多久、试几次由 songbird 管
        self.joining = Some(room.driver.borrow_mut().connect(info.clone()));
        self.used = Some(info);
    }

    /// 断了，或者没连上。主网关马上会说是不是被踢、被拖走了，都没说就隔一会儿重新进。
    fn lost(&mut self, room: &Room, why: &str, news: &impl Fn(News)) {
        if self.since.take().is_some_and(|at| at.elapsed() >= STEADY) {
            self.failures = 0;
        }
        if self.failures > 0 {
            crate::warning!("服务器 {}：语音一直连不上（{why}）", self.guild);
        } else {
            crate::info!("服务器 {}：语音断了（{why}）", self.guild);
        }
        room.set_online(false, news);
        (self.used, self.joining, self.session) = (None, None, None);
        let wait = AGAIN[self.failures.min(AGAIN.len() - 1)];
        self.failures += 1;
        self.until = Some(Instant::now() + Duration::from_secs(wait));
    }

    /// 等的时间到了。
    fn hurry(&mut self, room: &Room, news: &impl Fn(News)) {
        self.until = None;
        if self.leaving {
            self.enter(room, news); // 没有确认，多半本来就不在里面
        } else if self.session.is_some() && self.server.is_some() && self.used.is_none() {
            self.connect(room, news); // 换了频道，还是原来的语音服务器
        } else {
            self.rejoin(room, news);
        }
    }

    /// 先离开，等主网关确认了再进。
    fn rejoin(&mut self, room: &Room, news: &impl Fn(News)) {
        room.set_online(false, news);
        room.driver.borrow_mut().leave();
        (self.used, self.joining) = (None, None);
        self.leaving = true;
        self.owed += 1;
        self.until = Some(Instant::now() + GOODBYE);
        news(News::Gateway(None));
    }
    fn enter(&mut self, room: &Room, news: &impl Fn(News)) {
        (self.session, self.server, self.leaving) = (None, None, false);
        self.until = Some(Instant::now() + ANSWER);
        news(News::Gateway(Some(room.channel.get())));
    }
}

struct Lost(mpsc::UnboundedSender<Signal>);
#[async_trait::async_trait]
impl EventHandler for Lost {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::DriverDisconnect(data) = ctx
            && data.reason != Some(DisconnectReason::Requested)
        {
            let why = data
                .reason
                .map_or("原因不明".into(), |reason| format!("{reason:?}"));
            let _ = self.0.send(Signal::Lost(why));
        }
        None
    }
}

/// 放完了、停掉了，或者解不出来。
struct Done(Mutex<Option<Ended>>);
#[async_trait::async_trait]
impl EventHandler for Done {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let error = match ctx {
            EventContext::Track([(state, _), ..]) => match &state.playing {
                PlayMode::Errored(error) => Some(error.to_string()),
                _ => None,
            },
            _ => None,
        };
        let ended = self.0.lock().ok().and_then(|mut ended| ended.take());
        let _ = ended.map(|ended| ended.send(error));
        None
    }
}

#[cfg(test)]
mod tests;
