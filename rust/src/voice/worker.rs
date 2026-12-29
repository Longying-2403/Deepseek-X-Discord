//! 点歌和语音的辅助进程，是程序自己再开的一个（dsbot --voice）。只收发一行一个的 JSON，主网关由主程序管。
//! 主程序只给它 Bot 的编号，不给令牌和任何密钥。它以 nobody 用户运行，读不了配置和数据。
//! 按歌名找歌要用的联网搜索，次数和预算都在主程序那边，见 Songs::search。
mod room;
#[cfg(test)]
mod tests;

use crate::{
    log::{self, Level},
    music::{
        Asker, Audio, Bili, Ended, Missed, Player, Silent, Song, Source, Track, Trouble, Voice,
        pick_link, rank,
    },
};
use room::{News, Room, Signal};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{LocalSet, spawn_local},
    time::{Instant, sleep, timeout},
};

pub const MODE: &str = "--voice";
/// 进语音频道最多等多久。
const JOIN_WAIT: Duration = Duration::from_secs(25);
/// 请主程序搜歌最多等多久。
const SEARCH_WAIT: Duration = Duration::from_secs(60);
/// 多久看一次：没人了、放完很久了就离开。
const TICK: Duration = Duration::from_secs(5);

/// 语音服务器的域名。别的地址不连。
const HOSTS: &[&str] = &[".discord.media", ".discord.gg", ".discord.com"];

type Send = Box<dyn Fn(Value)>;

/// 一个服务器里谁在哪个语音频道，是不是 bot。
type People = HashMap<u64, (u64, bool)>;

/// 谁在哪个语音频道，它自己连着哪些，都在这里。
struct Lobby {
    bot: u64,
    hosts: &'static [&'static str],
    send: Send,
    rooms: RefCell<HashMap<u64, Rc<Room>>>,
    people: RefCell<HashMap<u64, People>>,
    names: RefCell<HashMap<u64, String>>,
    /// 语音频道进不去的原因，每次点歌时更新。
    problems: RefCell<HashMap<u64, Option<String>>>,
    /// 请主程序搜歌，等它回。
    asks: RefCell<HashMap<u64, oneshot::Sender<Found>>>,
    keys: Cell<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Found {
    results: Vec<(String, String)>,
    refused: Option<String>,
}

impl Lobby {
    fn new(bot: u64, hosts: &'static [&'static str], send: Send) -> Rc<Self> {
        Rc::new(Self {
            bot,
            hosts,
            send,
            rooms: Default::default(),
            people: Default::default(),
            names: Default::default(),
            problems: Default::default(),
            asks: Default::default(),
            keys: Cell::new(1),
        })
    }
    fn room(&self, guild: u64) -> Option<Rc<Room>> {
        self.rooms.borrow().get(&guild).cloned()
    }
    /// 连着的，或者正在连的。正在离开的不算。
    fn open_room(&self, guild: u64) -> Option<Rc<Room>> {
        self.room(guild).filter(|room| !room.is_closing())
    }

    fn tell_everyone(&self, signal: impl Fn() -> Signal) {
        let rooms: Vec<_> = self.rooms.borrow().values().cloned().collect();
        rooms.iter().for_each(|room| room.tell(signal()));
    }

    fn enter(self: &Rc<Self>, guild: u64, channel: u64) {
        let (room, inbox) = Room::open(channel);
        self.rooms.borrow_mut().insert(guild, room.clone());
        let lobby = self.clone();
        let news = move |news| {
            let (op, channel) = match news {
                News::Gateway(channel) => ("gateway", channel),
                News::Connected(channel) => ("connected", Some(channel)),
                News::Reconnecting => ("reconnecting", None),
                News::Gone => {
                    lobby.rooms.borrow_mut().remove(&guild);
                    ("disconnected", None)
                }
            };
            (lobby.send)(json!({"op": op, "guild_id": guild, "channel_id": channel}));
        };
        spawn_local(room.live(self.bot, guild, inbox, news));
    }
}

