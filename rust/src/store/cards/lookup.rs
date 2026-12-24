//! 按名字查卡。共享模式下查询范围来自本服务器与同组服务器的出现记录。

use super::{BATCH, Card, CardStore};
use crate::textutil::is_space;
use caseless::Caseless;
use rusqlite::{Result, params_from_iter};
use std::collections::{BTreeMap, BTreeSet};

pub struct CardMatch {
    pub card: Card,
    pub shown: String,
    pub note: &'static str,
    pub local: bool,
}

fn fold(s: &str) -> String {
    s.chars().default_case_fold().collect()
}

fn key(wanted: &str) -> String {
    let normalized = wanted
        .split(is_space)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    fold(
        normalized
            .trim_start_matches(['@', '＠'])
            .trim_matches(is_space),
    )
}

fn partial(needle: &str, name: &str) -> bool {
    name.contains(needle) || (name.chars().nth(1).is_some() && needle.contains(name))
}

#[derive(Default)]
struct Names {
    here: Option<String>,
    // 按服务器 ID 排序后保留第一个原始拼法。
    aliases: Vec<(String, String)>,
}

impl Names {
    fn add(&mut self, name: String) {
        if name.is_empty() {
            return;
        }
        let folded = fold(&name);
        if !self.aliases.iter().any(|(f, _)| f == &folded) {
            self.aliases.push((folded, name));
        }
    }

    fn matches(&self, card: &Card, needle: &str, restricted: bool) -> Option<(usize, String)> {
        let local_name = self.here.as_deref().filter(|s| !s.is_empty());
        let own = local_name.map(fold);
        // 同名时区分本服频道、别服昵称、本服只在私信出现、未在本服出现。
        let tier = match self.here.as_deref() {
            Some("") => 2,
            Some(_) => 1,
            None => 3,
        };
        let include_card = !restricted || tier == 2;
        let card_name = if include_card {
            fold(&card.name)
        } else {
            String::new()
        };
        for offset in [0, 4] {
            let matches = |s: &str| {
                if offset == 0 {
                    s == needle
                } else {
                    partial(needle, s)
                }
            };
            if let Some(name) = local_name
                && own.as_deref().is_some_and(matches)
            {
                return Some((offset, name.to_string()));
            }
            let alias = self.aliases.iter().find(|(f, _)| matches(f));
            if alias.is_none() && !matches(&card_name) {
                continue;
            }
            let shown = if let Some(name) = local_name {
                name
            } else if offset == 0 {
                alias.map_or(card.name.as_str(), |(_, original)| original)
            } else if !card.name.is_empty() && include_card {
                if restricted {
                    self.aliases
                        .iter()
                        .find(|(f, _)| *f == card_name)
                        .map_or(&card.name, |(_, n)| n)
                } else {
                    &card.name
                }
            } else {
                self.aliases.first().map_or(&card.name, |(_, n)| n)
            };
            return Some((tier + offset, shown.to_string()));
        }
        None
    }
}

