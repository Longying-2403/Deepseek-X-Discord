use super::{Web, items, links::error, string};
use crate::{
    models::{FileText, LinkResult},
    net::{Http, check_url, host_of},
    textutil::one_line,
};
use chrono::DateTime;
use chrono_tz::Tz;
use serde_json::Value;

const PHOTO_HOSTS: &[&str] = &["pbs.twimg.com"];
const MAX_PHOTO_BYTES: usize = 8_000_000;

pub fn tweet_photos(status: &Value) -> Vec<String> {
    items(&status["media"]["photos"])
        .filter_map(|p| p["url"].as_str())
        .filter(|url| {
            PHOTO_HOSTS.contains(&host_of(url).as_str())
                && check_url(url, Some(PHOTO_HOSTS)).is_ok()
        })
        .take(2)
        .map(str::to_owned)
        .collect()
}

fn count(v: &Value) -> String {
    match v.as_f64() {
        Some(n) if n >= 100_000_000. => format!("{:.1}亿", n / 100_000_000.),
        Some(n) if n >= 10_000. => format!("{:.1}万", n / 10_000.),
        Some(n) if n >= 0. => (n as u64).to_string(),
        _ => String::new(),
    }
}
fn date(s: &Value, tz: &str) -> String {
    if let Some(ts) = s["created_timestamp"].as_f64().filter(|t| *t > 0.)
        && let Some(when) = DateTime::from_timestamp(ts as i64, 0)
        && let Ok(zone) = tz.parse::<Tz>()
    {
        return when
            .with_timezone(&zone)
            .format("%Y-%m-%d %H:%M")
            .to_string();
    }
    one_line(string(&s["created_at"]), 40)
}
fn who(s: &Value) -> (String, String) {
    let a = &s["author"];
    (
        one_line(string(&a["name"]), 40),
        one_line(string(&a["screen_name"]), 40),
    )
}

fn media_lines(status: &Value) -> Vec<String> {
    let media = &status["media"];
    let photos = items(&media["photos"]).filter(|v| v.is_object());
    let mut n = 0;
    let mut alts = Vec::new();
    for p in photos {
        n += 1;
        let alt = string(&p["altText"]);
        if alts.len() < 4 && !alt.trim().is_empty() {
            alts.push(one_line(alt, 80));
        }
    }
    let mut lines = Vec::new();
    if n > 0 {
        let mut line = if n > 1 {
            format!("[图片 ×{n}]")
        } else {
            "[图片]".to_string()
        };
        if !alts.is_empty() {
            line.push_str(&format!(" 图片说明：{}", alts.join("；")));
        }
        lines.push(line);
    }
    for v in items(&media["videos"]).filter(|v| v.is_object()).take(4) {
        let line = if v["type"] == "gif" {
            "[GIF]".to_owned()
        } else if let Some(seconds) = v["duration"].as_f64().filter(|s| *s > 0.) {
            let seconds = seconds as u64;
            format!("[视频 {}:{:02}]", seconds / 60, seconds % 60)
        } else {
            "[视频]".into()
        };
        lines.push(line);
    }
    lines
}

fn article(s: &Value) -> String {
    let mut lines = Vec::new();
    let title = one_line(string(&s["title"]), 80);
    if !title.is_empty() {
        lines.push(format!("《{title}》"));
    }
    let blocks = items(&s["content"]["blocks"])
        .map(|b| string(&b["text"]).trim())
        .filter(|b| !b.is_empty())
        .collect::<Vec<_>>();
    let body = if blocks.is_empty() {
        string(&s["preview_text"]).trim().to_owned()
    } else {
        blocks.join("\n")
    };
    if !body.is_empty() {
        lines.push(body);
    }
    lines.join("\n")
}