impl Voice for Rc<Lobby> {
    fn user_channel(&self, guild: u64, user: u64) -> Option<u64> {
        let people = self.people.borrow();
        people.get(&guild)?.get(&user).map(|(channel, _)| *channel)
    }
    fn bot_channel(&self, guild: u64) -> Option<u64> {
        self.open_room(guild).map(|room| room.channel())
    }
    fn is_online(&self, guild: u64) -> bool {
        self.open_room(guild).is_some_and(|room| room.is_online())
    }
    fn guilds(&self) -> Vec<u64> {
        let rooms = self.rooms.borrow();
        let open = rooms.iter().filter(|(_, room)| !room.is_closing());
        open.map(|(guild, _)| *guild).collect()
    }
    fn listeners(&self, guild: u64) -> usize {
        let (here, people) = (self.bot_channel(guild), self.people.borrow());
        let people = people.get(&guild).into_iter().flat_map(HashMap::values);
        people
            .filter(|(channel, bot)| Some(*channel) == here && !bot)
            .count()
    }
    fn channel_name(&self, channel: u64) -> String {
        let name = self.names.borrow().get(&channel).cloned();
        name.filter(|name| !name.is_empty())
            .unwrap_or("语音频道".into())
    }

    async fn connect(&self, guild: u64, channel: u64) -> Result<(), Trouble> {
        if let Some(Some(problem)) = self.problems.borrow().get(&channel) {
            return Err(Trouble::new(problem));
        }
        // 正在离开的先等它离开完
        while let Some(room) = self.room(guild).filter(|room| room.is_closing()) {
            room.change().await;
        }
        match self.room(guild) {
            None => self.enter(guild, channel),
            // 已经在里面了。正在重连也不用等：歌先排着，连好了再放
            Some(room) if room.channel() == channel => return Ok(()),
            Some(room) => room.tell(Signal::Go(channel)),
        }
        let until = Instant::now() + JOIN_WAIT;
        loop {
            let Some(room) = self.open_room(guild) else {
                return Err(Trouble::new("进不了那个语音频道"));
            };
            if room.is_online() {
                return Ok(());
            }
            let left = until.saturating_duration_since(Instant::now());
            if timeout(left, room.change()).await.is_err() {
                self.disconnect(guild).await;
                let why = "连语音频道超时了（可能是网络问题），再试一次";
                return Err(Trouble::new(why));
            }
        }
    }
    fn play(&self, guild: u64, file: &Path, ended: Ended) -> Result<(), Silent> {
        let room = self.open_room(guild).ok_or(Silent::NotReady)?;
        room.play(file, ended)
    }
    fn pause(&self, guild: u64) {
        let _ = self.open_room(guild).map(|room| room.pause());
    }
    fn resume(&self, guild: u64) {
        let _ = self.open_room(guild).map(|room| room.resume());
    }
    fn stop(&self, guild: u64) {
        let _ = self.open_room(guild).map(|room| room.stop());
    }
    async fn disconnect(&self, guild: u64) {
        if let Some(room) = self.open_room(guild) {
            room.tell(Signal::Leave);
        }
        while let Some(room) = self.room(guild).filter(|room| room.is_closing()) {
            room.change().await;
        }
    }
}

/// 找歌和下载。按歌名找时先请主程序用 DeepSeek、Tavily 搜，都没有再用 B站自己的搜索。
struct Songs {
    bili: Bili,
    lobby: Rc<Lobby>,
}
impl Source for Songs {
    type Audio = Audio;
    async fn search(&self, query: &str, asker: &Asker) -> Result<Vec<String>, Trouble> {
        let found = self.lobby.search(query, asker).await?;
        if found.is_empty() {
            return self.bili.search(query).await;
        }
        Ok(found)
    }
    async fn resolve(&self, url: &str) -> Result<Song<Audio>, Trouble> {
        self.bili.resolve(url).await
    }
    async fn download(&self, track: &Track<Audio>) -> Result<PathBuf, Missed> {
        self.bili.download(track).await
    }
    fn discard(&self, file: &Path) {
        self.bili.discard(file);
    }
}

impl Lobby {
    async fn search(&self, query: &str, asker: &Asker) -> Result<Vec<String>, Trouble> {
        let key = self.keys.get();
        self.keys.set(key + 1);
        let (tx, rx) = oneshot::channel();
        self.asks.borrow_mut().insert(key, tx);
        let short: String = query.chars().take(200).collect();
        (self.send)(json!({"op": "search", "key": key, "guild_id": asker.guild,
            "channel_id": asker.channel, "user_id": asker.user, "query": short}));
        let found = timeout(SEARCH_WAIT, rx).await;
        self.asks.borrow_mut().remove(&key);
        let found = found.ok().and_then(Result::ok).unwrap_or_default();
        match found.refused {
            Some(why) => Err(Trouble::stop(why)),
            None => Ok(rank(query, &found.results)),
        }
    }
}

