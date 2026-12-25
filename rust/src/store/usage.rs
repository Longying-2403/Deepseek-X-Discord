//! 用量流水与按日统计。日期由调用方按 Bot 所在时区给出。
use super::Store;
use crate::models::Usage;
use rusqlite::{Result, params};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct UsageRecord<'a> {
    pub ts: f64,
    pub day: &'a str,
    pub guild_id: i64,
    pub channel_id: i64,
    pub kind: &'a str,
    pub outcome: &'a str,
    pub tokens: Usage,
    pub cost: f64,
}

#[derive(Default, Debug, PartialEq, serde::Serialize)]
pub struct DayStats {
    pub calls: u64,
    pub estimates: u64,
    pub hit: u64,
    pub miss: u64,
    pub output: u64,
    pub cost: f64,
    pub hit_rate: Option<f64>,
    pub outcomes: BTreeMap<String, u64>,
}

impl Store {
    pub fn record_usage(&self, record: &UsageRecord<'_>) -> Result<i64> {
        let u = record.tokens;
        self.db.execute("INSERT INTO usage(ts,day,guild_id,channel_id,kind,outcome,hit,miss,output,reasoning,cost,estimated)
            VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",params![record.ts,record.day,record.guild_id,record.channel_id,record.kind,
            record.outcome,u.hit,u.miss,u.output,u.reasoning,record.cost,u.estimated])?;
        Ok(self.db.last_insert_rowid())
    }

    pub(crate) fn remove_estimate(&self, id: i64) -> Result<()> {
        if self
            .db
            .execute("DELETE FROM usage WHERE id=? AND outcome='uncertain'", [id])?
            != 1
        {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    }

    /// 对已有记录结算，不另开一条。跨午夜时账期按完成时间重算。
    pub fn update_usage(
        &self,
        id: i64,
        outcome: &str,
        tokens: Usage,
        cost: f64,
        ts: Option<f64>,
        day: Option<&str>,
    ) -> Result<()> {
        self.db.execute(
            "UPDATE usage SET outcome=?,hit=?,miss=?,output=?,reasoning=?,cost=?,estimated=?,
            ts=COALESCE(?,ts),day=COALESCE(?,day) WHERE id=?",
            params![
                outcome,
                tokens.hit,
                tokens.miss,
                tokens.output,
                tokens.reasoning,
                cost,
                tokens.estimated,
                ts,
                day,
                id
            ],
        )?;
        Ok(())
    }

    pub fn set_outcome(&self, id: i64, outcome: &str) -> Result<()> {
        self.db.execute(
            "UPDATE usage SET outcome=? WHERE id=?",
            params![outcome, id],
        )?;
        Ok(())
    }

    pub fn count_usage(&self, day: &str, guild: i64, kind: &str) -> Result<u64> {
        self.db.query_row(
            "SELECT COUNT(*) FROM usage WHERE day=? AND guild_id=? AND kind=?",
            params![day, guild, kind],
            |r| r.get(0),
        )
    }

    pub fn channel_spent(&self, day: &str, channel: i64) -> Result<f64> {
        Ok(self.channel_spending(day, channel)?.0)
    }

    // 只读检查旧库时不会执行升级，只有此前已经标为 uncertain 的用量能确定是估算。
    fn estimated_sql(&self) -> Result<&'static str> {
        if self.db.is_readonly(rusqlite::MAIN_DB)?
            && !self
                .db
                .prepare_cached("SELECT 1 FROM pragma_table_info('usage') WHERE name='estimated'")?
                .exists([])?
        {
            return Ok("0");
        }
        Ok("estimated")
    }

    pub(crate) fn channel_spending(&self, day: &str, channel: i64) -> Result<(f64, u64)> {
        let estimated = self.estimated_sql()?;
        self.db.query_row(
            &format!("SELECT COALESCE(SUM(cost),0), COUNT(*) FILTER(WHERE {estimated} OR outcome='uncertain')
             FROM usage WHERE day=? AND channel_id=?"),
            params![day, channel],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn spend_by_guild(&self, day: &str) -> Result<BTreeMap<i64, f64>> {
        self.db
            .prepare("SELECT guild_id,SUM(cost) FROM usage WHERE day=? GROUP BY guild_id")?
            .query_map([day], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn day_stats(
        &self,
        day: &str,
        guild: Option<i64>,
        channel: Option<i64>,
    ) -> Result<DayStats> {
        // 打开链接、找图和按歌名搜索只计工具次数，估算的用量不影响缓存命中率。
        let estimated = self.estimated_sql()?;
        let filter = "day=?1 AND (?2 IS NULL OR guild_id=?2) AND (?3 IS NULL OR channel_id=?3)
             AND kind NOT IN ('link','image') AND NOT(kind='search' AND outcome='music')";
        let args = params![day, guild, channel];
        let mut stats=self.db.query_row(&format!(
            "SELECT COUNT(*),COALESCE(SUM(output),0),COALESCE(SUM(cost),0),
                COALESCE(SUM(hit) FILTER(WHERE kind IN ('mention','proactive') AND NOT {estimated} AND outcome NOT IN ('error','uncertain')),0),
                COALESCE(SUM(miss) FILTER(WHERE kind IN ('mention','proactive') AND NOT {estimated} AND outcome NOT IN ('error','uncertain')),0),
                COUNT(*) FILTER(WHERE {estimated} OR outcome='uncertain')
             FROM usage WHERE {filter}"),args,|r|Ok(DayStats{
               calls:r.get(0)?,output:r.get(1)?,cost:r.get(2)?,hit:r.get(3)?,miss:r.get(4)?,estimates:r.get(5)?,..Default::default()
             }))?;
        let total = stats.hit + stats.miss;
        stats.hit_rate = (total != 0).then_some(stats.hit as f64 / total as f64);
        stats.outcomes = self
            .db
            .prepare(&format!(
                "SELECT outcome,COUNT(*) FROM usage WHERE {filter} GROUP BY outcome"
            ))?
            .query_map(args, |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_>>()?;
        Ok(stats)
    }
}
