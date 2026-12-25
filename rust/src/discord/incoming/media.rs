use super::{id, items, name, number};
use crate::{
    files::MAX_RAW_BYTES,
    models::{
        AttachmentFetch, FileAttachment, ImageAttachment, ImageKind, IncomingMessage, LinkRef,
    },
    net::{Http, HttpClient, check_url},
    textutil::{clean_custom_emoji, is_space, one_line},
    web::{MAX_LINKS_PER_MESSAGE, find_urls, openable, tweet_id},
};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
};

const CDN: &[&str] = &[
    "discordapp.net",
    "discordapp.com",
    "discord.com",
    "discord.media",
];
const MAX_PREVIEWS: usize = 2;

fn media_url(v: &Value) -> Option<&str> {
    name(v).filter(|url| url.starts_with("https://") && check_url(url, Some(CDN)).is_ok())
}

/// 保留签名链接在下载闭包内。只对已经通过校验的 CDN 地址创建入口，实际连接也逐跳检查。
fn fetcher(http: &HttpClient, url: &str, size: u64) -> Option<AttachmentFetch> {
    let cap = if size == 0 {
        MAX_RAW_BYTES
    } else {
        usize::try_from(size).ok().filter(|&n| n <= MAX_RAW_BYTES)?
    };
    let url = url.to_owned();
    let http = http.clone();
    Some(Arc::new(move || {
        let url = url.clone();
        let http = http.clone();
        Box::pin(async move {
            let (bytes, _) = http.patient().fetch(&url, cap, Some(CDN)).await?;
            Ok(bytes)
        })
    }))
}

fn attachment(m: &mut IncomingMessage, att: &Value, http: &HttpClient) {
    let Some(filename) = name(&att["filename"]) else {
        return;
    };
    let size = number(&att["size"]).unwrap_or(0);
    let content_type = att["content_type"]
        .as_str()
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let lower = filename.to_ascii_lowercase();
    let image = matches!(
        content_type.as_deref(),
        Some("image/png" | "image/jpeg" | "image/gif" | "image/webp")
    ) || [".png", ".jpg", ".jpeg", ".gif", ".webp"]
        .iter()
        .any(|ext| lower.ends_with(ext));
    let fetch = media_url(&att["url"])
        .or_else(|| media_url(&att["proxy_url"]))
        .and_then(|url| fetcher(http, url, size));
    let file = FileAttachment {
        id: id(&att["id"]),
        filename: filename.to_owned(),
        content_type,
        size,
        fetch,
    };
    if image {
        m.images.push(ImageAttachment {
            file,
            kind: ImageKind::Image,
        });
    } else {
        m.files.push(file);
    }
}

fn embed_image(embed: &Value) -> Option<&str> {
    [&embed["thumbnail"], &embed["image"]]
        .into_iter()
        .find_map(|obj| media_url(&obj["proxy_url"]).or_else(|| media_url(&obj["url"])))
}

fn preview(m: &mut IncomingMessage, url: &str, kind: ImageKind, http: &HttpClient) {
    // URL 查询参数可能带签名，不属于文件名。
    let filename = url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .chars()
        .take(60)
        .collect();
    m.images.push(ImageAttachment {
        kind,
        file: FileAttachment {
            filename,
            fetch: fetcher(http, url, 0),
            ..Default::default()
        },
    });
}

fn link_key(url: &str) -> String {
    tweet_id(url).map_or_else(|| url.to_owned(), |tid| format!("tweet:{tid}"))
}

fn clean(v: &Value) -> Option<String> {
    let text = clean_custom_emoji(name(v)?);
    let text = text.trim_matches(is_space);
    (!text.is_empty()).then(|| text.to_owned())
}

fn embeds(m: &mut IncomingMessage, data: &Value, raw: &str, inner: &str, http: &HttpClient) {
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https?://\S+").unwrap());
    let embeds = items(&data["embeds"]);
    m.awaiting_embeds = embeds.is_empty() && URL.is_match(raw);
    let urls = find_urls(&format!("{raw} {inner}"), MAX_LINKS_PER_MESSAGE);
    let in_text: HashSet<_> = urls.iter().map(|url| link_key(url)).collect();
    let mut previews = HashMap::new();
    let mut pictured = HashSet::new();
    let mut noted = HashSet::new();
    let mut notes = Vec::new();
    for embed in embeds {
        let kind = embed["type"].as_str().unwrap_or_default();
        let link = name(&embed["url"]);
        if matches!(kind, "gifv" | "image") {
            if let Some(url) = embed_image(embed) {
                let is_gif = kind == "gifv"
                    || url
                        .split('?')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .ends_with(".gif");
                preview(
                    m,
                    url,
                    if is_gif {
                        ImageKind::Gif
                    } else {
                        ImageKind::Image
                    },
                    http,
                );
                if let Some(link) = link {
                    m.text = m.text.replace(link, "").trim_matches(is_space).to_owned();
                }
            }
            continue;
        }
        let title = clean(&embed["title"]).or_else(|| clean(&embed["author"]["name"]));
        let site = clean(&embed["provider"]["name"]).or_else(|| clean(&embed["footer"]["text"]));
        let description = clean(&embed["description"]);
        let key = link.map(link_key).unwrap_or_else(|| {
            title
                .as_ref()
                .or(description.as_ref())
                .cloned()
                .unwrap_or_default()
        });
        if (title.is_some() || description.is_some()) && noted.insert(key.clone()) {
            let label = if kind == "rich" && !in_text.contains(&key) {
                "卡片"
            } else {
                "链接预览"
            };
            let head = [site.as_deref(), title.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" - ");
            let mut note = if head.is_empty() {
                format!("[{label}]")
            } else {
                format!("[{label}: {}]", one_line(&head, 80))
            };
            if let Some(desc) = description {
                note.push(' ');
                note.push_str(&one_line(&desc, 300));
            }
            notes.push(note);
        }
        if link.is_some() {
            previews.entry(key.clone()).or_insert((title, site));
        }
        if pictured.len() < MAX_PREVIEWS
            && let Some(url) = embed_image(embed)
            && pictured.insert(key)
        {
            preview(m, url, ImageKind::Preview, http);
        }
    }
    if !notes.is_empty() {
        m.text = format!("{} {}", m.text, notes.join(" "))
            .trim_matches(is_space)
            .to_owned();
    }
    for url in urls.into_iter().filter(|url| openable(url)) {
        let key = link_key(&url);
        let (title, site) = previews.get(&key).cloned().unwrap_or_default();
        m.links.push(LinkRef {
            url,
            title,
            site,
            preview_image: pictured.contains(&key),
        });
    }
}

pub(super) fn append(
    m: &mut IncomingMessage,
    data: &Value,
    raw: &str,
    inner: &str,
    http: &HttpClient,
) {
    for att in items(&data["attachments"]) {
        attachment(m, att, http);
    }
    embeds(m, data, raw, inner, http);
    for sticker in items(&data["sticker_items"]) {
        let Some(name) = name(&sticker["name"]) else {
            continue;
        };
        m.stickers.push(name.to_owned());
        let Some(sid) = id(&sticker["id"]) else {
            continue;
        };
        let url = match number(&sticker["format_type"]) {
            Some(1 | 2) => format!("https://cdn.discordapp.com/stickers/{sid}.png"),
            Some(4) => format!("https://media.discordapp.net/stickers/{sid}.gif"),
            _ => continue,
        };
        m.images.push(ImageAttachment {
            kind: ImageKind::Sticker,
            file: FileAttachment {
                filename: name.to_owned(),
                fetch: fetcher(http, &url, 0),
                ..Default::default()
            },
        });
    }
}
