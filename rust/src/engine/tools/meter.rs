//! 工具发出前同步占用一次日限和一份预算。完成、失败或取消都更新同一笔流水。

use crate::{
    config::AppConfig,
    engine::budget::{Budget, Call, Limits, Reservation},
    models::{ChatMessage, Usage},
    store::{Store, usage::UsageRecord},
};
use rusqlite::{Result, params};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
pub(super) struct Meter<'a> {
    budget: Budget<'a>,
    pub(super) store: &'a Store,
    cfg: &'a AppConfig,
    limits: Limits,
    call: Call<'static>,
    clock: Option<&'a dyn Fn() -> f64>,
    /// 按歌名找歌：共用搜索次数，单独记成 music。超了预算不拒绝，只是不用收费的搜索。
    song: bool,
}

/// 为什么这次不办。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refused {
    Limit,
    Budget,
    Cooldown,
}

type Begun<'a> = std::result::Result<Ticket<'a>, Refused>;

/// 用账期索引缩小查询范围，冷却仍可跨越午夜。
pub(super) fn image_cooling(
    store: &Store,
    budget: &Budget<'_>,
    cfg: &AppConfig,
    guild: i64,
    channel: i64,
    now: f64,
) -> Result<bool> {
    let cooldown = cfg.engine.image_cooldown_seconds;
    if cooldown <= 0. {
        return Ok(false);
    }
    let since = now - cooldown;
    let day = budget.day(since)?;
    store.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM usage
         WHERE day>=? AND guild_id=? AND channel_id=? AND kind='image' AND ts>?)",
        params![day, guild, channel, since],
        |row| row.get(0),
    )
}

impl<'a> Meter<'a> {
    pub(super) fn new(
        budget: Budget<'a>,
        store: &'a Store,
        cfg: &'a AppConfig,
        limits: Limits,
        call: Call<'static>,
    ) -> Self {
        Self {
            budget,
            store,
            cfg,
            limits,
            call,
            clock: None,
            song: false,
        }
    }

    pub(super) fn for_songs(mut self) -> Self {
        self.song = true;
        self
    }

    /// 时钟只借给当前任务，取消时也能按结束时刻结算。
    pub(super) fn with_clock<'s>(&'s self, clock: &'s dyn Fn() -> f64) -> Meter<'s> {
        Meter {
            clock: Some(clock),
            ..self.clone()
        }
    }

    pub(super) fn model(&self) -> &'a str {
        &self.cfg.deepseek.model
    }

    /// 回话之前附带问一句模型。和别的工具一样只用普通预算，不够就不问。
    pub(super) fn ask(
        &self,
        kind: &'static str,
        input: &[ChatMessage],
        max_tokens: Option<usize>,
        now: f64,
    ) -> Result<Option<Reservation<'a>>> {
        let call = Call {
            kind,
            hard: Some(false),
            ..self.call
        };
        self.budget
            .reserve(call, self.limits, input, max_tokens, now)
    }

    /// limit 为 0 时不限次数。日限按服务器共享，找图冷却按频道、从开始时间算。
    pub(super) fn begin(
        &self,
        kind: &'static str,
        limit: u64,
        paid: bool,
        free: bool,
        now: f64,
    ) -> Result<Begun<'a>> {
        // 工具始终使用普通预算，即使本轮点名回复能用硬上限。
        let call = Call {
            kind,
            hard: Some(false),
            ..self.call
        };
        let day = self.budget.day(now)?;
        if limit > 0 && self.store.count_usage(&day, call.guild_id, kind)? >= limit {
            return Ok(Err(Refused::Limit));
        }
        if kind == "image"
            && image_cooling(
                self.store,
                &self.budget,
                self.cfg,
                call.guild_id,
                call.channel_id,
                now,
            )?
        {
            return Ok(Err(Refused::Cooldown));
        }
        // 已结算支出达到日限就停止搜索。仅因在途预留或余款不足时仍可改用免费搜索。
        if matches!(kind, "search" | "autosearch" | "image")
            && !self.song
            && self.budget.over(call.guild_id, self.limits, now)?.0
        {
            return Ok(Err(Refused::Budget));
        }

        let hold = if paid {
            let amount = self.cost(kind, 1, Usage::default(), now);
            self.budget.reserve_tool(call, self.limits, amount, now)?
        } else {
            None
        };
        if paid && hold.is_none() && !free {
            return Ok(Err(Refused::Budget));
        }
        let row = self.store.record_usage(&UsageRecord {
            ts: now,
            day: &day,
            guild_id: call.guild_id,
            channel_id: call.channel_id,
            kind,
            outcome: "pending",
            ..Default::default()
        })?;
        Ok(Ok(Ticket {
            pay: hold.is_some(),
            paid: Arc::default(),
            meter: self.clone(),
            kind,
            row,
            started: now,
            finished: false,
            _hold: hold,
        }))
    }

    fn cost(&self, kind: &str, paid: u64, usage: Usage, now: f64) -> f64 {
        let pricing = &self.cfg.pricing;
        match kind {
            "search" | "autosearch" => pricing.search_cost(paid) + pricing.cost(&usage, now),
            "link" => pricing.fetch_cost(paid),
            _ => 0.,
        }
    }
}

