//! 读 agent.toml：bot 在哪、密钥、能开关哪些程序。
use crate::signing;
use ring::hmac;
use serde::{Deserialize, Deserializer, de::Error};
use std::{collections::BTreeMap, fs, io::ErrorKind, path::Path};
use toml::Value;

const EXAMPLE: &str = include_str!("../agent.example.toml");
/// 样例里密钥的位置。新建设置时换成随机的一串。
const PLACE: &str = "在这里填 DESKTOP_TOKEN";

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct App {
    #[serde(deserialize_with = "text")]
    pub name: String,
    /// 程序路径、快捷方式，或者 steam:// 这类链接。
    #[serde(deserialize_with = "text")]
    pub open: String,
    #[serde(deserialize_with = "texts")]
    pub args: Vec<String>,
    /// 关的时候按这个进程名关，不填就不能关。
    #[serde(deserialize_with = "text")]
    pub process: String,
    #[serde(deserialize_with = "texts")]
    pub aliases: Vec<String>,
}

pub struct Config {
    pub servers: Vec<String>,
    pub key: hmac::Key,
    pub apps: BTreeMap<String, App>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct File {
    #[serde(deserialize_with = "texts")]
    servers: Vec<String>,
    #[serde(deserialize_with = "text")]
    token: String,
    apps: BTreeMap<String, App>,
}

/// 数字没加引号也行，比如 args = ["-port", 8080]。
fn text<'de, D: Deserializer<'de>>(from: D) -> Result<String, D::Error> {
    match Value::deserialize(from)? {
        Value::String(text) => Ok(text),
        number @ (Value::Integer(_) | Value::Float(_)) => Ok(number.to_string()),
        _ => Err(D::Error::custom("这里要写一段字，两头加引号")),
    }
}
fn texts<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    struct Text(#[serde(deserialize_with = "text")] String);
    let list = Vec::<Text>::deserialize(from)?;
    Ok(list.into_iter().map(|text| text.0).collect())
}

/// 第一次运行还没有设置：在旁边建一份，填好再来。
pub fn load(path: &Path) -> Result<Config, String> {
    let shown = path.display();
    match fs::read(path) {
        Ok(text) => parse(&text).map_err(|why| format!("{shown} {why}")),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let token = signing::random().ok_or("生成不了随机密钥")?;
            fs::write(path, EXAMPLE.replace(PLACE, &token))
                .map_err(|e| format!("建不了 {shown}：{e}"))?;
            Err(format!(
                "第一次运行，设置建好了：{shown}\n\
                 用记事本打开它，填好 bot 的地址和要让它开关的程序。\n\
                 里面的 token 是刚生成的随机密钥，照样填进 NAS 上 .env 的 DESKTOP_TOKEN。\n\
                 都填好以后，再打开一次这个小程序。"
            ))
        }
        Err(e) => Err(format!("读不了 {shown}：{e}")),
    }
}

