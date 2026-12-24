//! 运行时参数、可撤销的人设修改和按用户、服务器隔离的私信设置。
use super::{Store, decode, encode, now};
use crate::{
    settings::{OverrideStore, Scope},
    textutil::is_space,
};
use rusqlite::{Error, OptionalExtension, Result, params};
use serde_json::Value;
use std::collections::BTreeMap;

pub struct PersonaChange {
    pub ts: f64,
    pub scope: Scope,
    pub old: Option<String>,
    pub new: Option<String>,
    pub by_user: i64,
    pub via: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Reach {
    pub level: String,
    pub from_hour: Option<i64>,
    pub until_hour: Option<i64>,
}

fn scope(name: &str, id: u64) -> Result<Scope> {
    Scope::from_parts(name, id).map_err(|_| Error::InvalidQuery)
}

// 借用同一个 Store，交给 Settings 后仍能在原连接上读写聊天记录。
impl OverrideStore for &Store {
    fn load_overrides(&self) -> std::result::Result<Vec<(Scope, String, Value)>, String> {
        Store::load_overrides(self).map_err(|e| e.to_string())
    }

    fn set_override(
        &mut self,
        scope: Scope,
        key: &str,
        value: &Value,
    ) -> std::result::Result<(), String> {
        Store::set_override(self, scope, key, value).map_err(|e| e.to_string())
    }

    fn delete_override(&mut self, scope: Scope, key: &str) -> std::result::Result<(), String> {
        Store::delete_override(self, scope, key).map_err(|e| e.to_string())
    }
}

impl Store {
    pub fn load_overrides(&self) -> Result<Vec<(Scope, String, Value)>> {
        self.db
            .prepare("SELECT scope,scope_id,key,value FROM overrides")?
            .query_map([], |r| {
                Ok((
                    scope(&r.get::<_, String>(0)?, r.get(1)?)?,
                    r.get(2)?,
                    decode(&r.get::<_, String>(3)?)?,
                ))
            })?
            .collect()
    }

    pub fn set_override(&self, scope: Scope, key: &str, value: &Value) -> Result<()> {
        let (kind, id) = scope.parts();
        self.db.execute(
            "INSERT INTO overrides(scope,scope_id,key,value) VALUES(?,?,?,?)
            ON CONFLICT(scope,scope_id,key) DO UPDATE SET value=excluded.value",
            params![kind, id, key, encode(value)?],
        )?;
        Ok(())
    }

    pub fn delete_override(&self, scope: Scope, key: &str) -> Result<()> {
        let (kind, id) = scope.parts();
        self.db.execute(
            "DELETE FROM overrides WHERE scope=? AND scope_id=? AND key=?",
            params![kind, id, key],
        )?;
        Ok(())
    }

