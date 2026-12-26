//! 在本机开一个假的 B站，接口和下载都走真的 HTTP。
use super::*;
use crate::{music::Flag, net::FetchError};
use serde_json::json;
use std::{cell::Cell, collections::HashMap, rc::Rc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::LocalSet,
};

const LINK: &str = "https://www.bilibili.com/video/BV1xx411c7mD";

/// 下载时服务器怎么回。
#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Status(u16),
    /// 说好了有内容，却什么都不给。
    Empty,
    /// 只给这么多字节就断开。
    Cut(usize),
    /// 不理会要哪一段，给整个文件。
    Whole,
    /// 不回应，等着。
    Hang,
}

#[derive(Default)]
struct Server {
    /// 接口的回复。没有的一律“啥都木有”。
    data: RefCell<HashMap<&'static str, Value>>,
    /// 声音，和接下来几次下载的意外。
    sound: RefCell<Vec<u8>>,
    replies: RefCell<Vec<Reply>>,
    /// 每个请求：路径（带参数），要哪一段。
    requests: RefCell<Vec<(String, String)>>,
    cookies: RefCell<Vec<String>>,
    downloading: Rc<Flag>,
    port: Cell<u16>,
}

impl Server {
    fn address(&self) -> String {
        format!("http://localhost:{}", self.port.get())
    }
    fn asked(&self, path: &str) -> Vec<String> {
        let requests = self.requests.borrow();
        let paths = requests.iter().map(|(p, _)| p.clone());
        paths.filter(|p| p.starts_with(path)).collect()
    }
    fn ranges(&self) -> Vec<String> {
        let requests = self.requests.borrow();
        let downloads = requests
            .iter()
            .filter(|(path, _)| path.starts_with("/sound"));
        downloads.map(|(_, range)| range.clone()).collect()
    }
    fn set(&self, path: &'static str, data: Value) {
        self.data
            .borrow_mut()
            .insert(path, json!({"code": 0, "data": data}));
    }
    fn fail(&self, path: &'static str, code: i64) {
        let reply = json!({"code": code, "message": "啥都木有"});
        self.data.borrow_mut().insert(path, reply);
    }

    async fn serve(self: Rc<Self>, mut socket: TcpStream) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            match socket.read_u8().await {
                Ok(byte) => head.push(byte),
                Err(_) => return,
            }
        }
        let head = String::from_utf8(head).unwrap();
        let field = |name: &str| {
            let lines = head.lines().filter_map(|line| line.split_once(": "));
            let mut found = lines.filter(|(key, _)| key.eq_ignore_ascii_case(name));
            found
                .next()
                .map_or(String::new(), |(_, value)| value.to_owned())
        };
        let path = head.split(' ').nth(1).unwrap().to_owned();
        assert_eq!(field("referer"), SITE);
        assert!(field("user-agent").starts_with("Mozilla/5.0"));
        let range = field("range");
        self.requests
            .borrow_mut()
            .push((path.clone(), range.clone()));
        let (status, extra, body) = if path.starts_with("/sound") {
            self.downloading.set();
            let sound = self.sound.borrow().clone();
            let (from, to) = range
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let (from, to): (usize, usize) = (from.parse().unwrap(), to.parse().unwrap());
            let part = sound[from..sound.len().min(to + 1)].to_vec();
            let extra = format!("Content-Range: bytes {from}-{to}/{}\r\n", sound.len());
            let next = {
                let mut replies = self.replies.borrow_mut();
                (!replies.is_empty()).then(|| replies.remove(0))
            };
            match next {
                Some(Reply::Status(302)) => {
                    let to = format!("Location: {}/sound-moved\r\n", self.address());
                    (302, to, Vec::new())
                }
                Some(Reply::Status(status)) => (status, String::new(), Vec::new()),
                Some(Reply::Empty) => (206, extra, Vec::new()),
                Some(Reply::Whole) => (200, String::new(), sound),
                Some(Reply::Hang) => return std::future::pending().await,
                Some(Reply::Cut(count)) => {
                    let head = format!(
                        "HTTP/1.1 206 OK\r\n{extra}Content-Length: {}\r\n\r\n",
                        part.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&part[..count]).await;
                    return;
                }
                None => (206, extra, part),
            }
        } else {
            self.cookies.borrow_mut().push(field("cookie"));
            let api = path.split('?').next().unwrap();
            let missing = json!({"code": -404, "message": "啥都木有"});
            let reply = self.data.borrow().get(api).cloned().unwrap_or(missing);
            let status = reply["http"].as_u64().unwrap_or(200) as u16;
            (status, String::new(), reply.to_string().into_bytes())
        };
        let length = body.len();
        let head = format!(
            "HTTP/1.1 {status} X\r\n{extra}Content-Length: {length}\r\nConnection: close\r\n\r\n"
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&body).await;
    }
}

