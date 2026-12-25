//! 对话记录与消息编号。追加、压缩和批量修订都在事务成功后才更新内存。

use super::{Store, decode, encode, now};
use rusqlite::{Connection, OptionalExtension, Result, params, params_from_iter};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const MSGMAP_KEEP: i64 = 3000;

#[derive(Clone, PartialEq)]
pub struct Turn {
    pub id: i64,
    pub role: String,
    pub content: Value,
    pub created_at: f64,
    pub origin: Option<i64>,
}

#[derive(Clone, PartialEq)]
pub struct Conversation {
    /// 频道 ID，或连通组的负数 ID。组内每条记录另存来源频道。
    pub channel_id: i64,
    pub guild_id: i64,
    pub summary: Option<String>,
    pub next_short_id: i64,
    pub turns: Vec<Turn>,
    pub reviewed_upto: i64,
    pub sparse: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Assignment {
    pub short_id: i64,
    pub message_id: i64,
    pub author_id: Option<i64>,
    pub author_name: Option<String>,
}

impl Assignment {
    pub fn new(short_id: i64, message_id: i64) -> Self {
        Self {
            short_id,
            message_id,
            author_id: None,
            author_name: None,
        }
    }

    pub fn with_author(mut self, user: i64, name: impl Into<String>) -> Self {
        self.author_id = Some(user);
        self.author_name = Some(name.into());
        self
    }
}

pub type MessageRows = BTreeMap<i64, Vec<(i64, Option<String>)>>;
pub type AttachedMemory = (i64, i64, i64, String);

// 在分批之前去重，避免同一个消息在不同批次里重复返回。SQL 只拼接占位符。
fn batches(ids: &[i64], mut run: impl FnMut(&str, &[i64]) -> Result<()>) -> Result<()> {
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    for chunk in sorted.chunks(500) {
        let marks = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        run(&marks, chunk)?;
    }
    Ok(())
}

pub(super) fn trim_msgmap(db: &Connection, key: i64, next: i64, sparse: bool) -> Result<()> {
    if key < 0 || sparse {
        // 加新频道和断开拿回记录都会跳号。按条数保留，确保旧消息依旧能删改。
        db.execute(
            "DELETE FROM msgmap WHERE channel_id=?1 AND short_id < (
             SELECT short_id FROM msgmap WHERE channel_id=?1 ORDER BY short_id DESC LIMIT 1 OFFSET ?2)",
            [key, MSGMAP_KEEP - 1],
        )?;
    } else {
        db.execute(
            "DELETE FROM msgmap WHERE channel_id=? AND short_id < ?",
            [key, next.saturating_sub(MSGMAP_KEEP)],
        )?;
    }
    Ok(())
}

impl Store {
    /// 只探测复查门槛，不读取正文。按 (channel_id, id) 索引从上次进度之后查找，
    /// 找到第 minimum 条 user 记录即可停。冷启动时安静时长以最新记录（包括助手回复）为准。
    pub(crate) fn pending_review_at(&self, key: i64, minimum: usize) -> Result<Option<f64>> {
        self.db
            .prepare_cached(
                "SELECT (SELECT created_at FROM turns WHERE channel_id=?1 ORDER BY id DESC LIMIT 1)
                 WHERE EXISTS (
                     SELECT 1 FROM turns
                     WHERE channel_id=?1 AND id>COALESCE(
                         (SELECT reviewed_upto FROM conversations WHERE channel_id=?1), 0
                     ) AND role='user'
                     LIMIT 1 OFFSET ?2
                 )",
            )?
            .query_row(params![key, minimum.saturating_sub(1)], |row| row.get(0))
            .optional()
    }

    pub fn load_conversation(&self, channel_id: i64, guild_id: i64) -> Result<Conversation> {
        let mut conv = Conversation {
            channel_id,
            guild_id,
            summary: None,
            next_short_id: 1,
            turns: Vec::new(),
            reviewed_upto: 0,
            sparse: false,
        };
        self.db
            .query_row(
                "SELECT summary, next_short_id, reviewed_upto, took_back
             FROM conversations WHERE channel_id=?",
                [channel_id],
                |r| {
                    conv.summary = r.get(0)?;
                    conv.next_short_id = r.get(1)?;
                    conv.reviewed_upto = r.get(2)?;
                    conv.sparse = r.get(3)?;
                    Ok(())
                },
            )
            .optional()?;
        conv.turns = self.record_turns(channel_id)?;
        Ok(conv)
    }

