use super::{
    Web, WebError, items,
    links::{error, site_name},
    string,
};
use crate::{
    models::{FileText, LinkResult},
    net::Http,
    textutil::one_line,
};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const NOT_OPEN: &str = "网站可能要登录，或者不让机器人看";
const OVER: &str = "今天的预算用完了，没有打开";
const EMPTY: &str = "打开了，但是没有能读的文字（可能是视频、图片，或者要登录）";

pub fn parse_page(data: &Value) -> Result<(String, &str), WebError> {
    if !data.is_object() {
        return Err(WebError::bad_format());
    }
    let content = string(&data["content"]);
    if content.trim().is_empty() {
        return Err(WebError {
            status: Some(200),
            ..WebError::new("读到的网页是空的")
        });
    }
    Ok((one_line(string(&data["title"]), 200), content))
}

pub fn parse_extract(data: &Value) -> Result<&str, WebError> {
    if !data.is_object() {
        return Err(WebError {
            transient: true,
            ..WebError::new("Tavily 返回的格式不对")
        });
    }
    for item in items(&data["results"]) {
        let body = string(&item["raw_content"]);
        if !body.trim().is_empty() {
            return Ok(body);
        }
    }
    for item in items(&data["failed_results"]) {
        let message = string(&item["error"]);
        if !message.is_empty() {
            return Err(WebError::new(&format!(
                "打不开（{}）",
                one_line(message, 120)
            )));
        }
    }
    Err(WebError::new("打不开，没拿到内容"))
}

/// 跳过一层配对括号。目的地址最多 2000 项，每段括号内最多 300 字。
fn destination(raw: &str) -> Option<usize> {
    let mut units = 0;
    let mut depth = None;
    for (i, c) in raw.char_indices() {
        match (c, depth) {
            ('(', Some(_)) | ('\n', _) => return None,
            (')', None) => return Some(i + 1),
            (')', Some(_)) => depth = None,
            ('(', None) => {
                depth = Some(0);
                units += 1;
            }
            (_, None) => units += 1,
            (_, Some(300)) => return None,
            (_, Some(n)) => depth = Some(n + 1),
        }
        if units > 2000 {
            return None;
        }
    }
    None
}

fn strip_links(text: &str, images: bool) -> String {
    // 从固定的 ]( 向前看一个标签。连续未闭合的 [ 不会反复扫描整段文字。
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut floor = 0;
    let mut closing = 0;
    for (pos, _) in text.match_indices("](") {
        if pos < cursor {
            continue;
        }
        let label = text[floor..pos]
            .char_indices()
            .rev()
            .take(301)
            .take_while(|&(_, c)| c != '\n' && c != ']')
            .filter(|&(j, c)| {
                c == '[' && (!images || j > 0 && text.as_bytes()[floor + j - 1] == b'!')
            })
            .last()
            .map(|(j, _)| floor + j);
        floor = pos + 1;
        let Some(label) = label else {
            continue;
        };
        let start = pos + 2;
        let end = if images {
            if closing < start {
                let Some(length) = text[start..].find(')') else {
                    break;
                };
                closing = start + length;
            }
            let raw = &text[start..closing];
            if raw.len() > 8000 || raw.contains('\n') || raw.chars().count() > 2000 {
                continue;
            }
            closing + 1
        } else {
            let Some(size) = destination(&text[start..]) else {
                continue;
            };
            start + size
        };
        if images {
            out.push_str(&text[cursor..label - 1]);
        } else {
            out.push_str(&text[cursor..label]);
            out.push_str(&text[label + 1..pos]);
        }
        cursor = end;
        floor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

pub fn tidy_markdown(raw: &str, limit: Option<usize>) -> (String, bool) {
    static DATA: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\bdata:[A-Za-z0-9.+/;=_-]{0,100},[A-Za-z0-9\-._~:/?#@!$&*+,;=%]{100,}")
            .unwrap()
    });
    static LONG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"https?://[A-Za-z0-9\-._~:/?#@!$&*+,;=%]{300,}").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>\n]{1,200}>").unwrap());
    static BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
    // 内嵌图和跟踪参数先单独去掉，不能让它们挤掉后面的正文。
    let text = DATA.replace_all(raw, "");
    let text = LONG.replace_all(&text, "");
    let cut = limit.and_then(|n| {
        text.char_indices()
            .nth(n.saturating_mul(5).saturating_add(1000))
            .map(|(i, _)| i)
    });
    let text = &text[..cut.unwrap_or(text.len())];
    let text = strip_links(&strip_links(text, true), false);
    let text = TAG.replace_all(&text, "");
    let lines = text
        .split('\n')
        .map(str::trim_end)
        .filter(|line| line.is_empty() || !line.trim_matches(|c| " |-*_=#>".contains(c)).is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (
        BLANK.replace_all(&lines, "\n\n").trim().to_owned(),
        cut.is_some(),
    )
}

