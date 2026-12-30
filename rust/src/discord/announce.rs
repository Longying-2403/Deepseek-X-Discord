//! 更新公告只使用主人确认的正文。私信预览只列人数，发送结果不会记录收件人名单。
use super::{
    delivery::{open_dm, text_body},
    pages,
    rest::Api,
    ui,
};
use crate::{
    engine::Engine,
    settings::Context,
    store::Store,
    textutil::{is_space, one_line},
};
use rusqlite::{Error, OptionalExtension, Result};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

pub const MAX_TITLE_CHARS: usize = 80;
pub const MAX_CHARS: usize = 1700;
pub(super) const DM_DAYS: f64 = 30.;
const GAP: Duration = Duration::from_millis(1500);
const FOOT: &str = "-# 不想再收到更新公告：打开 `/ds`，把「更新公告」关掉";
/// 这一版改了什么，说给用的人听。主人点「发公告」时框里先填好这些，发之前照样能改。
/// server 只和服务器有关，dm 只和私信有关，both 两边都有关。
const NOTES: &[(&str, &str)] = &[
    (
        "both",
        concat!(
            "我的指令变少了，打开就是面板，点按钮、选选单就能改。",
            "`/ds` 里是你自己的设置：人设卡、私信、提醒。"
        ),
    ),
    (
        "server",
        concat!(
            "点歌用 `/ds-music`：填歌名就点一首，什么都不填会打开播放面板，",
            "和我在同一个语音频道的人都能暂停、切歌、删歌。管理员的设置都在 `/dsadmin`。"
        ),
    ),
    (
        "both",
        concat!(
            "`/ds-rp`、`/ds-dm` 和那些要填一串参数的旧指令都没有了。",
            "还看得到的话，按 Ctrl+R 刷新 Discord，手机上把 App 完全关掉再打开。"
        ),
    ),
    (
        "server",
        "服务器自己的表情，我现在看得懂画的是什么了，也会自己挑着用。",
    ),
    (
        "both",
        "你在消息下面点的反应，我也看得到了。话多的时候，不会再少掉结尾。",
    ),
];

pub fn default_title() -> String {
    format!("更新公告 · v{}", crate::VERSION)
}
pub fn draft(scope: &str) -> String {
    NOTES
        .iter()
        .filter(|(s, _)| scope == "all" || *s == "both" || *s == scope)
        .map(|(_, text)| format!("- {text}"))
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(MAX_CHARS)
        .collect()
}

/// 写公告、发公告的每一页，都换在主人面板原来的那条消息上。
pub(super) fn page(text: &str, more: Vec<Value>, buttons: Vec<Value>) -> Vec<Value> {
    let mut row = vec![pages::back("p8owner:all:")];
    row.extend(buttons);
    let mut blocks = vec![pages::head("发公告", "", ""), ui::text(text)];
    blocks.extend(more);
    blocks.push(ui::row(row));
    blocks
}

fn clean_title(raw: &str) -> String {
    let title = one_line(raw, usize::MAX);
    if title.is_empty() {
        default_title()
    } else {
        title.chars().take(MAX_TITLE_CHARS).collect()
    }
}
fn clean_body(text: &str) -> String {
    text.trim_matches(is_space)
        .chars()
        .take(MAX_CHARS)
        .collect()
}
pub fn compose(title: &str, body: &str, dm: bool) -> String {
    let mut content = format!("📢 **{}**\n{}", clean_title(title), clean_body(body));
    if dm {
        content.push('\n');
        content.push_str(FOOT);
    }
    content
}

#[derive(PartialEq, Eq, Clone)]
struct Recipient {
    user: i64,
    guild: i64,
    channel: i64,
    default_enabled: bool,
}

impl Recipient {
    fn eligible(&self, db: &Store) -> Result<bool> {
        if db.announce_off(self.user)?
            || db.dm_home(self.user)? != Some((self.guild, Some(self.channel)))
        {
            return Ok(false);
        }
        // 多人发送时设置可能已更改。优先使用服务器设置，全局设置次之。
        let current: Option<String> = db
            .connection()
            .query_row(
                "SELECT value FROM overrides WHERE key='dm' AND ((scope='guild' AND scope_id=?)
              OR (scope='global' AND scope_id=0)) ORDER BY scope='guild' DESC LIMIT 1",
                [self.guild],
                |row| row.get(0),
            )
            .optional()?;
        Ok(current
            .as_deref()
            .map_or(self.default_enabled, |v| v == "true"))
    }
}

#[derive(PartialEq, Eq, Clone)]
pub struct Plan {
    scope: String,
    channels: Vec<(i64, i64, String)>,
    unset: Vec<String>,
    gone: Vec<String>,
    people: Vec<Recipient>,
    refused: usize,
    stale: usize,
    closed: usize,
}