/// X 的回复计数和当前帖的引用信息来自同一份响应。这里不展开评论或下载视频。
pub fn format_tweet(s: &Value, tz: &str) -> (String, String) {
    let (name, handle) = who(s);
    let head = match (name.is_empty(), handle.is_empty()) {
        (true, true) => "某人".to_string(),
        (true, false) => format!("@{handle}"),
        (false, true) => name,
        (false, false) => format!("{name}（@{handle}）"),
    };
    let when = date(s, tz);
    let mut lines = vec![if when.is_empty() {
        format!("{head} 发的推文：")
    } else {
        format!("{head} {when} 发的推文：")
    }];
    let replying = string(&s["replying_to"]["screen_name"]);
    if !replying.is_empty() {
        lines.push(format!("（这是在回复 @{}）", one_line(replying, 40)));
    }
    let text = string(&s["text"]).trim();
    if !text.is_empty() {
        lines.push(text.to_owned());
    }
    let long = article(&s["article"]);
    if !long.is_empty() {
        lines.push(format!("[长文] {long}"));
    }
    lines.extend(media_lines(s));
    let poll = &s["poll"];
    let choices = items(&poll["choices"])
        .filter(|v| v.is_object())
        .map(|c| {
            let percent = match &c["percentage"] {
                Value::String(p) => p.clone(),
                Value::Null => "None".to_owned(),
                v => v.to_string(),
            };
            format!("{} {percent}%", one_line(string(&c["label"]), 40))
        })
        .collect::<Vec<_>>();
    if !choices.is_empty() {
        let total = count(&poll["total_votes"]);
        let votes = if total.is_empty() {
            String::new()
        } else {
            format!("（共 {total} 票）")
        };
        lines.push(format!("[投票{votes}] {}", choices.join(" / ")));
    }
    let card = &s["card"];
    let title = string(&card["title"]);
    let description = string(&card["description"]);
    if !title.is_empty() || !description.is_empty() {
        let mut line = format!("[链接卡片] {}", one_line(title, 100));
        if !description.is_empty() {
            line.push_str(&format!("：{}", one_line(description, 200)));
        }
        let domain = string(&card["domain"]);
        if !domain.is_empty() {
            line.push_str(&format!("（{}）", one_line(domain, 40)));
        }
        lines.push(line);
    }
    let quote = &s["quote"];
    if quote.is_object() {
        if quote["type"] == "tombstone" {
            lines.push(format!(
                "[引用的推文看不到：{}]",
                one_line(string(&quote["message"]), 80)
            ));
        } else {
            let (author, id) = who(quote);
            let body = one_line(string(&quote["text"]), 600);
            let media = media_lines(quote).join(" ");
            lines.push(
                format!("[引用 {author}（@{id}）] {body} {media}")
                    .trim_end()
                    .to_owned(),
            );
        }
    }
    let note = one_line(string(&s["community_note"]["text"]), 500);
    if !note.is_empty() {
        lines.push(format!("[社区笔记] {note}"));
    }
    let stats = [
        ("赞", "likes"),
        ("转发", "reposts"),
        ("回复", "replies"),
        ("浏览", "views"),
    ]
    .into_iter()
    .filter_map(|(label, key)| {
        let n = count(&s[key]);
        (!n.is_empty()).then(|| format!("{label} {n}"))
    })
    .collect::<Vec<_>>();
    if !stats.is_empty() {
        lines.push(format!("（{}）", stats.join(" · ")));
    }
    let title = if handle.is_empty() {
        "推文".to_owned()
    } else {
        format!("@{handle} 的推文")
    };
    (title, lines.join("\n"))
}

impl<H: Http> Web<'_, H> {
    async fn photo(&self, url: Option<&String>, side: usize) -> Option<String> {
        let parser = self.parser?;
        let (raw, _) = self
            .http
            .fetch(url?, MAX_PHOTO_BYTES, Some(PHOTO_HOSTS))
            .await
            .ok()?;
        parser.data_uri_bytes(raw, side).await
    }

    pub(super) async fn tweet(
        &self,
        id: &str,
        max_chars: usize,
        side: Option<usize>,
    ) -> LinkResult {
        let endpoint = format!("https://api.fxtwitter.com/2/status/{id}");
        let Ok((status, data)) = self.http.api("GET", &endpoint, None, None, 15.).await else {
            return error("暂时读不到这条推文（FxTwitter 连不上）", true, 0);
        };
        if matches!(status, 401 | 403 | 404)
            || matches!(data["code"].as_u64(), Some(401 | 403 | 404))
        {
            return error(
                "这条推文看不到（可能被删了，或者是私密账号、要登录才能看）",
                false,
                0,
            );
        }
        let post = &data["status"];
        if status != 200 || !post.is_object() {
            return error("暂时读不到这条推文（FxTwitter 出错了）", true, 0);
        }
        if post["type"] == "tombstone" {
            let message = one_line(string(&post["message"]), 80);
            let reason = if message.is_empty() {
                "看不到"
            } else {
                &message
            };
            return error(&format!("这条推文看不到（{reason}）"), false, 0);
        }
        let (title, text) = format_tweet(post, self.tz);
        let truncated = text.chars().count() > max_chars;
        let mut detail = String::from("x.com");
        if truncated {
            detail.push_str("，太长只读了前面");
        }
        let urls = tweet_photos(post);
        let mut images = Vec::new();
        if !matches!(post["possibly_sensitive"], Value::Null | Value::Bool(false)) {
            if !urls.is_empty() {
                detail.push_str("，可能是敏感内容，没附图");
            }
        } else if let Some(side) = side.filter(|s| *s > 0) {
            let (a, b) = tokio::join!(
                self.photo(urls.first(), side),
                self.photo(urls.get(1), side)
            );
            images.extend(a);
            images.extend(b);
        }
        LinkResult {
            title,
            result: FileText {
                kind: "X 推文".into(),
                text: text.chars().take(max_chars).collect(),
                detail,
                images,
                truncated,
                ..Default::default()
            },
            paid: 0,
        }
    }
}
