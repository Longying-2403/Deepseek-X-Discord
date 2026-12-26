//! 链接、排序、编号和歌名。
use super::super::links::*;
use super::LINK;
use crate::music::{pick_link, rank};

fn first(text: &str) -> Option<String> {
    all_links(text).into_iter().next()
}

#[test]
fn video_links_in_every_form() {
    const BV: &str = "BV1xx411c7mD";
    for (text, want) in [
        (
            format!("放 https://m.bilibili.com/video/{BV}?p=3&x=1 吧"),
            format!("{LINK}?p=3"),
        ),
        (
            format!("https://www.bilibili.com/video/bv{}/", &BV[2..]),
            LINK.into(),
        ),
        (
            "就是 av55185686 那个".into(),
            "https://www.bilibili.com/video/av55185686".into(),
        ),
        (format!("BV号是{BV}"), LINK.into()),
        (
            "https://b23.tv/AbC123x 这个".into(),
            "https://b23.tv/AbC123x".into(),
        ),
        (
            format!("放 bilibili.com/video/{BV}?p=2 这个"),
            format!("{LINK}?p=2"),
        ),
        (
            format!("放这个https://m.bilibili.com/video/{BV}/"),
            LINK.into(),
        ),
        (
            format!("（https://www.bilibili.com/video/{BV}?p=2）"),
            format!("{LINK}?p=2"),
        ),
        (
            "www.bilibili.com/video/av170001".into(),
            "https://www.bilibili.com/video/av170001".into(),
        ),
        ("B23.tv/AbC12 这个".into(), "https://b23.tv/AbC12".into()),
        (
            "https://www.bilibili.com/festival/2021bnj?bvid=BV1Do4y1d7K7&spm=1".into(),
            "https://www.bilibili.com/video/BV1Do4y1d7K7".into(),
        ),
        // 有的地区会跳到带语言的网址
        (
            format!("https://www.bilibili.com/en/video/{BV}/?spm_id_from=1"),
            LINK.into(),
        ),
        (
            format!("放 bilibili.com/zh-Hans/video/{BV}?p=2"),
            format!("{LINK}?p=2"),
        ),
    ] {
        assert_eq!(first(&text), Some(want), "{text}");
    }
    // 太短的不算 av 号
    for text in [
        "周杰伦 晴天",
        "av1 编码",
        "evilbilibili.com/video/BV1xx411c7mD",
        "xBV1xx411c7mD",
    ] {
        assert_eq!(first(text), None, "{text}");
    }
    let all = all_links(&format!("{BV} 和 bilibili.com/video/{BV} 还有 av170001"));
    assert_eq!(all, [LINK, "https://www.bilibili.com/video/av170001"]);
    // 链接后面带着的不算另一个视频
    assert_eq!(all_links(&format!("{LINK}#av170001")), [LINK]);
    assert_eq!(canonical("https://space.bilibili.com/123"), None);
    assert_eq!(canonical(&format!("{LINK}?p=1")).unwrap(), LINK);
    assert!(is_short("https://b23.tv/x") && !is_short(LINK));
}

#[test]
fn links_that_are_not_a_single_video() {
    let other = "这个 B站链接不是单个视频（番剧、空间、合集这些放不了），发 bilibili.com/video/… 的视频链接";
    for (text, want) in [
        (
            "https://www.youtube.com/watch?v=x",
            Some("现在只能放 B站的，YouTube 的放不了"),
        ),
        (
            "youtube.com/watch?v=x",
            Some("现在只能放 B站的，YouTube 的放不了"),
        ),
        ("https://live.bilibili.com/1", Some("这是直播，直播不放")),
        ("https://www.bilibili.com/bangumi/play/ep123", Some(other)),
        ("music.163.com/song?id=1", Some("只能放 B站的视频链接")),
        ("听www.example.org", Some("只能放 B站的视频链接")),
        ("周杰伦 晴天", None),
        ("Mr.Children Sign", None),
    ] {
        assert_eq!(unsupported(text), want, "{text}");
    }
}

#[test]
fn a_miscopied_link_is_corrected_from_the_message() {
    let other = "https://www.bilibili.com/video/BV1Do4y1d7K7";
    let message = format!("放 {LINK} 吧");
    assert_eq!(pick_link(&LINK.replace("mD", "mX"), &message), LINK);
    assert_eq!(pick_link("周杰伦 晴天", &message), "周杰伦 晴天");
    // 说的是别的视频，比如“换成 #12 发的那个”
    assert_eq!(pick_link(other, &message), other);
    // 要的是第 2 P
    let part = format!("{LINK}?p=2");
    assert_eq!(pick_link(&part, &format!("放 {part}")), part);
}