    pub fn record_turns(&self, key: i64) -> Result<Vec<Turn>> {
        let mut stmt = self.db.prepare(
            "SELECT id, role, content, created_at, origin FROM turns
             WHERE channel_id=? ORDER BY id",
        )?;
        stmt.query_map([key], |r| {
            Ok(Turn {
                id: r.get(0)?,
                role: r.get(1)?,
                content: decode(r.get_ref(2)?.as_str()?)?,
                created_at: r.get(3)?,
                origin: r.get(4)?,
            })
        })?
        .collect()
    }

    pub fn turn_content(&self, turn_id: i64) -> Result<Option<Value>> {
        self.db
            .query_row("SELECT content FROM turns WHERE id=?", [turn_id], |r| {
                decode(r.get_ref(0)?.as_str()?)
            })
            .optional()
    }

    pub fn update_turn(&self, turn_id: i64, content: &Value) -> Result<()> {
        self.db.execute(
            "UPDATE turns SET content=? WHERE id=?",
            params![encode(content)?, turn_id],
        )?;
        Ok(())
    }

    pub fn update_turns(&self, pairs: &[(i64, Value)]) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE turns SET content=? WHERE id=?")?;
            for (turn_id, content) in pairs {
                stmt.execute(params![encode(content)?, turn_id])?;
            }
        }
        tx.commit()
    }

    /// 调用方在分配本轮消息编号时递增 next_short_id。失败时不向内存追加记录。
    pub fn append_round(
        &self,
        conv: &mut Conversation,
        user_content: Value,
        assistant_content: &str,
        assigned: &[Assignment],
        now: f64,
        origin: Option<i64>,
    ) -> Result<()> {
        self.append_round_with(
            conv,
            user_content,
            assistant_content,
            assigned,
            now,
            origin,
            |_, _| Ok(()),
        )
    }

    /// 让私信来源、未审核的连通发言等撤回索引与正文同时落库，避免部分提交。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn append_round_with(
        &self,
        conv: &mut Conversation,
        user_content: Value,
        assistant_content: &str,
        assigned: &[Assignment],
        now: f64,
        origin: Option<i64>,
        mark: impl FnOnce(i64, i64) -> Result<()>,
    ) -> Result<()> {
        let key = conv.channel_id;
        let tx = self.db.unchecked_transaction()?;
        let insert = |role: &str, content: Value| -> Result<Turn> {
            tx.execute(
                "INSERT INTO turns (channel_id, role, content, created_at, origin) VALUES (?, ?, ?, ?, ?)",
                params![key,role,encode(&content)?,now,origin],
            )?;
            Ok(Turn {
                id: tx.last_insert_rowid(),
                role: role.to_owned(),
                content,
                created_at: now,
                origin,
            })
        };
        let user = insert("user", user_content)?;
        let assistant = insert("assistant", Value::from(assistant_content))?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO msgmap (channel_id, short_id, message_id, author_id, author_name, origin)
                 VALUES (?, ?, ?, ?, ?, ?)"
            )?;
            for a in assigned {
                stmt.execute(params![
                    key,
                    a.short_id,
                    a.message_id,
                    a.author_id,
                    a.author_name,
                    origin
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO conversations (channel_id, guild_id, summary, next_short_id, updated_at)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(channel_id) DO UPDATE SET
             next_short_id=excluded.next_short_id, updated_at=excluded.updated_at",
            params![key, conv.guild_id, conv.summary, conv.next_short_id, now],
        )?;
        trim_msgmap(&tx, key, conv.next_short_id, conv.sparse)?;
        mark(user.id, assistant.id)?;
        tx.commit()?;
        conv.turns.extend([user, assistant]);
        Ok(())
    }

    /// 在 append_round_with 的事务里追加查卡、翻记录的结果及最终回复。
    pub(crate) fn append_lookup(
        &self,
        key: i64,
        content: &Value,
        answer: &str,
        at: f64,
        origin: Option<i64>,
    ) -> Result<(i64, i64)> {
        if self.db.is_autocommit() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut insert = self.db.prepare_cached(
            "INSERT INTO turns(channel_id,role,content,created_at,origin) VALUES (?,?,?,?,?)",
        )?;
        let user = insert.insert(params![key, "user", encode(content)?, at, origin])?;
        let assistant = insert.insert(params![key, "assistant", encode(answer)?, at, origin])?;
        Ok((user, assistant))
    }

    /// 只加载最近的编号。还原反向索引时按编号从大到小遍历，保留同一消息的最新编号。
    pub fn load_msgmap(&self, key: i64) -> Result<BTreeMap<i64, i64>> {
        let mut stmt = self.db.prepare(
            "SELECT short_id, message_id FROM msgmap
             WHERE channel_id=? ORDER BY short_id DESC LIMIT ?",
        )?;
        stmt.query_map([key, MSGMAP_KEEP], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn load_msg_origins(&self, key: i64) -> Result<BTreeMap<i64, i64>> {
        let mut stmt = self.db.prepare(
            "SELECT short_id, origin FROM msgmap WHERE channel_id=? AND origin IS NOT NULL
             ORDER BY short_id DESC LIMIT ?",
        )?;
        stmt.query_map([key, MSGMAP_KEEP], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn load_authors(
        &self,
        key: i64,
        short_ids: &[i64],
    ) -> Result<BTreeMap<i64, (i64, String)>> {
        let mut authors = BTreeMap::new();
        batches(short_ids, |marks, ids| {
            let mut stmt = self.db.prepare(&format!(
                "SELECT short_id, author_id, COALESCE(author_name,'') FROM msgmap
                 WHERE channel_id=? AND short_id IN ({marks}) AND author_id IS NOT NULL"
            ))?;
            let mut rows = stmt.query(params_from_iter(std::iter::once(&key).chain(ids)))?;
            while let Some(r) = rows.next()? {
                authors.insert(r.get(0)?, (r.get(1)?, r.get(2)?));
            }
            Ok(())
        })?;
        Ok(authors)
    }

    pub fn recent_authors(
        &self,
        key: i64,
        limit: usize,
        origin: Option<i64>,
    ) -> Result<Vec<(i64, String)>> {
        let mut seen = BTreeSet::new();
        let mut authors = Vec::new();
        let mut stmt = self.db.prepare(
            "SELECT author_id, author_name FROM msgmap WHERE channel_id=?1 AND author_id IS NOT NULL
             AND (?2 IS NULL OR origin=?2) ORDER BY short_id DESC LIMIT ?3"
        )?;
        let mut rows = stmt.query(params![key, origin, limit.saturating_mul(5)])?;
        while let Some(r) = rows.next()? {
            let id = r.get(0)?;
            if let Some(name) = r.get::<_, Option<String>>(1)?
                && !name.is_empty()
                && seen.insert(id)
            {
                authors.push((id, name));
                if authors.len() == limit {
                    break;
                }
            }
        }
        Ok(authors)
    }

    pub fn message_rows(&self, key: i64, message_ids: &[i64]) -> Result<MessageRows> {
        let mut out = MessageRows::new();
        batches(message_ids, |marks, ids| {
            let mut stmt = self.db.prepare(&format!(
                "SELECT short_id, message_id, author_name FROM msgmap
                 WHERE channel_id=? AND message_id IN ({marks}) ORDER BY short_id"
            ))?;
            let mut rows = stmt.query(params_from_iter(std::iter::once(&key).chain(ids)))?;
            while let Some(r) = rows.next()? {
                out.entry(r.get(1)?)
                    .or_default()
                    .push((r.get(0)?, r.get(2)?));
            }
            Ok(())
        })?;
        Ok(out)
    }

    pub fn message_keys(&self, message_ids: &[i64]) -> Result<BTreeSet<i64>> {
        let mut out = BTreeSet::new();
        batches(message_ids, |marks, ids| {
            let mut stmt = self.db.prepare(&format!(
                "SELECT DISTINCT channel_id FROM msgmap WHERE message_id IN ({marks})"
            ))?;
            let mut rows = stmt.query(params_from_iter(ids))?;
            while let Some(r) = rows.next()? {
                out.insert(r.get(0)?);
            }
            Ok(())
        })?;
        Ok(out)
    }

    pub fn msg_origins(&self, key: i64, short_ids: &[i64]) -> Result<BTreeMap<i64, i64>> {
        let mut out = BTreeMap::new();
        batches(short_ids, |marks, ids| {
            let mut stmt = self.db.prepare(&format!(
                "SELECT short_id, origin FROM msgmap WHERE channel_id=? AND short_id IN ({marks}) AND origin IS NOT NULL"
            ))?;
            let mut rows = stmt.query(params_from_iter(std::iter::once(&key).chain(ids)))?;
            while let Some(r) = rows.next()? {
                out.insert(r.get(0)?, r.get(1)?);
            }
            Ok(())
        })?;
        Ok(out)
    }

    pub fn next_short_id(&self, key: i64) -> Result<i64> {
        Ok(self
            .db
            .query_row(
                "SELECT next_short_id FROM conversations WHERE channel_id=?",
                [key],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(1))
    }

    pub fn note_dm_memory(&self, turn_id: i64, key: i64, user_id: i64, name: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO dm_memory_attached (turn_id, channel_id, user_id, name) VALUES (?, ?, ?, ?)
             ON CONFLICT(turn_id, user_id) DO UPDATE SET name=excluded.name",
            params![turn_id,key,user_id,name],
        )?;
        Ok(())
    }

    pub fn dm_memory_turns(
        &self,
        user_id: Option<i64>,
        guild_id: Option<i64>,
    ) -> Result<Vec<AttachedMemory>> {
        // 只撤回某位用户的记忆时，保留 SQLite 使用 user_id 索引的条件。
        let mut sql = String::from(
            "SELECT a.turn_id, a.channel_id, a.user_id, a.name FROM dm_memory_attached a",
        );
        if guild_id.is_some() {
            sql.push_str(" JOIN conversations c ON c.channel_id=a.channel_id AND c.guild_id=?");
        }
        if user_id.is_some() {
            sql.push_str(" WHERE a.user_id=?");
        }
        sql.push_str(" ORDER BY a.turn_id");
        let mut stmt = self.db.prepare_cached(&sql)?;
        let args = params_from_iter(guild_id.into_iter().chain(user_id));
        stmt.query_map(args, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
    }

    pub fn forget_dm_memory(&self, pairs: &[(i64, i64)]) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare("DELETE FROM dm_memory_attached WHERE turn_id=? AND user_id=?")?;
            for &(turn_id, user_id) in pairs {
                stmt.execute([turn_id, user_id])?;
            }
        }
        tx.commit()
    }

    pub fn dm_noticed(&self, user_id: i64, what: &str) -> Result<bool> {
        self.db
            .prepare("SELECT 1 FROM dm_notices WHERE user_id=? AND what=?")?
            .exists(params![user_id, what])
    }

    pub fn mark_dm_noticed(&self, user_id: i64, what: &str, now: f64) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO dm_notices (user_id,what,at) VALUES (?,?,?)",
            params![user_id, what, now],
        )?;
        Ok(())
    }

    pub fn set_reviewed(&self, conv: &mut Conversation, turn_id: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO conversations (channel_id, guild_id, summary, next_short_id, updated_at, reviewed_upto)
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(channel_id) DO UPDATE SET
             reviewed_upto=MAX(conversations.reviewed_upto, excluded.reviewed_upto)",
            params![conv.channel_id,conv.guild_id,conv.summary,conv.next_short_id,now(),turn_id],
        )?;
        conv.reviewed_upto = conv.reviewed_upto.max(turn_id);
        Ok(())
    }

    pub fn mark_reviewed(&self, turn_ids: &[i64]) -> Result<()> {
        if turn_ids.is_empty() {
            return Ok(());
        }
        let tx = self.db.unchecked_transaction()?;
        batches(turn_ids, |marks, ids| {
            tx.execute(
                &format!("UPDATE turns SET reviewed=1 WHERE id IN ({marks})"),
                params_from_iter(ids),
            )?;
            Ok(())
        })?;
        tx.commit()
    }

    pub fn reviewed_turns(&self, key: i64, after: i64) -> Result<BTreeSet<i64>> {
        self.db
            .prepare("SELECT id FROM turns WHERE channel_id=? AND id>? AND reviewed=1")?
            .query_map([key, after], |r| r.get(0))?
            .collect()
    }

    pub fn record_guild(&self, key: i64) -> Result<Option<i64>> {
        self.db
            .query_row(
                "SELECT guild_id FROM conversations WHERE channel_id=? AND guild_id<>0",
                [key],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn turn_ids(&self, key: i64) -> Result<BTreeSet<i64>> {
        self.db
            .prepare("SELECT id FROM turns WHERE channel_id=?")?
            .query_map([key], |r| r.get(0))?
            .collect()
    }

    pub fn load_unvetted(&self, key: i64) -> Result<(Vec<i64>, BTreeSet<i64>)> {
        Ok(self
            .db
            .query_row(
                "SELECT turns, edits FROM chat_unvetted WHERE channel_id=?",
                [key],
                |r| {
                    Ok((
                        decode(r.get_ref(0)?.as_str()?)?,
                        decode(r.get_ref(1)?.as_str()?)?,
                    ))
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn save_unvetted(&self, key: i64, turns: &[i64], edits: &[i64]) -> Result<()> {
        if turns.is_empty() && edits.is_empty() {
            self.db
                .execute("DELETE FROM chat_unvetted WHERE channel_id=?", [key])?;
        } else {
            let sorted = |values: &[i64]| encode(&values.iter().collect::<BTreeSet<_>>());
            self.db.execute(
                "INSERT OR REPLACE INTO chat_unvetted (channel_id, turns, edits) VALUES (?, ?, ?)",
                params![key, sorted(turns)?, sorted(edits)?],
            )?;
        }
        Ok(())
    }

    /// 记录涉及摘要的来源频道，确保频道离开后仍能撤回这部分信息。
    pub fn compact(
        &self,
        conv: &mut Conversation,
        summary: &str,
        remove_count: usize,
    ) -> Result<()> {
        if remove_count == 0 {
            return Ok(());
        }
        let removed = conv
            .turns
            .get(..remove_count)
            .ok_or_else(|| rusqlite::Error::InvalidParameterName("remove_count".into()))?;
        let key = conv.channel_id;
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM turns WHERE channel_id=? AND id<=?",
            [key, removed[remove_count - 1].id],
        )?;
        if key < 0 {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO chat_sync_summary (sync_id, channel_id) VALUES (?, ?)",
            )?;
            for origin in removed
                .iter()
                .filter_map(|t| t.origin)
                .collect::<BTreeSet<_>>()
            {
                stmt.execute([key, origin])?;
            }
        }
        tx.execute(
            "INSERT INTO conversations (channel_id, guild_id, summary, next_short_id, updated_at)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(channel_id) DO UPDATE SET
             summary=excluded.summary, updated_at=excluded.updated_at",
            params![key, conv.guild_id, summary, conv.next_short_id, now()],
        )?;
        tx.commit()?;
        conv.summary = Some(summary.into());
        conv.turns.drain(..remove_count);
        Ok(())
    }

    pub fn conversation_channels(&self, guild_id: i64) -> Result<Vec<i64>> {
        self.db.prepare(
            "SELECT channel_id FROM conversations c WHERE guild_id=?1 AND (summary IS NOT NULL
             OR EXISTS (SELECT 1 FROM turns t WHERE t.channel_id=c.channel_id))
             UNION SELECT s.channel_id FROM chat_syncs s WHERE s.guild_id=?1
             AND EXISTS (SELECT 1 FROM turns t WHERE t.channel_id=s.sync_id AND t.origin=s.channel_id)
             ORDER BY channel_id"
        )?.query_map([guild_id],|r|r.get(0))?.collect()
    }

    /// 私信换服由上层先清空原记录，再更新服务器归属。
    pub fn move_conversation(&self, channel_id: i64, guild_id: i64) -> Result<()> {
        self.db.execute(
            "UPDATE conversations SET guild_id=? WHERE channel_id=?",
            [guild_id, channel_id],
        )?;
        Ok(())
    }

    pub fn reset_conversation(&self, key: i64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("DELETE FROM turns WHERE channel_id=?", [key])?;
        tx.execute("DELETE FROM chat_unvetted WHERE channel_id=?", [key])?;
        tx.execute(
            "UPDATE conversations SET summary=NULL, updated_at=? WHERE channel_id=?",
            params![now(), key],
        )?;
        tx.commit()
    }
}
