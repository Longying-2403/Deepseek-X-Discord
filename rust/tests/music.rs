//! 用空的占位文件测试控制流程，不读取音频，也不启动语音进程。
use dsbot::{
    actions::{
        MusicOp::{self, *},
        Removal,
    },
    music::{Effect, Player, Update, positions},
};
use std::{fs, path::Path};
use tempfile::{TempDir, tempdir};

fn player(titles: &[&str]) -> (TempDir, Player) {
    let root = tempdir().unwrap();
    for t in titles {
        fs::write(root.path().join(format!("{t}.flac")), []).unwrap();
    }
    let p = Player::new(root.path());
    (root, p)
}
fn play(s: &str) -> MusicOp {
    Play(s.into())
}
fn delete(s: &str) -> MusicOp {
    Remove(Removal::Query(s.into()))
}
fn request(p: &mut Player, op: MusicOp) -> Update {
    p.request(1, Some(20), 7, 30, &op, 2.)
}
fn attempt(effects: &[Effect], filename: &str) -> u64 {
    let mut plays = effects.iter().filter_map(|e| match e {
        Effect::Play { id, path } => {
            assert_eq!(path, Path::new(filename));
            Some(*id)
        }
        _ => None,
    });
    let id = plays.next().expect("应有一个播放任务");
    assert!(plays.next().is_none());
    id
}
fn start(p: &mut Player, title: &str) -> u64 {
    assert_eq!(
        request(p, play(title)).effects,
        [Effect::Join { channel: 20 }]
    );
    attempt(&p.connected(1, 20, 2.), &format!("{title}.flac"))
}

#[test]
fn position_syntax_and_bounds_match_the_reference() {
    for (s, ns) in [
        ("2", vec![2]),
        ("２", vec![2]),
        ("第2首", vec![2]),
        ("#3", vec![3]),
        ("2号", vec![2]),
        ("2.", vec![2]),
        ("第二首", vec![2]),
        ("第十二首", vec![12]),
        ("二十首", vec![20]),
        ("第九十九首", vec![99]),
        ("2 3", vec![2, 3]),
        ("2、5和7", vec![2, 5, 7]),
        ("第1首和第3首", vec![1, 3]),
        ("最后一首", vec![-1]),
        ("-1", vec![-1]),
        ("2-3", vec![2, 3]),
        ("4~2", vec![2, 3, 4]),
        ("2到4", vec![2, 3, 4]),
        ("第 2 到第 4 首", vec![2, 3, 4]),
        ("2 - 3", vec![2, 3]),
        ("第 2 首", vec![2]),
        ("2 号", vec![2]),
        ("第 二 首", vec![2]),
        ("第 2 和第 4 首", vec![2, 4]),
    ] {
        assert_eq!(positions(s), Some(ns), "{s}")
    }
    for s in [
        "",
        "测试标题",
        "七",
        "我和你",
        "1-0",
        "1-200",
        "2.3",
        "第十十首",
        "0-4",
        "2-99999999",
    ] {
        assert_eq!(positions(s), None, "{s}");
    }
}

#[test]
fn local_library_excludes_paths_hidden_files_and_other_formats() {
    let (root, mut p) = player(&[]);
    assert!(!p.available());
    for file in [
        ".隐藏.mp3",
        "-option.flac",
        "not_audio.txt",
        "media.m3u8",
        "file.MP3",
    ] {
        fs::write(root.path().join(file), []).unwrap();
    }
    fs::create_dir(root.path().join("sub.flac")).unwrap();
    fs::write(root.path().join("sub.flac").join("nested.wav"), []).unwrap();
    assert_eq!(p.reload().unwrap(), 1);
    for q in [
        "../file.MP3",
        r"..\file.MP3",
        r"C:\file.mp3",
        "file:///file.mp3",
        "https://example.test/file",
        "file\n.mp3",
        ".隐藏",
        "nested",
        "not_audio",
        "sub.flac",
        "＊",
    ] {
        assert!(request(&mut p, play(q)).effects.is_empty(), "{q}");
    }
    assert!(p.guilds().is_empty());
    assert_eq!(
        request(&mut p, play("File")).effects,
        [Effect::Join { channel: 20 }]
    );
    attempt(&p.connected(1, 20, 5.), "file.MP3");
    p.leave(1);
    assert!(root.path().join("file.MP3").is_file());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 6);
}

