//! 人设卡与删除记录。正数是服务器，负数是服务器组，0 表示全局。

mod groups;
mod lookup;
mod shared;

pub use groups::GroupCards;
pub use lookup::CardMatch;
pub use shared::ShareChange;

use super::CardStore;
use crate::textutil::is_space;
use regex::Regex;
use rusqlite::{OptionalExtension, Result, Row, params};
use serde::Serialize;
use std::sync::LazyLock;

pub const CARD_VERSIONS_KEEP: usize = 5;
pub const SHARED: i64 = 0;
// SQL 变量上限留出范围和服务器参数。
const BATCH: usize = 900;

#[derive(Clone, PartialEq, Serialize)]
pub struct Card {
    pub guild_id: i64,
    pub user_id: i64,
    pub name: String,
    pub text: String,
    pub updated_at: f64,
    pub via: String,
}

impl Card {
    fn from_row(row: &Row<'_>) -> Result<Self> {
        Ok(Self {
            guild_id: row.get("guild_id")?,
            user_id: row.get("user_id")?,
            name: row.get("name")?,
            text: row.get("text")?,
            updated_at: row.get("updated_at")?,
            via: row.get("via")?,
        })
    }
}

pub fn clean_card(text: &str) -> String {
    static GAPS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    GAPS.replace_all(text.trim_matches(is_space), "\n\n")
        .into_owned()
}

impl CardStore {
    pub fn get(&self, scope: i64, user: i64) -> Result<Option<Card>> {
        self.db
            .query_row(
                "SELECT * FROM cards WHERE guild_id = ? AND user_id = ?",
                [scope, user],
                Card::from_row,
            )
            .optional()
    }

    fn insert_card(&self, scope: i64, card: &Card) -> Result<()> {
        self.db.execute(
            "INSERT INTO cards (guild_id, user_id, name, text, updated_at, via) VALUES (?, ?, ?, ?, ?, ?)",
            params![scope, card.user_id, card.name, card.text, card.updated_at, card.via],
        )?;
        Ok(())
    }

    fn add_version(&self, scope: i64, user: i64, text: &str, now: f64, merged: bool) -> Result<()> {
        self.db.execute(
            "INSERT INTO card_versions (guild_id, user_id, text, replaced_at, merged) VALUES (?, ?, ?, ?, ?)",
            params![scope, user, text, now, merged],
        )?;
        Ok(())
    }

    fn trim_versions(&self, scope: i64, user: i64) -> Result<()> {
        self.db.execute(
            "DELETE FROM card_versions WHERE guild_id = ?1 AND user_id = ?2 AND id NOT IN
             (SELECT id FROM card_versions WHERE guild_id = ?1 AND user_id = ?2 ORDER BY id DESC LIMIT ?3)",
            params![scope,user,CARD_VERSIONS_KEEP],
        )?;
        Ok(())
    }

    pub fn put(
        &self,
        scope: i64,
        user: i64,
        name: &str,
        text: &str,
        via: &str,
        now: f64,
    ) -> Result<bool> {
        self.write_card(scope, user, name, text, via, now, None)
    }