/// 主程序发来的一行。编号有时是数字，有时是 Discord 原来的字符串。
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Message {
    /// 主网关重新登录：原来的语音会话都没了，等新的快照。
    Reset,
    /// 网络悄悄断过：语音那条多半也断了，可是语音库要十几分钟才发现。
    Stale,
    People {
        guild_id: Id,
        people: Vec<(u64, u64, bool)>,
    },
    Person {
        guild_id: Id,
        user_id: Id,
        channel_id: Option<Id>,
        #[serde(default)]
        bot: bool,
    },
    Places {
        names: Vec<(u64, String)>,
    },
    Request(Request),
    /// 播放面板现在该写什么。
    Board {
        guild_id: Id,
        key: u64,
    },
    Found {
        key: u64,
        #[serde(flatten)]
        found: Found,
    },
    Join {
        guild_id: Id,
        channel_id: Id,
    },
    State {
        guild_id: Id,
        data: State,
    },
    Server {
        guild_id: Id,
        data: Server,
    },
    Leave {
        guild_id: Id,
    },
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(try_from = "Value")]
struct Id(u64);
impl TryFrom<Value> for Id {
    type Error = &'static str;
    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let id = value.as_u64().or_else(|| value.as_str()?.parse().ok());
        id.filter(|id| *id > 0).map(Self).ok_or("编号不对")
    }
}

#[derive(Deserialize)]
struct Request {
    guild_id: Id,
    channel_id: Id,
    key: u64,
    /// 模型一轮里的动作。不是的话就是播放面板上的一次操作，办完以后把面板该写的一起带回去。
    round: bool,
    items: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    user_id: u64,
    name: String,
    op: String,
    #[serde(default)]
    query: String,
    /// 他那条消息的原文，模型抄的链接可能抄错一两个字。
    said: Option<String>,
    #[serde(default)]
    targets: Vec<String>,
    sep: Option<String>,
    voice: Option<Place>,
}
#[derive(Deserialize)]
struct Place {
    id: u64,
    name: String,
    problem: Option<String>,
}
#[derive(Deserialize)]
struct State {
    guild_id: Id,
    user_id: Id,
    channel_id: Option<Id>,
    #[serde(default)]
    session_id: Option<String>,
}
#[derive(Deserialize)]
struct Server {
    guild_id: Id,
    token: Option<String>,
    endpoint: Option<String>,
}

struct Worker<S: Source> {
    lobby: Rc<Lobby>,
    player: Player<S, Rc<Lobby>>,
    reported: RefCell<HashMap<u64, String>>,
}

