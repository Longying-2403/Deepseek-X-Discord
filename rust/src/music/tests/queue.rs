//! 从队列里删歌、清空，播放面板上列出来的歌，和模型一轮里写的几个动作。
use super::*;
use crate::music::queue::Round;

const GONE: &str = "这首已经不在队列里了（可能刚放完，或者被删了）";

impl Rig {
    /// 第一首在放，后面的排着。每一首写上歌名和谁点的。
    async fn queue_up(&self, songs: &[(&str, u64)]) -> Vec<String> {
        let mut urls = Vec::new();
        for (i, (title, user)) in songs.iter().enumerate() {
            urls.push(self.add(av(910000 + i), title));
            self.play_as(*user, &urls[i]).await;
        }
        settle().await;
        urls
    }
    /// 都是阿明点的。
    async fn mine(&self, titles: &[&str]) -> Vec<String> {
        let songs: Vec<_> = titles.iter().map(|title| (*title, 11)).collect();
        self.queue_up(&songs).await
    }
    fn remove(&self, user: u64, targets: &[&str]) -> String {
        let targets: Vec<_> = targets.iter().map(|t| t.to_string()).collect();
        self.player.remove(GUILD, user, &targets, None)
    }
    fn remove_in(&self, round: &mut Round<()>, user: u64, target: &str) -> String {
        self.player
            .remove(GUILD, user, &[target.into()], Some(round))
    }
    async fn play_in(&self, round: &mut Round<()>, query: &str) -> String {
        self.player
            .play(&asker(GUILD, 11), query, Some(round))
            .await
    }
    fn board(&self) -> Board {
        self.player.board(GUILD)
    }
}
fn said_by(name: &str, title: &str) -> String {
    format!("《{title}》{LABEL}（{name} 点的）")
}

#[test]
fn by_number() {
    run(async |r| {
        let urls = r.mine(&["歌0", "歌1", "歌2", "歌3"]).await;
        assert_eq!(r.downloads(), urls[..3]); // 正在放的，加上接下来两首
        let out = r.remove(12, &["2"]);
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 2 首", said_by("阿明", "歌2"))
        );
        assert_eq!(r.waiting(), ["歌1", "歌3"]);
        assert!(
            r.source
                .discarded
                .borrow()
                .contains(&"/cache/av910002-3.m4a".into())
        );
        settle().await;
        assert_eq!(r.downloads(), urls); // 往前挪了：后面那首接着下载
        assert!(r.said().is_empty());
    });
    // 编号都按删之前的队列算
    run(async |r| {
        r.mine(&["歌0", "歌1", "歌2", "歌3", "歌4", "歌5"]).await;
        let out = r.remove(11, &["2", "4"]);
        let names = format!("{}、{}", said_by("阿明", "歌2"), said_by("阿明", "歌4"));
        assert_eq!(out, format!("从队列里删掉了 2 首：{names}，后面还有 3 首"));
        assert_eq!(r.waiting(), ["歌1", "歌3", "歌5"]);
        let out = r.remove(11, &["第1首和第三首"]);
        assert!(out.starts_with("从队列里删掉了 2 首：《歌1》"), "{out}");
        assert_eq!(r.waiting(), ["歌3"]);
    });
    // 同一首只删一次
    run(async |r| {
        r.mine(&["歌0", "歌1", "歌2", "歌3"]).await;
        let out = r.remove(12, &["2 2"]);
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 2 首", said_by("阿明", "歌2"))
        );
        let out = r.remove(12, &["2 最后一首"]);
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 1 首", said_by("阿明", "歌3"))
        );
    });
}

#[test]
fn own_latest_when_nothing_is_said() {
    run(async |r| {
        r.queue_up(&[("歌0", 11), ("歌1", 11), ("歌2", 12), ("歌3", 11)])
            .await;
        let out = r.remove(11, &[]);
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 2 首", said_by("阿明", "歌3"))
        );
        let out = r.remove(11, &[" "]);
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 1 首", said_by("阿明", "歌1"))
        );
        // 队列里没有他点的了，正在放的是他点的：切掉
        let out = r.remove(11, &[]);
        assert_eq!(
            out,
            format!("跳过了正在放的《歌0》{LABEL}，接下来放《歌2》{LABEL}")
        );
        let out = r.remove(11, &[]);
        assert_eq!(out, "队列里没有你点的歌；要删别人点的，说是第几首或者歌名");
        settle().await;
        assert!(r.said().is_empty()); // 回复里已经说了接下来放什么
    });
    run(async |r| {
        r.queue_up(&[("歌0", 11), ("歌1", 11), ("歌2", 12), ("歌3", 11)])
            .await;
        let out = r.remove(12, &["", "1"]);
        let names = format!("{}、{}", said_by("小雨", "歌2"), said_by("阿明", "歌1"));
        assert_eq!(out, format!("从队列里删掉了 2 首：{names}，后面还有 1 首"));
    });
}

