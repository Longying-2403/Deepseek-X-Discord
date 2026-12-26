//! 真的运行编译好的小程序：第一次运行建好设置，日志写在旁边，不会开两个。
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::{Child, Command},
    thread::sleep,
    time::Duration,
};

fn start(config: &Path) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dsbot-desktop"));
    command.arg("--background").arg(config).spawn().unwrap()
}
/// 等日志里出现这句话。
fn logged(config: &Path, text: &str) -> String {
    for _ in 0..100 {
        let log = fs::read_to_string(config.with_file_name("agent.log")).unwrap_or_default();
        if log.contains(text) {
            return log;
        }
        sleep(Duration::from_millis(100));
    }
    panic!("日志里没有「{text}」");
}

#[test]
fn it_prepares_its_config_then_keeps_trying_to_connect() {
    let folder = tempfile::tempdir().unwrap();
    let config = folder.path().join("agent.toml");
    assert!(!start(&config).wait().unwrap().success());
    let log = logged(&config, "第一次运行");
    let text = fs::read_to_string(&config).unwrap();
    let token = text.split_once("\ntoken = \"").unwrap().1;
    let token = token.split_once('"').unwrap().0;
    assert!(token.len() == 32 && !log.contains(token));

    // 换成本机的地址，免得真的去连。每次都说没有这个网页
    let bot = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/desktop", bot.local_addr().unwrap());
    let lines = text.lines().filter(|line| !line.contains("ws://"));
    let mut lines: Vec<_> = lines.collect();
    let servers = lines.iter().position(|line| line.starts_with("servers"));
    let address = format!("'{url}'");
    lines.insert(servers.unwrap() + 1, &address);
    fs::write(&config, lines.join("\n")).unwrap();
    let mut first = start(&config);
    for _ in 0..2 {
        let (tcp, _) = bot.accept().unwrap();
        let mut request = BufReader::new(tcp);
        let mut line = String::new();
        while request.read_line(&mut line).unwrap() > 2 {
            line.clear();
        }
        let answer = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        request.get_mut().write_all(answer.as_bytes()).unwrap();
    }
    let log = logged(&config, "连不上");
    assert!(log.contains("能开关 2 个程序：记事本、Steam"), "{log}");
    #[cfg(windows)]
    {
        assert!(!start(&config).wait().unwrap().success()); // 已经有一个了
        assert!(first.try_wait().unwrap().is_none());
    }
    #[cfg(not(windows))]
    sleep(Duration::from_millis(300));
    let log = logged(&config, "连不上");
    assert_eq!(log.matches("启动").count(), 2);
    assert_eq!(log.matches(&url).count(), 1, "同样的原因只说一次");
    first.kill().unwrap();
    first.wait().unwrap();
}

#[test]
fn a_mistyped_option_is_not_a_settings_file() {
    let folder = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_dsbot-desktop"));
    let command = command.args(["--background", "-backgroud"]);
    assert!(!command.current_dir(&folder).status().unwrap().success());
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
}