impl<S: Source + 'static> Worker<S> {
    fn new(lobby: Rc<Lobby>, source: S, clock: impl Fn() -> f64 + 'static) -> Rc<Self> {
        let speaker = lobby.clone();
        let say = move |channel: u64, text: String| {
            (speaker.send)(json!({"op": "say", "channel_id": channel, "text": text}));
        };
        Rc::new(Self {
            player: Player::new(source, lobby.clone(), say, clock),
            lobby,
            reported: Default::default(),
        })
    }

    fn handle(self: &Rc<Self>, message: Message) {
        let lobby = &self.lobby;
        match message {
            Message::Reset => {
                lobby.people.borrow_mut().clear();
                lobby.tell_everyone(|| Signal::Leave);
            }
            Message::Stale => lobby.tell_everyone(|| Signal::Lost("网络断过".into())),
            Message::People { guild_id, people } => {
                let people = people
                    .into_iter()
                    .map(|(user, channel, bot)| (user, (channel, bot)));
                lobby
                    .people
                    .borrow_mut()
                    .insert(guild_id.0, people.collect());
            }
            Message::Person {
                guild_id,
                user_id,
                channel_id,
                bot,
            } => {
                let mut people = lobby.people.borrow_mut();
                let people = people.entry(guild_id.0).or_default();
                match channel_id {
                    Some(channel) => people.insert(user_id.0, (channel.0, bot)),
                    None => people.remove(&user_id.0),
                };
            }
            Message::Places { names } => lobby.names.borrow_mut().extend(names),
            Message::Request(request) => {
                let worker = self.clone();
                spawn_local(async move { worker.request(request).await });
            }
            Message::Board { guild_id, key } => {
                let board = self.player.board(guild_id.0);
                (lobby.send)(json!({"op": "done", "key": key, "board": board}));
            }
            Message::Found { key, found } => {
                let waiting = lobby.asks.borrow_mut().remove(&key);
                let _ = waiting.map(|waiting| waiting.send(found));
            }
            Message::Join {
                guild_id,
                channel_id,
            } => {
                let lobby = lobby.clone();
                spawn_local(async move {
                    let _ = lobby.connect(guild_id.0, channel_id.0).await;
                });
            }
            Message::State { guild_id, data } => {
                if data.guild_id != guild_id || data.user_id.0 != lobby.bot {
                    return;
                }
                let Some(room) = lobby.room(guild_id.0) else {
                    // 这边已经离开了，它却还在频道里，比如断网时攒着的“进频道”后来才办到
                    if data.channel_id.is_some() {
                        let leave = json!({"op": "gateway", "guild_id": guild_id.0});
                        (lobby.send)(leave);
                    }
                    return;
                };
                let session = data.session_id.filter(|session| !session.is_empty());
                room.tell(Signal::State(match (data.channel_id, session) {
                    (None, _) => None,
                    (Some(channel), Some(session)) => Some((channel.0, session)),
                    (Some(_), None) => return,
                }));
            }
            Message::Server { guild_id, data } => {
                let room = lobby.open_room(guild_id.0);
                let Some(room) = room.filter(|_| data.guild_id == guild_id) else {
                    return;
                };
                let server = data.endpoint.zip(data.token);
                match server.map(|(endpoint, token)| (address(&endpoint, lobby.hosts), token)) {
                    None => room.tell(Signal::Server(None)),
                    Some((Some(host), token)) => room.tell(Signal::Server(Some((host, token)))),
                    Some((None, _)) => room.tell(Signal::Leave),
                }
            }
            Message::Leave { guild_id } => match lobby.room(guild_id.0) {
                Some(room) => room.tell(Signal::Leave),
                None => {
                    let gone = json!({"op": "disconnected", "guild_id": guild_id.0});
                    (lobby.send)(gone);
                }
            },
        }
    }

    /// 按顺序办，编号都照这一轮开始时的队列算。
    async fn request(&self, request: Request) {
        let guild = request.guild_id.0;
        let mut round = self.player.round(guild);
        let mut texts = Vec::new();
        let mut outside = false;
        for item in request.items {
            if let Some(place) = item.voice {
                self.lobby.names.borrow_mut().insert(place.id, place.name);
                self.lobby
                    .problems
                    .borrow_mut()
                    .insert(place.id, place.problem);
            }
            let (player, user) = (&self.player, item.user_id);
            outside = item.op != "play" && player.apart(guild, user);
            let mut whole = request.round.then_some(&mut round);
            texts.push(match item.op.as_str() {
                "play" => {
                    let query = match &item.said {
                        Some(said) => pick_link(&item.query, said),
                        None => item.query,
                    };
                    let asker = Asker {
                        guild,
                        channel: request.channel_id.0,
                        user,
                        name: item.name,
                    };
                    player.play(&asker, &query, Some(&mut round)).await
                }
                "skip" => player.skip(guild, user, whole.take()),
                "remove" => player.remove(guild, user, &item.targets, whole.take()),
                "clear" => player.clear(guild, user, whole.take()),
                "pause" => player.pause(guild, user),
                "resume" => player.resume(guild, user),
                "stop" => player.stop(guild, user).await,
                _ => player.queue_text(guild, item.sep.as_deref().unwrap_or("\n")),
            });
        }
        self.report();
        let mut done = json!({"op": "done", "key": request.key, "texts": texts});
        if !request.round {
            done["board"] = json!(self.player.board(guild));
            done["added"] = json!(self.player.added(guild, &round));
            done["outside"] = outside.into();
        }
        (self.lobby.send)(done);
    }

    /// 在放什么变了就告诉主程序，它写进给模型看的那一句。
    fn report(&self) {
        let mut reported = self.reported.borrow_mut();
        let mut guilds = self.lobby.guilds();
        guilds.extend(reported.keys());
        for guild in guilds {
            let text = self.player.status(guild);
            if text.as_ref() != reported.get(&guild) {
                (self.lobby.send)(json!({"op": "status", "guild_id": guild, "text": text}));
                match text {
                    Some(text) => reported.insert(guild, text),
                    None => reported.remove(&guild),
                };
            }
        }
    }

    async fn tick(&self) {
        self.player.tick().await;
        self.report();
    }
}

