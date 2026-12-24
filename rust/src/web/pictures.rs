use super::{Web, WebError, good_url, items, string};
use crate::{
    models::Picture,
    net::{Http, check_url, host_of},
    textutil::one_line,
};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::atomic::Ordering};

pub(super) fn unsupported_safe_search(data: &Value) -> bool {
    static SAFE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new("(?i)safe[\\s_-]?search").unwrap());
    let detail = data
        .get("detail")
        .or_else(|| data.get("error"))
        .or_else(|| data.get("message"))
        .unwrap_or(data);
    let field = detail
        .get("error")
        .or_else(|| detail.get("message"))
        .unwrap_or(detail);
    if let Some(message) = field.as_str() {
        SAFE.is_match(&one_line(message, 200))
    } else {
        // JSON 校验错误有时以数组返回，字段名出现在 loc 里。
        SAFE.is_match(&one_line(&field.to_string(), 200))
    }
}

pub fn parse_images(data: &Value) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let extras = items(&data["results"]).flat_map(|r| items(&r["images"]));
    items(&data["images"])
        .chain(extras)
        .filter_map(|item| {
            let url = item.as_str().or_else(|| item["url"].as_str())?;
            if !good_url(url)
                || url
                    .split(['?', '#'])
                    .next()?
                    .to_ascii_lowercase()
                    .ends_with(".svg")
                || !seen.insert(url)
            {
                return None;
            }
            Some((url.to_owned(), one_line(string(&item["description"]), 160)))
        })
        .take(12)
        .collect()
}

impl<H: Http> Web<'_, H> {
    pub async fn image_urls(&self, query: &str) -> Result<Vec<(String, String)>, WebError> {
        let mut payload = json!({"query":query,"search_depth":"basic","max_results":5,"include_images":true,
            "include_image_descriptions":true,"include_answer":false});
        if self.safe.load(Ordering::Relaxed) {
            payload["safe_search"] = true.into();
        }
        let data = self.tavily("search", payload).await?;
        Ok(parse_images(&data))
    }

    async fn picture(
        &self,
        item: Option<&(String, String)>,
        max_bytes: usize,
        side: usize,
    ) -> Option<Picture> {
        let (url, description) = item?;
        let parser = self.parser?;
        check_url(url, None).ok()?;
        let (data, _) = self.http.fetch(url, max_bytes, None).await.ok()?;
        let mut picture = parser.picture_bytes(data, max_bytes, side).await?;
        picture.host = host_of(url);
        picture.description = one_line(description, 120);
        Some(picture)
    }

    pub async fn find(
        &self,
        query: &str,
        keep: usize,
        max_bytes: usize,
        view_side: usize,
    ) -> Result<Vec<Picture>, WebError> {
        if self.parser.is_none() {
            return Err(WebError::new("未配置图片解析器"));
        }
        let keep = keep.clamp(1, 12);
        let mut items = self.image_urls(query).await?;
        items.truncate(keep * 2);
        let mut out = Vec::<Picture>::new();
        // 固定并发上限；模型只看到解析子进程审核过的静态候选图。
        for batch in items.chunks(2) {
            let (a, b) = tokio::join!(
                self.picture(batch.first(), max_bytes, view_side),
                self.picture(batch.get(1), max_bytes, view_side)
            );
            for pic in [a, b].into_iter().flatten() {
                if out.iter().all(|old| pic.data != old.data) {
                    out.push(pic);
                    if out.len() == keep {
                        return Ok(out);
                    }
                }
            }
        }
        Ok(out)
    }
}
