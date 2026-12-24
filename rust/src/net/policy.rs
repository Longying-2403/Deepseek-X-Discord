//! 检查原始地址及 URL 解析器最终使用的主机。域名还会在连接器的 DNS 解析阶段复查。
use super::FetchError;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::{Host, Url};

const LOCAL_SUFFIXES: &[&str] = &[
    ".local",
    ".localhost",
    ".localdomain",
    ".internal",
    ".intranet",
    ".lan",
    ".home",
    ".corp",
    ".private",
    ".test",
    ".invalid",
    ".example",
    ".arpa",
];

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !matches!(
            (a, b, c),
            (0 | 224.., _, _)              // 本网络、组播、保留地址及广播地址
            | (100, 64..=127, _)           // 运营商共享地址
            | (192, 0, 0)                  // IETF 协议分配
            | (192, 88, 99)                // 已弃用的中继
            | (198, 18..=19, _) // 基准测试
        )
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return public_v4(mapped);
    }
    match ip.segments() {
        // 标准 NAT64 和 6to4 还需核对其中的 IPv4。
        [0x64, 0xff9b, 0, 0, 0, 0, a, b] | [0x2002, a, b, ..] => {
            public_v4(Ipv4Addr::from((u32::from(a) << 16) | u32::from(b)))
        }
        // 特殊用途、Teredo、文档示例及非全球单播。
        [0x2001, 0..=0x01ff | 0xdb8, ..] | [0x3fff, 0..=0xfff, ..] => false,
        [0x2000..=0x3fff, ..] => true,
        _ => false,
    }
}

pub fn address_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

/// 此函数仅提取名称，不能代替 check_url 或带解析检查的下载接口。
pub fn host_of(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| {
            u.host().map(|h| match h {
                Host::Ipv6(v) => v.to_string(),
                other => other.to_string(),
            })
        })
        .unwrap_or_default()
}

fn allowed(host: &str, rule: &str) -> bool {
    let rule = rule.trim_end_matches('.').to_ascii_lowercase();
    !rule.is_empty() && (host == rule || host.strip_suffix(&rule).is_some_and(|p| p.ends_with('.')))
}

/// 规范化前先检查原始 authority。URL 库会接受空凭据和非标准数字地址并悄悄将其改写。
fn raw_host(raw: &str) -> Result<&str, FetchError> {
    let invalid = || FetchError::reject("网址格式不对");
    if raw.contains('\\') || raw.chars().any(char::is_control) || raw.trim() != raw {
        return Err(invalid());
    }
    let (_, tail) = raw.split_once("://").ok_or_else(invalid)?;
    let authority = tail.split(['/', '?', '#']).next().ok_or_else(invalid)?;
    if authority.contains('@') {
        return Err(FetchError::reject("网址里带了用户名密码"));
    }
    if authority.is_empty() || authority.contains('%') || authority.chars().any(char::is_whitespace)
    {
        return Err(invalid());
    }
    if authority.starts_with('[') {
        return authority
            .split_once(']')
            .map(|(s, _)| &s[1..])
            .ok_or_else(invalid);
    }
    Ok(authority
        .split(':')
        .next()
        .ok_or_else(invalid)?
        .trim_end_matches('.'))
}

pub(super) fn parsed(raw: &str, allowed_hosts: Option<&[&str]>) -> Result<Url, FetchError> {
    let original = raw_host(raw)?;
    let mut url = Url::parse(raw).map_err(|_| FetchError::reject("网址格式不对"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(FetchError::reject("只支持 http / https"));
    }
    if !matches!(url.port_or_known_default(), Some(80 | 443)) {
        return Err(FetchError::reject("只连默认端口"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchError::reject("网址里带了用户名密码"));
    }
    let host = url.host().ok_or_else(|| FetchError::reject("没有主机名"))?;
    let name = url.host_str().unwrap_or_default().trim_end_matches('.');
    if allowed_hosts.is_some_and(|items| !items.iter().any(|domain| allowed(name, domain))) {
        return Err(FetchError::reject("不在允许的网站里"));
    }
    let public = match host {
        Host::Ipv4(ip) => {
            if original.parse::<Ipv4Addr>() != Ok(ip) {
                return Err(FetchError::reject("不标准的 IP 写法"));
            }
            public_v4(ip)
        }
        Host::Ipv6(ip) => public_v6(ip),
        Host::Domain(_) => {
            if !name.contains('.')
                || name.split('.').any(str::is_empty)
                || LOCAL_SUFFIXES.iter().any(|s| name.ends_with(s))
            {
                return Err(FetchError::reject("内网主机名"));
            }
            let last = name.rsplit('.').next().unwrap_or_default();
            if last.bytes().all(|b| b.is_ascii_digit())
                || last
                    .strip_prefix("0x")
                    .is_some_and(|n| n.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(FetchError::reject("不标准的 IP 写法"));
            }
            true
        }
    };
    if !public {
        return Err(FetchError::reject("内网地址"));
    }
    url.set_fragment(None);
    Ok(url)
}

pub fn check_url(url: &str, allowed_hosts: Option<&[&str]>) -> Result<(), FetchError> {
    parsed(url, allowed_hosts).map(drop)
}

/// 只有相对路径才让 URL 库补全；绝对、协议相对的跳转目标重新经过原始校验。
pub(super) fn next(
    current: &Url,
    location: &str,
    allowed_hosts: Option<&[&str]>,
) -> Result<Url, FetchError> {
    if location.is_empty()
        || location.trim() != location
        || location.contains('\\')
        || location.chars().any(char::is_control)
    {
        return Err(FetchError::reject("跳转地址无效"));
    }
    if location.starts_with("//") {
        return parsed(&format!("{}:{location}", current.scheme()), allowed_hosts);
    }
    if location
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|v| v.contains(':'))
    {
        return parsed(location, allowed_hosts);
    }
    let url = current
        .join(location)
        .map_err(|_| FetchError::reject("跳转地址无效"))?;
    parsed(url.as_str(), allowed_hosts)
}