#[test]
fn by_title() {
    run(async |r| {
        r.mine(&["周杰伦 - 晴天", "稻香", "七里香"]).await;
        let out = r.remove(12, &["《稻香》"]);
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 1 首", said_by("阿明", "稻香"))
        );
        assert_eq!(
            r.remove(12, &["不存在的歌"]),
            "队列里没有对得上「不存在的歌」的歌"
        );
        assert_eq!(r.waiting(), ["七里香"]);
    });
    run(async |r| {
        r.queue_up(&[("晴天 MV", 11), ("晴天 现场版", 12), ("晴天 钢琴版", 11)])
            .await;
        let listed = format!(
            "正在放的《晴天 MV》{LABEL}、第 1 首《晴天 现场版》{LABEL}、第 2 首《晴天 钢琴版》{LABEL}"
        );
        let out = r.remove(13, &["晴天"]);
        assert_eq!(
            out,
            format!("有好几首对得上「晴天」：{listed}，说一下是第几首")
        );
        assert_eq!(r.waiting().len(), 2);
        // 其中只有一首是她点的：就是那首
        let out = r.remove(12, &["晴天"]);
        assert!(out.starts_with("从队列里删掉了《晴天 现场版》"), "{out}");
    });
    // 同一首点了两次，删后点的那次。正在放的接着放
    run(async |r| {
        let urls = r.mine(&["晴天", "稻香"]).await;
        for url in &urls {
            r.play(url).await;
        }
        assert!(
            r.remove(12, &["稻香"])
                .starts_with("从队列里删掉了《稻香》")
        );
        assert_eq!(r.waiting(), ["稻香", "晴天"]);
        assert!(
            r.remove(12, &["晴天"])
                .starts_with("从队列里删掉了《晴天》")
        );
        assert_eq!(
            (r.current(), r.waiting()),
            ("晴天".into(), vec!["稻香".into()])
        );
    });
}

#[test]
fn numbers_that_do_not_fit() {
    const CURRENT: &str = "后面没有排着的歌了（正在放的这首要用切歌）";
    run(async |r| {
        r.mine(&["歌0", "歌1", "歌2", "歌3"]).await;
        assert_eq!(r.remove(12, &["5"]), "队列里只有 3 首，没有第 5 首");
        assert_eq!(
            r.remove(12, &["0"]),
            "编号从 1 开始（1 是下一首；正在放的这首要用切歌）"
        );
        let out = r.remove(12, &["2 9"]);
        let (deleted, missing) = (said_by("阿明", "歌2"), "队列里只有 3 首，没有第 9 首");
        assert_eq!(
            out,
            format!("从队列里删掉了{deleted}，后面还有 2 首；{missing}")
        );
        assert!(
            r.remove(12, &["最后一首"])
                .starts_with("从队列里删掉了《歌3》")
        );
        assert!(r.remove(12, &["-1"]).starts_with("从队列里删掉了《歌1》"));
        assert_eq!(r.remove(12, &["1"]), CURRENT);
    });
    // 超出去的编号不是歌名：不能切掉“2005”那首，也不能删掉“4K”那首
    run(async |r| {
        r.mine(&[
            "晴天 2005 演唱会",
            "【4K修复】稻香 MV",
            "七里香",
            "Live 1080P 晴天",
        ])
        .await;
        assert_eq!(r.remove(12, &["5"]), "队列里只有 3 首，没有第 5 首");
        assert_eq!(r.remove(12, &["4"]), "队列里只有 3 首，没有第 4 首");
        r.player.clear(GUILD, 12, None);
        assert_eq!(r.remove(12, &["1"]), CURRENT);
        assert_eq!(r.current(), "晴天 2005 演唱会");
    });
    run(async |r| {
        r.mine(&[
            "【2024跨年】周杰伦 晴天",
            "歌1",
            "歌2",
            "歌3",
            "Live 2013 青花瓷",
        ])
        .await;
        let out = r.remove(12, &["2-3"]);
        let names = format!("{}、{}", said_by("阿明", "歌2"), said_by("阿明", "歌3"));
        assert_eq!(out, format!("从队列里删掉了 2 首：{names}，后面还有 2 首"));
        assert_eq!(r.current(), "【2024跨年】周杰伦 晴天");
        assert_eq!(r.remove(12, &["2.3"]), "队列里没有对得上「2.3」的歌");
        assert_eq!(r.remove(12, &["1-0"]), "队列里没有对得上「1-0」的歌");
        let out = r.remove(12, &["1~5"]);
        let names = format!(
            "{}、{}",
            said_by("阿明", "歌1"),
            said_by("阿明", "Live 2013 青花瓷")
        );
        let tail = "后面没有排着的歌了；队列里只有 2 首，没有第 3、4、5 首";
        assert_eq!(out, format!("从队列里删掉了 2 首：{names}，{tail}"));
    });
}

