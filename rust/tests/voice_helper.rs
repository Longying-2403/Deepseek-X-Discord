//! 真的启动点歌的辅助进程：打招呼、办事、收拾下载文件夹、换成 nobody 用户、跟着主程序退出。
use dsbot::voice::Voice;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};
use tokio::sync::mpsc;

const PROGRAM: &str = env!("CARGO_BIN_EXE_dsbot");

fn first_line(bot: &str, cache: &Path) -> (Value, bool) {
    let mut child = Command::new(PROGRAM);
    let child = child.args(["--voice", bot]).arg(cache);
    let mut child = child
        .env("TMPDIR", cache.parent().unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    // 看不懂的行跳过去，不会退出
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(b"not-json\n{\"op\":\"state\",\"guild_id\":1}\n");
    let _ = input.write_all(b"{\"op\":\"board\",\"guild_id\":1,\"key\":7}\n");
    let answered = lines
        .next()
        .is_some_and(|line| line.unwrap().contains("\"key\":7"));
    drop(input);
    assert!(lines.next().is_none());
    child.wait().unwrap();
    (first, answered)
}

#[test]
fn it_says_when_it_is_ready_or_what_is_wrong() {
    let folder = tempfile::tempdir().unwrap();
    let cache = folder.path().join("数据").join("music-cache");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("上次剩下的.m4a"), "old").unwrap();
    assert_eq!(first_line("42", &cache), (json!({"op": "ready"}), true));
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
    let (refused, answered) = first_line("0", &cache);
    assert_eq!(
        refused,
        json!({"op": "unavailable", "reason": "Bot 的编号不对"})
    );
    assert!(!answered);
}

/// 下载文件夹被换成了链接：不跟过去清别人的文件，改用临时文件夹。
#[cfg(unix)]
#[test]
fn links_are_not_followed_when_cleaning_up() {
    let folder = tempfile::tempdir().unwrap();
    let (data, cache) = (
        folder.path().join("data"),
        folder.path().join("music-cache"),
    );
    fs::create_dir(&data).unwrap();
    fs::write(data.join("聊天记录"), "别删").unwrap();
    std::os::unix::fs::symlink(&data, &cache).unwrap();
    assert_eq!(first_line("42", &cache).0, json!({"op": "ready"}));
    assert_eq!(fs::read_dir(&data).unwrap().count(), 1);
    assert!(folder.path().join("dsbot-music").is_dir());
}

#[tokio::test(flavor = "current_thread")]
async fn the_main_program_starts_it_and_notices_when_it_ends() {
    let folder = tempfile::tempdir().unwrap();
    // 数据文件夹只有 root 进得去，它降权以后照样能用里面的下载文件夹
    #[cfg(unix)]
    fs::set_permissions(
        folder.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let cache = folder.path().join("music-cache");
    let (gateway, _keep) = mpsc::channel(4);
    let (events, mut rx) = mpsc::channel(16);
    let voice = Voice::launch(
        42,
        Path::new(PROGRAM),
        &cache,
        gateway.clone(),
        events.clone(),
    );
    let voice = voice.await.ok().unwrap();
    let guild = json!({"id": "1", "voice_states": []});
    voice.observe("GUILD_CREATE", &guild, 0.);
    let board = voice.board(1);
    let answer = async {
        let line = rx.recv().await.unwrap();
        assert_eq!(line.kind, "VOICE_WORKER");
        voice.observe(&line.kind, &line.data, 0.);
    };
    let board = tokio::join!(board, answer).0.unwrap();
    assert!(!board.playing && board.songs.is_empty() && board.place.is_none());
    drop(voice);
    assert_eq!(rx.recv().await.unwrap().kind, "VOICE_WORKER_EXIT");

    let missing = Voice::launch(42, Path::new("没有这个程序"), &cache, gateway, events).await;
    assert_eq!(missing.err().unwrap(), "辅助进程启动不了");
}

/// 在镜像里由 root 启动：换成 nobody，附加的组也去掉。说准备好了，就是写得进下载文件夹。
#[cfg(target_os = "linux")]
#[test]
fn root_is_dropped_and_the_download_folder_still_works() {
    if std::env::var_os("DSBOT_TEST_ROOT").is_none() {
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let cache = folder.path().join("music-cache");
    let mut child = Command::new(PROGRAM);
    let child = child.args(["--voice", "42"]).arg(&cache);
    let mut child = child
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.contains("ready"), "{line}");
    let proc = Path::new("/proc").join(child.id().to_string());
    let status = fs::read_to_string(proc.join("status")).unwrap();
    let field = |name: &str| {
        let line = status.lines().find(|line| line.starts_with(name)).unwrap();
        line[name.len()..]
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(field("Uid:"), ["65534"; 4]);
    assert_eq!(field("Gid:"), ["65534"; 4]);
    assert!(field("Groups:").is_empty());
    assert_eq!(field("CapEff:"), ["0000000000000000"]);
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}