#[cfg(unix)]
#[test]
fn symlinks_hardlinks_and_swapped_files_are_never_handed_to_voice() {
    use std::os::unix::fs::symlink;
    let (root, mut p) = player(&["甲", "乙", "丙"]);
    let outside = tempdir().unwrap();
    let f = outside.path().join("private.flac");
    fs::write(&f, []).unwrap();
    symlink(&f, root.path().join("link.flac")).unwrap();
    fs::hard_link(&f, root.path().join("hard.flac")).unwrap();
    symlink(root.path(), outside.path().join("dir")).unwrap();
    assert!(!Player::new(outside.path().join("dir")).available());
    assert_eq!(p.reload().unwrap(), 3);
    let id = start(&mut p, "甲");
    request(&mut p, play("乙"));
    request(&mut p, play("丙"));
    fs::remove_file(root.path().join("乙.flac")).unwrap();
    symlink(&f, root.path().join("乙.flac")).unwrap();
    attempt(&p.ended(1, id, true, 7.), "丙.flac");
}

#[test]
fn guilds_are_independent_and_all_mutations_check_the_invokers_channel() {
    let (_root, mut p) = player(&["片段 A", "片段 B"]);
    assert!(
        p.request(1, None, 7, 30, &play("片段 A"), 0.)
            .effects
            .is_empty()
    );
    start(&mut p, "片段 A");
    for op in [
        play("片段 B"),
        Pause,
        Resume,
        Skip,
        Stop,
        Clear,
        delete("片段 A"),
    ] {
        for voice in [Some(21), None] {
            let u = p.request(1, voice, 8, 31, &op, 3.);
            assert!(u.effects.is_empty() && u.text.contains("语音频道"));
        }
    }
    assert!(
        p.request(1, None, 8, 31, &Queue, 3.)
            .text
            .contains("片段 A")
    );
    assert_eq!(
        p.request(2, Some(22), 8, 31, &play("片段 B"), 3.).effects,
        [Effect::Join { channel: 22 }]
    );
    attempt(&p.connected(2, 22, 4.), "片段 B.flac");
    assert_eq!(p.guilds(), [1, 2]);
    assert_eq!(request(&mut p, Pause).effects, [Effect::Pause]);
    assert!(request(&mut p, Pause).effects.is_empty());
    assert!(p.status(1).unwrap().contains("暂停"));
    assert_eq!(request(&mut p, Resume).effects, [Effect::Resume]);
    assert!(request(&mut p, Resume).effects.is_empty());
    assert_eq!(request(&mut p, Stop).effects, [Effect::Stop, Effect::Leave]);
    assert_eq!(p.guilds(), [2]);
    assert!(p.status(2).unwrap().contains("片段 B"));
}

#[test]
fn stable_ids_title_ambiguity_and_latest_for_requester() {
    let (_root, mut p) = player(&[
        "雨夜",
        "夜色 原版",
        "夜色 演出",
        "雨",
        "1874",
        "2005",
        "短句 条目 12",
    ]);
    assert!(request(&mut p, play("夜色")).text.contains("好几首"));
    let id = start(&mut p, "雨夜");
    for q in ["夜色 原版", "1874", "2005", "短句 条目 12"] {
        request(&mut p, play(q));
    }
    p.request(1, Some(20), 8, 30, &play("夜色 演出"), 3.);
    assert_eq!(p.choices(1, "夜").len(), 3);
    assert!(p.choices(1, "2 3").is_empty());
    assert!(
        p.request(1, Some(20), 9, 30, &delete("夜色"), 3.)
            .text
            .contains("好几首")
    );
    assert!(
        p.request(1, Some(20), 8, 30, &delete("夜色"), 4.)
            .text
            .contains("夜色 演出")
    );
    assert!(request(&mut p, delete("雨")).text.contains("没有"));
    assert!(
        request(&mut p, delete("1874"))
            .text
            .contains("删掉了《1874》")
    );
    assert!(!request(&mut p, delete("005")).text.contains("删掉了"));
    assert!(
        request(&mut p, delete("条目 短句"))
            .text
            .contains("删掉了《短句")
    );
    let chosen = p.choices(1, "1")[0].1.clone();
    let new_id = attempt(&p.ended(1, id, true, 6.), "夜色 原版.flac");
    let next = delete(&chosen);
    let u = request(&mut p, next.clone());
    assert_eq!(u.effects[0], Effect::Stop);
    attempt(&u.effects, "2005.flac");
    assert!(request(&mut p, next).text.contains("已经不在"));
    assert!(p.ended(1, new_id, true, 7.).is_empty());
    request(&mut p, play("2005"));
    assert!(request(&mut p, delete("2005")).effects.is_empty());
    assert_eq!(p.choices(1, "").len(), 1);
    assert!(
        request(&mut p, Remove(Removal::Latest))
            .effects
            .contains(&Effect::Stop)
    );
}

