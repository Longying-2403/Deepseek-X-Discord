//! 服务器长期记忆、私信记忆。编号只增不减，清空也不回收旧编号。

use super::MemoryStore;
use crate::textutil::one_line;
use rusqlite::{Connection, OptionalExtension, Result, Row, params, params_from_iter};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, PartialEq, Serialize)]
pub struct Memory {
    pub no: i64,
    pub text: String,
    pub updated_at: f64,
    pub via: String,
    /// 记录最初来自哪个服务器。组内整理时只能修改本服务器的条目。
    pub origin: Option<i64>,
}

#[derive(Clone, PartialEq, Serialize)]
pub struct DmMemory {
    pub no: i64,
    pub text: String,
    pub sensitive: bool,
    pub updated_at: f64,
    pub via: String,
    /// 本人授权共享这一版内容时的名字。
    pub shared_as: Option<String>,
}

pub fn clean_memory(text: &str) -> String {
    one_line(text, usize::MAX)
}

fn memory(row: &Row<'_>) -> Result<Memory> {
    Ok(Memory {
        no: row.get("no")?,
        text: row.get("text")?,
        updated_at: row.get("updated_at")?,
        via: row.get("via")?,
        origin: row.get("origin")?,
    })
}

fn dm(row: &Row<'_>) -> Result<DmMemory> {
    Ok(DmMemory {
        no: row.get("no")?,
        text: row.get("text")?,
        sensitive: row.get("sensitive")?,
        updated_at: row.get("updated_at")?,
        via: row.get("via")?,
        shared_as: row.get("shared_as")?,
    })
}

fn remove_scope(db: &Connection, scope: i64) -> Result<()> {
    db.execute("DELETE FROM memories WHERE guild_id = ?", [scope])?;
    db.execute("DELETE FROM memory_seq WHERE guild_id = ?", [scope])?;
    Ok(())
}

impl MemoryStore {
    pub fn entries(&self, guild_id: i64) -> Result<Vec<Memory>> {
        self.db.prepare(
            "SELECT no, text, updated_at, via, origin FROM memories WHERE guild_id = ? ORDER BY no",
        )?.query_map([guild_id], memory)?.collect()
    }

    pub fn count(&self, guild_id: i64) -> Result<usize> {
        self.db.query_row(
            "SELECT COUNT(*) FROM memories WHERE guild_id = ?",
            [guild_id],
            |row| row.get(0),
        )
    }

    pub fn get(&self, guild_id: i64, no: i64) -> Result<Option<Memory>> {
        self.db.query_row(
            "SELECT no, text, updated_at, via, origin FROM memories WHERE guild_id = ? AND no = ?",
            [guild_id, no], memory,
        ).optional()
    }

    pub fn add(
        &self,
        guild_id: i64,
        text: &str,
        via: &str,
        now: f64,
        origin: Option<i64>,
    ) -> Result<i64> {
        let tx = self.db.unchecked_transaction()?;
        let no = tx.query_row(
            "INSERT INTO memory_seq (guild_id, next_no) VALUES (?, 2)
             ON CONFLICT (guild_id) DO UPDATE SET next_no = next_no + 1 RETURNING next_no - 1",
            [guild_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO memories (guild_id, no, text, created_at, updated_at, via, origin)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)",
            params![guild_id, no, clean_memory(text), now, via, origin],
        )?;
        tx.commit()?;
        Ok(no)
    }

    pub fn edit(&self, guild_id: i64, no: i64, text: &str, via: &str, now: f64) -> Result<bool> {
        // 独立服务器改写从旧组带回的条目后，来源改记为它自己。
        Ok(self.db.execute(
            "UPDATE memories SET text = ?, updated_at = ?, via = ?,
             origin = CASE WHEN guild_id > 0 THEN guild_id ELSE origin END WHERE guild_id = ? AND no = ?",
            params![clean_memory(text), now, via, guild_id, no],
        )? > 0)
    }

    pub fn delete(&self, guild_id: i64, no: i64) -> Result<bool> {
        Ok(self.db.execute(
            "DELETE FROM memories WHERE guild_id = ? AND no = ?",
            [guild_id, no],
        )? > 0)
    }

    pub fn clear(&self, guild_id: i64) -> Result<usize> {
        self.db
            .execute("DELETE FROM memories WHERE guild_id = ?", [guild_id])
    }

