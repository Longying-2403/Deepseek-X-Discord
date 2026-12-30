//! 本地自然日预算。请求前同步预留，结算时按完成时刻的账期和峰谷价格落一笔流水。
//! 模型派发前把估算落到同一条流水。取消只释放内存预留，未知费用保留待核对。

use crate::{
    config::AppConfig,
    llm::estimate_usage,
    models::{ChatMessage, Usage},
    render::local_time,
    settings::{Context, Settings},
    store::{Store, usage::UsageRecord},
};
use chrono_tz::Tz;
use rusqlite::{Error, Result};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

fn invalid(message: &'static str) -> Error {
    Error::ToSqlConversionFailure(message.into())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub guild: f64,
    pub global: f64,
    pub dm: f64,
}

impl Limits {
    pub fn from_settings<S>(settings: &Settings<S>, context: Context) -> Result<Self> {
        let get = |name, scope| {
            settings
                .get(name, scope)
                .and_then(|value| value.as_f64())
                .filter(|v| v.is_finite() && *v >= 0.)
                .ok_or_else(|| invalid("无效的每日预算"))
        };
        Ok(Self {
            guild: get("daily_budget_usd", context)?,
            // 即使数据库里有单独的频道、服务器覆盖，也只认全局设置。
            global: get("global_daily_budget_usd", Context::default())?,
            dm: get("dm_daily_budget_usd", context)?,
        })
    }
}

#[derive(Clone, Copy)]
pub struct Call<'k> {
    pub guild_id: i64,
    pub channel_id: i64,
    pub kind: &'k str,
    pub private: bool,
    /// 这一批触发点名的用户中包括主人。
    pub owner: bool,
    /// 显式指定是否按硬上限预留。省略时按点名和私信身份决定。
    pub hard: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
pub struct Receipt {
    pub row: i64,
    pub cost: f64,
}

#[derive(Default)]
struct Spend {
    day: String,
    changes: u64,
    guilds: BTreeMap<i64, f64>,
    total: f64,
}

struct Hold {
    guild: i64,
    dm: Option<i64>,
    amount: f64,
    posted: RefCell<Option<Posted>>,
}

enum Posted {
    Estimate { row: i64, day: String },
    Actual(Receipt),
}

struct Ledger<'a> {
    store: &'a Store,
    cfg: &'a AppConfig,
    zone: Tz,
    spend: RefCell<Spend>,
    pending: RefCell<Vec<Rc<Hold>>>,
}

/// 所有频道共用这份账本。克隆后仍可看到彼此的预留。
#[derive(Clone)]
pub struct Budget<'a>(Rc<Ledger<'a>>);

impl<'a> Budget<'a> {
    pub fn new(store: &'a Store, cfg: &'a AppConfig) -> Result<Self> {
        let zone = cfg
            .bot
            .timezone
            .parse()
            .map_err(|_| invalid("无效的账本时区"))?;
        let mult = cfg.engine.hard_stop_multiplier;
        if !mult.is_finite() || mult < 0. {
            return Err(invalid("无效的硬上限倍数"));
        }
        Ok(Self(Rc::new(Ledger {
            store,
            cfg,
            zone,
            spend: RefCell::default(),
            pending: RefCell::default(),
        })))
    }

    pub fn day(&self, now: f64) -> Result<String> {
        Ok(local_time(now, self.0.zone)
            .map_err(invalid)?
            .date_naive()
            .to_string())
    }

    // 单进程使用同一连接。没有写操作的多次定时检查可以直接复用当日统计。
    // 结算、工具流水、跨日后从 SQLite 取值，不再把刚插入的金额手工加一遍。
    fn spend(&self, guild_id: i64, day: &str) -> Result<(f64, f64)> {
        let mut cache = self.0.spend.borrow_mut();
        let changes = self.0.store.connection().total_changes();
        if cache.day != day || cache.changes != changes {
            let guilds = self.0.store.spend_by_guild(day)?;
            let total = guilds.values().sum();
            *cache = Spend {
                day: day.to_owned(),
                changes,
                guilds,
                total,
            };
        }
        Ok((
            cache.guilds.get(&guild_id).copied().unwrap_or(0.),
            cache.total,
        ))
    }

    /// 已达到每日上限、已达到硬上限。这里读取账本，申请新预留时再检查未落账的金额。
    pub fn over(&self, guild_id: i64, limits: Limits, now: f64) -> Result<(bool, bool)> {
        let (guild, total) = self.spend(guild_id, &self.day(now)?)?;
        let mult = self.0.cfg.engine.hard_stop_multiplier;
        Ok((
            guild >= limits.guild || total >= limits.global,
            guild >= limits.guild * mult || total >= limits.global * mult,
        ))
    }