/// 歌名就是数字，队列又没那么长：按歌名找，但不算正在放的那首。
#[test]
fn long_numbers_can_still_be_titles() {
    run(async |r| {
        r.mine(&["1874 现场", "陈奕迅《1874》MV", "18745 不是这首", "稻香"])
            .await;
        let out = r.remove(12, &["1874"]);
        assert!(
            out.starts_with("从队列里删掉了《陈奕迅《1874》MV》"),
            "{out}"
        );
        assert_eq!(
            r.remove(12, &["第1874首"]),
            "队列里只有 2 首，没有第 1874 首"
        );
        assert_eq!(r.remove(12, &["187"]), "队列里只有 2 首，没有第 187 首");
        assert_eq!(r.remove(12, &["1874"]), "队列里只有 2 首，没有第 1874 首");
    });
    // 小雨说的就是阿明刚删掉的那首：不会再删掉另一首
    run(async |r| {
        let urls = r.mine(&["歌0", "陈奕迅《1874》", "歌2"]).await;
        r.play(&urls[1]).await;
        let mut round = r.player.round(GUILD);
        r.remove_in(&mut round, 11, "3");
        assert_eq!(r.remove_in(&mut round, 12, "1874"), GONE);
        assert_eq!(r.waiting(), ["陈奕迅《1874》", "歌2"]);
    });
    run(async |r| {
        r.queue_up(&[("歌0", 11), ("1874 MV", 11), ("1874 钢琴版", 13)])
            .await;
        let mut round = r.player.round(GUILD);
        r.remove_in(&mut round, 11, "1");
        let out = r.remove_in(&mut round, 12, "1874");
        assert!(out.starts_with("有好几首对得上「1874」"), "{out}");
        assert!(out.contains("已经不在队列里的《1874 MV》"), "{out}");
        assert_eq!(r.waiting(), ["1874 钢琴版"]);
    });
}

