//! 连通频道共用一份以负数为键的记录。原频道的记录保留，断开时只取回本次加入之后自己的部分。

use super::{Store, chat::trim_msgmap, now};
use rusqlite::{Connection, OptionalExtension, Result, params};
use std::{collections::BTreeMap, fmt};

#[derive(Debug)]
pub enum SyncError {
    SameChannel,
    AlreadyLinked,
    DifferentGroups,
    NotLinked,
    Unavailable,
    Busy,
    Exhausted,
    Database(rusqlite::Error),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SameChannel => "不能把一个频道连到它自己。",
            Self::AlreadyLinked => "这两个频道已经连通了。",
            Self::DifferentGroups => "两个频道都已经在别的连通组里了：先把其中一个断开。",
            Self::NotLinked => "这个频道没有连通。",
            Self::Unavailable => "只能连通已确认归属的公开文字频道。",
            Self::Busy => "还有对话正在进行，请等本轮结束后重试。",
            Self::Exhausted => "连通组编号已用尽。",
            Self::Database(_) => "操作连通组时无法读写数据库。",
        })
    }
}

impl std::error::Error for SyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for SyncError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

pub type Channel<'a> = (i64, i64, &'a str);
pub type Unlinked = (i64, Vec<i64>, Vec<i64>);

