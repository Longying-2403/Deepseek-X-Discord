//! 普通主动接话只看还在缓冲区的真人消息。频道冒泡和主动私信另有独立的授权、计时与每日上限。
//! 时间和随机分位由调用方传入，离线回放不需要睡眠。

mod topics;

use crate::{
    actions::Action,
    config::{AppConfig, BUBBLE_LEVELS, Interval, REACH_LEVELS, check_range, level_of},
    models::IncomingMessage,
    prompts::{BUBBLE_GREET, BUBBLE_NOTE, REACH_FREE, REACH_NOTE, format_prompt},
    render::{local_time, neutralize},
    settings::{Scope, Settings, View},
    store::Store,
    textutil::one_line,
};
use chrono::{DateTime, Days, TimeZone, Timelike};
use chrono_tz::Tz;
use rusqlite::{Error, OptionalExtension, Result};
use serde_json::Value;
use std::collections::BTreeSet;

pub use topics::{SearchPlan, parse_topics};

pub const FRESH_SECONDS: f64 = 300.;
const FOLLOW_IDLE: f64 = 300.;
const FOLLOW_SETTLE: f64 = 5.;
const FOLLOW_MAX_WAIT: f64 = 30.;
const FOLLOW_PASSES: usize = 3;
const REACH_FAIL_LIMIT: usize = 2;
const SEND_FAIL_LIMIT: usize = 3;
const SEND_FAIL_BACKOFF: f64 = 1800.;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Mention,
    Proactive,
    Bubble,
}

#[derive(Clone, Copy)]
struct Profile {
    interval: Interval,
    strikes: i64,
    start: Option<i64>,
    end: Option<i64>,
    dm_user: Option<i64>,
}

impl Profile {
    fn in_hours(self, hour: i64) -> bool {
        match (self.start, self.end) {
            (Some(start), Some(end)) if start < end => (start..end).contains(&hour),
            (Some(start), Some(end)) if start > end => hour >= start || hour < end,
            _ => true,
        }
    }

    fn next_open(self, local: DateTime<Tz>, roll: f64) -> Result<f64> {
        let hour = u32::try_from(self.start.unwrap_or(0)).map_err(|_| Error::InvalidQuery)?;
        let date = if local.hour() >= hour {
            local
                .date_naive()
                .checked_add_days(Days::new(1))
                .ok_or(Error::InvalidQuery)?
        } else {
            local.date_naive()
        };
        let start = date.and_hms_opt(hour, 0, 0).ok_or(Error::InvalidQuery)?;
        // 夏令时跳过了这个整点时，沿用切换前的偏移。重复的整点取第一次。
        let timestamp = match local.timezone().from_local_datetime(&start).earliest() {
            Some(t) => t.timestamp(),
            None => start
                .and_local_timezone(local.fixed_offset().timezone())
                .single()
                .ok_or(Error::InvalidQuery)?
                .timestamp(),
        };
        Ok(timestamp as f64 + 3600. * percentile(roll))
    }
}

/// 每次判断重新取设置，频道与私信的冒泡授权互不继承。
pub struct Policy<'a> {
    store: &'a Store,
    cfg: &'a AppConfig,
    channel: i64,
    private: bool,
    live: bool,
    proactive: bool,
    follow: bool,
    check_minutes: usize,
    quiet_seconds: f64,
    max_wait_seconds: f64,
    dm_limit: f64,
    daily_search_limit: u64,
    profile: Option<Profile>,
}

fn percentile(roll: f64) -> f64 {
    if roll.is_finite() {
        roll.clamp(0., 1.)
    } else {
        0.
    }
}

fn index(roll: f64, count: usize) -> usize {
    ((percentile(roll) * count as f64) as usize).min(count.saturating_sub(1))
}