impl CardStore {
    fn rows_for(&self, scope: i64, allowed: Option<&BTreeMap<i64, Names>>) -> Result<Vec<Card>> {
        let Some(people) = allowed else {
            return self
                .db
                .prepare("SELECT * FROM cards WHERE guild_id = ? ORDER BY user_id")?
                .query_map([scope], Card::from_row)?
                .collect();
        };
        let mut out = vec![];
        let users: Vec<_> = people.keys().copied().collect();
        for batch in users.chunks(BATCH) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut stmt = self.db.prepare(&format!(
                "SELECT * FROM cards WHERE guild_id = ? AND user_id IN ({marks}) ORDER BY user_id"
            ))?;
            let args = params_from_iter(std::iter::once(scope).chain(batch.iter().copied()));
            for row in stmt.query_map(args, Card::from_row)? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    fn aliases(
        &self,
        scope: i64,
        here: i64,
        near: Option<&BTreeSet<i64>>,
    ) -> Result<BTreeMap<i64, Names>> {
        let mut people = BTreeMap::<i64, Names>::new();
        let mut add = |user: i64, guild: i64, name: String| {
            let names = people.entry(user).or_default();
            if guild == here {
                names.here = Some(name.clone());
            }
            names.add(name);
        };
        if let Some(near) = near {
            self.visit_near(scope, here, near, false, |row| {
                add(row.get(0)?, row.get(1)?, row.get(2)?);
                Ok(())
            })?;
        } else {
            let mut stmt = self.db.prepare(
                "SELECT user_id,seen_in,name FROM card_seen WHERE guild_id = ? ORDER BY seen_in",
            )?;
            let mut rows = stmt.query([scope])?;
            while let Some(r) = rows.next()? {
                add(r.get(0)?, r.get(1)?, r.get(2)?);
            }
        }
        Ok(people)
    }

    fn visit_near(
        &self,
        scope: i64,
        here: i64,
        near: &BTreeSet<i64>,
        owners_only: bool,
        mut visit: impl FnMut(&rusqlite::Row<'_>) -> Result<()>,
    ) -> Result<()> {
        // 数人时只读取去重后的 ID，避免把各服昵称一并带出数据库。
        let (fields, order) = if owners_only {
            ("DISTINCT s.user_id", "")
        } else {
            ("s.user_id,s.seen_in,s.name", "ORDER BY s.seen_in")
        };
        let mut guilds = near.clone();
        guilds.insert(here);
        let ids: Vec<_> = guilds.into_iter().collect();
        for batch in ids.chunks(BATCH) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut stmt = self.db.prepare(&format!(
                "SELECT {fields} FROM card_seen s JOIN cards c USING(guild_id,user_id)
                 WHERE s.guild_id = ? AND s.seen_in IN ({marks}) AND (s.seen_in = ? OR s.name != '') {order}"
            ))?;
            let args = params_from_iter(
                std::iter::once(scope)
                    .chain(batch.iter().copied())
                    .chain([here]),
            );
            let mut rows = stmt.query(args)?;
            while let Some(r) = rows.next()? {
                visit(r)?;
            }
        }
        Ok(())
    }

    pub fn find(&self, scope: i64, wanted: &str, limit: usize) -> Result<Vec<Card>> {
        let needle = key(wanted);
        if needle.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let aliases = self.aliases(scope, 0, None)?;
        let mut exact = vec![];
        let mut similar = vec![];
        for card in self.rows_for(scope, None)? {
            let name = fold(&card.name);
            let forms = || {
                std::iter::once(name.as_str()).chain(
                    aliases
                        .get(&card.user_id)
                        .into_iter()
                        .flat_map(|a| a.aliases.iter().map(|(f, _)| f.as_str())),
                )
            };
            if forms().any(|n| n == needle) {
                exact.push(card);
                if exact.len() == limit {
                    break;
                }
            } else if exact.is_empty()
                && similar.len() < limit
                && forms().any(|n| partial(&needle, n))
            {
                similar.push(card);
            }
        }
        Ok(if exact.is_empty() { similar } else { exact })
    }

    /// 先找完全匹配，再找包含关系，每轮只使用最优先的一档。near=Some 时限制为本服及同组。
    pub fn find_here(
        &self,
        scope: i64,
        wanted: &str,
        here: i64,
        limit: usize,
        near: Option<&BTreeSet<i64>>,
    ) -> Result<Vec<CardMatch>> {
        const NOTES: [&str; 4] = [
            "",
            "（这是他在这里的名字；你查的是他在别的服务器用的名字）",
            "（他只在私信里跟你聊过，不知道他在这里叫什么，这是他在别的服务器用过的名字）",
            "（还没在这个服务器出现过：是别的服务器记下的人，别当成这里同名的人）",
        ];
        let needle = key(wanted);
        if needle.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let names = self.aliases(scope, here, near)?;
        let empty = Names::default();
        let mut best = usize::MAX;
        let mut hits = vec![];
        for card in self.rows_for(scope, near.map(|_| &names))? {
            let forms = names.get(&card.user_id).unwrap_or(&empty);
            let Some((rank, shown)) = forms.matches(&card, &needle, near.is_some()) else {
                continue;
            };
            if rank < best {
                best = rank;
                hits.clear();
            }
            if rank == best && hits.len() < limit {
                let tier = rank % 4;
                hits.push(CardMatch {
                    card,
                    shown,
                    note: NOTES[tier],
                    local: tier < 2,
                });
                if best == 0 && hits.len() == limit {
                    break;
                }
            }
        }
        Ok(hits)
    }

    pub fn owners_near(
        &self,
        scope: i64,
        here: i64,
        near: &BTreeSet<i64>,
    ) -> Result<BTreeSet<i64>> {
        let mut out = BTreeSet::new();
        self.visit_near(scope, here, near, true, |row| {
            out.insert(row.get(0)?);
            Ok(())
        })?;
        Ok(out)
    }

    pub fn named_here(&self, scope: i64, guild: i64) -> Result<Vec<(i64, String)>> {
        self.db
            .prepare(
                "SELECT s.user_id,s.name FROM card_seen s JOIN cards c USING(guild_id,user_id)
             WHERE s.guild_id = ? AND s.seen_in = ? AND s.name != ''",
            )?
            .query_map([scope, guild], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn owners_seen(&self, scope: i64, guild: i64) -> Result<Vec<(i64, String)>> {
        self.db.prepare(
            "SELECT s.user_id,COALESCE(NULLIF(s.name,''),c.name) FROM card_seen s JOIN cards c USING(guild_id,user_id)
             WHERE s.guild_id = ? AND s.seen_in = ? AND (s.name != '' OR c.name != '')"
        )?.query_map([scope,guild], |r|Ok((r.get(0)?,r.get(1)?)))?.collect()
    }
}