#[test]
fn removing_a_song_that_is_still_downloading() {
    run(async |r| {
        let urls = r.songs(910000, 2);
        let gate = r.source.gate(&urls[0]); // 很长的视频
        r.play(&urls[0]).await;
        r.play(&urls[1]).await;
        let out = r.remove(12, &["1"]);
        let next = format!("下一首《歌1》{LABEL}还在下载，下好了就放");
        assert_eq!(
            out,
            format!("从队列里删掉了{}，{next}", said_by("阿明", "歌0"))
        );
        gate.set(); // 下载被中断
        settle().await;
        assert_eq!(r.voice.played(), ["/cache/av910001-2.m4a"]);
        assert_eq!(r.said(), [format!("🎵 现在放：{}", said_by("阿明", "歌1"))]);
    });
    // 删掉唯一的一首：没歌了，过一阵安静地离开
    run(async |r| {
        let url = r.add(av(1), "歌0");
        let gate = r.source.gate(&url);
        r.play(&url).await;
        let out = r.remove(11, &[]);
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面没有歌了", said_by("阿明", "歌0"))
        );
        gate.set();
        settle().await;
        assert!(r.voice.played().is_empty());
        assert_eq!(r.queue(), "现在没在放歌");
        r.tick_after(301.).await;
        assert!(!r.voice.here());
    });
    // 删掉开头两首以后没卡住：接着下载，接着放
    run(async |r| {
        let urls = r.songs(910000, 4);
        let gate = r.source.gate(&urls[0]);
        for url in &urls {
            r.play(url).await;
        }
        let out = r.remove(12, &["1 2 2"]);
        assert!(out.starts_with("从队列里删掉了 2 首：《歌0》"), "{out}");
        gate.set();
        settle().await;
        assert_eq!(r.current(), "歌2");
    });
    // 点歌的人还在等，这首就被别人删了
    run(async |r| {
        let urls = r.songs(910000, 2);
        r.source.gate(&urls[0]);
        r.play(&urls[0]).await;
        r.player.skip(GUILD, 11, None); // 被切掉了，可它还没下载完：下一首要排在它后面
        let removing = async {
            settle().await;
            r.remove(12, &["1"])
        };
        let (played, removed) = tokio::join!(r.play(&urls[1]), removing);
        assert_eq!(
            removed,
            format!("从队列里删掉了{}，后面没有歌了", said_by("阿明", "歌1"))
        );
        assert_eq!(played, format!("《歌1》{LABEL}还没开始放就被切掉了"));
    });
    // 被 B站拦下来的时候删掉的，等够了也不会再下载
    run(async |r| {
        let urls = r.songs(910000, 4);
        *r.source.risk.borrow_mut() = Some(urls[1].clone());
        for url in &urls {
            r.play(url).await;
        }
        settle().await;
        let last = r
            .player
            .with(GUILD, |g| g.queue.back().cloned())
            .flatten()
            .unwrap();
        assert!(!last.fetching.get());
        r.remove(12, &["3"]);
        assert!(last.finished.is_set() && last.cancelled.is_set());
        r.tick_after(180.).await;
        assert_eq!(r.downloads().len(), 4);
        assert!(!r.downloads().contains(&urls[3]));
    });
}

#[test]
fn clearing_keeps_the_current_song() {
    run(async |r| {
        assert_eq!(r.player.clear(GUILD, 11, None), "现在没在放歌");
        assert_eq!(r.remove(11, &["1"]), "现在没在放歌");
        r.mine(&["歌0", "歌1", "歌2"]).await;
        let out = r.player.clear(GUILD, 12, None);
        assert_eq!(
            out,
            format!("清掉了后面排着的 2 首，正在放的《歌0》{LABEL}放完就没了")
        );
        assert_eq!(r.queue(), format!("正在放：{}", said_by("阿明", "歌0")));
        let files = ["/cache/av910001-2.m4a", "/cache/av910002-3.m4a"];
        assert_eq!(*r.source.discarded.borrow(), files);
        assert_eq!(r.player.clear(GUILD, 12, None), "后面没有排着的歌");
        r.finish().await;
        assert_eq!(r.queue(), "现在没在放歌");
        assert_eq!(r.voice.played().len(), 1);
    });
    run(async |r| {
        let urls = r.songs(910000, 2);
        let gate = r.source.gate(&urls[0]);
        r.play(&urls[0]).await;
        r.play(&urls[1]).await;
        let out = r.player.clear(GUILD, 11, None);
        assert_eq!(out, "清掉了队列里的 2 首，现在没有歌了");
        gate.set();
        settle().await;
        assert!(r.voice.played().is_empty());
        assert_eq!(r.downloads(), urls[..1]);
    });
}