fn parse(text: &[u8]) -> Result<Config, String> {
    let text = std::str::from_utf8(text).map_err(|_| "要存成 UTF-8 编码")?;
    let mut file: File = toml::from_str(text).map_err(|e| {
        let at = e.span().map_or(0, |span| span.start);
        let line = text[..at].matches('\n').count();
        let why = match text.lines().nth(line) {
            // 报错里可能带着写错的内容，密钥不能写进日志
            Some(wrong) if wrong.trim_start().starts_with("token") => "两头要加引号",
            _ => e.message(),
        };
        format!("第 {} 行写错了：{why}", line + 1)
    })?;
    file.servers
        .retain(|url| url.starts_with("ws://") || url.starts_with("wss://"));
    if file.servers.is_empty() {
        return Err("里要填 servers，例如 ws://192.168.31.13:8765/desktop".into());
    }
    let key = signing::key(&file.token)
        .ok_or("里的 token 要和 NAS 上 .env 的 DESKTOP_TOKEN 一样，至少 16 个字符")?;
    for (key, app) in &mut file.apps {
        if app.name.is_empty() {
            app.name.clone_from(key);
        }
    }
    Ok(Config {
        servers: file.servers,
        key,
        apps: file.apps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled() -> String {
        EXAMPLE.replace(PLACE, &"t".repeat(32))
    }

    #[test]
    fn the_example_works_once_the_token_is_filled_in() {
        let config = parse(format!("\u{feff}{}", filled()).as_bytes())
            .ok()
            .unwrap();
        assert_eq!(config.servers.len(), 2);
        assert_eq!(config.apps.keys().collect::<Vec<_>>(), ["notepad", "steam"]);
        let steam = &config.apps["steam"];
        assert_eq!(
            (steam.name.as_str(), steam.process.as_str()),
            ("Steam", "steam.exe")
        );
        assert_eq!(steam.aliases, ["蒸汽"]);
        assert!(steam.args.is_empty());
    }

    #[test]
    fn numbers_may_go_without_quotes() {
        let text = "servers = ['ws://x:1/desktop']\ntoken = 1234567890123456\n\
                    [apps.360]\nname = 360\nopen = 'a.exe'\nargs = ['-port', 8080, 0.5]";
        let config = parse(text.as_bytes()).ok().unwrap();
        let app = &config.apps["360"];
        assert_eq!(
            (app.name.as_str(), app.args.join(" ")),
            ("360", "-port 8080 0.5".into())
        );
        let key = signing::key("1234567890123456").unwrap();
        assert_eq!(signing::sign(&config.key, "x"), signing::sign(&key, "x"));
    }

    #[test]
    fn mistakes_are_explained_without_repeating_the_token() {
        let wrong = |text: &str| parse(text.as_bytes()).err().unwrap();
        assert!(wrong("").contains("servers"));
        assert!(wrong("servers = ['http://x:1/desktop']").contains("servers"));
        let short = "servers = ['ws://x:1/desktop']\ntoken = 'short'";
        assert!(wrong(short).contains("DESKTOP_TOKEN"));
        for secret in [
            "很长的一串密钥",
            "abcdef0123456789",
            "\"abcdef0123456789",
            "0123456789abcdef",
            "12345678901234567890123",
            "['abcdef0123456789']",
        ] {
            let why = wrong(&format!("servers = ['ws://x:1/desktop']\ntoken = {secret}"));
            let shown = secret.trim_matches(|c| "\"[']".contains(c));
            assert!(
                why.starts_with("第 2 行写错了") && !why.contains(shown),
                "{why}"
            );
        }
        let why = wrong(&format!(
            "{}\n[apps.a]\nopen = 'C:\\a.exe'\nargs = 1",
            filled()
        ));
        let line = filled().lines().count() + 4;
        assert!(why.starts_with(&format!("第 {line} 行")), "{why}");
        assert!(
            parse(b"token = '\xb2\xe2'")
                .err()
                .unwrap()
                .contains("UTF-8")
        );
        let nameless = format!("{}\n[apps.tool]\nopen = 'a.exe'", filled());
        let config = parse(nameless.as_bytes()).ok().unwrap();
        assert_eq!(config.apps["tool"].name, "tool");
    }

    #[test]
    fn a_first_run_leaves_a_config_with_its_own_token() {
        let folder = tempfile::tempdir().unwrap();
        let mut tokens = Vec::new();
        for name in ["one.toml", "two.toml"] {
            let path = folder.path().join(name);
            let told = load(&path).err().unwrap();
            let text = fs::read_to_string(&path).unwrap();
            let token = toml::from_str::<File>(&text).unwrap().token;
            assert_eq!(token.len(), 32);
            assert!(told.contains(name) && !told.contains(&token));
            assert!(load(&path).is_ok());
            tokens.push(token);
        }
        assert_ne!(tokens[0], tokens[1]);
    }
}