/// 即使重启以来无人说话，显式启用的频道和已绑定频道的主动私信也要重新计时。
pub fn wake_channels<S>(store: &Store, settings: &Settings<S>) -> Result<Vec<i64>> {
    let mut channels: BTreeSet<i64> = store.dm_reach_channels()?.into_keys().collect();
    for (id, value) in settings.scoped("channel", "bubble") {
        if matches!(level_of(value), Ok("low" | "mid" | "high")) {
            channels.insert(id.try_into().map_err(|_| Error::InvalidQuery)?);
        }
    }
    Ok(channels.into_iter().collect())
}

impl<'a> Policy<'a> {
    pub fn new<S>(
        store: &'a Store,
        cfg: &'a AppConfig,
        view: &View<'_, S>,
        channel: i64,
        private: bool,
    ) -> Result<Self> {
        let flag = |key| view.get(key).and_then(Value::as_bool) == Some(true);
        let number = |key| view.get(key).and_then(Value::as_f64).unwrap_or_default();
        let live = flag(if private { "dm" } else { "enabled" });
        let profile = if !live {
            None
        } else if private {
            // 定时检查可能涉及很多私信，只查询当前频道的绑定。
            let mut stmt = store.connection().prepare_cached(
                "SELECT h.user_id,r.level,r.from_hour,r.until_hour FROM dm_homes h
                 JOIN dm_reach r ON h.user_id=r.user_id WHERE h.channel_id=?",
            )?;
            stmt.query_row([channel], |row| {
                let user: i64 = row.get(0)?;
                let level: String = row.get(1)?;
                let start = row.get(2)?;
                let end = row.get(3)?;
                Ok(REACH_LEVELS
                    .iter()
                    .find(|(code, _)| *code == level)
                    .map(|&(_, interval)| Profile {
                        interval,
                        strikes: i64::try_from(cfg.engine.reach_max_unanswered.max(1))
                            .unwrap_or(i64::MAX),
                        start,
                        end,
                        dm_user: Some(user),
                    }))
            })
            .optional()?
            .flatten()
        } else if matches!(view.origin("bubble"), Some(Scope::Channel(id)) if i64::try_from(id) == Ok(channel))
        {
            let level = view
                .get("bubble")
                .and_then(|v| level_of(v).ok())
                .unwrap_or("off");
            BUBBLE_LEVELS
                .iter()
                .find(|(code, _)| *code == level)
                .map(|&(_, interval)| Profile {
                    interval,
                    strikes: 1,
                    start: Some(cfg.engine.bubble_from_hour as i64),
                    end: Some(cfg.engine.bubble_until_hour as i64),
                    dm_user: None,
                })
        } else {
            None
        };
        Ok(Self {
            store,
            cfg,
            channel,
            private,
            live,
            profile,
            proactive: flag("proactive"),
            follow: flag("follow"),
            check_minutes: number("check_minutes") as usize,
            quiet_seconds: number("quiet_seconds"),
            max_wait_seconds: number("max_wait_seconds"),
            dm_limit: number("dm_daily_budget_usd"),
            daily_search_limit: if flag("web_search") && cfg.engine.max_searches_per_round > 0 {
                number("daily_search_limit") as u64
            } else {
                0
            },
        })
    }

    fn local(&self, now: f64) -> Result<DateTime<Tz>> {
        let tz = self
            .cfg
            .bot
            .timezone
            .parse()
            .map_err(|_| Error::InvalidQuery)?;
        local_time(now, tz).map_err(|_| Error::InvalidQuery)
    }

    fn check_interval(&self, roll: f64) -> f64 {
        let (lo, hi) = check_range(self.check_minutes);
        (lo as f64 + (hi - lo) as f64 * percentile(roll)) * 60.
    }

    fn bubble_interval(&self, roll: f64) -> f64 {
        let (lo, hi, _, _) = self.profile.map_or((4., 6., 0, 0), |p| p.interval);
        (lo + (hi - lo) * percentile(roll)) * 3600.
    }

    pub fn bubble_on(&self) -> bool {
        self.profile.is_some()
    }
}