/// 播放面板上写的和能选的，跟着队列走。
#[test]
fn the_board_follows_the_queue() {
    let row = |text: &str, id: u32| (text.to_owned(), format!("id:{id}"));
    run(async |r| {
        let empty = Board {
            text: r.queue(),
            ..Board::default()
        };
        assert_eq!(r.board(), empty);
        r.queue_up(&[("晴天", 11), ("稻香", 12), ("【首发】七里香", 11)])
            .await;
        let mut now = Board {
            place: Some(format!("语音{VOICE}")),
            playing: true,
            paused: false,
            queued: 2,
            text: r.queue(),
            songs: vec![
                row("正在放：晴天（阿明 点的）", 1),
                row("1. 稻香（小雨 点的）", 2),
                row("2. 【首发】七里香（阿明 点的）", 3),
            ],
        };
        assert_eq!(r.board(), now);
        r.player.pause(GUILD, 11);
        (now.paused, now.text) = (true, r.queue());
        assert_eq!(r.board(), now);
        r.player.resume(GUILD, 11);
        r.finish().await; // 看过之后队列往前走了一首
        let out = r.remove(12, &["id:3"]);
        let deleted = said_by("阿明", "【首发】七里香");
        assert_eq!(out, format!("从队列里删掉了{deleted}，后面没有排着的歌了"));
        assert_eq!(r.current(), "稻香");
        // 选了正在放的就是切歌，再选一次已经不在了
        let out = r.remove(12, &["id:2"]);
        assert_eq!(out, format!("跳过了正在放的《稻香》{LABEL}，后面没有歌了"));
        r.play(LINK).await;
        r.add(LINK, "晴天");
        r.play(LINK).await;
        assert_eq!(r.remove(12, &["id:2"]), GONE);
    });
    run(async |r| {
        let long = "很长的标题".repeat(40);
        let titles: Vec<_> = (0..31).map(|_| &*long).collect();
        r.mine(&titles).await;
        let songs = r.board().songs;
        assert_eq!(songs.len(), 25);
        assert!(
            songs
                .iter()
                .all(|(name, value)| name.chars().count() <= 100 && !value.is_empty())
        );
        assert!(r.queue().ends_with("\n……后面还有 15 首"));
    });
}

/// “点错了，删掉”删的是刚点上的那首。放完了、删掉了就没有这个按钮。
#[test]
fn the_song_just_added_can_be_taken_back() {
    run(async |r| {
        let mut round = r.player.round(GUILD);
        assert_eq!(r.player.added(GUILD, &round), None);
        for (n, url) in r.songs(1, 2).iter().enumerate() {
            r.play_in(&mut round, url).await;
            let added = r.player.added(GUILD, &round);
            assert_eq!(added, Some(format!("id:{}", n + 1)));
        }
        r.remove(11, &["id:2"]);
        assert_eq!(r.player.added(GUILD, &round), None);
        assert_eq!(r.current(), "歌0");
    });
}

/// 模型一轮里写了好几个动作，编号和“正在放的”都按这一轮开始时算。
#[test]
fn several_actions_in_one_round() {
    run(async |r| {
        r.queue_up(&[("歌0", 11), ("歌1", 11), ("稻香", 12), ("歌3", 11)])
            .await;
        let mut round = r.player.round(GUILD);
        let out = r.remove_in(&mut round, 11, "1");
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 2 首", said_by("阿明", "歌1"))
        );
        let out = r.remove_in(&mut round, 11, "3");
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 1 首", said_by("阿明", "歌3"))
        );
        let out = r.remove_in(&mut round, 11, "1");
        assert_eq!(out, format!("第 1 首《歌1》{LABEL}已经不在队列里了"));
        assert_eq!(r.remove_in(&mut round, 11, "歌1"), GONE);
        let out = r.player.skip(GUILD, 12, Some(&mut round));
        assert!(out.starts_with("跳过了《歌0》"), "{out}");
        let out = r.player.skip(GUILD, 12, Some(&mut round));
        assert_eq!(out, "要切的那首已经不在放了");
        // 稻香那时还排着，现在正在放：一起清掉
        let out = r.player.clear(GUILD, 12, Some(&mut round));
        assert_eq!(out, "清掉了队列里的 1 首，现在没有歌了");
    });
    // 删歌时已经切掉了正在放的，就不再切下一首
    run(async |r| {
        r.mine(&["歌0", "歌1", "歌2"]).await;
        let mut round = r.player.round(GUILD);
        r.remove_in(&mut round, 12, "id:1");
        let out = r.player.skip(GUILD, 12, Some(&mut round));
        assert_eq!(out, "要切的那首已经不在放了");
        assert_eq!(r.current(), "歌1");
        assert!(r.player.skip(GUILD, 12, None).starts_with("跳过了《歌1》"));
    });
    run(async |r| {
        let mut round = r.player.round(GUILD);
        let url = r.add(av(1), "新歌");
        r.play_in(&mut round, &url).await;
        let out = r.player.skip(GUILD, 12, Some(&mut round));
        assert_eq!(out, "叫我切歌的时候还没在放歌，刚点的这首照放");
        assert_eq!(r.current(), "新歌");
    });
}