// 保留完整频道引用。为私信人数、跳过原因和确认提示留足空间。
fn names<'a>(mut labels: impl ExactSizeIterator<Item = &'a str>, mut room: usize) -> String {
    let mut shown = Vec::new();
    while let Some(label) = labels.next() {
        let cost = label.encode_utf16().count() + 1;
        if cost > room {
            return format!("{}，另有 {} 个", shown.join("、"), labels.len() + 1);
        }
        room -= cost;
        shown.push(label);
    }
    shown.join("、")
}

impl Plan {
    pub fn new(
        scope: &str,
        db: &Store,
        engine: &Engine<'_>,
        guilds: &BTreeMap<u64, Value>,
        now: f64,
    ) -> Result<Self> {
        if !matches!(scope, "server" | "dm" | "all") || !now.is_finite() {
            return Err(Error::InvalidQuery);
        }
        let mut plan = Self {
            scope: scope.to_owned(),
            channels: vec![],
            unset: vec![],
            gone: vec![],
            people: vec![],
            refused: 0,
            stale: 0,
            closed: 0,
        };
        if scope != "dm" {
            let chosen = db.announce_channels()?;
            for (&gid, guild) in guilds {
                if guild["unavailable"] == true {
                    continue;
                }
                let label = guild["name"]
                    .as_str()
                    .map_or_else(|| gid.to_string(), |n| one_line(n, 80));
                let label = format!("「{}」", label.replace('@', "＠").replace('<', "＜"));
                let channels = guild["channels"].as_array();
                let guild = i64::try_from(gid).map_err(|_| Error::InvalidQuery)?;
                let Some(&cid) = chosen.get(&guild) else {
                    plan.unset.push(label);
                    continue;
                };
                // 删除频道时引擎会保留其名称，不能只依赖历史位置判断它还存在。
                if cid <= 0
                    || !channels.is_some_and(|list| {
                        list.iter().any(|ch| {
                            super::id(&ch["id"]) == Some(cid as u64)
                                && matches!(ch["type"].as_u64(), Some(0 | 5))
                                && (ch["guild_id"].is_null()
                                    || super::id(&ch["guild_id"]) == Some(gid))
                        })
                    })
                    || !engine
                        .places
                        .get(&(cid as u64))
                        .is_some_and(|(p, _)| p.guild_id == gid && !p.dm)
                {
                    plan.gone.push(label);
                } else {
                    plan.channels
                        .push((guild, cid, format!("{label} <#{cid}>")));
                }
            }
        }
        if scope != "server" {
            for (user, guild, channel, at) in db.dm_people()? {
                let gid = guild as u64;
                let context = Context {
                    guild_id: Some(gid),
                    ..Default::default()
                };
                if db.announce_off(user)? {
                    plan.refused += 1
                } else if !at.is_finite() || at < now - DM_DAYS * 86400. {
                    plan.stale += 1
                } else if user <= 0
                    || guild <= 0
                    || channel <= 0
                    || guilds.get(&gid).is_none_or(|g| g["unavailable"] == true)
                    || engine.settings.get("dm", context).and_then(Value::as_bool) != Some(true)
                {
                    plan.closed += 1;
                } else {
                    plan.people.push(Recipient {
                        user,
                        guild,
                        channel,
                        default_enabled: engine.settings.origin("dm", context).is_none(),
                    });
                }
            }
        }
        Ok(plan)
    }

    /// 独立测试实例的频道白名单同样约束预览、确认和最终发送。
    pub fn restrict(&mut self, channels: &[u64], direct_messages: bool) {
        if !channels.is_empty() {
            self.channels
                .retain(|(_, cid, _)| channels.contains(&(*cid as u64)));
            self.unset.clear();
            self.gone.clear();
        }
        if !direct_messages {
            self.people.clear();
            self.refused = 0;
            self.stale = 0;
            self.closed = 0;
        }
    }

    pub fn empty(&self) -> bool {
        self.channels.is_empty() && self.people.is_empty()
    }

    fn skipped_servers(&self, lines: &mut Vec<String>) {
        for (why, servers) in [
            ("未设公告频道", &self.unset),
            ("公告频道已失效", &self.gone),
        ] {
            if !servers.is_empty() {
                let list = names(servers.iter().map(String::as_str), 240);
                lines.push(format!("{why}，跳过 {list}"))
            }
        }
    }