    pub fn dm_over(&self, channel_id: i64, limits: Limits, now: f64) -> Result<bool> {
        Ok(self.0.store.channel_spent(&self.day(now)?, channel_id)? >= limits.dm)
    }

    /// 返回 None 时未调用模型，也不生成流水。返回的预留不持有引擎或消息切片的借用。
    pub fn reserve(
        &self,
        call: Call<'_>,
        limits: Limits,
        messages: &[ChatMessage],
        max_tokens: Option<usize>,
        now: f64,
    ) -> Result<Option<Reservation<'a>>> {
        let estimate = estimate_usage(messages, max_tokens);
        let amount = self.0.cfg.pricing.cost(&estimate, now);
        self.acquire(call, limits, estimate, amount, now)
    }

    /// Search / Fetch 按次预留，与并发的模型请求共用服务器、全局和私信额度。
    pub(super) fn reserve_tool(
        &self,
        call: Call<'_>,
        limits: Limits,
        amount: f64,
        now: f64,
    ) -> Result<Option<Reservation<'a>>> {
        self.acquire(call, limits, Usage::default(), amount, now)
    }

    fn acquire(
        &self,
        call: Call<'_>,
        limits: Limits,
        estimate: Usage,
        amount: f64,
        now: f64,
    ) -> Result<Option<Reservation<'a>>> {
        let day = self.day(now)?;
        if !amount.is_finite() || amount < 0. {
            return Err(invalid("无效的预计费用"));
        }
        let mention = call.kind == "mention";
        let owner_dm = call.private && mention && call.owner;
        let hard = call.hard.unwrap_or(mention && (!call.private || owner_dm));
        let mult = if hard {
            self.0.cfg.engine.hard_stop_multiplier
        } else {
            1.
        };
        let limit_dm = call.private
            && !owner_dm
            && (matches!(call.kind, "mention" | "proactive" | "bubble")
                || (!call.owner
                    && matches!(call.kind, "search" | "autosearch" | "link" | "emoji")));
        let (mut guild, mut total) = self.spend(call.guild_id, &day)?;
        let mut channel = 0.;
        for pending in self.0.pending.borrow().iter() {
            // 同日估算已经包含在 SQLite 统计里。仍在等待回执时，跨日继续占用新日额度。
            match pending.posted.borrow().as_ref() {
                Some(Posted::Actual(_)) => continue,
                Some(Posted::Estimate { day: booked, .. }) if *booked == day => continue,
                _ => {}
            }
            total += pending.amount;
            if pending.guild == call.guild_id {
                guild += pending.amount;
            }
            if pending.dm == Some(call.channel_id) {
                channel += pending.amount;
            }
        }
        let fits = |spent: f64, limit: f64| spent < limit && spent + amount <= limit;
        if !fits(guild, limits.guild * mult) || !fits(total, limits.global * mult) {
            return Ok(None);
        }
        if limit_dm {
            channel += self.0.store.channel_spent(&day, call.channel_id)?;
            if !fits(channel, limits.dm) {
                return Ok(None);
            }
        }
        let hold = Rc::new(Hold {
            guild: call.guild_id,
            dm: call.private.then_some(call.channel_id),
            amount,
            posted: RefCell::default(),
        });
        self.0.pending.borrow_mut().push(hold.clone());
        Ok(Some(Reservation {
            budget: self.clone(),
            hold,
            channel: call.channel_id,
            kind: call.kind.to_owned(),
            estimate,
        }))
    }
}

/// 每次实际模型调用持有一份，不可克隆。结算消费所有权，重试需独立申请额度。
#[must_use = "请求期间请保留预留，完成后结算，取消时释放"]
pub struct Reservation<'a> {
    budget: Budget<'a>,
    hold: Rc<Hold>,
    channel: i64,
    kind: String,
    estimate: Usage,
}