#[test]
fn batch_preserves_original_positions_and_does_not_start_cancelled_work() {
    let (_root, mut p) = player(&["零", "甲", "乙", "丙", "丁", "戊"]);
    let no_work = p.batch(
        1,
        Some(20),
        7,
        30,
        &[play("零"), Remove(Removal::Latest)],
        0.,
    );
    assert!(no_work.effects.is_empty());
    assert!(p.channel(1).is_none());
    let id = start(&mut p, "零");
    for title in ["甲", "乙", "丙", "丁"] {
        request(&mut p, play(title));
    }
    let u = p.batch(
        1,
        Some(20),
        7,
        30,
        &[Queue, delete("第二首"), delete("第 4 首"), delete("第2首")],
        3.,
    );
    assert!(u.effects.is_empty());
    assert!(u.text.contains("已经不在"));
    assert!(u.text.ends_with("1. 《甲》\n2. 《丙》"));
    let u = p.batch(
        1,
        Some(20),
        7,
        30,
        &[play("戊"), Skip, Clear, Skip, Queue],
        4.,
    );
    assert_eq!(u.effects[0], Effect::Stop);
    assert!(u.text.ends_with("正在放：《戊》"));
    attempt(&u.effects, "戊.flac");
    assert!(p.ended(1, id, true, 4.).is_empty());
    let u = p.batch(
        1,
        Some(20),
        7,
        30,
        &[play("不存在"), Remove(Removal::Latest)],
        6.,
    );
    assert!(u.effects.is_empty() && u.text.contains("没点上"));
    assert!(p.status(1).unwrap().contains('戊'));
}

#[test]
fn queue_selection_limits_and_duplicate_protection() {
    let (_root, mut p) = player(&["同名", "另一首"]);
    start(&mut p, "同名");
    for _ in 0..27 {
        request(&mut p, play("同名"));
    }
    assert_eq!(p.choices(1, "").len(), 25);
    assert!(request(&mut p, Queue).text.ends_with("后面还有 12 首"));
    let u = p.batch(1, Some(20), 7, 30, &[delete("同名"), delete("同名")], 4.);
    assert!(u.effects.is_empty() && u.text.contains("已经不在"));
    assert!(
        request(&mut p, delete("1-24 1 99"))
            .text
            .contains("只有 26 首")
    );
    assert_eq!(p.choices(1, "").len(), 3);
    let u = p.request(1, Some(20), 9, 31, &Remove(Removal::Latest), 5.);
    assert!(u.text.contains("没有你点的"));
    request(&mut p, Clear);
    assert_eq!(p.choices(1, "").len(), 1);
}

#[test]
fn disconnect_reconnect_and_stop_cancel_stale_callbacks() {
    let (_root, mut p) = player(&["零", "甲"]);
    let first = start(&mut p, "零");
    request(&mut p, play("甲"));
    request(&mut p, Pause);
    assert_eq!(p.disconnected(1, 6.), [Effect::Stop]);
    assert!(p.disconnected(1, 7.).is_empty());
    assert!(p.ended(1, first, false, 7.).is_empty());
    assert!(p.connected(1, 99, 7.).is_empty());
    let replay = p.connected(1, 20, 8.);
    let second = attempt(&replay, "零.flac");
    assert_ne!(first, second);
    assert!(replay.contains(&Effect::Pause));
    assert!(p.connected(1, 20, 9.).is_empty());
    assert!(p.ended(1, first, true, 9.).is_empty());
    let next = p.ended(1, second, false, 10.);
    assert!(
        next.iter()
            .any(|x| matches!(x,Effect::Notice{channel:30,text} if text.contains("失败")))
    );
    let last = attempt(&next, "甲.flac");
    assert!(!next.contains(&Effect::Pause));
    request(&mut p, Stop);
    assert!(p.ended(1, last, true, 12.).is_empty());
    assert!(p.connected(1, 20, 13.).is_empty());
    assert!(p.guilds().is_empty());
}

#[test]
fn connection_deadline_empty_channel_and_idle_expiry_are_independent() {
    let (_root, mut p) = player(&["甲", "乙"]);
    request(&mut p, play("甲"));
    request(&mut p, play("乙"));
    assert!(request(&mut p, delete("1")).text.contains('甲'));
    let id = attempt(&p.connected(1, 20, 3.), "乙.flac");
    assert!(p.tick(1, 0, 5.).is_empty());
    assert!(p.tick(1, 1, 124.).is_empty());
    assert!(p.tick(1, 0, 125.).is_empty());
    assert!(p.tick(1, 0, 244.).is_empty());
    assert!(p.tick(1, 0, 245.).contains(&Effect::Leave));
    assert!(p.ended(1, id, true, 246.).is_empty());
    request(&mut p, play("甲"));
    assert!(p.tick(1, 3, 61.).is_empty());
    assert!(p.tick(1, 3, 62.).contains(&Effect::Leave));
    let last = start(&mut p, "乙");
    assert!(p.ended(1, last, true, 20.).is_empty());
    assert!(p.tick(1, 2, 319.).is_empty());
    assert_eq!(p.tick(1, 2, 320.), [Effect::Leave]);
    assert!(p.tick(1, 2, 321.).is_empty());
}
