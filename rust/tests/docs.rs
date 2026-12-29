//! 说明文档里写的命令、参数和链接都要真的有。
use dsbot::{
    config::SPECS,
    discord::commands::{control, global},
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

const PAGES: [&str; 5] = [
    "README.md",
    "DEPLOYMENT.md",
    "CONTRIBUTING.md",
    "TODO.md",
    "docs/guide.md",
];

fn page(name: &str) -> (PathBuf, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("读不到 {name}：{e}"));
    (path, text.replace("\r\n", "\n"))
}

/// 命令只有两种写法：光写名字，或者后面跟着“栏:内容”。内容里可以有空格。
fn check(menu: &[Value], command: &str) -> Result<(), String> {
    let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
    let found = menu
        .iter()
        .find(|c| c["name"] == name.trim_start_matches('/'));
    let options = found.ok_or("没有这条命令")?["options"].as_array();
    let key = rest.split_once(':').map(|(key, _)| key);
    if rest.is_empty()
        || options
            .into_iter()
            .flatten()
            .any(|o| key == o["name"].as_str())
    {
        return Ok(());
    }
    Err(format!("没有「{rest}」这种写法"))
}

#[test]
fn every_command_in_the_docs_exists() {
    let menu: Vec<Value> = [global(), control()]
        .iter()
        .flat_map(|list| list.as_array().unwrap().clone())
        .collect();
    assert!(check(&menu, "/ds-music 歌:周杰伦 晴天").is_ok());
    for wrong in [
        "/ds-rp",
        "/ds 状态",
        "/ds-music 切歌",
        "/dsadmin 状态",
        "/dsowner 设置 参数:联网搜索 值:关",
    ] {
        assert!(check(&menu, wrong).is_err(), "{wrong}");
    }
    let mut seen = 0;
    for name in PAGES {
        let (_, text) = page(name);
        for line in text.lines() {
            for span in line.split('`').skip(1).step_by(2) {
                if span.starts_with("/ds") {
                    seen += 1;
                    if let Err(why) = check(&menu, span) {
                        panic!("{name} 里的 `{span}` 不对：{why}");
                    }
                }
            }
        }
    }
    assert!(seen > 100);
}

/// 新加了参数，使用手册的参数表和 config.toml 里都要写。人设太长，不在表里。
#[test]
fn every_setting_is_in_the_guide_and_in_the_config() {
    let (_, guide) = page("docs/guide.md");
    let (_, config) = page("config.toml");
    let about = guide.split("\n## 参数说明\n").nth(1).unwrap();
    let about = about.split("\n## ").next().unwrap();
    for spec in SPECS {
        let row = format!("\n| {} |", spec.label);
        let named = about.contains(&row) || about.contains(&format!("「{}」默认", spec.label));
        assert!(
            named || spec.key == "persona",
            "参数表里没有「{}」",
            spec.label
        );
        let line = format!("\n{} = ", spec.key);
        assert!(config.contains(&line), "config.toml 里没有 {}", spec.key);
    }
}

/// GitHub 给标题起锚点的办法：去掉标点，空格换成短横，字母小写。
fn anchors(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| {
            line.trim_start_matches('#')
                .trim()
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect()
        })
        .collect()
}

#[test]
fn every_link_in_the_docs_leads_somewhere() {
    let mut seen = 0;
    for name in PAGES.into_iter().chain(["docs/rust-migration.md"]) {
        let (path, text) = page(name);
        for target in text.split("](").skip(1) {
            let target = target.split(')').next().unwrap();
            if target.starts_with("http") {
                continue;
            }
            seen += 1;
            let (file, anchor) = target.split_once('#').unwrap_or((target, ""));
            let to = if file.is_empty() {
                path.clone()
            } else {
                path.parent().unwrap().join(file)
            };
            assert!(to.exists(), "{name} 链到了不存在的 {target}");
            if !anchor.is_empty() {
                let text = fs::read_to_string(&to).unwrap();
                let found = anchors(&text).iter().any(|a| a == anchor);
                assert!(found, "{name} 链到了不存在的标题 {target}");
            }
        }
    }
    assert!(seen > 50);
}
