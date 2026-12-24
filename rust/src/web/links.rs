use super::Web;
use crate::{
    models::{FileText, LinkResult},
    net::{Http, check_url, host_of},
};
use regex::Regex;
use std::sync::LazyLock;
use url::Url;

pub const MAX_LINKS_PER_MESSAGE: usize = 5;
const X_HOSTS: &[&str] = &[
    "x.com",
    "twitter.com",
    "mobile.twitter.com",
    "mobile.x.com",
    "fxtwitter.com",
    "fixupx.com",
    "vxtwitter.com",
    "fixvx.com",
    "twittpr.com",
];
const SKIP: &[&str] = &[
    "discord.com",
    "discordapp.com",
    "discord.gg",
    "discordapp.net",
    "discord.media",
    "tenor.com",
    "giphy.com",
    "klipy.com",
];
const MEDIA: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".avif", ".heic", ".mp4", ".mov",
    ".webm", ".mkv", ".m4v", ".mp3", ".m4a", ".wav", ".ogg", ".flac", ".zip", ".rar", ".7z", ".gz",
    ".exe", ".apk", ".dmg", ".iso",
];

pub fn find_urls(text: &str, limit: usize) -> Vec<String> {
    static URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)https?://[^\s<>"'\x60|。，、；：！？「」『』（）【】《》…]+"#).unwrap()
    });
    let mut out = vec![];
    if limit == 0 {
        return out;
    }
    for found in URL.find_iter(text) {
        let mut s = found.as_str();
        let mut extra = s
            .matches(')')
            .count()
            .saturating_sub(s.matches('(').count());
        while let Some(c) = s.chars().next_back() {
            if c == ')' && extra > 0 {
                extra -= 1;
            } else if !".,;:!?]}>'\"。，、；：！？）】」』》…".contains(c) {
                break;
            }
            s = &s[..s.len() - c.len_utf8()];
        }
        if s.chars().take(11).count() > 10 && !out.iter().any(|v| v == s) {
            out.push(s.to_owned());
        }
        if out.len() >= limit {
            break;
        }
    }
    out
}

pub fn site_name(url: &str) -> String {
    let host = host_of(url);
    host.strip_prefix("www.").unwrap_or(&host).to_owned()
}

pub fn tweet_id(url: &str) -> Option<String> {
    static STATUS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^/(?:[^/]+|i(?:/web)?)/status(?:es)?/([0-9]{2,20})(?:/|$)").unwrap()
    });
    if !X_HOSTS.contains(&site_name(url).as_str()) {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    Some(STATUS.captures(parsed.path())?[1].to_owned())
}

fn belongs(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

pub fn openable(url: &str) -> bool {
    static VIDEO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("^/(?:[a-z]{2}(?:-[a-z]{2,4})?/)?video/").unwrap());
    if check_url(url, None).is_err() {
        return false;
    }
    let host = site_name(url);
    if X_HOSTS.contains(&host.as_str()) {
        return tweet_id(url).is_some();
    }
    if SKIP.iter().any(|d| belongs(&host, d)) || matches!(host.as_str(), "b23.tv" | "bili2233.cn") {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    if belongs(&host, "bilibili.com") && VIDEO.is_match(&path) {
        return false;
    }
    !MEDIA.iter().any(|ext| path.ends_with(ext))
}

pub(super) fn error(message: &str, transient: bool, paid: u64) -> LinkResult {
    LinkResult {
        result: FileText {
            error: message.into(),
            transient,
            ..Default::default()
        },
        paid,
        ..Default::default()
    }
}

impl<H: Http> Web<'_, H> {
    pub fn mode(&self) -> &'static str {
        if self.paid_search() || self.free_search() {
            "all"
        } else {
            "x"
        }
    }

    pub fn readable(&self, url: &str) -> bool {
        openable(url) && (self.mode() == "all" || tweet_id(url).is_some())
    }

    pub fn paid_fetch(&self, url: &str) -> bool {
        self.paid_search() && tweet_id(url).is_none()
    }

    pub async fn read(
        &self,
        url: &str,
        max_chars: usize,
        image_side: Option<usize>,
        pay: bool,
    ) -> LinkResult {
        if !self.readable(url) {
            return error("这个链接打不开，只能看 Discord 的预览", false, 0);
        }
        if let Some(id) = tweet_id(url) {
            self.tweet(&id, max_chars, image_side).await
        } else {
            self.page(url, max_chars, pay).await
        }
    }
}