/// 短链接跳到哪里。
#[derive(Default)]
struct Redirects(Vec<(&'static str, &'static str)>);
impl Http for Redirects {
    async fn api(
        &self,
        _: &str,
        _: &str,
        _: Option<&Value>,
        _: Option<&str>,
        _: f64,
    ) -> Result<(u16, Value), FetchError> {
        unreachable!()
    }
    async fn fetch(
        &self,
        _: &str,
        _: usize,
        _: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        unreachable!()
    }
    async fn redirect_target(&self, url: &str) -> Result<Option<String>, FetchError> {
        match self.0.iter().find(|(from, _)| *from == url) {
            Some((_, "")) => Err(FetchError::default()),
            Some((_, to)) => Ok(Some(to.to_string())),
            None => Ok(None),
        }
    }
}

struct Rig {
    server: Rc<Server>,
    bili: Bili<Redirects>,
    cache: tempfile::TempDir,
}

fn run(test: impl AsyncFnOnce(Rig)) {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_all().build().unwrap();
    LocalSet::new().block_on(&runtime, async {
        let server = Rc::new(Server::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        server.port.set(listener.local_addr().unwrap().port());
        let serving = server.clone();
        tokio::task::spawn_local(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::task::spawn_local(serving.clone().serve(socket));
            }
        });
        let cache = tempfile::tempdir().unwrap();
        let client = Client::builder().no_proxy().user_agent("Mozilla/5.0");
        let client = client
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut bili = Bili::with(
            client,
            Redirects::default(),
            &server.address(),
            cache.path(),
        );
        bili.gaps = (Duration::from_millis(5), Duration::from_millis(5));
        server.set("/x/frontend/finger/spi", json!({"b_3": "ABC-123infoc"}));
        server.set("/x/web-interface/view", view());
        let sound = format!("{}/sound?deadline=99999999999", server.address());
        server.set("/x/player/wbi/playurl", stream(&sound));
        let keys = json!({"code": -101, "data": {"wbi_img": {
            "img_url": "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
            "sub_url": "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}});
        server
            .data
            .borrow_mut()
            .insert("/x/web-interface/nav", keys);
        *server.sound.borrow_mut() = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        test(Rig {
            server,
            bili,
            cache,
        })
        .await;
    });
}

fn view() -> Value {
    json!({"bvid": "BV1xx411c7mD", "title": "晴天", "owner": {"name": "周杰伦"}, "cid": 7,
        "duration": 269, "rights": {"is_stein_gate": 0}, "is_upower_exclusive": false,
        "pages": [{"cid": 7, "part": "", "duration": 269}]})
}
fn stream(url: &str) -> Value {
    let track = |id: u32, codecs: &str, bandwidth: u32, url: &str| json!({"id": id, "codecs": codecs, "bandwidth": bandwidth, "baseUrl": url});
    json!({"timelength": 269500, "dash": {"audio": [
        track(30216, "mp4a.40.5", 999999, "http://localhost/he-aac"),
        track(30280, "mp4a.40.2", 184657, url),
        track(30232, "mp4a.40.2", 101064, "http://localhost/worse")]}})
}

impl Rig {
    async fn track(&self) -> Track<Audio> {
        let song = self.bili.resolve(LINK).await.ok().unwrap();
        self.server.requests.borrow_mut().clear();
        Track::new(song, 1, "阿明".into())
    }
    async fn problem(&self, url: &str) -> Trouble {
        self.bili.resolve(url).await.err().expect("应该放不了")
    }
    async fn download(&self) -> Result<Vec<u8>, String> {
        match self.bili.download(&self.track().await).await {
            Ok(file) => {
                let sound = std::fs::read(&file).unwrap();
                self.bili.discard(&file);
                Ok(sound)
            }
            Err(Missed::Trouble(trouble)) => Err(trouble.text),
            Err(Missed::Later(why)) => Err(format!("等一会儿：{why}")),
        }
    }
    /// 下载前这些次都出意外。
    async fn after(&self, replies: &[Reply]) -> Result<(), String> {
        self.server.replies.borrow_mut().clear();
        let track = replies.to_vec();
        let result = {
            let song = self.track().await;
            *self.server.replies.borrow_mut() = track;
            match self.bili.download(&song).await {
                Ok(file) => {
                    assert!(std::fs::read(&file).unwrap() == *self.server.sound.borrow());
                    self.bili.discard(&file);
                    Ok(())
                }
                Err(Missed::Trouble(trouble)) => Err(trouble.text),
                Err(Missed::Later(why)) => Err(format!("等一会儿：{why}")),
            }
        };
        // 没下完的都清理掉了
        assert_eq!(std::fs::read_dir(self.cache.path()).unwrap().count(), 0);
        result
    }
}

#[test]
fn a_video_is_resolved_and_downloaded() {
    run(async |r| {
        let song = r
            .bili
            .resolve("https://www.bilibili.com/video/av170001")
            .await
            .ok()
            .unwrap();
        assert_eq!(
            (&*song.title, &*song.uploader, song.seconds),
            ("晴天", "周杰伦", Some(269.5))
        );
        assert_eq!(song.url, LINK);
        // 挑码率最高的 AAC-LC，不挑放不出来的 HE-AAC
        assert!(song.audio.url.contains("/sound?"));
        assert_eq!(
            r.server.asked("/x/web-interface/view"),
            ["/x/web-interface/view?aid=170001"]
        );
        let signed = r.server.asked("/x/player/wbi/playurl").remove(0);
        assert!(
            signed.contains("bvid=BV1xx411c7mD&cid=7&fnval=4048&try_look=1&wts="),
            "{signed}"
        );
        assert!(signed.contains("&w_rid="));
        // 访客编号只要一次，之后每次都带上
        let cookies = r.server.cookies.borrow().clone();
        assert_eq!(
            cookies,
            [
                "",
                "buvid3=ABC-123infoc",
                "buvid3=ABC-123infoc",
                "buvid3=ABC-123infoc"
            ]
        );

        assert_eq!(r.download().await.unwrap(), *r.server.sound.borrow());
        // 从头要到尾的会被拦下来，每次都写明起止
        assert_eq!(r.server.ranges(), ["bytes=0-33554431"]);
    });
    // 访客编号没拿到：下次再要
    run(async |r| {
        let visitor = "/x/frontend/finger/spi";
        let down = json!({"http": 500});
        r.server.data.borrow_mut().insert(visitor, down);
        assert!(r.bili.resolve(LINK).await.is_ok());
        r.server.set(visitor, json!({"b_3": "XYZ"}));
        assert!(r.bili.resolve(LINK).await.is_ok());
        let cookies = r.server.cookies.borrow();
        assert_eq!(cookies.last().unwrap(), "buvid3=XYZ");
    });
}

/// 换成 nobody 用户以后，数据文件夹的完整路径走不进去：给的是相对的路径，就一直用相对的。
#[test]
fn the_download_folder_may_be_relative() {
    run(async |mut r| {
        let folder = tempfile::tempdir_in(".").unwrap();
        r.bili.cache = folder.path().file_name().unwrap().into();
        let track = r.track().await;
        let file = r.bili.download(&track).await.ok().unwrap();
        assert!(file.is_relative() && file.is_file(), "{file:?}");
        r.bili.discard(&file);
        assert!(!file.exists() && r.bili.check().is_ok());
        r.bili.cache = "没有这个文件夹".into();
        assert!(r.bili.check().is_err());
        let full = "存不下来，bot 的硬盘满了或者没有权限";
        assert_eq!(r.download().await, Err(full.into()));
        assert!(r.server.ranges().is_empty());
    });
}

#[test]
fn videos_with_several_parts() {
    run(async |r| {
        let mut info = view();
        info["pages"] = json!([{"cid": 7, "part": "第一首"}, {"cid": 8, "part": "第二首"}]);
        r.server.set("/x/web-interface/view", info);
        let song = r.bili.resolve(LINK).await.ok().unwrap();
        assert_eq!((&*song.title, &*song.url), ("晴天 p01 第一首", LINK));
        let second = format!("{LINK}?p=2");
        let song = r.bili.resolve(&second).await.ok().unwrap();
        assert_eq!((song.title, song.url), ("晴天 p02 第二首".into(), second));
        assert!(r.server.asked("/x/player/wbi/playurl")[1].contains("cid=8&"));
        let missing = r.problem(&format!("{LINK}?p=3")).await;
        assert_eq!(missing.text, "这个视频只有 2 个分 P");
    });
}

#[test]
fn videos_that_cannot_be_played() {
    run(async |r| {
        let videos = "/x/web-interface/view";
        for (code, text, retry) in [
            (-404, GONE, true),
            (-400, GONE, true),
            (62002, GONE, true),
            (-403, MEMBERS, true),
            (-352, RISK, false),
            (-412, RISK, false),
            (-10403, "这个视频在这里看不了（地区限制）", true),
            (1234, "出错了（1234 啥都木有）", true),
        ] {
            r.server.fail(videos, code);
            let trouble = r.problem(LINK).await;
            assert_eq!((&*trouble.text, trouble.retry), (text, retry), "{code}");
        }
        for (key, value, text) in [
            (
                "redirect_url",
                json!("https://www.bilibili.com/bangumi/play/ep1"),
                "这个链接放不了（不是单个 B站视频，比如跳到了番剧之类的页面）",
            ),
            (
                "rights",
                json!({"is_stein_gate": 1}),
                "这是互动视频，不是单个视频，放不了",
            ),
            ("is_upower_exclusive", json!(true), MEMBERS),
            ("bvid", json!(null), CHANGED),
        ] {
            let mut info = view();
            info[key] = value;
            r.server.set(videos, info);
            assert_eq!(r.problem(LINK).await.text, text);
        }
        for (status, text) in [(412, RISK), (502, "B站出错了（HTTP 502），过一会儿再试")]
        {
            r.server
                .data
                .borrow_mut()
                .insert(videos, json!({"http": status}));
            let trouble = r.problem(LINK).await;
            assert_eq!((&*trouble.text, trouble.retry), (text, false));
        }
        // 充电专属，但是这次能看
        let mut info = view();
        info["is_upower_exclusive"] = json!(true);
        info["is_upower_play"] = json!(true);
        r.server.set(videos, info);
        assert!(r.bili.resolve(LINK).await.is_ok());
        assert_eq!(r.server.asked("/x/web-interface/nav").len(), 1);
        // 被风控时接口也说成功，只给一张凭据。下次重新拿签名的钥匙
        let streams = "/x/player/wbi/playurl";
        r.server.set(streams, json!({"v_voucher": "voucher_x"}));
        assert_eq!(r.problem(LINK).await.text, RISK);
        r.server.set(streams, json!({"durl": []}));
        assert_eq!(r.problem(LINK).await.text, SILENT);
        assert_eq!(r.server.asked("/x/web-interface/nav").len(), 2);
    });
}

#[test]
fn old_videos_use_the_complete_mp4() {
    let part = |url: &str| json!({"url": url, "length": 80384});
    let flv = json!({"durl": [part("http://x.com/1.flv"), part("http://x.com/2.flv")]});
    let mp4 = json!({"durl": [part("https://x.com/a.mp4?deadline=5")]});
    assert!(choose(&flv).is_none());
    assert!(choose(&json!({"durl": [part("http://x.com/1.flv")]})).is_none());
    let audio = choose(&mp4).unwrap();
    assert_eq!(audio.url, "https://x.com/a.mp4?deadline=5");
    assert!(audio.expired());
    // 离过期还有一会儿就直接用
    let soon =
        |seconds: f64| Audio::new(&format!("https://x.com/a?deadline={:.0}", now() + seconds));
    assert!(soon(100.).expired() && !soon(200.).expired());
    assert!(!Audio::new("https://x.com/a").expired());
}

#[test]
fn searching_ranks_by_title() {
    run(async |r| {
        let video = |bvid: &str, title: &str| json!({"bvid": bvid, "title": title});
        r.server.set(
            "/x/web-interface/wbi/search/type",
            json!({"result": [
            video("BV1aaaaaaaaa", "<em class=\"keyword\">晴天</em> 钢琴"),
            video("BV1bbbbbbbbb", "周杰伦<em class=\"keyword\">晴天</em>MV"),
            {"title": "没有编号"}]}),
        );
        let found = r.bili.search("晴天(MV)!").await.unwrap();
        assert_eq!(
            found,
            ["bbbbbbbbb", "aaaaaaaaa"].map(|id| format!("{SITE}video/BV1{id}"))
        );
        let asked = r.server.asked("/x/web-interface/wbi/search/type").remove(0);
        assert!(asked.contains("?keyword=%E6%99%B4%E5%A4%A9MV&page=1&search_type=video&wts="));
        r.server
            .set("/x/web-interface/wbi/search/type", json!({"numResults": 0}));
        assert!(r.bili.search("不存在").await.unwrap().is_empty());
        // 没让搜的时候，有时报错，有时说成功却什么都不给
        let search = "/x/web-interface/wbi/search/type";
        for reply in [
            json!({"code": -412}),
            json!({"code": 0, "data": {"v_voucher": "voucher_x"}}),
            json!({"code": 0, "data": {"numResults": 1000}}),
        ] {
            r.server.data.borrow_mut().insert(search, reply);
            let trouble = r.bili.search("晴天").await.unwrap_err();
            assert_eq!(trouble.text, format!("{RISK}，或者直接贴 B站链接"));
            assert!(!trouble.retry);
        }
        // 整个 B站都连不上的时候，贴链接也没用
        let down = json!({"http": 502});
        r.server.data.borrow_mut().insert(search, down);
        let trouble = r.bili.search("晴天").await.unwrap_err();
        assert_eq!(trouble.text, "B站出错了（HTTP 502），过一会儿再试");
    });
}

/// 和网页的签名算法对得上，样例来自公开的接口文档。
#[test]
fn requests_are_signed_like_the_web_page() {
    let key = mixed("7cd084941338484aae1ad9425b84077c4932caff0ff746eab6f01bf08b70ac45").unwrap();
    assert_eq!(key, "ea1db124af3c7062474693fa704f4ff8");
    let signed = signature(
        &[("foo", "114"), ("bar", "514"), ("zab", "1919810")],
        1702204169,
        &key,
    );
    assert_eq!(
        signed,
        "bar=514&foo=114&wts=1702204169&zab=1919810&w_rid=8f6f2b5b3d485fe1886cec6a0be8c5d4"
    );
    assert_eq!(mixed("太短"), None);
}

#[test]
fn short_links_only_lead_to_bilibili_videos() {
    let missing = "这个短链接展开不了（失效了？），发完整的 bilibili.com/video/… 链接";
    let other = "这个短链接指向的不是 B站视频";
    let down = "短链接打不开（连不上 b23.tv），发完整的 B站视频链接试试";
    let web = Redirects(vec![
        (
            "https://b23.tv/a",
            "https://www.bilibili.com/video/BV1xx411c7mD?p=1&share_source=copy",
        ),
        ("https://b23.tv/b", "https://bili2233.cn/b2"),
        (
            "https://bili2233.cn/b2",
            "https://m.bilibili.com/video/BV1xx411c7mD?p=2",
        ),
        ("https://b23.tv/c", "https://www.bilibili.com/read/cv1"),
        (
            "https://b23.tv/d",
            "https://evil.example.com/video/BV1xx411c7mD",
        ),
        ("https://b23.tv/e", ""),
        ("https://b23.tv/f", "https://b23.tv/f"),
        ("https://b23.tv/g", "https://b23.tv/nowhere"),
    ]);
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.build().unwrap().block_on(async {
        for (id, want) in [
            ("a", Ok(LINK.to_owned())),
            ("b", Ok(format!("{LINK}?p=2"))),
            ("c", Err(other)),
            ("d", Err(other)),
            ("e", Err(down)),
            ("f", Err(other)),
            ("g", Err(other)),
            ("x", Err(missing)),
        ] {
            let got = expand(&web, &format!("https://b23.tv/{id}")).await;
            assert_eq!(
                got.map_err(|trouble| trouble.text),
                want.map_err(str::to_owned),
                "{id}"
            );
        }
    });
}

#[test]
fn downloads_survive_a_bad_connection() {
    use Reply::*;
    run(async |r| {
        // 断在半路：接着下，不从头来
        assert_eq!(
            r.after(&[Cut(40_000), Cut(10_000), Status(503)]).await,
            Ok(())
        );
        let ranges = [
            "bytes=0-33554431",
            "bytes=40000-99999",
            "bytes=50000-99999",
            "bytes=50000-99999",
        ];
        assert_eq!(r.server.ranges(), ranges);
        // 每次只给几个字节就断的，不会一直要下去
        let lost = "连不上 B站，过一会儿再试";
        assert_eq!(r.after(&[Cut(5); 4]).await, Err(lost.into()));
        assert_eq!(r.server.ranges().len(), 4);
        // 不理会要哪一段的服务器，和换了地方的
        assert_eq!(r.after(&[Cut(40_000), Whole]).await, Ok(()));
        assert_eq!(r.after(&[Status(302)]).await, Ok(()));
        let down = "B站的服务器出错了（HTTP 503），过一会儿再试";
        assert_eq!(r.after(&[Status(503); 4]).await, Err(down.into()));
        // 拿到了不少再断，就重新数
        *r.server.sound.borrow_mut() = vec![7; 3 << 20];
        let bumpy = [Empty, Empty, Empty, Cut(1 << 20), Empty, Empty];
        assert_eq!(r.after(&bumpy).await, Ok(()));
    });
    // 写不进硬盘：再下载也没用
    run(async |r| {
        let track = r.track().await;
        let path = r.cache.path().join("x");
        std::fs::write(&path, "").unwrap();
        let mut locked = std::fs::File::open(&path).unwrap();
        let halt = r.bili.fetch(&track.song.audio, &mut locked).await;
        assert!(matches!(halt, Err(Halt::Failed(t)) if t.text.starts_with("存不下来")));
        assert_eq!(r.server.ranges().len(), 1);
    });
}

#[test]
fn refused_downloads_get_a_new_address_once() {
    use Reply::*;
    let views = "/x/web-interface/view";
    run(async |r| {
        assert_eq!(r.after(&[Status(403)]).await, Ok(()));
        assert_eq!(r.server.asked(views).len(), 1);
        assert_eq!(r.after(&[Status(567); 4]).await, Ok(()));
        assert_eq!(r.server.ranges().len(), 5);
        assert_eq!(r.after(&[Empty; 4]).await, Ok(()));
        // 说好了一共 0 个字节，也是没给
        assert_eq!(r.after(&[Status(200)]).await, Ok(()));
        assert_eq!(r.after(&[Status(200); 2]).await, Err(STALLED.into()));

        let denied = "B站不让下载这个视频的声音";
        assert_eq!(r.after(&[Status(403); 2]).await, Err(denied.into()));
        assert_eq!(r.after(&[Status(567); 8]).await, Err(BLOCKED.into()));
        assert_eq!(r.after(&[Empty; 8]).await, Err(STALLED.into()));
        // 两次不一样时，照更能说明情况的那次说
        let blocked_first = [&[Status(567); 4][..], &[Status(403)]].concat();
        assert_eq!(r.after(&blocked_first).await, Err(BLOCKED.into()));
        let blocked_last = [&[Empty; 4][..], &[Status(567); 4]].concat();
        assert_eq!(r.after(&blocked_last).await, Err(BLOCKED.into()));
        let stalled = [&[Empty; 4][..], &[Status(403)]].concat();
        assert_eq!(r.after(&stalled).await, Err(STALLED.into()));
    });
    // 重新拿地址时被风控：留在队列里，过几分钟再下载。视频没了就直接跳过
    run(async |r| {
        let track = r.track().await;
        r.server.fail(views, -352);
        *r.server.replies.borrow_mut() = vec![Status(403)];
        let result = r.bili.download(&track).await;
        assert!(matches!(result, Err(Missed::Later(why)) if why == RISK));
        r.server.fail(views, -404);
        let result = r.bili.download(&track).await;
        assert!(matches!(result, Err(Missed::Trouble(t)) if t.text == GONE));
        assert_eq!(r.server.ranges().len(), 1); // 被拒绝过的地址不再去试
    });
    // 排了很久，地址快过期了：先重新拿一次
    run(async |r| {
        let mut track = r.track().await;
        track.song.audio.deadline = Some(now() + 60.);
        let file = r.bili.download(&track).await.ok().unwrap();
        assert_eq!(r.server.asked(views).len(), 1);
        assert!(file.is_file());
    });
}

/// 声音的地址指到家里的内网：不连，也不重试。
#[test]
fn sound_is_never_fetched_from_the_home_network() {
    run(async |r| {
        let inside = format!("http://127.0.0.1:{}/sound", r.server.port.get());
        r.server.set("/x/player/wbi/playurl", stream(&inside));
        let denied = "B站不让下载这个视频的声音";
        assert_eq!(r.after(&[]).await, Err(denied.into()));
        assert!(r.server.ranges().is_empty());
    });
}

/// 连着要好几次也会隔开，太密会被风控。
#[test]
fn requests_for_information_are_spaced_out() {
    run(async |mut r| {
        r.bili.gaps.0 = Duration::from_millis(60);
        let start = Instant::now();
        let links = [LINK; 3].map(|link| r.bili.resolve(link));
        assert!(
            futures_util::future::join_all(links)
                .await
                .iter()
                .all(Result::is_ok)
        );
        assert!(start.elapsed() >= Duration::from_millis(120));
    });
}

#[test]
fn cancelling_stops_the_download_at_once() {
    run(async |r| {
        let track = r.track().await;
        *r.server.replies.borrow_mut() = vec![Reply::Hang];
        let cancel = async {
            r.server.downloading.wait().await;
            track.cancelled.set();
        };
        let (result, ()) = tokio::join!(r.bili.download(&track), cancel);
        assert!(matches!(result, Err(Missed::Trouble(t)) if t.text == "取消了"));
        assert_eq!(std::fs::read_dir(r.cache.path()).unwrap().count(), 0);
    });
}

/// 声音的地址是 B站给的，也不能连到家里的内网。
#[test]
fn addresses_inside_the_home_network_are_refused() {
    for (url, want) in [
        ("https://upos-sz-mirrorcosov.bilivideo.com/a.m4s", true),
        ("https://xy1x2x3x4xy.mcdn.bilivideo.cn:4483/a.m4s", true),
        ("https://8.8.8.8:4483/a.m4s", true),
        ("http://192.168.1.1/a.m4s", false),
        ("http://127.0.0.1/a.m4s", false),
        ("http://[::1]/a.m4s", false),
        ("file:///etc/passwd", false),
    ] {
        assert_eq!(reachable(&Url::parse(url).unwrap()), want, "{url}");
    }
}

impl Bili {
    /// 什么都连不上的 B站。
    pub(crate) fn nowhere() -> Self {
        let client = Client::builder().no_proxy().build().unwrap();
        Bili::with(
            client,
            HttpClient::new().unwrap(),
            "http://localhost:1",
            ".",
        )
    }
}

/// 声音文件有多少秒，解到最后一刻都不出错才算。
fn seconds(file: &Path) -> f64 {
    use symphonia::core::{errors::Error, io::MediaSourceStream};
    let source = Box::new(std::fs::File::open(file).unwrap());
    let source = MediaSourceStream::new(source, Default::default());
    let probed = symphonia::default::get_probe().format(
        &Default::default(),
        source,
        &Default::default(),
        &Default::default(),
    );
    let mut format = probed.unwrap().format;
    let codecs = symphonia::default::get_codecs();
    let (id, mut decoder) = format
        .tracks()
        .iter()
        .find_map(|t| {
            Some((
                t.id,
                codecs.make(&t.codec_params, &Default::default()).ok()?,
            ))
        })
        .unwrap();
    let mut length = 0.;
    loop {
        match format.next_packet() {
            Ok(packet) if packet.track_id() == id => {
                let sound = decoder.decode(&packet).unwrap();
                length += sound.frames() as f64 / f64::from(sound.spec().rate);
            }
            Ok(_) => (),
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return length;
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// 真的去 B站找歌、下载、解码。B站改版放不了歌时跑它，看卡在哪一步：
/// cargo test --lib real_bilibili -- --ignored --nocapture
#[test]
#[ignore = "要连 B站"]
fn real_bilibili_still_works() {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_all().build().unwrap();
    LocalSet::new().block_on(&runtime, async {
        let folder = tempfile::tempdir().unwrap();
        let bili = Bili::new(folder.path()).unwrap();
        let mut links = bili.search("周杰伦 晴天").await.unwrap();
        println!("搜到 {} 个", links.len());
        links.truncate(2);
        // 多 P 的、只有带画面的 MP4 的
        links.push("https://www.bilibili.com/video/av170001?p=2".into());
        links.push("https://www.bilibili.com/video/BV1nx411u79K".into());
        for link in links {
            let song = bili.resolve(&link).await.map_err(|t| t.text).unwrap();
            let track = Track::new(song, 1, String::new());
            println!("{}", track.label());
            let file = match bili.download(&track).await {
                Ok(file) => file,
                Err(Missed::Later(why)) => panic!("{why}"),
                Err(Missed::Trouble(trouble)) => panic!("{}", trouble.text),
            };
            let (got, want) = (seconds(&file), track.song.seconds.unwrap());
            println!(
                "  {} KB，{got:.1} 秒",
                std::fs::metadata(&file).unwrap().len() / 1024
            );
            assert!((got - want).abs() < 2., "应该有 {want} 秒");
        }
        let gone = bili
            .resolve("https://www.bilibili.com/video/BV1GJ411x7h7")
            .await;
        assert_eq!(gone.err().unwrap().text, GONE);
    });
}