#[derive(Default)]
pub struct Schedule {
    // 恢复时尚无活动时间，私信还可能在等成员核验。首次调度前不能按普通空闲会话回收。
    pub(super) awaiting_check: bool,
    pub following: bool,
    pub last_activity_at: f64,
    pub next_check_at: f64,
    pub gap_until: f64,
    pub bubble_due_at: f64,
    pub send_failures: usize,
    send_backoff_until: f64,
    passes: usize,
    waiting_since: Option<f64>,
    last_speak_at: f64,
    last_bubble_at: f64,
    bubble_cap_day: String,
    bubble_cap: usize,
    unseen: usize,
    scout_at: f64,
}

#[derive(Debug, PartialEq)]
pub struct BubbleStatus {
    pub today: i64,
    pub limit: usize,
    pub waiting: bool,
    pub unanswered: i64,
    pub due_in: Option<f64>,
}

impl Schedule {
    pub(super) fn following_now(&self, p: &Policy<'_>, now: f64) -> bool {
        self.following && p.follow && now - self.last_activity_at < FOLLOW_IDLE
    }
    pub(super) fn spoke_ago(&self, now: f64) -> Option<f64> {
        (self.last_speak_at > 0.).then_some(now - self.last_speak_at)
    }
    pub(super) fn send_blocked(&self, now: f64) -> bool {
        self.send_failures >= SEND_FAIL_LIMIT && now < self.send_backoff_until
    }

    /// 只在收到真人消息时调用。打字事件只需更新 last_activity_at。
    pub fn heard(&mut self, p: &Policy<'_>, now: f64, roll: f64) -> Result<()> {
        self.awaiting_check = false;
        self.last_activity_at = now;
        if !p.bubble_on() {
            self.bubble_due_at = 0.;
            return Ok(());
        }
        let (last, waiting, day, count) = p.store.bubble_state(p.channel)?;
        self.last_bubble_at = last;
        if waiting != 0 {
            p.store.set_bubble_state(p.channel, last, 0, &day, count)?;
        }
        self.unseen += 1;
        self.bubble_due_at = now + p.bubble_interval(roll);
        Ok(())
    }

    fn stop_following(&mut self, p: &Policy<'_>, now: f64, roll: f64) {
        self.following = false;
        self.passes = 0;
        self.waiting_since = None;
        self.next_check_at = now + p.check_interval(roll);
    }

    fn glance(&mut self, p: &Policy<'_>, pending: &[IncomingMessage], now: f64, roll: f64) -> bool {
        if p.private || (!p.proactive && !self.following) || now < self.gap_until {
            return false;
        }
        let mut people = pending.iter().filter(|m| !m.is_bot).map(|m| m.received_at);
        let Some(first) = people.next() else {
            self.waiting_since = None;
            return false;
        };
        if self.following && (!p.follow || now - self.last_activity_at >= FOLLOW_IDLE) {
            self.stop_following(p, now, roll);
        }
        if self.following {
            return now - self.last_activity_at >= FOLLOW_SETTLE || now - first >= FOLLOW_MAX_WAIT;
        }
        if !p.proactive || now < self.next_check_at {
            return false;
        }
        let earliest = std::iter::once(first)
            .chain(people)
            .filter(|t| now - *t <= FRESH_SECONDS)
            .reduce(f64::min);
        let Some(start) = earliest else {
            self.waiting_since = None;
            self.next_check_at = now + p.check_interval(roll);
            return false;
        };
        let since = *self
            .waiting_since
            .get_or_insert(start.max(self.next_check_at));
        now - self.last_activity_at >= p.quiet_seconds || now - since >= p.max_wait_seconds
    }

    fn cap(&mut self, profile: Profile, day: &str, roll: f64) -> usize {
        let (_, _, lo, hi) = profile.interval;
        if day != self.bubble_cap_day || !(lo..=hi).contains(&self.bubble_cap) {
            self.bubble_cap_day = day.into();
            self.bubble_cap = lo + index(roll, hi - lo + 1);
        }
        self.bubble_cap
    }