    pub fn add_persona_change(&self, c: &PersonaChange, request: &str) -> Result<i64> {
        let (kind, id) = c.scope.parts();
        self.db.execute("INSERT INTO persona_history(ts,scope,scope_id,old,new,by_user,via,request) VALUES(?,?,?,?,?,?,?,?)",
            params![c.ts,kind,id,c.old,c.new,c.by_user,c.via,request])?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn last_persona_change(&self, scopes: &[Scope]) -> Result<Option<(i64, PersonaChange)>> {
        if scopes.is_empty() {
            return Ok(None);
        }
        let keys = std::iter::repeat_n("(scope=? AND scope_id=?)", scopes.len())
            .collect::<Vec<_>>()
            .join(" OR ");
        let sql = format!(
            "SELECT id,ts,scope,scope_id,old,new,by_user,via FROM persona_history
            WHERE ({keys}) AND via!='undo' AND reverted=0 ORDER BY id DESC LIMIT 1"
        );
        let args = scopes.iter().flat_map(|s| {
            let (kind, id) = s.parts();
            [kind.to_owned(), id.to_string()]
        });
        self.db
            .query_row(&sql, rusqlite::params_from_iter(args), |r| {
                Ok((
                    r.get(0)?,
                    PersonaChange {
                        ts: r.get(1)?,
                        scope: scope(&r.get::<_, String>(2)?, r.get(3)?)?,
                        old: r.get(4)?,
                        new: r.get(5)?,
                        by_user: r.get(6)?,
                        via: r.get(7)?,
                    },
                ))
            })
            .optional()
    }

    pub fn mark_persona_reverted(&self, id: i64) -> Result<()> {
        self.db
            .execute("UPDATE persona_history SET reverted=1 WHERE id=?", [id])?;
        Ok(())
    }

    pub fn dm_home(&self, user: i64) -> Result<Option<(i64, Option<i64>)>> {
        self.db
            .query_row(
                "SELECT guild_id,channel_id FROM dm_homes WHERE user_id=?",
                [user],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }

    pub fn dm_homes(&self) -> Result<BTreeMap<i64, (i64, i64)>> {
        self.db
            .prepare(
                "SELECT channel_id,user_id,guild_id FROM dm_homes WHERE channel_id IS NOT NULL",
            )?
            .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect()
    }

    pub fn dm_users_for_guild(&self, guild: i64) -> Result<Vec<i64>> {
        let (sql, key) = match self.group_of(guild)? {
            Some(group) => (
                "SELECT user_id FROM dm_homes WHERE guild_id IN (SELECT guild_id FROM server_groups WHERE group_id=?)",
                group,
            ),
            None => ("SELECT user_id FROM dm_homes WHERE guild_id=?", guild),
        };
        self.db
            .prepare(sql)?
            .query_map([key], |r| r.get(0))?
            .collect()
    }

    pub fn set_dm_home(&self, user: i64, guild: i64, channel: Option<i64>) -> Result<()> {
        self.db.execute("INSERT INTO dm_homes(user_id,guild_id,channel_id,updated_at) VALUES(?,?,?,?)
            ON CONFLICT(user_id) DO UPDATE SET guild_id=excluded.guild_id,
                channel_id=COALESCE(excluded.channel_id,dm_homes.channel_id),updated_at=excluded.updated_at",
            params![user,guild,channel,now()])?;
        Ok(())
    }

    pub fn dm_prompt(&self, user: i64, guild: i64) -> Result<String> {
        Ok(self
            .db
            .query_row(
                "SELECT prompt FROM dm_prompts WHERE user_id=? AND guild_id=?",
                [user, guild],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn set_dm_prompt(&self, user: i64, guild: i64, text: &str) -> Result<()> {
        let text = text.trim_matches(is_space);
        if text.is_empty() {
            self.db.execute(
                "DELETE FROM dm_prompts WHERE user_id=? AND guild_id=?",
                [user, guild],
            )?;
        } else {
            self.db.execute(
                "INSERT INTO dm_prompts(user_id,guild_id,prompt) VALUES(?,?,?)
                ON CONFLICT(user_id,guild_id) DO UPDATE SET prompt=excluded.prompt",
                params![user, guild, text],
            )?;
        }
        Ok(())
    }

    pub fn dm_reach(&self, user: i64) -> Result<Option<Reach>> {
        self.db
            .query_row(
                "SELECT level,from_hour,until_hour FROM dm_reach WHERE user_id=?",
                [user],
                |r| {
                    Ok(Reach {
                        level: r.get(0)?,
                        from_hour: r.get(1)?,
                        until_hour: r.get(2)?,
                    })
                },
            )
            .optional()
    }

    pub fn dm_reach_channels(&self) -> Result<BTreeMap<i64, (i64, Reach)>> {
        self.db
            .prepare(
                "SELECT h.channel_id,h.user_id,r.level,r.from_hour,r.until_hour
            FROM dm_reach r JOIN dm_homes h ON h.user_id=r.user_id WHERE h.channel_id IS NOT NULL",
            )?
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    (
                        r.get(1)?,
                        Reach {
                            level: r.get(2)?,
                            from_hour: r.get(3)?,
                            until_hour: r.get(4)?,
                        },
                    ),
                ))
            })?
            .collect()
    }

    pub fn set_dm_reach(&self, user: i64, reach: Option<&Reach>) -> Result<()> {
        if let Some(reach) = reach {
            self.db.execute("INSERT INTO dm_reach(user_id,level,from_hour,until_hour,updated_at) VALUES(?,?,?,?,?)
                ON CONFLICT(user_id) DO UPDATE SET level=excluded.level,from_hour=excluded.from_hour,
                until_hour=excluded.until_hour,updated_at=excluded.updated_at",params![user,reach.level,reach.from_hour,reach.until_hour,now()])?;
        } else {
            self.db
                .execute("DELETE FROM dm_reach WHERE user_id=?", [user])?;
        }
        Ok(())
    }
}
