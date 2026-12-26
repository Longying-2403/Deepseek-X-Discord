//! bot 和桌面小程序之间的签名。小程序（desktop_agent）直接编译这个文件，两边不会不一样。
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::Value;
use std::fmt::Write;

/// 两边填的是同一串，至少 16 个字符。
pub fn key(token: &str) -> Option<hmac::Key> {
    let token = token.trim();
    (token.chars().count() >= 16).then(|| hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes()))
}

/// 一串别人猜不到、每次都不同的字。
pub fn random() -> Option<String> {
    let mut bytes = [0; 16];
    SystemRandom::new().fill(&mut bytes).ok()?;
    Some(hex(&bytes))
}

/// 连上时小程序签 bot 给的 nonce。每次连接都不同，录下来的签名换一次连接就没用了。
pub fn auth(nonce: &str) -> String {
    format!("auth\n{nonce}")
}
/// bot 收下以后，签小程序发来的整段话。里面有小程序自己出的 nonce，录下以前的连接也冒充不了 bot。
pub fn ready(auth: &str) -> String {
    format!("ready\n{auth}")
}
/// bot 派活时签的。
pub fn run(nonce: &str, id: u64, op: &str, target: &str) -> String {
    format!("run\n{nonce}\n{id}\n{op}\n{target}")
}
/// 小程序报结果时签的。真假写成首字母大写的，和最早的 Python 版一样。
pub fn result(nonce: &str, id: u64, ok: bool, text: &str) -> String {
    let ok = if ok { "True" } else { "False" };
    format!("result\n{nonce}\n{id}\n{ok}\n{text}")
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(text, "{b:02x}").unwrap();
    }
    text
}

pub fn sign(key: &hmac::Key, body: &str) -> String {
    hex(hmac::sign(key, body.as_bytes()).as_ref())
}

pub fn verified(key: &hmac::Key, body: &str, mac: &Value) -> bool {
    let Some(s) = mac
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')))
    else {
        return false;
    };
    let mut bytes = [0u8; 32];
    for (byte, at) in bytes.iter_mut().zip((0..64).step_by(2)) {
        let Ok(b) = u8::from_str_radix(&s[at..at + 2], 16) else {
            return false;
        };
        *byte = b;
    }
    hmac::verify(key, body.as_bytes(), &bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 用 Python 另外算的，前四个和最早的小程序一样。格式一变，装着旧小程序的电脑就连不上了。
    #[test]
    fn signatures_never_change() {
        let key = key(&"t".repeat(32)).unwrap();
        for (body, mac) in [
            (
                auth("hello"),
                "8f734e702fde3e018437cdce41845fed0f76e472603f8d214b4b6e01ca33ef3d",
            ),
            (
                run("n", 1, "open", "steam"),
                "f0a4d372663e2d53b71913b4cb508b332ed83a74e54c9e0cc7fbc44356cc07dd",
            ),
            (
                result("n", 1, true, "已打开"),
                "867b5c9317d84de888835635d8269ee1e57cee2739cb34b3cacd6f2d3fa37097",
            ),
            (
                result("n", 2, false, "没打开"),
                "bc2ecf558651210aad98a6ed3c5025c41d1b4dedfd8b5e31e172016e118abe2a",
            ),
            (
                ready(r#"{"type":"auth"}"#),
                "b03ba8d31bac0f2f12349cb9bdc83f4a6d5b525025a77094b753cf7a813e8a86",
            ),
        ] {
            assert_eq!(sign(&key, &body), mac);
            assert!(verified(&key, &body, &json!(mac)));
            assert!(!verified(&key, &ready(&body), &json!(mac)));
            assert!(!verified(&key, &body, &Value::Null));
            for wrong in [
                String::new(),
                mac[..62].to_owned(),
                format!("{mac}00"),
                mac.to_uppercase(),
                "+".repeat(64),
                format!("{}a", "非".repeat(21)), // 也是 64 个字节
            ] {
                assert!(!verified(&key, &body, &json!(wrong)), "{wrong}");
            }
        }
    }

    #[test]
    fn a_key_needs_sixteen_characters() {
        let sixteen = "t".repeat(16);
        let same = |token: &str| sign(&key(token).unwrap(), "x");
        assert_eq!(same(&sixteen), same(&format!("　{sixteen} \r\n")));
        assert!(key(&sixteen[1..]).is_none() && key(&" ".repeat(20)).is_none());
        let (one, two) = (random().unwrap(), random().unwrap());
        assert!(one.len() == 32 && one != two && key(&one).is_some());
    }
}