    pub fn bubble_status(
        &mut self,
        p: &Policy<'_>,
        now: f64,
        roll: f64,
    ) -> Result<Option<BubbleStatus>> {
        let Some(profile) = p.profile else {
            return Ok(None);
        };
        let (last, waiting, old_day, count) = p.store.bubble_state(p.channel)?;
        self.last_bubble_at = last;
        let day = p.local(now)?.date_naive().to_string();
        Ok(Some(BubbleStatus {
            today: if day == old_day { count } else { 0 },
            limit: self.cap(profile, &day, roll),
            waiting: waiting >= profile.strikes,
            unanswered: waiting,
            due_in: (self.bubble_due_at != 0.).then_some((self.bubble_due_at - now).max(0.)),
        }))
    }

    fn bubble_ready(&mut self, p: &Policy<'_>, now: f64, roll: f64) -> Result<bool> {
        self.awaiting_check = false;
        let Some(profile) = p.profile else {
            self.bubble_due_at = 0.;
            return Ok(false);
        };
        if p.store.sync_of(p.channel)?.is_some() {
            return Ok(false);
        }
        if self.bubble_due_at == 0. {
            self.bubble_due_at = now + p.bubble_interval(roll);
            return Ok(false);
        }
        if now < self.bubble_due_at {
            return Ok(false);
        }
        let (last, waiting, old_day, count) = p.store.bubble_state(p.channel)?;
        self.last_bubble_at = last;
        if waiting >= profile.strikes {
            return Ok(false);
        }
        let local = p.local(now)?;
        if !profile.in_hours(i64::from(local.hour())) {
            self.bubble_due_at = profile.next_open(local, roll)?;
            return Ok(false);
        }
        let day = local.date_naive().to_string();
        let cap = self.cap(profile, &day, roll);
        if old_day == day && count >= cap as i64 {
            return Ok(false);
        }
        Ok(!p.private || p.store.channel_spent(&day, p.channel)? < p.dm_limit)
    }

    /// 点名、暂停、全局预算与频道错误冷却由调用方先处理。空缓冲不会触发普通主动接话。
    pub fn ready(
        &mut self,
        p: &Policy<'_>,
        pending: &[IncomingMessage],
        now: f64,
        roll: f64,
    ) -> Result<Option<Mode>> {
        if !p.live || now < self.send_backoff_until {
            return Ok(None);
        }
        if self.glance(p, pending, now, roll) {
            return Ok(Some(Mode::Proactive));
        }
        if self.bubble_ready(p, now, roll)? {
            if self.following {
                self.stop_following(p, now, roll);
            }
            return Ok(Some(Mode::Bubble));
        }
        Ok(None)
    }

    fn note(&self, p: &Policy<'_>, dm_with: Option<&str>, now: f64, what: &str) -> String {
        let quiet = self
            .last_activity_at
            .max(self.last_speak_at)
            .max(self.last_bubble_at);
        let hours = if quiet == 0. {
            0.
        } else {
            (now - quiet) / 3600.
        };
        let duration = if hours >= 48. {
            format!(" {} 天", (hours / 24.).round_ties_even() as u64)
        } else if hours >= 1. {
            format!(" {} 个小时", hours.round_ties_even() as u64)
        } else {
            "好一阵".into()
        };
        let name = dm_with.filter(|s| !s.is_empty()).unwrap_or("对方");
        let user = neutralize(&one_line(name, 32))
            .replace('{', "｛")
            .replace('}', "｝");
        format_prompt(
            if p.private { REACH_NOTE } else { BUBBLE_NOTE },
            &[("quiet", &duration), ("user", &user), ("what", what)],
        )
    }

    pub fn greeting(&self, p: &Policy<'_>, dm_with: Option<&str>, now: f64) -> String {
        self.note(
            p,
            dm_with,
            now,
            if p.private { REACH_FREE } else { BUBBLE_GREET },
        )
    }