    pub fn keeps_numbers(&self, dst: i64) -> Result<bool> {
        self.db.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM memories WHERE guild_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM memory_seq WHERE guild_id = ?1)",
            [dst],
            |row| row.get(0),
        )
    }

    /// 只预览合并后的新增条数和总数，相同内容计一次。
    pub fn merge_preview(&self, src: i64, dst: i64) -> Result<(usize, usize)> {
        self.db.query_row(
            "SELECT COUNT(DISTINCT text), COUNT(DISTINCT CASE WHEN guild_id = ?2 THEN text END)
             FROM memories WHERE guild_id IN (?1, ?2)",
            [src, dst],
            |row| {
                let total: usize = row.get(0)?;
                let existing: usize = row.get(1)?;
                Ok((total - existing, total))
            },
        )
    }

    /// 合并到用过的组时，跳过重复内容并顺序分配新编号。直接移动原行，保留创建时间。
    /// 恢复只连了一半的组时传 None，暂不改写已知的来源服务器。
    pub fn merge_scope(&self, src: i64, dst: i64, members: Option<&[i64]>) -> Result<usize> {
        if src == dst {
            return Ok(0);
        }
        let tx = self.db.unchecked_transaction()?;
        let keep = self.keeps_numbers(dst)?;
        let source = self.entries(src)?;
        let mut have = HashSet::new();
        let mut next = 1;
        if !keep {
            if !source.is_empty() {
                have = tx
                    .prepare("SELECT text FROM memories WHERE guild_id = ?")?
                    .query_map([dst], |row| row.get::<_, String>(0))?
                    .collect::<Result<_>>()?;
            }
            next = tx.query_row(
                "SELECT MAX(COALESCE((SELECT next_no FROM memory_seq WHERE guild_id = ?1), 1),
                            COALESCE((SELECT MAX(no) + 1 FROM memories WHERE guild_id = ?1), 1))",
                [dst],
                |row| row.get::<_, i64>(0),
            )?;
        }
        let mut added = 0;
        {
            let mut update = tx.prepare(
                "UPDATE memories SET guild_id = ?, no = ?, origin = ? WHERE guild_id = ? AND no = ?",
            )?;
            for entry in source {
                if !keep && !have.insert(entry.text) {
                    continue;
                }
                let origin = entry
                    .origin
                    .filter(|id| members.is_none_or(|ids| ids.contains(id)))
                    .unwrap_or(src);
                let no = if keep { entry.no } else { next };
                update.execute([dst, no, origin, src, entry.no])?;
                if !keep {
                    next = next
                        .checked_add(1)
                        .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, next))?;
                }
                added += 1;
            }
        }
        if keep {
            tx.execute(
                "UPDATE memory_seq SET guild_id = ? WHERE guild_id = ?",
                [dst, src],
            )?;
            // 旧库若缺计数器，按已有的最大编号补齐。完全空的目标仍能接收原编号。
            tx.execute(
                "INSERT INTO memory_seq (guild_id, next_no) SELECT ?1, MAX(no) + 1
                 FROM memories WHERE guild_id = ?1 HAVING COUNT(*) > 0 ON CONFLICT (guild_id) DO NOTHING",
                [dst],
            )?;
        } else {
            tx.execute(
                "INSERT INTO memory_seq (guild_id, next_no) VALUES (?, ?)
                 ON CONFLICT (guild_id) DO UPDATE SET next_no = excluded.next_no",
                [dst, next],
            )?;
            remove_scope(&tx, src)?;
        }
        tx.commit()?;
        Ok(added)
    }

    /// 退出组时用完整副本替换可能只复制了一半的数据。
    pub fn copy_scope(&self, src: i64, dst: i64) -> Result<usize> {
        if src == dst {
            return self.count(src);
        }
        let tx = self.db.unchecked_transaction()?;
        remove_scope(&tx, dst)?;
        let copied = tx.execute(
            "INSERT INTO memories (guild_id, no, text, created_at, updated_at, via, origin)
             SELECT ?, no, text, created_at, updated_at, via, origin FROM memories WHERE guild_id = ?",
            [dst, src],
        )?;
        tx.execute("INSERT INTO memory_seq (guild_id, next_no) SELECT ?, next_no FROM memory_seq WHERE guild_id = ?", [dst, src])?;
        tx.commit()?;
        Ok(copied)
    }

    pub fn drop_scope(&self, scope: i64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        remove_scope(&tx, scope)?;
        tx.commit()
    }

    pub fn group_scopes(&self) -> Result<BTreeMap<i64, usize>> {
        self.db
            .prepare(
                "SELECT guild_id, COUNT(*) FROM memories WHERE guild_id < 0 GROUP BY guild_id",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    pub fn lowest_scope(&self) -> Result<i64> {
        self.db.query_row(
            "SELECT MIN(id) FROM (SELECT 0 AS id UNION ALL SELECT MIN(guild_id) FROM memories
             UNION ALL SELECT MIN(guild_id) FROM memory_seq)",
            [],
            |row| row.get(0),
        )
    }

    pub fn dm_entries(&self, user_id: i64) -> Result<Vec<DmMemory>> {
        self.db.prepare(
            "SELECT no, text, sensitive, updated_at, via, shared_as FROM dm_memories WHERE user_id = ? ORDER BY no",
        )?.query_map([user_id], dm)?.collect()
    }

    pub fn dm_get(&self, user_id: i64, no: i64) -> Result<Option<DmMemory>> {
        self.db.query_row(
            "SELECT no, text, sensitive, updated_at, via, shared_as FROM dm_memories WHERE user_id = ? AND no = ?",
            [user_id, no], dm,
        ).optional()
    }

    /// 指定空名单时返回空结果。只有 None 表示查询所有用户已授权的非敏感内容。
    pub fn dm_shared(&self, user_ids: Option<&[i64]>) -> Result<Vec<(i64, DmMemory)>> {
        const QUERY: &str = "SELECT user_id, no, text, sensitive, updated_at, via, shared_as
                             FROM dm_memories WHERE shared_as IS NOT NULL AND sensitive = 0";
        let shared = |row: &Row<'_>| Ok((row.get::<_, i64>(0)?, dm(row)?));
        let Some(ids) = user_ids else {
            return self
                .db
                .prepare(&format!("{QUERY} ORDER BY updated_at DESC, user_id, no"))?
                .query_map([], shared)?
                .collect();
        };
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut result = Vec::new();
        for batch in ids.chunks(500) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut stmt = self
                .db
                .prepare(&format!("{QUERY} AND user_id IN ({marks})"))?;
            for row in stmt.query_map(params_from_iter(batch), shared)? {
                result.push(row?);
            }
        }
        result.sort_by(|(user, a), (other, b)| {
            b.updated_at
                .total_cmp(&a.updated_at)
                .then(user.cmp(other))
                .then(a.no.cmp(&b.no))
        });
        Ok(result)
    }

    pub fn dm_share(&self, user_id: i64, no: i64, name: Option<&str>) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE dm_memories SET shared_as = ?1 WHERE user_id = ?2 AND no = ?3 AND (?1 IS NULL OR sensitive = 0)",
            params![name, user_id, no],
        )? > 0)
    }

    pub fn dm_add(
        &self,
        user_id: i64,
        text: &str,
        sensitive: bool,
        via: &str,
        now: f64,
    ) -> Result<i64> {
        let tx = self.db.unchecked_transaction()?;
        let no = self.insert_dm(user_id, text, sensitive, via, now)?;
        tx.commit()?;
        Ok(no)
    }

    /// 与整批私信记忆编辑共用外层事务，避免后一个操作出错时留下已改写的前半批。
    pub(crate) fn insert_dm(
        &self,
        user_id: i64,
        text: &str,
        sensitive: bool,
        via: &str,
        now: f64,
    ) -> Result<i64> {
        let no = self.db.query_row(
            "INSERT INTO dm_memory_seq (user_id, next_no) VALUES (?, 2)
             ON CONFLICT (user_id) DO UPDATE SET next_no = next_no + 1 RETURNING next_no - 1",
            [user_id],
            |row| row.get(0),
        )?;
        self.db.execute(
            "INSERT INTO dm_memories (user_id, no, text, sensitive, created_at, updated_at, via)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![user_id, no, clean_memory(text), sensitive, now, via],
        )?;
        Ok(no)
    }

    /// 本人只授权共享当时的内容。改写正文或改成敏感后，在同一条 SQL 里撤销授权。
    pub fn dm_edit(
        &self,
        user_id: i64,
        no: i64,
        text: Option<&str>,
        sensitive: Option<bool>,
        via: &str,
        now: f64,
    ) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE dm_memories SET text = COALESCE(?1, text), sensitive = COALESCE(?2, sensitive),
             shared_as = CASE WHEN COALESCE(?1, text) = text AND COALESCE(?2, sensitive) = 0 THEN shared_as END,
             updated_at = ?3, via = ?4 WHERE user_id = ?5 AND no = ?6 AND (text != ?1 OR sensitive != ?2)",
            params![text.map(clean_memory), sensitive, now, via, user_id, no],
        )? > 0)
    }

    pub fn dm_delete(&self, user_id: i64, no: i64) -> Result<bool> {
        Ok(self.db.execute(
            "DELETE FROM dm_memories WHERE user_id = ? AND no = ?",
            [user_id, no],
        )? > 0)
    }

    pub fn dm_clear(&self, user_id: i64, now: f64) -> Result<usize> {
        let tx = self.db.unchecked_transaction()?;
        let count = tx.execute("DELETE FROM dm_memories WHERE user_id = ?", [user_id])?;
        tx.execute(
            "INSERT INTO dm_memory_cleared (user_id, cleared_at) VALUES (?, ?)
             ON CONFLICT (user_id) DO UPDATE SET cleared_at = excluded.cleared_at",
            params![user_id, now],
        )?;
        tx.commit()?;
        Ok(count)
    }

    pub fn dm_cleared_at(&self, user_id: i64) -> Result<Option<f64>> {
        self.db
            .query_row(
                "SELECT cleared_at FROM dm_memory_cleared WHERE user_id = ?",
                [user_id],
                |row| row.get(0),
            )
            .optional()
    }
}