#[test]
fn songs_added_in_the_same_round() {
    run(async |r| {
        r.mine(&["歌0", "歌1"]).await;
        let new = r.add(av(1), "新歌");
        let mut round = r.player.round(GUILD);
        r.play_in(&mut round, &new).await;
        let out = r.remove_in(&mut round, 11, "");
        assert_eq!(
            out,
            format!("从队列里删掉了{}，后面还有 1 首", said_by("阿明", "新歌"))
        );
        // 最后一次没点上：不改删之前那首
        let mut round = r.player.round(GUILD);
        r.play_in(&mut round, &new).await;
        r.play_in(&mut round, &av(2)).await;
        assert_eq!(
            r.remove_in(&mut round, 11, ""),
            "这次点的歌没点上，没有要删的"
        );
        assert_eq!(r.waiting(), ["歌1", "新歌"]);
    });
    run(async |r| {
        r.mine(&["歌0", "歌1", "歌2"]).await;
        let (new, other) = (r.add(av(1), "新歌"), r.add(av(2), "别人的歌"));
        let mut round = r.player.round(GUILD);
        r.play_in(&mut round, &new).await;
        let out = r.remove_in(&mut round, 11, "3");
        assert_eq!(out, "说的时候队列里只有 2 首，没有第 3 首");
        r.play_as(12, &other).await; // 有人用 /ds-music 刚点的
        let out = r.player.clear(GUILD, 11, Some(&mut round));
        assert_eq!(
            out,
            format!("清掉了之前排着的 2 首，这次点的《新歌》{LABEL}留着，后面还有别人刚点的 1 首")
        );
        let mut round = r.player.round(GUILD);
        r.player.clear(GUILD, 11, None);
        assert_eq!(
            r.player.clear(GUILD, 11, Some(&mut round)),
            "后面没有排着的歌"
        );
    });
}

/// 这一轮办到一半，有歌放完了、下载失败了，也还认得，不会改删别的。
#[test]
fn songs_that_drop_out_during_the_round_are_still_known() {
    run(async |r| {
        let urls = r.songs(910000, 3);
        let gate = r.source.gate(&urls[2]);
        r.play(&urls[0]).await;
        r.play_as(12, &urls[1]).await;
        r.play_as(12, &urls[2]).await;
        settle().await;
        let mut round = r.player.round(GUILD);
        let lost = Trouble::new("这个视频不存在，或者已经被删了");
        r.source.fail.borrow_mut().insert(urls[2].clone(), lost);
        gate.set(); // 她新点的那首下载失败了
        settle().await;
        assert_eq!(r.remove_in(&mut round, 12, ""), GONE);
        assert_eq!(r.waiting(), ["歌1"]);
    });
    run(async |r| {
        r.queue_up(&[("晴天 MV", 11), ("晴天 钢琴版", 13)]).await;
        let mut round = r.player.round(GUILD);
        r.finish().await; // MV 放完了，钢琴版开始放
        let out = r.remove_in(&mut round, 12, "晴天");
        assert!(out.starts_with("有好几首对得上「晴天」"), "{out}");
        assert_eq!(r.current(), "晴天 钢琴版");
    });
}

/// 提示词里举的例子和真的回复一模一样。
#[test]
fn prompt_examples_match_real_replies() {
    run(async |r| {
        let rules = crate::prompts::SYSTEM_RULES;
        let shown = |text: &str| rules.contains(&format!("（点歌：{text}）"));
        let info =
            |title: &str, uploader: &str, seconds| Ok((title.into(), uploader.into(), seconds));
        for (id, info) in [
            (1, info("周杰伦 - 晴天", "周杰伦", 270.)),
            (2, info("稻香", "周杰伦", 223.)),
            (3, info("七里香", "UP", 200.)),
        ] {
            r.source.infos.borrow_mut().insert(av(id), info);
        }
        assert!(shown(&r.play(&av(1)).await));
        r.play_as(12, &av(2)).await;
        r.play(&av(3)).await;
        assert!(shown(&r.remove(12, &[])));
        let away = r.player.skip(GUILD, 99, None);
        assert!(shown(&away.replace("语音500", "音乐厅")));
    });
}
