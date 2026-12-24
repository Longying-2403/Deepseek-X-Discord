use super::{Web, WebError, items, string};
use crate::{
    models::SearchResult,
    net::Http,
    textutil::{is_space, one_line},
};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime};
use chrono_tz::Tz;
use regex::Regex;
use serde_json::{Value, json};
use std::{collections::HashSet, sync::LazyLock};

const MAX_SOURCES: usize = 5;
#[derive(serde::Serialize, Default)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub summary: String,
    pub site: String,
    pub date: Option<String>,
}

impl Hit {
    fn heading(&self) -> String {
        let raw = if !self.title.is_empty() {
            &self.title
        } else if !self.site.is_empty() {
            &self.site
        } else {
            &self.url
        };
        one_line(raw, 80)
    }
}

/// 只作为来源展示，下载前还需通过 net::check_url 与实际 DNS 校验。
pub fn good_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.chars().take(2001).count() <= 2000
        && !url.chars().any(|c| is_space(c) || c < ' ')
}

pub fn parse_hits(data: &Value) -> Result<(Vec<Hit>, bool), WebError> {
    let results = data["results"]
        .as_array()
        .ok_or_else(WebError::bad_format)?;
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for item in results {
        let url = string(&item["url"]);
        if !good_url(url) || !seen.insert(url) {
            continue;
        }
        let summary = string(&item["summary"]);
        hits.push(Hit {
            title: one_line(string(&item["title"]), usize::MAX)
                .chars()
                .take(200)
                .collect(),
            url: url.to_owned(),
            summary: if summary.is_empty() {
                string(&item["snippet"])
            } else {
                summary
            }
            .to_owned(),
            site: one_line(string(&item["site_name"]), 60),
            date: item["date"].as_str().map(str::to_owned),
        });
    }
    Ok((hits, !results.is_empty()))
}

pub fn local_date(date: Option<&str>, tz: &str) -> String {
    let Some(raw) = date.map(str::trim) else {
        return String::new();
    };
    let Ok(zone) = tz.parse::<Tz>() else {
        return String::new();
    };
    let time = DateTime::parse_from_rfc3339(raw)
        .map(|t| t.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f").map(|d| d.and_utc())
        })
        .or_else(|_| {
            NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f").map(|d| d.and_utc())
        })
        .or_else(|_| {
            NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                .map(|d| d.and_time(chrono::NaiveTime::MIN).and_utc())
        });
    // 换时区会越界的离谱年份当成没写。
    time.ok()
        .filter(|t| (2..9999).contains(&t.year()))
        .map(|t| t.with_timezone(&zone).date_naive().to_string())
        .unwrap_or_default()
}

pub fn format_hits<'a>(hits: &'a [Hit], max_chars: usize, tz: &str) -> (String, &'a [Hit]) {
    static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*#{1,6}\s[^\n]*\n?").unwrap());
    let mut lines = Vec::new();
    let mut size = 0;
    for h in hits {
        let date = local_date(h.date.as_deref(), tz);
        let about = [h.site.as_str(), &date]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("，");
        let mut block = format!("{}. {}", lines.len() + 1, h.heading());
        if !about.is_empty() {
            block.push_str(&format!("（{about}）"));
        }
        let gist = one_line(
            &HEAD.replace(h.summary.trim(), ""),
            (max_chars / 3).max(200),
        );
        if !gist.is_empty() {
            block.push('\n');
            block.push_str(&gist);
        }
        size += block.chars().count() + 1;
        if !lines.is_empty() && size > max_chars {
            break;
        }
        lines.push(block);
    }
    (lines.join("\n"), &hits[..lines.len()])
}

