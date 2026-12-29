//! B站点歌：找歌、下载音频、每个服务器一个播放队列。在辅助进程里运行，见 voice/worker.rs。
//!
//! 找歌：话里有 B站视频链接（BV 号、av 号、b23.tv 短链接都行）就直接用。给的是歌名就先由主程序用 DeepSeek 或 Tavily
//! 只搜 bilibili.com，都没有才用 B站自己的搜索，那个接口很容易被风控拦下来。
//! 播放：进点歌的人所在的语音频道。同一个频道里的人都能切歌、暂停、停止、删歌，在放什么谁都能问。
mod bili;
mod links;
mod player;
mod queue;
#[cfg(test)]
mod tests;

pub use bili::{Audio, Bili};
pub use links::{pick_link, rank};
pub use player::Player;
pub use queue::Board;

use crate::textutil::one_line;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};
use tokio::sync::{Notify, oneshot};

/// 放不了的原因，直接说给点歌的人听。
#[derive(Clone, Debug)]
pub struct Trouble {
    pub text: String,
    /// 换一个结果还值得试。被风控拦下来时不值得。
    pub retry: bool,
}
impl Trouble {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            retry: true,
        }
    }
    pub fn stop(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            retry: false,
        }
    }
}

/// 没下载成。
pub enum Missed {
    Trouble(Trouble),
    /// 下载前要重新向 B站拿信息，却被拦下来了。这首先留在队列里，过几分钟再下载。
    Later(String),
}

/// 没放出来。
pub enum Silent {
    /// 语音还没连好，比如正在重连。这首先留在队列里。
    NotReady,
    Failed(String),
}

/// 谁在哪里点的歌。
#[derive(Clone, Debug)]
pub struct Asker {
    pub guild: u64,
    /// 文字频道，自动放下一首、下载失败时在这里说一声。
    pub channel: u64,
    pub user: u64,
    pub name: String,
}

/// 一个视频。audio 是下载音频要用的，由 Source 自己定。
pub struct Song<A> {
    pub url: String,
    pub title: String,
    pub uploader: String,
    pub seconds: Option<f64>,
    pub audio: A,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// 还没下载好。
    Waiting,
    Ready,
    Failed,
    Cancelled,
}

/// 队列里的一首。同一首歌点两次是两首。
pub struct Track<A> {
    pub song: Song<A>,
    /// 谁点的。
    user: u64,
    name: String,
    /// 第几个点的。播放面板上选的就是它，队列往前走了也认得出是哪一首。
    serial: u64,
    stage: Cell<Stage>,
    error: RefCell<String>,
    file: RefCell<Option<PathBuf>>,
    /// 已经交给后台下载了，可能还在等前面那首下完。
    fetching: Cell<bool>,
    /// 下载好了却放不出来的次数。
    failures: Cell<u32>,
    /// 点歌的人正等着结果，由那边说，频道里不用另外说。
    awaited: Cell<bool>,
    pub cancelled: Flag,
    finished: Flag,
}

impl<A> Track<A> {
    fn new(song: Song<A>, user: u64, name: String) -> Self {
        Self {
            song,
            user,
            name,
            serial: 0,
            stage: Cell::new(Stage::Waiting),
            error: Default::default(),
            file: Default::default(),
            fetching: Cell::new(false),
            failures: Cell::new(0),
            awaited: Cell::new(false),
            cancelled: Flag::default(),
            finished: Flag::default(),
        }
    }
    /// 播放面板上选这首时的值。
    fn choice(&self) -> String {
        format!("id:{}", self.serial)
    }
    /// 《标题》（UP主：xx） [4:29]
    fn label(&self) -> String {
        let title = one_line(&self.song.title, 80);
        let title = if title.is_empty() {
            "没有标题"
        } else {
            &title
        };
        let mut text = format!("《{title}》");
        if !self.song.uploader.is_empty() {
            text += &format!("（UP主：{}）", one_line(&self.song.uploader, 30));
        }
        if let Some(seconds) = self.song.seconds.filter(|s| *s > 0.) {
            text += &format!(" [{}]", links::clock(seconds));
        }
        text
    }
    fn matches(&self, title: &str) -> bool {
        links::title_matches(title, &self.song.title, &self.song.uploader)
    }
}

/// 只会从没有变成有的记号，可以等它。
#[derive(Default)]
pub struct Flag {
    set: Cell<bool>,
    wake: Notify,
}
impl Flag {
    pub fn set(&self) {
        self.set.set(true);
        self.wake.notify_waiters();
    }
    pub fn is_set(&self) -> bool {
        self.set.get()
    }
    pub async fn wait(&self) {
        // 都在一个线程里，看完和开始等之间不会被插进来
        while !self.is_set() {
            self.wake.notified().await;
        }
    }
}

pub trait Source {
    type Audio;
    /// 按歌名找到的 B站视频，排好序。
    async fn search(&self, query: &str, asker: &Asker) -> Result<Vec<String>, Trouble>;
    /// 拿视频信息。
    async fn resolve(&self, url: &str) -> Result<Song<Self::Audio>, Trouble>;
    /// 下载音频。取消了要马上停下来。
    async fn download(&self, track: &Track<Self::Audio>) -> Result<PathBuf, Missed>;
    /// 删掉下载的音频。
    fn discard(&self, file: &Path);
}

/// 放完了，或者放到一半的错误。
pub type Ended = oneshot::Sender<Option<String>>;

pub trait Voice {
    /// 这个人在哪个语音频道。
    fn user_channel(&self, guild: u64, user: u64) -> Option<u64>;
    /// 它自己在哪个语音频道，重连的时候也算。
    fn bot_channel(&self, guild: u64) -> Option<u64>;
    /// 连着，放得出声音。重连的时候不算。
    fn is_online(&self, guild: u64) -> bool;
    /// 它在哪些服务器的语音频道里。
    fn guilds(&self) -> Vec<u64>;
    /// 它在的语音频道里除了它还有几个真人。
    fn listeners(&self, guild: u64) -> usize;
    fn channel_name(&self, channel: u64) -> String;
    /// 进这个语音频道，或者换过去。已经在里面、只是在重连的，不用等。
    async fn connect(&self, guild: u64, channel: u64) -> Result<(), Trouble>;
    fn play(&self, guild: u64, file: &Path, ended: Ended) -> Result<(), Silent>;
    fn pause(&self, guild: u64);
    fn resume(&self, guild: u64);
    fn stop(&self, guild: u64);
    async fn disconnect(&self, guild: u64);
}

fn same<A>(a: &Rc<Track<A>>, b: &Rc<Track<A>>) -> bool {
    Rc::ptr_eq(a, b)
}
fn among<A>(track: &Rc<Track<A>>, list: &[Rc<Track<A>>]) -> bool {
    list.iter().any(|t| same(t, track))
}