#[must_use = "请在工具返回后结算，取消时会自动记为失败"]
pub(super) struct Ticket<'a> {
    pub(super) pay: bool,
    pub(super) paid: Arc<AtomicU64>,
    meter: Meter<'a>,
    kind: &'static str,
    row: i64,
    started: f64,
    finished: bool,
    // pending 已是本次调用的流水，Reservation 只负责占用和释放在途金额。
    _hold: Option<Reservation<'a>>,
}

impl Ticket<'_> {
    pub(super) fn finish(mut self, ok: bool, paid: u64, usage: Usage, now: f64) -> Result<()> {
        // 提供商在拿到收费结果时就更新计数。返回值和计数器可能指同一次请求。
        self.paid.fetch_max(paid, Ordering::Relaxed);
        self.record(ok, usage, now)?;
        self.finished = true;
        Ok(())
    }

    fn record(&self, ok: bool, usage: Usage, now: f64) -> Result<()> {
        let paid = self.paid.load(Ordering::Relaxed);
        let cost = self.meter.cost(self.kind, paid, usage, now);
        if !cost.is_finite() || cost < 0. {
            return Err(rusqlite::Error::ToSqlConversionFailure(
                "工具费用无效".into(),
            ));
        }
        let outcome = match (ok, self.kind) {
            _ if self.meter.song => "music",
            (false, _) => "error",
            (true, "autosearch") => "search",
            (true, kind) => kind,
        };
        if self.kind == "image" || (self.kind == "link" && cost == 0.) {
            return self.meter.store.set_outcome(self.row, outcome);
        }
        let day = self.meter.budget.day(now)?;
        self.meter
            .store
            .update_usage(self.row, outcome, usage, cost, Some(now), Some(&day))
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        if !self.finished {
            // 即使回退中的任务被取消也要收费。没有提供时钟时保留开始时的账期。
            let now = self.meter.clock.map_or(self.started, |clock| clock());
            let _ = self.record(false, Usage::default(), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter<'a>(store: &'a Store, cfg: &'a AppConfig) -> Result<Meter<'a>> {
        Ok(Meter::new(
            Budget::new(store, cfg)?,
            store,
            cfg,
            Limits {
                guild: 1.,
                global: 1.,
                dm: 0.,
            },
            Call {
                guild_id: 4,
                channel_id: 5,
                private: false,
                owner: false,
                kind: "mention",
                hard: Some(true),
            },
        ))
    }

    #[test]
    fn pending_slots_are_shared_and_cancellation_keeps_billed_calls() -> Result<()> {
        let db = Store::in_memory()?;
        let mut cfg = AppConfig::default();
        cfg.pricing.search_per_1000 = 1000.;
        let m = meter(&db, &cfg)?;
        let mut other = m.clone();
        other.call.channel_id += 1;
        let search = m.begin("search", 1, true, false, 10.)?.unwrap();
        assert!(search.pay);
        assert!(other.begin("search", 1, false, true, 10.)?.is_err());
        assert!(other.begin("link", 0, true, false, 10.)?.is_err());
        let link = other.begin("link", 0, true, true, 10.)?.unwrap();
        assert!(!link.pay);
        link.finish(true, 0, Usage::default(), 11.)?;
        search.paid.store(1, Ordering::Relaxed);
        drop(search);
        let day = m.budget.day(10.)?;
        let stats = db.day_stats(&day, None, None)?;
        assert_eq!(
            (stats.calls, stats.cost, stats.outcomes["error"]),
            (1, 1., 1)
        );
        assert_eq!(db.count_usage(&day, 4, "link")?, 1);
        assert_eq!(m.budget.over(4, m.limits, 11.)?, (true, false));
        Ok(())
    }

    #[test]
    fn cancelled_fetch_across_midnight_uses_the_task_clock() -> Result<()> {
        let db = Store::in_memory()?;
        let mut cfg = AppConfig::default();
        cfg.bot.timezone = "UTC".into();
        let m = meter(&db, &cfg)?;
        let t = m
            .with_clock(&|| 86401.)
            .begin("link", 1, true, false, 86399.)?
            .unwrap();
        t.paid.store(1, Ordering::Relaxed);
        drop(t);
        assert_eq!(db.count_usage("1970-01-01", 4, "link")?, 0);
        assert_eq!(
            db.channel_spent("1970-01-02", 5)?,
            cfg.pricing.fetch_cost(1)
        );
        Ok(())
    }

    #[test]
    fn free_search_only_falls_back_until_the_settled_limit() -> Result<()> {
        let db = Store::in_memory()?;
        let mut cfg = AppConfig::default();
        cfg.pricing.search_per_1000 = 1000.;
        let m = meter(&db, &cfg)?;
        let t = m.begin("search", 0, true, false, 1.)?.unwrap();
        let free = m.begin("autosearch", 0, true, true, 1.)?.unwrap();
        assert!(!free.pay);
        free.finish(true, 0, Usage::default(), 2.)?;
        t.finish(true, 1, Usage::default(), 3.)?;
        assert!(m.begin("search", 0, false, true, 4.)?.is_err());
        assert!(m.begin("autosearch", 0, true, true, 4.)?.is_err());
        assert!(!m.begin("link", 0, true, true, 4.)?.unwrap().pay);
        Ok(())
    }

    #[test]
    fn search_moves_to_finish_day_and_only_charges_once() -> Result<()> {
        let db = Store::in_memory()?;
        let mut cfg = AppConfig::default();
        cfg.bot.timezone = "UTC".into();
        let m = meter(&db, &cfg)?;
        let t = m.begin("autosearch", 1, true, false, 86399.)?.unwrap();
        t.paid.store(1, Ordering::Relaxed);
        let usage = Usage {
            miss: 12,
            output: 4,
            reasoning: 2,
            ..Default::default()
        };
        t.finish(true, 1, usage, 86401.)?;
        assert_eq!(db.count_usage("1970-01-01", 4, "autosearch")?, 0);
        let tokens: (u64, u64) = db.connection().query_row(
            "SELECT miss,reasoning FROM usage WHERE kind='autosearch'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(tokens, (12, 2));
        let stats = db.day_stats("1970-01-02", None, None)?;
        assert_eq!(
            (stats.calls, stats.output, stats.outcomes["search"]),
            (1, 4, 1)
        );
        assert_eq!(
            stats.cost,
            cfg.pricing.search_cost(1) + cfg.pricing.cost(&usage, 86401.)
        );
        assert!(m.begin("autosearch", 1, true, false, 86402.)?.is_err());
        assert!(m.begin("search", 1, true, false, 86402.)?.is_ok());
        Ok(())
    }

    #[test]
    fn image_cooldown_survives_failure_and_midnight_per_channel() -> Result<()> {
        let db = Store::in_memory()?;
        let mut cfg = AppConfig::default();
        cfg.bot.timezone = "UTC".into();
        cfg.engine.image_cooldown_seconds = 60.;
        let m = meter(&db, &cfg)?;
        let t = m.begin("image", 1, false, true, 86390.)?.unwrap();
        assert!(m.begin("image", 0, false, true, 86392.)?.is_err());
        t.finish(false, 0, Usage::default(), 86400.)?;
        let mut other = m.clone();
        other.call.channel_id += 1;
        assert!(other.begin("image", 1, false, true, 86401.)?.is_ok());
        assert!(m.begin("image", 0, false, true, 86449.)?.is_err());
        assert!(m.begin("image", 0, false, true, 86450.)?.is_ok());
        Ok(())
    }

    #[test]
    fn dm_uses_its_own_budget_and_billed_link_failures_release_the_hold() -> Result<()> {
        let db = Store::in_memory()?;
        let mut cfg = AppConfig::default();
        cfg.pricing.fetch_per_1000 = 500.;
        let mut m = meter(&db, &cfg)?;
        m.call.private = true;
        assert!(m.begin("link", 0, true, false, 0.)?.is_err());
        m.call.owner = true;
        let t = m.begin("link", 0, true, false, 1.)?.unwrap();
        t.finish(false, 1, Usage::default(), 2.)?;
        let next = m.begin("link", 0, true, false, 3.)?.unwrap();
        drop(next);
        let day = m.budget.day(3.)?;
        assert_eq!(db.count_usage(&day, 4, "link")?, 2);
        assert_eq!(db.channel_spent(&day, 5)?, 0.5);
        Ok(())
    }
}