    /// 整理任务开始后卡片可能被改动或删除。expected 为 None 时仅在没有当前卡时写入。
    #[allow(clippy::too_many_arguments)]
    pub fn put_if_unchanged(
        &self,
        scope: i64,
        user: i64,
        name: &str,
        text: &str,
        via: &str,
        now: f64,
        expected: Option<f64>,
    ) -> Result<bool> {
        self.write_card(scope, user, name, text, via, now, Some(expected))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_card(
        &self,
        scope: i64,
        user: i64,
        name: &str,
        text: &str,
        via: &str,
        now: f64,
        expected: Option<Option<f64>>,
    ) -> Result<bool> {
        let text = clean_card(text);
        let tx = self.db.unchecked_transaction()?;
        let old = self.get(scope, user)?;
        if expected.is_some_and(|stamp| stamp != old.as_ref().map(|c| c.updated_at)) {
            return Ok(false);
        }
        if let Some(card) = &old {
            if text == card.text && !text.is_empty() {
                if name != card.name {
                    self.touch_name(scope, user, name)?;
                }
                tx.commit()?;
                return Ok(false);
            }
            self.add_version(scope, user, &card.text, now, false)?;
            self.trim_versions(scope, user)?;
        } else if text.is_empty() {
            return Ok(false);
        }
        if text.is_empty() {
            tx.execute(
                "DELETE FROM cards WHERE guild_id = ? AND user_id = ?",
                [scope, user],
            )?;
            self.tombstone(scope, user, now)?;
        } else {
            tx.execute(
                "INSERT INTO cards (guild_id, user_id, name, text, updated_at, via) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (guild_id,user_id) DO UPDATE SET
                 name = CASE WHEN excluded.name = '' THEN cards.name ELSE excluded.name END,
                 text = excluded.text, updated_at = excluded.updated_at, via = excluded.via",
                params![scope,user,name,text,now,via],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn touch_name(&self, scope: i64, user: i64, name: &str) -> Result<()> {
        if !name.is_empty() {
            self.db.execute(
                "UPDATE cards SET name = ?1 WHERE guild_id = ?2 AND user_id = ?3 AND name != ?1",
                params![name, scope, user],
            )?;
        }
        Ok(())
    }

    pub fn swaps_on_restore(&self, scope: i64, user: i64) -> Result<bool> {
        self.db
            .query_row(
                "SELECT v.merged FROM card_versions v JOIN cards c USING(guild_id,user_id)
             WHERE v.guild_id = ? AND v.user_id = ? ORDER BY v.id DESC LIMIT 1",
                [scope, user],
                |r| r.get(0),
            )
            .optional()
            .map(Option::unwrap_or_default)
    }

    /// 还原从其他地方并进来的卡时，当前卡存为旧版本，允许再切回来。
    pub fn restore_previous(
        &self,
        scope: i64,
        user: i64,
        name: &str,
        now: f64,
    ) -> Result<Option<String>> {
        let tx = self.db.unchecked_transaction()?;
        let prior = tx.query_row(
            "SELECT id,text,merged FROM card_versions WHERE guild_id = ? AND user_id = ? ORDER BY id DESC LIMIT 1",
            [scope,user], |r| Ok((r.get::<_,i64>(0)?, r.get::<_,String>(1)?,r.get::<_,bool>(2)?)),
        ).optional()?;
        let Some((id, text, merged)) = prior else {
            return Ok(None);
        };
        tx.execute("DELETE FROM card_versions WHERE id = ?", [id])?;
        if merged && let Some(card) = self.get(scope, user)? {
            self.add_version(scope, user, &card.text, now, false)?;
            self.trim_versions(scope, user)?;
        }
        tx.execute(
            "INSERT INTO cards (guild_id,user_id,name,text,updated_at,via) VALUES (?, ?, ?, ?, ?, 'restore')
             ON CONFLICT (guild_id,user_id) DO UPDATE SET
             text = excluded.text, updated_at = excluded.updated_at, via = excluded.via",
            params![scope,user,name,text,now],
        )?;
        tx.commit()?;
        Ok(Some(text))
    }

    fn tombstone(&self, scope: i64, user: i64, now: f64) -> Result<()> {
        self.db.execute(
            "INSERT INTO card_tombstones (guild_id,user_id,deleted_at) VALUES (?,?,?)
             ON CONFLICT (guild_id,user_id) DO UPDATE SET deleted_at=excluded.deleted_at",
            params![scope, user, now],
        )?;
        Ok(())
    }

    pub fn deleted_at(&self, scope: i64, user: i64) -> Result<Option<f64>> {
        self.db.query_row(
            "SELECT MAX(deleted_at) FROM card_tombstones WHERE user_id = ? AND guild_id IN (?,0)",
            [user, scope],
            |r| r.get(0),
        )
    }

    /// 共享卡整理时还要遵守切换前各服务器的清空时间。
    pub fn forgotten_at(&self, scope: i64, user: i64) -> Result<Option<f64>> {
        if scope != SHARED {
            return self.deleted_at(scope, user);
        }
        self.db.query_row(
            "SELECT MAX(deleted_at) FROM card_tombstones WHERE user_id = ?",
            [user],
            |r| r.get(0),
        )
    }

    fn forget(&self, scope: i64, user: i64) -> Result<bool> {
        let keys = [scope, user];
        let cards = self
            .db
            .execute("DELETE FROM cards WHERE guild_id = ? AND user_id = ?", keys)?;
        let versions = self.db.execute(
            "DELETE FROM card_versions WHERE guild_id = ? AND user_id = ?",
            keys,
        )?;
        self.db.execute(
            "DELETE FROM card_seen WHERE guild_id = ? AND user_id = ?",
            keys,
        )?;
        Ok(cards + versions > 0)
    }

    pub fn delete(&self, scope: i64, user: i64, now: f64) -> Result<bool> {
        let tx = self.db.unchecked_transaction()?;
        let present = self.forget(scope, user)?;
        self.tombstone(scope, user, now)?;
        tx.commit()?;
        Ok(present)
    }

    pub fn delete_user(&self, user: i64, now: f64) -> Result<(usize, usize)> {
        let tx = self.db.unchecked_transaction()?;
        let cards = tx.execute("DELETE FROM cards WHERE user_id = ?", [user])?;
        let versions = tx.execute("DELETE FROM card_versions WHERE user_id = ?", [user])?;
        tx.execute("DELETE FROM card_seen WHERE user_id = ?", [user])?;
        self.tombstone(SHARED, user, now)?;
        tx.commit()?;
        Ok((cards, versions))
    }

    pub fn count(&self, scope: i64) -> Result<usize> {
        self.db.query_row(
            "SELECT COUNT(*) FROM cards WHERE guild_id = ?",
            [scope],
            |r| r.get(0),
        )
    }

    pub fn names(&self, scope: i64) -> Result<Vec<String>> {
        self.db
            .prepare(
                "SELECT DISTINCT name FROM cards WHERE guild_id = ? AND name != '' ORDER BY name",
            )?
            .query_map([scope], |r| r.get(0))?
            .collect()
    }

    pub fn own_texts(&self, scope: i64, user: i64) -> Result<Vec<String>> {
        self.db
            .prepare(
                "SELECT text FROM cards WHERE guild_id = ?1 AND user_id = ?2
             UNION ALL SELECT text FROM card_versions WHERE guild_id = ?1 AND user_id = ?2",
            )?
            .query_map([scope, user], |r| r.get(0))?
            .collect()
    }

    pub fn others(&self, scope: i64, user: i64) -> Result<Vec<String>> {
        self.db
            .prepare("SELECT text FROM cards WHERE guild_id = ? AND user_id != ?")?
            .query_map([scope, user], |r| r.get(0))?
            .collect()
    }

    pub fn owners(&self, scope: i64) -> Result<Vec<(i64, String)>> {
        self.db
            .prepare("SELECT user_id,name FROM cards WHERE guild_id = ? AND name != ''")?
            .query_map([scope], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    /// 不能把频道里已知的昵称覆盖成私信里的空名。
    pub fn note_seen(&self, scope: i64, user: i64, guild: i64, name: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO card_seen (guild_id,user_id,seen_in,name) VALUES (?,?,?,?)
             ON CONFLICT (guild_id,user_id,seen_in) DO UPDATE SET name=excluded.name
             WHERE excluded.name != '' AND excluded.name != card_seen.name",
            params![scope, user, guild, name],
        )?;
        Ok(())
    }
}