impl Reservation<'_> {
    /// 仅在授权通过、要交给 HTTP 的这一次尝试调用。写入失败时不能发送。
    pub(crate) fn submitting(&self, now: f64) -> Result<()> {
        let mut posted = self.hold.posted.borrow_mut();
        if posted.is_some() {
            return Err(Error::InvalidQuery);
        }
        let day = self.budget.day(now)?;
        let row = self.budget.0.store.record_usage(&UsageRecord {
            ts: now,
            day: &day,
            guild_id: self.hold.guild,
            channel_id: self.channel,
            kind: &self.kind,
            outcome: "uncertain",
            tokens: self.estimate,
            cost: self.hold.amount,
        })?;
        *posted = Some(Posted::Estimate { row, day });
        Ok(())
    }

    /// 明确未发出或被拒绝的尝试不占用流水。退避期间仍持有原来的内存预留。
    pub(crate) fn unbilled(&self) -> Result<()> {
        let mut posted = self.hold.posted.borrow_mut();
        let Some(Posted::Estimate { row, .. }) = posted.as_ref() else {
            return Err(Error::InvalidQuery);
        };
        self.budget.0.store.remove_estimate(*row)?;
        *posted = None;
        Ok(())
    }

    /// 拿到回执立即校正估算，避免等待私信成员复核期间关停而丢掉实际用量。
    pub(crate) fn received(&self, usage: Usage, now: f64) -> Result<()> {
        let receipt = self.record(usage, "pending", now)?;
        self.hold.posted.replace(Some(Posted::Actual(receipt)));
        Ok(())
    }

    fn record(&self, usage: Usage, outcome: &str, now: f64) -> Result<Receipt> {
        let day = self.budget.day(now)?;
        let ledger = &self.budget.0;
        let cost = ledger.cfg.pricing.cost(&usage, now);
        if !cost.is_finite() || cost < 0. {
            return Err(invalid("无效的结算费用"));
        }
        let row = match self.hold.posted.borrow().as_ref() {
            Some(Posted::Estimate { row, .. }) => {
                ledger
                    .store
                    .update_usage(*row, outcome, usage, cost, Some(now), Some(&day))?;
                *row
            }
            Some(Posted::Actual(_)) => return Err(Error::InvalidQuery),
            None => ledger.store.record_usage(&UsageRecord {
                ts: now,
                day: &day,
                guild_id: self.hold.guild,
                channel_id: self.channel,
                kind: &self.kind,
                outcome,
                tokens: usage,
                cost,
            })?,
        };
        Ok(Receipt { row, cost })
    }

    /// 已有实际回执时只更新结果，不因授权检查跨日而改变账期。
    pub fn settle(self, usage: Usage, outcome: &str, now: f64) -> Result<Receipt> {
        if let Some(Posted::Actual(receipt)) = *self.hold.posted.borrow() {
            if outcome != "pending" {
                self.budget.0.store.set_outcome(receipt.row, outcome)?;
            }
            return Ok(receipt);
        }
        self.record(usage, outcome, now)
    }

    /// 已知失败用量按原值入账，未发出或确认未计费时传 None。
    pub fn fail(self, usage: Option<Usage>, now: f64) -> Result<Receipt> {
        self.settle(usage.unwrap_or_default(), "error", now)
    }

    /// 发送后超时或响应中断且未知用量。连接阶段失败请用 fail(None, now)。
    pub fn timeout(self, now: f64) -> Result<Receipt> {
        let estimate = self.estimate;
        self.fail(Some(estimate), now)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.budget
            .0
            .pending
            .borrow_mut()
            .retain(|item| !Rc::ptr_eq(item, &self.hold));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submitted_estimate_is_counted_once_and_actual_usage_keeps_its_billing_day() -> Result<()> {
        let db = Store::in_memory()?;
        let mut cfg = AppConfig::default();
        cfg.bot.timezone = "UTC".into();
        cfg.pricing.output = 1_000_000.;
        cfg.pricing.offpeak_factor = 1.;
        let budget = Budget::new(&db, &cfg)?;
        let call = Call {
            guild_id: 1,
            channel_id: 2,
            kind: "mention",
            private: true,
            owner: false,
            hard: Some(false),
        };
        let reserve = |now, limit| {
            budget.reserve(
                call,
                Limits {
                    guild: limit,
                    global: limit,
                    dm: limit,
                },
                &[],
                Some(4),
                now,
            )
        };
        let hold = reserve(0., 4.)?.unwrap();
        hold.submitting(0.)?;
        assert_eq!(db.channel_spent("1970-01-01", 2)?, 2.);
        // 同日还有第二次请求的空间，跨日但尚未返回时仍占用 $2。
        assert!(reserve(1., 4.)?.is_some());
        assert!(reserve(1., 3.)?.is_none());
        assert!(reserve(86400., 3.)?.is_none());
        let actual = Usage {
            output: 1,
            ..Default::default()
        };
        hold.received(actual, 86400.)?;
        assert!(reserve(86401., 3.)?.is_some());
        let receipt = hold.settle(actual, "discarded", 2. * 86400.)?;
        assert_eq!(receipt.cost, 1.);
        assert_eq!(db.channel_spent("1970-01-01", 2)?, 0.);
        assert_eq!(
            db.day_stats("1970-01-02", None, None)?.outcomes["discarded"],
            1
        );
        assert_eq!(db.channel_spent("1970-01-03", 2)?, 0.);
        Ok(())
    }
}