fn allocate_sync(db: &Connection) -> Result<i64, SyncError> {
    // 编号表单独还原过时，仍不能覆盖已有的负数记录。
    let next: i64 = db
        .query_row("SELECT next_no FROM chat_sync_seq WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(1);
    let low: i64 = db.query_row(
        "SELECT COALESCE(MIN(channel_id),0) FROM conversations",
        [],
        |r| r.get(0),
    )?;
    let floor = 1_i64.checked_sub(low.min(0)).ok_or(SyncError::Exhausted)?;
    let no = next.max(floor);
    db.execute(
        "INSERT INTO chat_sync_seq (id,next_no) VALUES (1,?)
         ON CONFLICT(id) DO UPDATE SET next_no=excluded.next_no",
        [no.checked_add(1).ok_or(SyncError::Exhausted)?],
    )?;
    Ok(-no)
}

/// 原频道在连通期间可能被不识别连通组的旧版本写入过。此时避免混用已重复的消息编号。
fn take_back(
    db: &Connection,
    sync: i64,
    channel: i64,
    shared: (i64, i64),
    at: f64,
    keep: bool,
) -> Result<()> {
    let (guild, joined_turn, joined_sid, joined_next): (i64, i64, i64, i64) = db.query_row(
        "SELECT guild_id, joined_turn, joined_sid, joined_next FROM chat_syncs WHERE channel_id=?",
        [channel],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let (own_next, own_reviewed): (i64, i64) = db
        .query_row(
            "SELECT next_short_id, reviewed_upto FROM conversations WHERE channel_id=?",
            [channel],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or((1, 0));
    if joined_next != 0 && own_next > joined_next {
        if keep {
            db.execute(
                "INSERT OR REPLACE INTO chat_sync_kept (sync_id,channel_id,from_turn) VALUES (?,?,?)",
                [sync,channel,joined_turn],
            )?;
        }
        return Ok(());
    }

    let (shared_next, shared_reviewed) = shared;
    let last: i64 = db.query_row(
        "SELECT COALESCE(MAX(id),0) FROM turns WHERE channel_id=?",
        [channel],
        |r| r.get(0),
    )?;
    let pending = db
        .prepare("SELECT 1 FROM turns WHERE channel_id=? AND id>? AND reviewed=0 LIMIT 1")?
        .exists([channel, own_reviewed])?;

    // 原样复制 JSON，避免解码大型附件，也不会复制别的频道的摘要。
    db.execute(
        "INSERT INTO turns (channel_id, role, content, created_at, origin, reviewed)
         SELECT ?1, role, content, created_at, NULL, (id<=?2 OR reviewed)
         FROM turns WHERE channel_id=?3 AND origin=?1 AND id>?4 ORDER BY id",
        [channel, shared_reviewed, sync, joined_turn],
    )?;
    // 带回的记录有新 id。按复制顺序对应，不能假定原始 id 连续。
    let positions = "WITH old AS (
             SELECT id, row_number() OVER (ORDER BY id) n FROM turns
             WHERE channel_id=?1 AND origin=?2 AND id>?3
         ), new AS (
             SELECT id, row_number() OVER (ORDER BY id) n FROM turns
             WHERE channel_id=?2 AND id>?4
         )";
    db.execute(
        &format!(
            "{positions} INSERT INTO turn_sources(turn_id,fragment,source_channel,source_message)
         SELECT new.id,s.fragment,s.source_channel,s.source_message
         FROM old JOIN new USING(n) JOIN turn_sources s ON s.turn_id=old.id"
        ),
        [sync, channel, joined_turn, last],
    )?;
    db.execute(
        &format!(
            "{positions} INSERT INTO document_sources(turn_id,short_id,sources)
         SELECT new.id,s.short_id,s.sources
         FROM old JOIN new USING(n) JOIN document_sources s ON s.turn_id=old.id"
        ),
        [sync, channel, joined_turn, last],
    )?;
    // 单条标记跟随记录，整份进度只可跨过连续整理完的部分，不能跳过原频道积压的记录。
    let mut reviewed = 0_i64;
    if !pending {
        let mut stmt =
            db.prepare("SELECT id, reviewed FROM turns WHERE channel_id=? AND id>? ORDER BY id")?;
        let mut rows = stmt.query([channel, last])?;
        while let Some(row) = rows.next()? {
            if !row.get::<_, bool>(1)? {
                break;
            }
            reviewed = row.get(0)?;
        }
    }
    db.execute(
        "INSERT OR IGNORE INTO msgmap (channel_id, short_id, message_id, author_id, author_name, origin)
         SELECT ?1, short_id, message_id, author_id, author_name, NULL FROM msgmap
         WHERE channel_id=?2 AND origin=?1 AND short_id>=?3",
        [channel,sync,joined_sid],
    )?;
    let next = own_next.max(shared_next);
    db.execute(
        "INSERT INTO conversations (channel_id, guild_id, summary, next_short_id, updated_at, reviewed_upto, took_back)
         VALUES (?, ?, NULL, ?, ?, ?, 1) ON CONFLICT(channel_id) DO UPDATE SET
         next_short_id=MAX(conversations.next_short_id,excluded.next_short_id), updated_at=excluded.updated_at,
         reviewed_upto=MAX(conversations.reviewed_upto,excluded.reviewed_upto), took_back=1",
        params![channel,guild,next,at,reviewed],
    )?;
    trim_msgmap(db, channel, next, true)
}

impl Store {
    pub fn sync_of(&self, channel_id: i64) -> Result<Option<i64>> {
        self.db
            .prepare_cached("SELECT sync_id FROM chat_syncs WHERE channel_id=?")?
            .query_row([channel_id], |r| r.get(0))
            .optional()
    }

    pub fn conversation_key(&self, channel_id: i64) -> Result<i64> {
        Ok(self.sync_of(channel_id)?.unwrap_or(channel_id))
    }

    pub fn sync_members(&self, sync: i64) -> Result<Vec<i64>> {
        self.db
            .prepare_cached(
                "SELECT channel_id FROM chat_syncs WHERE sync_id=? ORDER BY joined_at, channel_id",
            )?
            .query_map([sync], |r| r.get(0))?
            .collect()
    }

    /// 外层按组创建顺序，内层按本次加入顺序。
    pub fn syncs(&self) -> Result<Vec<(i64, Vec<i64>)>> {
        let mut stmt = self.db.prepare(
            "SELECT sync_id, channel_id FROM chat_syncs ORDER BY sync_id DESC, joined_at, channel_id"
        )?;
        let mut out: Vec<(i64, Vec<i64>)> = Vec::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let sync = row.get(0)?;
            let channel = row.get(1)?;
            if let Some((id, members)) = out.last_mut()
                && *id == sync
            {
                members.push(channel);
            } else {
                out.push((sync, vec![channel]));
            }
        }
        Ok(out)
    }

    pub fn sync_place(&self, channel_id: i64) -> Result<Option<(i64, String)>> {
        self.db
            .query_row(
                "SELECT guild_id,name FROM chat_syncs WHERE channel_id=?",
                [channel_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }

    /// 两个独立频道建新组，目标频道先加入。已有组只接收未连通的频道。
    pub fn link_channels(
        &self,
        channel: Channel<'_>,
        other: Channel<'_>,
        at: f64,
    ) -> Result<(i64, Vec<i64>), SyncError> {
        self.link_channels_checked(channel, other, at, false)
    }

    /// 引擎接入新成员时，在加入的同一事务中阻止读取尚未核对可见范围的历史。
    pub(crate) fn link_channels_checked(
        &self,
        channel: Channel<'_>,
        other: Channel<'_>,
        at: f64,
        pending_check: bool,
    ) -> Result<(i64, Vec<i64>), SyncError> {
        if channel.0 == other.0 {
            return Err(SyncError::SameChannel);
        }
        let tx = self.db.unchecked_transaction()?;
        let (sync, joining) = match (self.sync_of(channel.0)?, self.sync_of(other.0)?) {
            (Some(a), Some(b)) => {
                return Err(if a == b {
                    SyncError::AlreadyLinked
                } else {
                    SyncError::DifferentGroups
                });
            }
            (Some(a), None) => (a, vec![other]),
            (None, Some(b)) => (b, vec![channel]),
            (None, None) => (allocate_sync(&tx)?, vec![other, channel]),
        };
        let mut start = self.next_short_id(sync)?.max(1);
        let mut arrivals = Vec::new();
        for (cid, gid, name) in joining {
            let own_next = self.next_short_id(cid)?;
            start = start.max(own_next);
            arrivals.push((cid, gid, name, own_next));
        }
        tx.execute(
            "INSERT INTO conversations (channel_id, guild_id, summary, next_short_id, updated_at)
             VALUES (?, 0, NULL, ?, ?) ON CONFLICT(channel_id) DO UPDATE SET
             next_short_id=MAX(conversations.next_short_id,excluded.next_short_id)",
            params![sync, start, at],
        )?;
        let mut last: Option<f64> =
            tx.query_row("SELECT MAX(joined_at) FROM chat_syncs", [], |r| r.get(0))?;
        let newest: i64 =
            tx.query_row("SELECT COALESCE(MAX(id),0) FROM turns", [], |r| r.get(0))?;
        let mut ids = Vec::new();
        for (cid, gid, name, own_next) in arrivals {
            let joined = last.map_or(at, |t| at.max(t + 0.001));
            last = Some(joined);
            tx.execute(
                "INSERT INTO chat_syncs (channel_id, sync_id, guild_id, name, joined_at, joined_turn, joined_sid, joined_next)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![cid,sync,gid,name,joined,newest,start,own_next],
            )?;
            // 重新加入时从新的边界开始整理，清除旧的补偿标记。
            tx.execute(
                "DELETE FROM chat_sync_kept WHERE sync_id=? AND channel_id=?",
                [sync, cid],
            )?;
            ids.push(cid);
        }
        if pending_check {
            self.mark_scrub(sync, false, false)?;
        }
        tx.commit()?;
        Ok((sync, ids))
    }

    /// 只剩一个频道时同时断开它并删除组记录。所有复制和清理在同一事务内完成。
    pub fn unlink_channel(&self, channel_id: i64, at: f64) -> Result<Unlinked, SyncError> {
        let tx = self.db.unchecked_transaction()?;
        let sync = self.sync_of(channel_id)?.ok_or(SyncError::NotLinked)?;
        let mut rest = self.sync_members(sync)?;
        rest.retain(|&id| id != channel_id);
        let mut leaving = vec![channel_id];
        if rest.len() <= 1 {
            leaving.append(&mut rest);
        }
        let shared = tx
            .query_row(
                "SELECT next_short_id, reviewed_upto FROM conversations WHERE channel_id=?",
                [sync],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or((1, 0));
        for &cid in &leaving {
            take_back(&tx, sync, cid, shared, at, !rest.is_empty())?;
            tx.execute("DELETE FROM chat_syncs WHERE channel_id=?", [cid])?;
        }
        if rest.is_empty() {
            for sql in [
                "DELETE FROM turns WHERE channel_id=?",
                "DELETE FROM msgmap WHERE channel_id=?",
                "DELETE FROM conversations WHERE channel_id=?",
                "DELETE FROM chat_sync_summary WHERE sync_id=?",
                "DELETE FROM chat_sync_kept WHERE sync_id=?",
                "DELETE FROM chat_unvetted WHERE channel_id=?",
                "DELETE FROM chat_sync_scrub WHERE sync_id=?",
            ] {
                tx.execute(sql, [sync])?;
            }
        }
        tx.commit()?;
        Ok((sync, leaving, rest))
    }

    pub fn raise_join_marks(&self, channel_id: i64, own_next: i64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        if let Some(sync) = self.sync_of(channel_id)? {
            tx.execute(
                "UPDATE chat_syncs SET joined_next=MAX(joined_next, ?1), joined_sid=MAX(joined_sid, ?1)
                 WHERE channel_id=?2", [own_next,channel_id],
            )?;
            tx.execute(
                "UPDATE conversations SET next_short_id=MAX(next_short_id, ?) WHERE channel_id=?",
                [own_next, sync],
            )?;
        }
        tx.commit()
    }

    pub fn sync_joined_turns(&self, sync: i64) -> Result<BTreeMap<i64, i64>> {
        // 同一频道如同时存在两类标记，只认本轮加入标记。
        self.db
            .prepare(
                "SELECT k.channel_id, k.from_turn FROM chat_sync_kept k WHERE k.sync_id=?1
                 AND NOT EXISTS (SELECT 1 FROM chat_syncs s
                                 WHERE s.channel_id=k.channel_id AND s.sync_id=k.sync_id)
                 UNION ALL SELECT channel_id, joined_turn FROM chat_syncs WHERE sync_id=?1",
            )?
            .query_map([sync], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn stale_syncs(&self) -> Result<Vec<i64>> {
        self.db.prepare(
            "SELECT s.channel_id FROM chat_syncs s JOIN conversations c ON c.channel_id=s.channel_id
             WHERE s.joined_next>0 AND c.next_short_id>s.joined_next ORDER BY s.channel_id"
        )?.query_map([],|r|r.get(0))?.collect()
    }

    pub fn origin_syncs(&self, channel_id: i64) -> Result<Vec<i64>> {
        self.db
            .prepare(
                "SELECT DISTINCT channel_id FROM turns WHERE origin=?1 AND channel_id<0
             UNION SELECT sync_id FROM chat_sync_summary WHERE channel_id=?1 ORDER BY 1 DESC",
            )?
            .query_map([channel_id], |r| r.get(0))?
            .collect()
    }

    /// 原成员只在摘要包含它的内容时才清除摘要。仍在组内时按原规则清除整份。
    pub fn drop_origin(&self, sync: i64, channel_id: i64, member: bool) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let ids = [sync, channel_id];
        let in_summary = member
            || tx
                .prepare("SELECT 1 FROM chat_sync_summary WHERE sync_id=? AND channel_id=?")?
                .exists(ids)?;
        tx.execute("DELETE FROM turns WHERE channel_id=? AND origin=?", ids)?;
        tx.execute("DELETE FROM msgmap WHERE channel_id=? AND origin=?", ids)?;
        let (mut turns, edits) = self.load_unvetted(sync)?;
        if !turns.is_empty() || !edits.is_empty() {
            let remaining = self.turn_ids(sync)?;
            turns.retain(|id| remaining.contains(id));
            let edits = self
                .message_rows(sync, &edits.into_iter().collect::<Vec<_>>())?
                .into_keys()
                .collect::<Vec<_>>();
            self.save_unvetted(sync, &turns, &edits)?;
        }
        if in_summary {
            tx.execute(
                "UPDATE conversations SET summary=NULL, updated_at=? WHERE channel_id=?",
                params![now(), sync],
            )?;
            tx.execute("DELETE FROM chat_sync_summary WHERE sync_id=?", [sync])?;
        }
        tx.execute(
            "DELETE FROM chat_sync_kept WHERE sync_id=? AND channel_id=?",
            ids,
        )?;
        tx.commit()
    }

    pub fn mark_scrub(&self, sync: i64, lookups: bool, whole: bool) -> Result<()> {
        self.db.execute(
            "INSERT INTO chat_sync_scrub (sync_id,lookups,whole) VALUES (?,?,?)
             ON CONFLICT(sync_id) DO UPDATE SET lookups=MAX(lookups,excluded.lookups), whole=MAX(whole,excluded.whole)",
            params![sync,lookups,whole],
        )?;
        Ok(())
    }

    pub fn pending_scrubs(&self) -> Result<BTreeMap<i64, (bool, bool)>> {
        self.db
            .prepare("SELECT sync_id,lookups,whole FROM chat_sync_scrub")?
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect()
    }

    pub fn pending_scrub(&self, sync: i64) -> Result<Option<(bool, bool)>> {
        self.db
            .query_row(
                "SELECT lookups,whole FROM chat_sync_scrub WHERE sync_id=?",
                [sync],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }

    pub fn clear_scrub(&self, sync: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM chat_sync_scrub WHERE sync_id=?", [sync])?;
        Ok(())
    }
}