    pub fn preview(&self) -> String {
        let mut lines = Vec::new();
        if self.scope != "dm" {
            if self.channels.is_empty() {
                lines.push("没有可用的服务器公告频道。".to_owned())
            } else {
                let labels = self.channels.iter().map(|(_, _, label)| label.as_str());
                lines.push(format!(
                    "将发到 {} 个公告频道（{}）",
                    self.channels.len(),
                    names(labels, 520)
                ));
            }
            self.skipped_servers(&mut lines);
        }
        if self.scope != "server" {
            lines.push(format!(
                "将私信 {} 人（最近 {DM_DAYS} 天私信过它、没拒收的）",
                self.people.len()
            ));
            let mut reasons = Vec::new();
            if self.refused > 0 {
                reasons.push(format!("{} 人拒收", self.refused))
            }
            if self.stale > 0 {
                reasons.push(format!("{} 人超过 {DM_DAYS} 天没私信", self.stale))
            }
            if self.closed > 0 {
                reasons.push(format!("{} 人的私信现在用不了", self.closed))
            }
            if !reasons.is_empty() {
                lines.push(format!("跳过了{}", reasons.join("，")))
            }
        }
        lines.join("\n")
    }

    /// 调用方验证发起人并重新比对预览后才能进入。每次只发一条，不重试结果不明的请求。
    pub async fn send(
        &self,
        title: &str,
        body: &str,
        db: &Store,
        api: &impl Api,
        now: f64,
    ) -> Result<String> {
        self.send_until(title, body, db, api, now, || false).await
    }

    pub(super) async fn send_until(
        &self,
        title: &str,
        body: &str,
        db: &Store,
        api: &impl Api,
        now: f64,
        stopping: impl Fn() -> bool,
    ) -> Result<String> {
        let title = clean_title(title);
        let body = clean_body(body);
        if self.empty() || body.is_empty() {
            return Ok("没有正文或有效收件人，未发送。".to_owned());
        }
        let public = compose(&title, &body, false);
        let private = compose(&title, &body, true);
        let note = format!(
            "（程序刚才替 bot 主人在这里发了一条更新公告，不是你写的，原文：{}。有人问起就照这个答，没人问不用提。）",
            one_line(&public, 1500)
        );
        let mut sent = 0;
        let mut dms = 0;
        let mut failed = vec![];
        let mut dm_failed = 0;
        let mut skipped = 0;
        let mut last = None;
        for (guild, cid, label) in &self.channels {
            if stopping() {
                break;
            }
            wait(last).await;
            if stopping() {
                break;
            }
            if db.announce_channel(*guild)? != Some(*cid) {
                skipped += 1;
                continue;
            }
            if post(api, *cid, &public).await {
                sent += 1;
                db.add_channel_note(*cid, &note, now)?;
            } else {
                failed.push(label.as_str())
            }
            last = Some(tokio::time::Instant::now());
        }
        for person in &self.people {
            if stopping() {
                break;
            }
            wait(last).await;
            if stopping() {
                break;
            }
            if !person.eligible(db)? {
                skipped += 1;
                continue;
            }
            // 私信归属会跨重启保存，仍有旧记录并不表示用户还在该服务器。
            let member =
                super::state::State::lookup(api, person.guild as u64, person.user as u64).await;
            if stopping() {
                break;
            }
            if member != Some(true) || !person.eligible(db)? {
                skipped += 1;
                continue;
            }
            let channel = open_dm(api, person.user as u64).await;
            if stopping() {
                break;
            }
            if !person.eligible(db)? {
                skipped += 1;
                continue;
            }
            if channel == Ok(person.channel as u64) && post(api, person.channel, &private).await {
                dms += 1;
                if db.dm_home(person.user)? == Some((person.guild, Some(person.channel))) {
                    db.add_channel_note(person.channel, &note, now)?;
                }
            } else {
                dm_failed += 1
            }
            last = Some(tokio::time::Instant::now());
        }
        db.add_announcement(
            now,
            &self.scope,
            &title,
            &body,
            (sent, dms, failed.len() + dm_failed),
        )?;
        let mut report = vec!["📢 发完了。".to_owned()];
        if self.scope != "dm" {
            report.push(format!("发到了 {sent} 个公告频道"))
        }
        if !failed.is_empty() {
            report.push(format!(
                "{} 个频道未确认成功（请检查发言权限）{}",
                failed.len(),
                names(failed.into_iter(), 520)
            ))
        }
        self.skipped_servers(&mut report);
        if self.scope != "server" {
            report.push(format!("私信发出去 {dms} 人，未确认成功 {dm_failed} 人"));
        }
        if skipped > 0 {
            report.push(format!("设置或收件范围已改变，跳过 {skipped} 个目标。"))
        }
        Ok(report.join("\n"))
    }
}

async fn wait(last: Option<tokio::time::Instant>) {
    if let Some(at) = last {
        tokio::time::sleep_until(at + GAP).await
    }
}

async fn post(api: &impl Api, cid: i64, content: &str) -> bool {
    let body = text_body(cid as u64, content, None, false, &[]);
    api.call("POST", &format!("/channels/{cid}/messages"), Some(body))
        .await
        .is_ok_and(|sent| super::id(&sent["id"]).is_some())
}