pub fn clean_markdown(raw: &str, limit: Option<usize>) -> String {
    tidy_markdown(raw, limit).0
}

pub fn page_title(text: &str) -> String {
    static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#{1,3}\s+(.+)$").unwrap());
    let start = text.chars().take(3000).collect::<String>();
    HEAD.captures(&start)
        .map(|m| one_line(m[1].trim_matches([' ', '#']), 80))
        .unwrap_or_default()
}

async fn tidy(url: &str, raw: String, max_chars: usize, title: String, paid: u64) -> LinkResult {
    let Ok((text, cut)) =
        tokio::task::spawn_blocking(move || tidy_markdown(&raw, Some(max_chars))).await
    else {
        return error("处理网页时出错", true, paid);
    };
    if text.is_empty() {
        return error(EMPTY, cut, paid);
    }
    let title = if title.is_empty() {
        page_title(&text)
    } else {
        title
    };
    let truncated = cut || text.chars().count() > max_chars;
    let mut detail = site_name(url);
    if truncated {
        detail.push_str("，太长只读了前面");
    }
    LinkResult {
        title,
        result: FileText {
            kind: "网页".into(),
            detail,
            text: text.chars().take(max_chars).collect(),
            truncated,
            ..Default::default()
        },
        paid,
    }
}

impl<H: Http> Web<'_, H> {
    async fn fetch_page(&self, url: &str) -> Result<(String, String), WebError> {
        let data = self.deepseek("fetch", &json!({"url":url}), 25.).await?;
        let (title, raw) = parse_page(&data)?;
        self.billed();
        Ok((title, raw.to_owned()))
    }

    async fn extract(&self, url: &str) -> Result<String, WebError> {
        let payload =
            json!({"urls":[url],"extract_depth":"basic","format":"markdown","timeout":15});
        let data = self.tavily("extract", payload).await?;
        Ok(parse_extract(&data)?.to_owned())
    }

    pub(super) async fn page(&self, url: &str, max_chars: usize, pay: bool) -> LinkResult {
        let mut reason = NOT_OPEN;
        let mut transient = false;
        let mut empty = None;
        let mut paid = 0;
        let why = |e: &WebError| {
            if e.transient {
                "读网页的服务暂时出错了"
            } else if e.ours {
                "读网页的服务这边出了问题"
            } else {
                NOT_OPEN
            }
        };
        if self.paid_search() && !pay {
            reason = OVER;
            transient = true;
        } else if self.paid_search() {
            match self.fetch_page(url).await {
                Ok((title, raw)) => {
                    paid = 1;
                    let got = tidy(url, raw, max_chars, title, paid).await;
                    if got.result.error.is_empty() || !self.free_search() {
                        return got;
                    }
                    empty = Some(got);
                }
                Err(e) => {
                    reason = why(&e);
                    transient = e.transient || e.ours;
                }
            }
        }
        if self.free_search() {
            match self.extract(url).await {
                Ok(raw) => {
                    let got = tidy(url, raw, max_chars, String::new(), paid).await;
                    if got.result.error.is_empty() || empty.is_none() {
                        return got;
                    }
                }
                Err(e) => {
                    if reason == NOT_OPEN {
                        reason = why(&e);
                    }
                    transient |= e.transient || e.ours;
                }
            }
        }
        if let Some(mut got) = empty {
            got.result.transient |= transient;
            return got;
        }
        error(&format!("打不开（{reason}）"), transient, paid)
    }
}
