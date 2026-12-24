//! 只在本库持久化组成员和退出进度。三库间的复制和清理由 groups 依次执行。
use super::Store;
use rusqlite::{Error, OptionalExtension, Result, params};

impl Store {
    pub fn memory_scope(&self, guild_id: i64) -> Result<i64> {
        Ok(self.group_of(guild_id)?.unwrap_or(guild_id))
    }

    pub fn group_of(&self, guild_id: i64) -> Result<Option<i64>> {
        self.db
            .prepare_cached("SELECT group_id FROM server_groups WHERE guild_id=?")?
            .query_row([guild_id], |r| r.get(0))
            .optional()
    }

    pub fn group_members(&self, group_id: i64) -> Result<Vec<i64>> {
        self.db
            .prepare_cached(
                "SELECT guild_id FROM server_groups WHERE group_id=? ORDER BY joined_at,guild_id",
            )?
            .query_map([group_id], |r| r.get(0))?
            .collect()
    }

    /// 组号依次为 -1、-2、…，组内始终按加入顺序返回。
    pub fn groups(&self) -> Result<Vec<(i64, Vec<i64>)>> {
        let mut query = self.db.prepare(
            "SELECT group_id,guild_id FROM server_groups ORDER BY group_id DESC,joined_at,guild_id",
        )?;
        let mut rows = query.query([])?;
        let mut groups: Vec<(i64, Vec<i64>)> = Vec::new();
        while let Some(row) = rows.next()? {
            let (group, guild) = (row.get::<_, i64>(0)?, row.get::<_, i64>(1)?);
            match groups.last_mut() {
                Some((last, members)) if *last == group => members.push(guild),
                _ => groups.push((group, vec![guild])),
            }
        }
        Ok(groups)
    }

    /// 另外两个库可能单独恢复自备份，分配时跳过那些库中出现过的负编号。
    pub fn new_group_id(&self, lowest: i64) -> Result<i64> {
        let tx = self.db.unchecked_transaction()?;
        let next: i64 = tx
            .query_row("SELECT next_no FROM server_group_seq WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(1);
        let number = next.max(
            1_i64
                .checked_sub(lowest.min(0))
                .ok_or(Error::InvalidQuery)?,
        );
        let following = number.checked_add(1).ok_or(Error::InvalidQuery)?;
        tx.execute(
            "INSERT INTO server_group_seq (id,next_no) VALUES (1,?)
                    ON CONFLICT(id) DO UPDATE SET next_no=excluded.next_no",
            [following],
        )?;
        tx.commit()?;
        Ok(-number)
    }

    pub fn join_group(&self, guild_id: i64, group_id: i64, now: f64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("INSERT INTO server_groups(guild_id,group_id,joined_at)
            VALUES(?1,?2,MAX(?3,COALESCE((SELECT MAX(joined_at)+0.001 FROM server_groups WHERE guild_id!=?1),?3)))
            ON CONFLICT(guild_id) DO UPDATE SET group_id=excluded.group_id,joined_at=excluded.joined_at",
            params![guild_id,group_id,now])?;
        tx.execute(
            "DELETE FROM server_group_leaving WHERE guild_id=?",
            [guild_id],
        )?;
        tx.commit()?;
        self.bump(guild_id);
        Ok(())
    }

    pub fn start_leaving(&self, guild_id: i64, now: f64) -> Result<()> {
        self.db.execute("INSERT INTO server_group_leaving(guild_id,group_id,at)
            SELECT guild_id,group_id,MAX(?2,COALESCE((SELECT MAX(at)+0.001 FROM server_group_leaving),?2))
            FROM server_groups WHERE guild_id=?1
            ON CONFLICT(guild_id) DO UPDATE SET group_id=excluded.group_id,at=excluded.at",
            params![guild_id,now])?;
        Ok(())
    }

    /// 已拿到副本才能取消映射。退出记录留到其余清理全部成功再删。
    pub fn unmap(&self, guild_id: i64) -> Result<()> {
        if self
            .db
            .execute("DELETE FROM server_groups WHERE guild_id=?", [guild_id])?
            != 0
        {
            self.bump(guild_id);
        }
        Ok(())
    }

    fn bump(&self, guild_id: i64) {
        *self.epochs.borrow_mut().entry(guild_id).or_default() += 1;
    }

    pub fn group_epoch(&self, guild_id: i64) -> u64 {
        self.epochs.borrow().get(&guild_id).copied().unwrap_or(0)
    }

    pub fn leaving(&self) -> Result<Vec<(i64, i64)>> {
        self.db
            .prepare("SELECT guild_id,group_id FROM server_group_leaving ORDER BY at,guild_id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn done_leaving(&self, guild_id: i64) -> Result<()> {
        self.db.execute(
            "DELETE FROM server_group_leaving WHERE guild_id=?",
            [guild_id],
        )?;
        Ok(())
    }
}