#[test]
fn originals_come_before_covers() {
    let video = |id: &str| format!("https://www.bilibili.com/video/{id}");
    let results = |all: &[(&str, &str)]| -> Vec<(String, String)> {
        all.iter()
            .map(|(id, title)| (video(id), title.to_string()))
            .collect()
    };
    let mut found = results(&[
        ("av1000001", "【钢琴】晴天 周杰伦 教学"),
        ("av1000002", "周杰伦《晴天》官方MV_哔哩哔哩_bilibili"),
        ("av1000002?share=1", "重复的"),
        ("av1000003", "晴天 翻唱"),
        ("av1000004", "周杰伦 晴天 Live 演唱会"),
    ]);
    // 没有空格也对得上；自己要钢琴版的给钢琴版
    assert_eq!(rank("周杰伦晴天", &found[..2])[0], video("av1000002"));
    assert_eq!(rank("晴天 钢琴", &found[..2])[0], video("av1000001"));
    let page = "https://search.bilibili.com/all?keyword=晴天";
    found.insert(0, (page.into(), "晴天-哔哩哔哩搜索".into()));
    let order = ["av1000002", "av1000004", "av1000001", "av1000003"].map(video);
    assert_eq!(rank("周杰伦 晴天", &found), order);
    // DeepSeek 真的搜到过的：讲这首歌的视频标题里也有 MV、歌名
    let talks = results(&[
        (
            "BV1KdgK6xESE",
            "你从来没有真的听懂过！藏着遗憾的和弦？MV里的神秘彩蛋？｜周杰伦《晴天》全面分析_哔哩哔哩_bilibili",
        ),
        (
            "BV1j442197tw",
            "日推神曲丨虽然叫晴天，但整个故事都在下雨丨『4K无损』周杰伦–晴天_哔哩哔哩_bilibili",
        ),
        (
            "BV1uAwcemE4M",
            "周杰伦「晴天」-MappleZS钢琴演奏_哔哩哔哩_bilibili",
        ),
    ]);
    assert_eq!(rank("周杰伦 晴天", &talks)[0], video("BV1j442197tw"));
    assert_eq!(rank("晴天 分析", &talks)[0], video("BV1KdgK6xESE"));
    // 没有标题：照原来的顺序
    let bare = results(&[("av9", ""), ("av8", "")]);
    assert_eq!(rank("晴天", &bare), ["av9", "av8"].map(video));
}

#[test]
fn positions_in_the_queue() {
    for (text, want) in [
        ("2", &[2][..]),
        ("第2首", &[2]),
        ("#3", &[3]),
        ("2号", &[2]),
        ("2.", &[2]),
        ("第二首", &[2]),
        ("第十二首", &[12]),
        ("二十首", &[20]),
        ("第二十二首", &[22]),
        ("2 3", &[2, 3]),
        ("2、5和7", &[2, 5, 7]),
        ("第1首和第3首", &[1, 3]),
        ("最后一首", &[-1]),
        ("-1", &[-1]),
        ("２", &[2]),
        ("2-3", &[2, 3]),
        ("4~2", &[2, 3, 4]),
        ("2到4", &[2, 3, 4]),
        ("第 2 到第 4 首", &[2, 3, 4]),
        ("2 - 3", &[2, 3]),
        ("第 2 首", &[2]),
        ("2 号", &[2]),
        ("第 二 首", &[2]),
        ("第 2 和第 4 首", &[2, 4]),
    ] {
        assert_eq!(positions(text).as_deref(), Some(want), "{text}");
    }
    for text in [
        "稻香",
        "七",
        "我和你",
        "",
        "1-0",
        "1-200",
        "2.3",
        "第十十首",
    ] {
        assert_eq!(positions(text), None, "{text}");
    }
}

#[test]
fn titles_said_in_other_words() {
    for (query, title, uploader, want) in [
        ("周杰伦 七里香", "七里香", "周杰伦", true),
        ("晴天", "周杰伦 - 晴天", "", true),
        ("周杰伦 稻香", "七里香", "周杰伦", false),
        ("《》", "七里香", "", false),
        // 一个字的要整个标题一样，或者和别的词一起
        ("雨", "雨夜", "", false),
        ("雨", "《雨》", "", true),
        ("雨 周杰伦", "【周杰伦】雨 MV", "", true),
        ("第 2 首", "【首发】周杰伦 第2张专辑 主打歌", "", false),
        // 只有数字的要单独写着
        ("2013", "Live 2013 青花瓷", "", true),
        ("5", "晴天 2005 演唱会", "", false),
        ("1-0", "Live 1080P 晴天", "", false),
    ] {
        assert_eq!(
            title_matches(query, title, uploader),
            want,
            "{query} {title}"
        );
    }
}
