//! B站：按歌名搜视频、拿视频信息、下载声音。用的是网页端公开的几个接口，不登录。
//! B站改版以后点不了歌，多半要改这里。
use super::{Missed, Song, Track, Trouble, links};
use crate::{
    discord::now,
    net::{self, Http, HttpClient},
    textutil::one_line,
};
use reqwest::{Client, Response, header};
use serde_json::Value;
use std::{
    cell::{Cell, OnceCell, RefCell},
    fs,
    io::{self, Seek, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::{Instant, sleep, sleep_until, timeout},
};
use url::{Host, Url};

const SITE: &str = "https://www.bilibili.com/";
/// 向 B站要一个视频的信息，或者搜一次，最多等多久。
const INFO_LIMIT: Duration = Duration::from_secs(60);
/// 一首最多下载 15 分钟：很长的视频遇上很慢的网。
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(900);
/// 声音的地址离过期不到这么多秒，先重新拿一次信息再下载。
const EXPIRY_MARGIN: f64 = 120.;
/// 一次要多少。B站的服务器只给写明了起止位置的请求，从头要到尾的会拦下来。
const CHUNK: u64 = 32 << 20;
/// 连着断这么多次就算了。
const TRIES: u32 = 4;
/// 一次拿到了这么多，前面断的就不算了。
const ENOUGH: u64 = 1 << 20;
const MAX_REPLY: usize = 10_000_000;
/// 签名用的钥匙过一阵会换。
const KEY_LIFE: Duration = Duration::from_secs(600);

const RISK: &str = "B站暂时把请求拦下来了（风控），过几分钟再试";
const GONE: &str = "这个视频不存在，或者已经被删了";
const MEMBERS: &str = "这个视频要登录、开大会员或者付费才能看";
const SILENT: &str = "这个视频没有能放的声音";
const CHANGED: &str = "B站的回复解析不了（可能被风控了，或者 B站改版了），过一会儿再试";
const SLOW: &str = "连 B站超时了，过一会儿再试";
const BLOCKED: &str = "B站的服务器这会儿把下载拦下来了（567），过一会儿再点一次试试";
const STALLED: &str = "B站的服务器一直不给数据，过一会儿再点一次试试";

fn risk() -> Trouble {
    Trouble::stop(RISK)
}
fn unreachable(error: &reqwest::Error) -> Trouble {
    if error.is_timeout() {
        Trouble::stop(SLOW)
    } else {
        Trouble::stop("连不上 B站，过一会儿再试")
    }
}
/// 接口的错误码换成说给人听的原因。
fn refusal(reply: &Value) -> Option<Trouble> {
    Some(match reply["code"].as_i64() {
        Some(0) => return None,
        None => Trouble::stop(CHANGED),
        Some(-352 | -401 | -412 | -509 | -799) => risk(),
        // 87007、87008：充电专属
        Some(-403 | 87007 | 87008) => Trouble::new(MEMBERS),
        // BV 号不对、被删了、审核中、只有 UP主自己能看
        Some(-400 | -404 | 62002 | 62004 | 62012) => Trouble::new(GONE),
        Some(-10403) => Trouble::new("这个视频在这里看不了（地区限制）"),
        Some(code) => {
            let why = one_line(reply["message"].as_str().unwrap_or_default(), 80);
            Trouble::new(format!("出错了（{code} {why}）"))
        }
    })
}

/// 声音在哪里下载。
#[derive(Clone)]
pub struct Audio {
    url: String,
    /// 什么时候过期。没写的当成没过期，下载时被拒绝了再重新拿。
    deadline: Option<f64>,
    /// 用它没下载成，不用再试了。
    refused: Cell<bool>,
}
impl Audio {
    fn new(url: &str) -> Self {
        let query = Url::parse(url).ok();
        let deadline = query.and_then(|url| {
            let mut pairs = url.query_pairs();
            let (_, deadline) = pairs.find(|(key, _)| key == "deadline")?;
            deadline.parse().ok()
        });
        Self {
            url: url.into(),
            deadline,
            refused: Cell::new(false),
        }
    }
    fn expired(&self) -> bool {
        let late = |at| now() > at - EXPIRY_MARGIN;
        self.refused.get() || self.deadline.is_some_and(late)
    }
}

/// 这次没下载成。前三种重新拿一次信息再试，新地址多半换了一台服务器。
enum Halt {
    /// 地址过期了，或者不让下载。
    Denied,
    /// 服务器一直不给数据。
    Stalled,
    /// 被服务器的防火墙拦下来了（567）。
    Blocked,
    /// 断了，或者服务器出错了。
    Lost(Trouble),
    /// 再试也没用，比如硬盘满了。
    Failed(Trouble),
}

/// 下载中的文件，没下完就删掉。路径照原样用相对的：换成 nobody 用户以后，从头写起的路径走不进数据文件夹。
struct Draft {
    path: PathBuf,
    file: fs::File,
    kept: bool,
}
impl Draft {
    fn new(path: PathBuf) -> io::Result<Self> {
        let file = fs::File::create_new(&path)?;
        Ok(Self {
            path,
            file,
            kept: false,
        })
    }
    fn keep(mut self) -> PathBuf {
        self.kept = true;
        self.path.clone()
    }
}
impl Drop for Draft {
    fn drop(&mut self) {
        if !self.kept {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub struct Bili<H = HttpClient> {
    client: Client,
    /// 展开短链接用。
    http: H,
    /// 接口的网址开头，测试时换成本机的。
    api: String,
    cache: PathBuf,
    /// 第几个文件，名字不会重复。
    files: Cell<u64>,
    /// B站给每个访客的编号，和网页一样带上。没给就不带。
    visitor: OnceCell<Option<String>>,
    key: RefCell<Option<(Instant, String)>>,
    /// 向 B站要信息一次一个，中间隔一会儿，太密会被风控。里面是上一次什么时候结束的。
    last: Mutex<Option<Instant>>,
    /// 两次要信息隔多久，下载断了第一次重试前等多久。
    pub(super) gaps: (Duration, Duration),
    /// 所有服务器加起来同时最多下载三首，每个服务器一次一首。
    downloads: Semaphore,
}

impl Bili {
    pub fn new(cache: impl Into<PathBuf>) -> Result<Self, net::FetchError> {
        let (client, http) = (net::browser()?, HttpClient::new()?);
        Ok(Self::with(client, http, "https://api.bilibili.com", cache))
    }
}

impl<H: Http> Bili<H> {
    pub(super) fn with(client: Client, http: H, api: &str, cache: impl Into<PathBuf>) -> Self {
        Self {
            client,
            http,
            api: api.into(),
            cache: cache.into(),
            files: Cell::new(0),
            visitor: OnceCell::new(),
            key: RefCell::new(None),
            last: Mutex::new(None),
            gaps: (Duration::from_millis(1500), Duration::from_millis(500)),
            downloads: Semaphore::new(3),
        }
    }

    async fn paced<T>(&self, work: impl Future<Output = Result<T, Trouble>>) -> Result<T, Trouble> {
        let mut last = self.last.lock().await;
        if let Some(last) = *last {
            sleep_until(last + self.gaps.0).await;
        }
        *last = Some(Instant::now()); // 中途取消了也要隔开
        let result = timeout(INFO_LIMIT, work).await;
        *last = Some(Instant::now());
        result.unwrap_or_else(|_| Err(Trouble::stop("B站那边太久没回应，过一会儿再试")))
    }

    async fn get(&self, path: &str, query: &str) -> Result<Value, Trouble> {
        let mut request = self.client.get(format!("{}{path}?{query}", self.api));
        request = request.header(header::REFERER, SITE);
        if let Some(Some(visitor)) = self.visitor.get() {
            request = request.header(header::COOKIE, format!("buvid3={visitor}"));
        }
        let reply = request.timeout(Duration::from_secs(20)).send().await;
        let reply = reply.map_err(|e| unreachable(&e))?;
        match reply.status().as_u16() {
            200 => (),
            412 | 429 => return Err(risk()),
            status => {
                return Err(Trouble::stop(format!(
                    "B站出错了（HTTP {status}），过一会儿再试"
                )));
            }
        }
        let body = net::body(reply, MAX_REPLY).await;
        let body = body.map_err(|e| Trouble::stop(if e.timeout { SLOW } else { CHANGED }))?;
        serde_json::from_slice(&body).map_err(|_| Trouble::stop(CHANGED))
    }

    /// 要一样数据。signed：参数要签名的接口。
    async fn data(
        &self,
        path: &str,
        params: &[(&str, &str)],
        signed: bool,
    ) -> Result<Value, Trouble> {
        // 连不上就下次再要
        if self.visitor.get().is_none()
            && let Ok(reply) = self.get("/x/frontend/finger/spi", "").await
        {
            let id = reply["data"]["b_3"].as_str().map(str::to_owned);
            let plain = |id: &String| id.bytes().all(|b| b.is_ascii_graphic() && b != b';');
            let _ = self.visitor.set(id.filter(plain));
        }
        let query = if signed {
            signature(params, now() as i64, &self.key().await?)
        } else {
            encoded(params)
        };
        let mut reply = self.get(path, &query).await?;
        // 被风控的时候也可能说成功，但是只给一张要验证的凭据
        let voucher = reply["data"]["v_voucher"].is_string();
        match refusal(&reply).or(voucher.then(risk)) {
            Some(trouble) => {
                self.key.take(); // 说不定是钥匙换了
                Err(trouble)
            }
            None => Ok(reply["data"].take()),
        }
    }

    /// 签名用的钥匙，网页每次打开也是这样拿的。没登录时错误码是 -101，照样给。
    async fn key(&self) -> Result<String, Trouble> {
        if let Some((at, key)) = &*self.key.borrow()
            && at.elapsed() < KEY_LIFE
        {
            return Ok(key.clone());
        }
        let nav = self.get("/x/web-interface/nav", "").await?;
        let name = |which: &str| {
            let url = nav["data"]["wbi_img"][which].as_str()?;
            url.rsplit('/').next()?.split('.').next()
        };
        let parts = name("img_url").zip(name("sub_url"));
        let key = parts.and_then(|(a, b)| mixed(&format!("{a}{b}")));
        let key = key
            .ok_or_else(|| refusal(&nav).filter(|t| !t.retry))
            .map_err(|trouble| trouble.unwrap_or_else(|| Trouble::stop(CHANGED)))?;
        *self.key.borrow_mut() = Some((Instant::now(), key.clone()));
        Ok(key)
    }

    /// 用 B站自己的搜索找，排好序。
    pub async fn search(&self, query: &str) -> Result<Vec<String>, Trouble> {
        let params = [("keyword", query), ("search_type", "video"), ("page", "1")];
        let searching = async {
            let path = "/x/web-interface/wbi/search/type";
            let found = self.data(path, &params, true).await?;
            // 真的没有时会写 0 个。连几个都没写，是没让搜
            if found["result"].is_null() && found["numResults"] != 0 {
                return Err(risk());
            }
            Ok(found)
        };
        let found = self
            .paced(searching)
            .await
            .map_err(|trouble| match &*trouble.text {
                RISK => Trouble::stop(format!("{RISK}，或者直接贴 B站链接")),
                _ => trouble,
            })?;
        let videos = found["result"].as_array().into_iter().flatten();
        let videos = videos.filter_map(|video| {
            let title = video["title"].as_str().unwrap_or_default();
            // 对上的字包在 <em> 里
            let title = title
                .replace("<em class=\"keyword\">", "")
                .replace("</em>", "");
            Some((format!("{SITE}video/{}", video["bvid"].as_str()?), title))
        });
        Ok(links::rank(query, &videos.collect::<Vec<_>>()))
    }

    pub async fn resolve(&self, url: &str) -> Result<Song<Audio>, Trouble> {
        if links::is_short(url) {
            let url = expand(&self.http, url).await?;
            return self.paced(self.video(&url)).await;
        }
        self.paced(self.video(url)).await
    }

    async fn video(&self, url: &str) -> Result<Song<Audio>, Trouble> {
        let (id, page) = links::video(url).ok_or_else(|| Trouble::new(GONE))?;
        let param = match id.strip_prefix("av") {
            Some(number) => ("aid", number),
            None => ("bvid", id),
        };
        let info = self.data("/x/web-interface/view", &[param], false).await?;
        if info["redirect_url"]
            .as_str()
            .is_some_and(|url| !url.is_empty())
        {
            return Err(Trouble::new(
                "这个链接放不了（不是单个 B站视频，比如跳到了番剧之类的页面）",
            ));
        }
        if info["rights"]["is_stein_gate"] == 1 {
            return Err(Trouble::new("这是互动视频，不是单个视频，放不了"));
        }
        // 充电专属的不登录只给开头几秒
        if info["is_upower_exclusive"] == true && info["is_upower_play"] != true {
            return Err(Trouble::new(MEMBERS));
        }
        let changed = || Trouble::stop(CHANGED);
        let bvid = info["bvid"].as_str().ok_or_else(changed)?;
        let pages = info["pages"].as_array().map_or(&[][..], Vec::as_slice);
        if page > pages.len().max(1) {
            return Err(Trouble::new(format!(
                "这个视频只有 {} 个分 P",
                pages.len().max(1)
            )));
        }
        let part = pages.get(page - 1).unwrap_or(&info);
        let cid = part["cid"].as_u64().ok_or_else(changed)?.to_string();
        let mut title = info["title"].as_str().unwrap_or_default().to_owned();
        let mut link = format!("{SITE}video/{bvid}");
        if pages.len() > 1 {
            title += &format!(" p{page:02} {}", part["part"].as_str().unwrap_or_default());
        }
        if page > 1 {
            link += &format!("?p={page}");
        }
        let stream = self.stream(bvid, &cid, false).await?;
        let audio = match choose(&stream) {
            Some(audio) => audio,
            // 很老的视频没有单独的声音，只有切成好几段的 FLV。手机网页用的 MP4 是完整的一个
            None => {
                let old = self.stream(bvid, &cid, true).await?;
                choose(&old).ok_or_else(|| Trouble::new(SILENT))?
            }
        };
        let length = stream["timelength"].as_f64().map(|ms| ms / 1000.);
        let length = length.or_else(|| part["duration"].as_f64());
        Ok(Song {
            url: link,
            title,
            uploader: info["owner"]["name"].as_str().unwrap_or_default().into(),
            seconds: length.filter(|s| *s > 0.),
            audio,
        })
    }

    async fn stream(&self, bvid: &str, cid: &str, mobile: bool) -> Result<Value, Trouble> {
        let mut params = vec![("bvid", bvid), ("cid", cid), ("try_look", "1")];
        params.push(if mobile {
            ("platform", "html5")
        } else {
            ("fnval", "4048")
        });
        self.data("/x/player/wbi/playurl", &params, true).await
    }

    pub async fn download(&self, track: &Track<Audio>) -> Result<PathBuf, Missed> {
        let work = async {
            let _slot = self.downloads.acquire().await;
            self.download_or_refresh(track).await
        };
        tokio::select! {
            biased;
            () = track.cancelled.wait() => Err(Missed::Trouble(Trouble::new("取消了"))),
            done = work => done,
        }
    }

    async fn download_or_refresh(&self, track: &Track<Audio>) -> Result<PathBuf, Missed> {
        let url = &track.song.url;
        let mut audio = track.song.audio.clone();
        if audio.expired() {
            audio = self.refresh(url).await?; // 排了很久，地址快过期了
        }
        let first = match self.save(&audio).await {
            Ok(file) => return Ok(file),
            Err(Halt::Lost(trouble) | Halt::Failed(trouble)) => {
                return Err(Missed::Trouble(trouble));
            }
            Err(halt) => halt,
        };
        // 重新拿的时候被拦下来了的话，过几分钟也直接重新拿
        track.song.audio.refused.set(true);
        let why = |halt: &Halt| match halt {
            Halt::Blocked => "下载被 B站的服务器拦下来了（567）",
            Halt::Stalled => "B站的服务器一直不给数据",
            _ => "声音的地址过期了",
        };
        crate::info!("{url}：{}，重新拿一次信息", why(&first));
        audio = self.refresh(url).await?;
        let second = match self.save(&audio).await {
            Ok(file) => return Ok(file),
            Err(Halt::Lost(trouble) | Halt::Failed(trouble)) => {
                return Err(Missed::Trouble(trouble));
            }
            Err(halt) => halt,
        };
        crate::info!("{url}：重新拿了信息还是不行，{}", why(&second));
        // 两次不一样时，照更能说明情况的那次说：有一次是被拦下来的，多半过一会儿就好，不是这个视频不能放
        Err(Missed::Trouble(match (&first, &second) {
            (Halt::Blocked, _) | (_, Halt::Blocked) => Trouble::stop(BLOCKED),
            (Halt::Stalled, _) | (_, Halt::Stalled) => Trouble::stop(STALLED),
            _ => Trouble::new("B站不让下载这个视频的声音"),
        }))
    }

    /// 重新拿声音的地址。拿的时候被拦下来了就过几分钟再说，别直接跳过这首。
    async fn refresh(&self, url: &str) -> Result<Audio, Missed> {
        match self.resolve(url).await {
            Ok(song) => Ok(song.audio),
            Err(trouble) if trouble.retry => Err(Missed::Trouble(trouble)),
            Err(trouble) => Err(Missed::Later(trouble.text)),
        }
    }

    fn draft(&self) -> io::Result<Draft> {
        let number = self.files.get() + 1;
        self.files.set(number);
        Draft::new(self.cache.join(format!("song-{number}.m4a")))
    }
    /// 下载文件夹写得进去吗。
    pub fn check(&self) -> io::Result<()> {
        self.draft().map(drop)
    }

    /// 下载到一个新文件里。没下完的随手删掉。
    async fn save(&self, audio: &Audio) -> Result<PathBuf, Halt> {
        let mut draft = self.draft().map_err(unsaved)?;
        match timeout(DOWNLOAD_LIMIT, self.fetch(audio, &mut draft.file)).await {
            Ok(done) => done?,
            Err(_) => {
                let why = "下载太久了（超过 15 分钟），没下完";
                return Err(Halt::Failed(Trouble::new(why)));
            }
        }
        Ok(draft.keep())
    }

    async fn fetch(&self, audio: &Audio, file: &mut fs::File) -> Result<(), Halt> {
        let (mut done, mut total, mut tries) = (0, None, 0);
        while total.is_none_or(|total| done < total) {
            let before = done;
            let halt = self.chunk(audio, file, &mut done, &mut total).await.err();
            let got = done.saturating_sub(before); // 有的服务器每次都从头给
            let few = got < ENOUGH && total != Some(done);
            let Some(halt) = halt.or(few.then_some(Halt::Stalled)) else {
                tries = 0;
                continue;
            };
            tries = if got < ENOUGH { tries + 1 } else { 1 };
            // 过期的再试也没用。别的隔一会儿再试，一口气连着要会被防火墙记上
            if matches!(halt, Halt::Denied | Halt::Failed(_)) || tries >= TRIES {
                return Err(halt);
            }
            sleep(self.gaps.1 * tries).await;
        }
        // 说好了一共 0 个字节
        if done == 0 {
            return Err(Halt::Stalled);
        }
        Ok(())
    }

    /// 要接下来的一段。断在半路时，已经写下的算数。
    async fn chunk(
        &self,
        audio: &Audio,
        file: &mut fs::File,
        done: &mut u64,
        total: &mut Option<u64>,
    ) -> Result<(), Halt> {
        let end = total.map_or(*done + CHUNK, |total| total.min(*done + CHUNK)) - 1;
        let mut reply = self
            .open(&audio.url, &format!("bytes={done}-{end}"))
            .await?;
        let size = reply
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());
        let size = size.and_then(|range| range.rsplit('/').next()?.parse().ok());
        let whole = reply.status() != 206;
        if whole {
            // 没理会要哪一段，从头给了整个文件
            file.set_len(0)
                .and_then(|()| file.rewind())
                .map_err(unsaved)?;
            *done = 0;
        }
        *total = size
            .filter(|_| !whole)
            .or(reply.content_length().filter(|_| whole));
        while let Some(piece) = reply.chunk().await.map_err(|e| lost(&e))? {
            file.write_all(&piece).map_err(unsaved)?;
            *done += piece.len() as u64;
        }
        if total.is_none() && *done > 0 {
            *total = Some(*done); // 没说有多大，给完了就是全部
        }
        Ok(())
    }

    /// 打开声音的地址。自己跟着跳转，每一步都只连公网。
    async fn open(&self, address: &str, range: &str) -> Result<Response, Halt> {
        let mut url = Url::parse(address).map_err(|_| Halt::Denied)?;
        for _ in 0..4 {
            if !reachable(&url) {
                return Err(Halt::Denied);
            }
            let request = self.client.get(url.clone()).header(header::REFERER, SITE);
            let request = request.header(header::RANGE, range);
            let reply = request.send().await.map_err(|e| lost(&e))?;
            let target = reply
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok());
            match reply.status().as_u16() {
                200 | 206 => return Ok(reply),
                301 | 302 | 303 | 307 | 308 => {
                    let next = target.and_then(|target| url.join(target).ok());
                    url = next.ok_or(Halt::Denied)?;
                }
                567 => return Err(Halt::Blocked),
                status @ (429 | 500..) => {
                    let why = format!("B站的服务器出错了（HTTP {status}），过一会儿再试");
                    return Err(Halt::Lost(Trouble::stop(why)));
                }
                _ => return Err(Halt::Denied),
            }
        }
        Err(Halt::Denied)
    }

    pub fn discard(&self, file: &Path) {
        let _ = fs::remove_file(file);
    }
}

fn lost(error: &reqwest::Error) -> Halt {
    Halt::Lost(unreachable(error))
}
fn unsaved(_: io::Error) -> Halt {
    Halt::Failed(Trouble::stop("存不下来，bot 的硬盘满了或者没有权限"))
}

/// 域名解析出来是不是公网，由连接器检查。这里只看直接写成 IP 的。
fn reachable(url: &Url) -> bool {
    let public = match url.host() {
        Some(Host::Ipv4(ip)) => net::address_is_public(ip.into()),
        Some(Host::Ipv6(ip)) => net::address_is_public(ip.into()),
        Some(Host::Domain(_)) => true,
        None => false,
    };
    public && matches!(url.scheme(), "https" | "http")
}

/// 挑音质最好的声音。64K 的有时是 HE-AAC，放不出来，有别的就不用它。
/// 没有单独的声音时，用声音和画面在一起的 MP4。
fn choose(stream: &Value) -> Option<Audio> {
    let url = |track: &Value| {
        let url = track["baseUrl"].as_str().or(track["base_url"].as_str());
        url.map(str::to_owned)
    };
    let audio = stream["dash"]["audio"].as_array().into_iter().flatten();
    let best = audio
        .filter(|track| url(track).is_some())
        .max_by_key(|track| {
            let plain = track["codecs"].as_str() == Some("mp4a.40.2");
            (plain, track["bandwidth"].as_u64())
        });
    if let Some(track) = best {
        return url(track).map(|url| Audio::new(&url));
    }
    let parts = stream["durl"].as_array()?;
    let [only] = parts.as_slice() else {
        return None;
    };
    let url = only["url"].as_str()?;
    let path = url.split('?').next().unwrap_or_default();
    path.ends_with(".mp4").then(|| Audio::new(url))
}

/// b23.tv 短链接换成视频链接。自己一步一步跟着跳转，只认 bilibili.com 的视频，别的地方都不去。
async fn expand(http: &impl Http, url: &str) -> Result<String, Trouble> {
    let mut current = url.to_owned();
    for hop in 0..3 {
        let target = http.redirect_target(&current).await.map_err(|e| {
            crate::info!("展开短链接 {current} 失败：{e}");
            Trouble::new("短链接打不开（连不上 b23.tv），发完整的 B站视频链接试试")
        })?;
        let Some(target) = target else {
            if hop > 0 {
                break;
            }
            let why = "这个短链接展开不了（失效了？），发完整的 bilibili.com/video/… 链接";
            return Err(Trouble::new(why));
        };
        let host = links::host(&target);
        if host == "bilibili.com" || host.ends_with(".bilibili.com") {
            match links::canonical(&target) {
                Some(video) => return Ok(video),
                None => break,
            }
        }
        if !links::is_short(&target) {
            break;
        }
        current = target;
    }
    Err(Trouble::new("这个短链接指向的不是 B站视频"))
}

/// 从两段名字里按固定的顺序挑 32 个字，就是签名用的钥匙。
fn mixed(names: &str) -> Option<String> {
    const ORDER: [usize; 32] = [
        46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19,
        29, 28, 14, 39, 12, 38, 41, 13,
    ];
    let names: Vec<char> = names.chars().collect();
    ORDER.iter().map(|i| names.get(*i)).collect()
}

fn encoded(params: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (key, value) in params {
        if !out.is_empty() {
            out.push('&');
        }
        out += key;
        out.push('=');
        for byte in value.bytes() {
            match byte {
                // 签名时要去掉这几个，别的地方用不到
                b'!' | b'\'' | b'(' | b')' | b'*' => (),
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(byte.into());
                }
                _ => out += &format!("%{byte:02X}"),
            }
        }
    }
    out
}

/// B站网页的参数签名：按名字排好，加上时间，和钥匙一起算 MD5。
fn signature(params: &[(&str, &str)], time: i64, key: &str) -> String {
    let time = time.to_string();
    let mut params = [params, &[("wts", &time)]].concat();
    params.sort();
    let query = encoded(&params);
    let digest = md5::compute(format!("{query}{key}"));
    format!("{query}&w_rid={digest:x}")
}

#[cfg(test)]
mod tests;