/// 语音服务器的地址，只要这几个域名下面的。
fn address(endpoint: &str, hosts: &[&str]) -> Option<String> {
    let address = endpoint.strip_prefix("wss://").unwrap_or(endpoint);
    let (host, port) = address.split_once(':').unwrap_or((address, "443"));
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-".contains(c);
    let ok = hosts.iter().any(|end| host.ends_with(end))
        && host.chars().all(plain)
        && host.split('.').all(|part| !part.is_empty())
        && port.parse::<u16>().is_ok();
    ok.then(|| address.to_owned())
}

fn print(line: Value) {
    println!("{line}");
}

/// 辅助进程的入口。参数是 Bot 的编号和下载文件夹。
pub fn serve(args: &[OsString]) -> ExitCode {
    log::relay(|level, text| {
        let level = match level {
            Level::Info => "INFO",
            _ => "WARNING",
        };
        print(json!({"op": "log", "level": level, "text": text}));
    });
    let unavailable = |why: &str| {
        print(json!({"op": "unavailable", "reason": why}));
        ExitCode::FAILURE
    };
    let bot = args.first().and_then(|bot| bot.to_str()?.parse().ok());
    let Some(bot) = bot.filter(|bot| *bot > 0) else {
        return unavailable("Bot 的编号不对");
    };
    if let Some(cache) = args.get(1) {
        if let Err(e) = prepare(Path::new(cache)) {
            return unavailable(&format!("建不了下载目录（{}）", e.kind()));
        }
        #[cfg(unix)]
        if rustix::process::geteuid().is_root() {
            return unavailable(&format!(
                "不能换成 nobody 用户（{}）",
                as_nobody(&args[0]).kind()
            ));
        }
    }
    let bili = match Bili::new(".") {
        Ok(bili) => bili,
        Err(e) => return unavailable(&e.message),
    };
    // 换了用户以后也写得进去，才算准备好了
    if let Err(e) = bili.check() {
        return unavailable(&format!("下载目录写不了（{}）", e.kind()));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(runtime) => LocalSet::new().block_on(&runtime, run(bot, bili)),
        Err(e) => return unavailable(&e.kind().to_string()),
    }
    ExitCode::SUCCESS
}

/// 下载文件夹在数据文件夹里，那里只有 root 进得去：先进到里面再换用户，之后只用相对路径。
/// 写不了时退回临时文件夹。
fn prepare(cache: &Path) -> io::Result<()> {
    let enter = |folder: &Path| {
        fs::create_dir_all(folder)?;
        // 这时候还是 root，不能跟着链接去清别的文件夹
        if fs::symlink_metadata(folder)?.is_symlink() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        for left in fs::read_dir(folder)? {
            fs::remove_file(left?.path())?; // 上次没来得及删的声音
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(folder, fs::Permissions::from_mode(0o777))?;
        }
        std::env::set_current_dir(folder)
    };
    enter(cache).or_else(|_| enter(&std::env::temp_dir().join("dsbot-music")))
}

/// 换成 nobody 用户，从头运行自己，留在下载文件夹里。成功就不会返回。
#[cfg(unix)]
fn as_nobody(bot: &OsString) -> io::Error {
    use std::os::unix::process::CommandExt;
    const NOBODY: u32 = 65534;
    match std::env::current_exe() {
        Ok(program) => {
            let mut again = std::process::Command::new(program);
            again.arg(MODE).arg(bot).uid(NOBODY).gid(NOBODY).exec()
        }
        Err(e) => e,
    }
}

async fn run(bot: u64, bili: Bili) {
    let lobby = Lobby::new(bot, HOSTS, Box::new(print));
    let songs = Songs {
        bili,
        lobby: lobby.clone(),
    };
    let started = Instant::now();
    let worker = Worker::new(lobby, songs, move || started.elapsed().as_secs_f64());
    let ticking = worker.clone();
    spawn_local(async move {
        loop {
            sleep(TICK).await;
            ticking.tick().await;
        }
    });
    print(json!({"op": "ready"}));
    let (tx, mut lines) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // 主程序关掉这边就退出。它会替这边离开语音频道
    while let Some(line) = lines.recv().await {
        if let Ok(message) = serde_json::from_str(&line) {
            worker.handle(message);
        }
    }
}