    /// 间隔按模型原本决定的动作计算，即使发送失败也避免每个 tick 再次询问。
    pub fn finish(
        &mut self,
        p: &Policy<'_>,
        mode: Mode,
        actions: &[Action],
        now: f64,
        roll: f64,
    ) -> Result<()> {
        let spoke = actions.iter().any(|a| match a {
            Action::Reply { messages, .. } => !messages.is_empty(),
            Action::Sticker { .. } | Action::Meme { .. } | Action::Pick { .. } => true,
            _ => false,
        });
        let reacted = actions.iter().any(|a| matches!(a, Action::React { .. }));
        let bubble = mode == Mode::Bubble;
        if spoke {
            self.last_speak_at = now;
        }
        let can_follow = !p.private && p.follow && (p.proactive || bubble);
        let gap = now + 30. + percentile(roll) * 15.;
        if mode != Mode::Mention {
            self.waiting_since = None;
            if self.following {
                self.gap_until = gap;
                self.passes = if spoke || reacted { 0 } else { self.passes + 1 };
                if self.passes >= FOLLOW_PASSES {
                    self.stop_following(p, now, roll);
                }
            } else {
                self.next_check_at = now + p.check_interval(roll);
            }
        }
        if spoke {
            self.gap_until = gap;
            if can_follow {
                self.following = true;
                self.passes = 0;
            }
        }
        if bubble {
            let day = p.local(now)?.date_naive().to_string();
            let (last, waiting, old_day, count) = p.store.bubble_state(p.channel)?;
            let count = if old_day == day { count } else { 0 };
            self.bubble_due_at = now + p.bubble_interval(roll);
            self.last_bubble_at = if spoke { now } else { last };
            p.store.set_bubble_state(
                p.channel,
                self.last_bubble_at,
                waiting + i64::from(spoke),
                &day,
                count + i64::from(spoke),
            )?;
            if spoke {
                topics::remember_links(p, actions, now)?;
            }
        }
        Ok(())
    }

    /// 有人接着让它办事，马上按叫了它重来一轮。隔一阵再看下一次。
    pub fn asked(&mut self, now: f64, roll: f64) {
        self.waiting_since = None;
        self.gap_until = now + 30. + percentile(roll) * 15.;
    }

    /// 重来的那一轮完了。说了话、加了表情就接着留意，又没话说的话算它没话说。
    pub fn answered(&mut self, p: &Policy<'_>, active: bool, now: f64, roll: f64) {
        self.passes = if active { 0 } else { self.passes + 1 };
        if self.following && self.passes >= FOLLOW_PASSES {
            self.stop_following(p, now, roll);
        }
    }

    pub fn sent(&mut self, p: &Policy<'_>, mode: Mode, success: bool) -> Result<()> {
        if success {
            self.send_failures = 0;
            return Ok(());
        }
        self.send_failures += 1;
        if self.send_failures >= SEND_FAIL_LIMIT {
            // 点名仍可以尝试发送，不会绕开普通接话和冒泡的失败冷却。
            self.send_backoff_until = self.last_speak_at + SEND_FAIL_BACKOFF;
        }
        if self.send_failures >= REACH_FAIL_LIMIT
            && mode == Mode::Bubble
            && let Some(user) = p.profile.and_then(|profile| profile.dm_user)
        {
            p.store.set_dm_reach(user, None)?;
            self.bubble_due_at = 0.;
        }
        Ok(())
    }

    pub fn defer(&mut self, p: &Policy<'_>, mode: Mode, now: f64, roll: f64) {
        let next = now + p.check_interval(roll);
        if self.following {
            self.gap_until = self.gap_until.max(next);
        } else if self.next_check_at <= now {
            self.next_check_at = next;
        }
        if mode == Mode::Bubble && self.bubble_due_at <= now {
            self.bubble_due_at = now + p.bubble_interval(roll);
        }
    }
}