pub fn parse_tavily_response(data: &Value) -> Result<SearchResult, WebError> {
    if !data.is_object() {
        return Err(WebError::new("响应格式不对"));
    }
    let mut sources = Vec::new();
    let mut lines = Vec::new();
    let answer = string(&data["answer"]).trim();
    if !answer.is_empty() {
        lines.push(answer.to_owned());
    }
    let mut seen = HashSet::new();
    for item in items(&data["results"]) {
        let title = one_line(string(&item["title"]), usize::MAX);
        let content = one_line(string(&item["content"]), usize::MAX)
            .chars()
            .take(400)
            .collect::<String>();
        if !title.is_empty() {
            lines.push(format!("- {title}：{content}"));
        } else if !content.is_empty() {
            lines.push(format!("- {content}"));
        }
        let url = string(&item["url"]);
        if sources.len() < MAX_SOURCES && good_url(url) && seen.insert(url) {
            let name = if title.is_empty() { url } else { &title };
            sources.push((name.chars().take(80).collect(), url.to_owned()));
        }
    }
    if lines.is_empty() {
        return Err(WebError::new("什么都没搜到"));
    }
    Ok(SearchResult {
        summary: lines.join("\n"),
        sources,
        provider: "Tavily".into(),
        ..Default::default()
    })
}

pub fn parse_results(data: &Value) -> Vec<(String, String)> {
    items(&data["results"])
        .filter_map(|v| {
            let url = string(&v["url"]);
            good_url(url).then(|| (url.into(), one_line(string(&v["title"]), 200)))
        })
        .collect()
}

impl<H: Http> Web<'_, H> {
    pub async fn search_hits(
        &self,
        query: &str,
        count: usize,
    ) -> Result<(Vec<Hit>, bool), WebError> {
        let clean = one_line(query, usize::MAX)
            .chars()
            .take(128)
            .collect::<String>();
        let clean = clean.trim();
        if clean.is_empty() {
            return Err(WebError::new("没有要搜的内容"));
        }
        let data = self
            .deepseek(
                "search",
                &json!({"query":clean,"count":count.clamp(1,50)}),
                15.,
            )
            .await?;
        let (hits, charged) = parse_hits(&data)?;
        if charged {
            self.billed();
        }
        Ok((hits, charged))
    }

    pub async fn search(
        &self,
        query: &str,
        max_chars: usize,
        pay: bool,
    ) -> Result<SearchResult, WebError> {
        let mut paid = 0;
        let mut first = None;
        if pay && self.paid_search() {
            match self.search_hits(query, 8).await {
                Err(e) => first = Some(e),
                Ok((hits, billed)) => {
                    paid = u64::from(billed);
                    if !hits.is_empty() {
                        let (summary, used) = format_hits(&hits, max_chars, self.tz);
                        let sources = used
                            .iter()
                            .take(MAX_SOURCES)
                            .map(|h| (h.heading(), h.url.clone()))
                            .collect();
                        return Ok(SearchResult {
                            summary,
                            sources,
                            provider: "DeepSeek".into(),
                            paid,
                            ..Default::default()
                        });
                    }
                    first = Some(WebError::new("什么都没搜到"));
                }
            }
        }
        let prefix = first.as_ref().map(|e| format!("DeepSeek：{e}"));
        if self.free_search() {
            let payload = json!({"query":query,"max_results":MAX_SOURCES,"search_depth":"basic","include_answer":false});
            let result = self
                .tavily("search", payload)
                .await
                .and_then(|v| parse_tavily_response(&v));
            return match result {
                Ok(r) => Ok(SearchResult { paid, ..r }),
                Err(e) => Err(WebError {
                    paid,
                    message: format!(
                        "{}Tavily：{e}",
                        prefix.map(|p| format!("{p}；")).unwrap_or_default()
                    ),
                    transient: e.transient || first.is_some_and(|f| f.transient),
                    ..e
                }),
            };
        }
        Err(WebError {
            message: prefix.unwrap_or_else(|| "没有能用的搜索".into()),
            paid,
            ..first.unwrap_or_default()
        })
    }

    /// 只查询指定域名的候选链接，具体使用方仍需校验结果所属的域名。
    pub async fn links(
        &self,
        query: &str,
        domains: &[&str],
        max_results: usize,
    ) -> Result<Vec<(String, String)>, WebError> {
        let payload = json!({"query":query,"search_depth":"basic","max_results":max_results,"include_domains":domains,"include_answer":false});
        Ok(parse_results(&self.tavily("search", payload).await?))
    }
}
