//! 服务器加入、退出记忆组时，卡和旧版本按所属范围迁移。
//! 全局共享模式下卡本身保留在 0，只移动各范围的删除记录。

use super::{CARD_VERSIONS_KEEP, CardStore, SHARED};
use rusqlite::{Connection, Result, params, params_from_iter};
use std::collections::{BTreeMap, BTreeSet};

impl CardStore {
    pub fn for_groups(&self) -> Result<GroupCards<'_>> {
        Ok(GroupCards {
            cards: self,
            shared: self.shared()?,
        })
    }

    pub fn users(&self, scope: i64) -> Result<BTreeSet<i64>> {
        self.db.prepare(
            "SELECT user_id FROM cards WHERE guild_id = ?1 UNION SELECT user_id FROM card_versions WHERE guild_id = ?1"
        )?.query_map([scope], |r| r.get(0))?.collect()
    }

    pub fn seen_in(&self, scope: i64) -> Result<BTreeMap<i64, BTreeSet<i64>>> {
        let mut out = BTreeMap::<i64, BTreeSet<i64>>::new();
        let mut stmt = self
            .db
            .prepare("SELECT user_id,seen_in FROM card_seen WHERE guild_id = ?")?;
        let mut rows = stmt.query([scope])?;
        while let Some(r) = rows.next()? {
            out.entry(r.get(0)?).or_default().insert(r.get(1)?);
        }
        Ok(out)
    }

    pub fn group_scopes(&self) -> Result<BTreeMap<i64, usize>> {
        self.db.prepare(
            "SELECT guild_id,COUNT(*) FROM
             (SELECT guild_id,user_id FROM cards WHERE guild_id < 0
              UNION SELECT guild_id,user_id FROM card_versions WHERE guild_id < 0) GROUP BY guild_id"
        )?.query_map([], |r|Ok((r.get(0)?,r.get(1)?)))?.collect()
    }

    pub fn lowest_scope(&self) -> Result<i64> {
        self.db.query_row(
            "SELECT MIN(m) FROM (SELECT 0 AS m UNION ALL SELECT MIN(guild_id) FROM cards
             UNION ALL SELECT MIN(guild_id) FROM card_versions UNION ALL SELECT MIN(guild_id) FROM card_tombstones
             UNION ALL SELECT MIN(guild_id) FROM card_seen)",[],|r| r.get(0),
        )
    }

    pub fn overlap_parts(&self, src: i64, dst: i64) -> Result<(usize, usize)> {
        self.db.query_row(
            "SELECT COUNT(CASE WHEN dst.text != src.text THEN 1 END),
                    COUNT(CASE WHEN dst.user_id IS NULL AND EXISTS (
                        SELECT 1 FROM card_tombstones t WHERE t.guild_id IN (0,?2)
                        AND t.user_id = src.user_id AND t.deleted_at > src.updated_at) THEN 1 END)
             FROM cards src LEFT JOIN cards dst ON dst.user_id = src.user_id AND dst.guild_id = ?2
             WHERE src.guild_id = ?1",
            [src, dst],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn overlap(&self, src: i64, dst: i64) -> Result<usize> {
        let (both, deleted) = self.overlap_parts(src, dst)?;
        Ok(both + deleted)
    }

    /// 只有旧版本时，迁移能放下的最近几条。目标有当前卡时优先还原它自己的历史。
    fn move_versions(&self, src: i64, dst: i64, user: i64, live: bool) -> Result<()> {
        let count: usize = self.db.query_row(
            "SELECT COUNT(*) FROM card_versions WHERE guild_id = ? AND user_id = ?",
            [dst, user],
            |r| r.get(0),
        )?;
        if count >= CARD_VERSIONS_KEEP {
            return Ok(());
        }
        self.db.execute(
            "UPDATE card_versions SET guild_id = ?, merged = CASE WHEN ? THEN 1 ELSE merged END WHERE id IN
             (SELECT id FROM card_versions WHERE guild_id = ? AND user_id = ? ORDER BY id DESC LIMIT ?)",
            params![dst,live,src,user,CARD_VERSIONS_KEEP-count],
        )?;
        if live {
            // 重新插入未合并的历史，沿用 id 的相对顺序，将它们排在末尾。
            let last:Option<i64>=self.db.query_row(
                "SELECT MAX(id) FROM card_versions WHERE guild_id = ? AND user_id = ? AND merged = 0",
                [dst,user], |r|r.get(0),
            )?;
            if let Some(id) = last {
                self.db.execute(
                    "INSERT INTO card_versions (guild_id,user_id,text,replaced_at,merged)
                     SELECT guild_id,user_id,text,replaced_at,merged FROM card_versions
                     WHERE guild_id = ? AND user_id = ? AND merged = 0 ORDER BY id",
                    [dst, user],
                )?;
                self.db.execute(
                    "DELETE FROM card_versions WHERE guild_id = ? AND user_id = ? AND merged = 0 AND id <= ?",
                    [dst,user,id],
                )?;
            }
        }
        Ok(())
    }

    /// 此人的当前卡迁入时，新卡自己的历史排在最后，超限时先淘汰原来组里最早的历史。
    fn take_versions(&self, src: i64, dst: i64, user: i64) -> Result<()> {
        self.db.execute(
            "UPDATE card_versions SET merged = 1 WHERE guild_id = ? AND user_id = ?",
            [dst, user],
        )?;
        self.db.execute(
            "INSERT INTO card_versions (guild_id,user_id,text,replaced_at,merged)
             SELECT ?,user_id,text,replaced_at,merged FROM card_versions
             WHERE guild_id = ? AND user_id = ? ORDER BY id",
            [dst, src, user],
        )?;
        Ok(())
    }

    fn merge_marks(&self, src: i64, dst: i64) -> Result<()> {
        self.db.execute(
            "INSERT INTO card_tombstones (guild_id,user_id,deleted_at)
             SELECT ?,user_id,deleted_at FROM card_tombstones WHERE guild_id = ?
             ON CONFLICT (guild_id,user_id) DO UPDATE SET deleted_at = MAX(card_tombstones.deleted_at,excluded.deleted_at)",
            [dst,src],
        )?;
        if src != SHARED {
            self.db
                .execute("DELETE FROM card_tombstones WHERE guild_id = ?", [src])?;
        }
        Ok(())
    }

    /// 加组。返回搬过去的当前卡数量和改存为旧版本的卡数量。源范围清空后可安全重试。
    pub fn merge_scope(&self, src: i64, dst: i64, now: f64) -> Result<(usize, usize)> {
        if src == dst || src == SHARED {
            return Ok((0, 0));
        }
        let tx = self.db.unchecked_transaction()?;
        let (mut moved, mut kept) = (0, 0);
        for user in self.users(src)? {
            let mine = self.get(src, user)?;
            let theirs = self.get(dst, user)?;
            match (&mine, &theirs) {
                (Some(card), Some(other)) => {
                    if card.text != other.text {
                        self.add_version(dst, user, &card.text, now, true)?;
                        kept += 1;
                    }
                }
                (Some(card), None)
                    if self
                        .deleted_at(dst, user)?
                        .is_some_and(|dead| dead > card.updated_at) =>
                {
                    self.add_version(dst, user, &card.text, now, true)?;
                    self.move_versions(src, dst, user, false)?;
                    kept += 1;
                }
                (Some(card), None) => {
                    self.insert_card(dst, card)?;
                    self.take_versions(src, dst, user)?;
                    moved += 1;
                }
                (None, _) => self.move_versions(src, dst, user, theirs.is_some())?,
            }
            self.trim_versions(dst, user)?;
            let name = mine
                .as_ref()
                .or(theirs.as_ref())
                .map_or("", |c| c.name.as_str());
            tx.execute(
                "INSERT INTO card_seen (guild_id,user_id,seen_in,name) VALUES (?,?,?,?)
                 ON CONFLICT (guild_id,user_id,seen_in) DO NOTHING",
                params![dst, user, src, name],
            )?;
        }
        self.merge_marks(src, dst)?;
        self.clear_cards(src)?;
        tx.commit()?;
        Ok((moved, kept))
    }

    fn clear_cards(&self, scope: i64) -> Result<()> {
        for table in ["cards", "card_versions", "card_seen"] {
            self.db
                .execute(&format!("DELETE FROM {table} WHERE guild_id = ?"), [scope])?;
        }
        Ok(())
    }

    fn copy_marks(&self, src: i64, dst: i64) -> Result<()> {
        self.db
            .execute("DELETE FROM card_tombstones WHERE guild_id = ?", [dst])?;
        self.db.execute(
            "INSERT INTO card_tombstones (guild_id,user_id,deleted_at)
             SELECT ?,user_id,deleted_at FROM card_tombstones WHERE guild_id = ?",
            [dst, src],
        )?;
        Ok(())
    }

    fn copy_batch(&self, src: i64, dst: i64, users: &[i64]) -> Result<usize> {
        let filter = if users.is_empty() {
            String::new()
        } else {
            let marks = vec!["?"; users.len()].join(",");
            format!(" AND user_id IN ({marks})")
        };
        let args = || params_from_iter([dst, src].into_iter().chain(users.iter().copied()));
        let copied=self.db.execute(
            &format!("INSERT INTO cards (guild_id,user_id,name,text,updated_at,via)
                     SELECT ?,user_id,name,text,updated_at,via FROM cards WHERE guild_id = ?{filter}"),
            args(),
        )?;
        self.db.execute(
            &format!("INSERT INTO card_versions (guild_id,user_id,text,replaced_at,merged)
                     SELECT ?,user_id,text,replaced_at,merged FROM card_versions WHERE guild_id = ?{filter} ORDER BY id"),
            args(),
        )?;
        Ok(copied)
    }

    /// 退组时仅带走对应用户的卡，但删除记录全部保留。None 复制全部，空集合不复制任何卡。
    pub fn copy_scope(&self, src: i64, dst: i64, users: Option<&BTreeSet<i64>>) -> Result<usize> {
        if src == dst || dst == SHARED {
            return Ok(0);
        }
        let tx = self.db.unchecked_transaction()?;
        self.clear_cards(dst)?;
        let mut copied = 0;
        if let Some(selection) = users {
            let ids: Vec<_> = selection.iter().copied().collect();
            for batch in ids.chunks(super::BATCH) {
                copied += self.copy_batch(src, dst, batch)?;
            }
        } else {
            copied = self.copy_batch(src, dst, &[])?;
        }
        self.copy_marks(src, dst)?;
        tx.commit()?;
        Ok(copied)
    }

    pub fn drop_users(&self, scope: i64, users: &BTreeSet<i64>) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        for &user in users {
            self.forget(scope, user)?;
        }
        tx.commit()
    }

    pub fn forget_seen_in(&self, scope: i64, guild: i64) -> Result<()> {
        self.db.execute(
            "DELETE FROM card_seen WHERE guild_id = ? AND seen_in = ?",
            [scope, guild],
        )?;
        Ok(())
    }

    pub fn drop_scope(&self, scope: i64) -> Result<()> {
        if scope == SHARED {
            return Ok(());
        }
        let tx = self.db.unchecked_transaction()?;
        self.clear_cards(scope)?;
        tx.execute("DELETE FROM card_tombstones WHERE guild_id = ?", [scope])?;
        tx.commit()
    }
}

/// 按当前共享模式选择组操作。一次组操作期间保持模式不变。
#[derive(Clone, Copy)]
pub struct GroupCards<'a> {
    cards: &'a CardStore,
    shared: bool,
}

impl<'a> GroupCards<'a> {
    pub fn connection(&self) -> &'a Connection {
        &self.cards.db
    }

    pub fn lowest_scope(&self) -> Result<i64> {
        self.cards.lowest_scope()
    }
    pub fn group_scopes(&self) -> Result<BTreeMap<i64, usize>> {
        self.cards.group_scopes()
    }

    pub fn overlap_parts(&self, src: i64, dst: i64) -> Result<(usize, usize)> {
        if self.shared {
            Ok((0, 0))
        } else {
            self.cards.overlap_parts(src, dst)
        }
    }
    pub fn overlap(&self, src: i64, dst: i64) -> Result<usize> {
        let (a, b) = self.overlap_parts(src, dst)?;
        Ok(a + b)
    }
    pub fn users(&self, scope: i64) -> Result<BTreeSet<i64>> {
        if self.shared {
            Ok(BTreeSet::new())
        } else {
            self.cards.users(scope)
        }
    }
    pub fn seen_in(&self, scope: i64) -> Result<BTreeMap<i64, BTreeSet<i64>>> {
        if self.shared {
            Ok(BTreeMap::new())
        } else {
            self.cards.seen_in(scope)
        }
    }

    pub fn merge_scope(&self, src: i64, dst: i64, now: f64) -> Result<(usize, usize)> {
        if !self.shared {
            return self.cards.merge_scope(src, dst, now);
        }
        if src != dst {
            let tx = self.cards.db.unchecked_transaction()?;
            self.cards.merge_marks(src, dst)?;
            tx.commit()?;
        }
        Ok((0, 0))
    }
    pub fn copy_scope(&self, src: i64, dst: i64, users: Option<&BTreeSet<i64>>) -> Result<usize> {
        if !self.shared {
            return self.cards.copy_scope(src, dst, users);
        }
        if src != dst && dst != SHARED {
            let tx = self.cards.db.unchecked_transaction()?;
            self.cards.copy_marks(src, dst)?;
            tx.commit()?;
        }
        Ok(0)
    }
    pub fn drop_users(&self, scope: i64, users: &BTreeSet<i64>) -> Result<()> {
        if self.shared {
            Ok(())
        } else {
            self.cards.drop_users(scope, users)
        }
    }
    pub fn forget_seen_in(&self, scope: i64, guild: i64) -> Result<()> {
        if self.shared {
            Ok(())
        } else {
            self.cards.forget_seen_in(scope, guild)
        }
    }
    pub fn drop_scope(&self, scope: i64) -> Result<()> {
        if !self.shared {
            return self.cards.drop_scope(scope);
        }
        if scope != SHARED {
            self.cards
                .db
                .execute("DELETE FROM card_tombstones WHERE guild_id = ?", [scope])?;
        }
        Ok(())
    }
}
