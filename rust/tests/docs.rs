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

/// 照着命令菜单一层层找。「歌:周杰伦 晴天」这样的内容里可以有空格。
fn check(menu: &[Value], command: &str) -> Result<(), String> {
    let mut words = command.split_whitespace();
    let name = words.next().unwrap().trim_start_matches('/');
    let mut at = menu.iter().find(|c| c["name"] == name);
    let mut filling = false;
    for word in words {
        let here = at.ok_or("没有这条命令")?;
        let options = here["options"].as_array().map_or(&[][..], Vec::as_slice);
        let sub = |o: &&Value| o["name"] == word && matches!(o["type"].as_u64(), Some(1 | 2));
        if let Some(next) = options.iter().find(sub) {
            (at, filling) = (Some(next), false);
        } else if let Some((key, value)) = word.split_once(':') {
            if !options.iter().any(|o| o["name"] == key) {
                return Err(format!("没有「{key}」这一栏"));
            }
            if key == "参数" && !SPECS.iter().any(|s| s.label == value) {
                return Err(format!("没有「{value}」这个参数"));
            }
            filling = true;
        } else if !filling {
            return Err(format!("没有「{word}」"));
        }
    }
    at.map(|_| ()).ok_or_else(|| "没有这条命令".into())
}

#[test]
fn every_command_in_the_docs_exists() {
    let menu: Vec<Value> = [global(false), control(false)]
        .iter()
        .flat_map(|list| list.as_array().unwrap().clone())
        .collect();
    assert!(check(&menu, "/dsowner 设置 参数:联网搜索 值:关").is_ok());
    for wrong in [
        "/ds 状态",
        "/dsadmin 状态",
        "/dsowner 总览 值:开",
        "/dsowner 设置 参数:胡说",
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
