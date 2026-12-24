//! 切换共享模式时，保留各地的昵称、近期旧版本和删除记录。整次切换一次提交。

use super::{CARD_VERSIONS_KEEP, Card, CardStore, SHARED};
use rusqlite::{OptionalExtension, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct ShareChange {
    pub shared: bool,
    pub people: usize,
    pub merged: usize,
    pub stayed: usize,
}

#[derive(Clone)]
struct Version {
    text: String,
    at: f64,
    merged: bool,
}

#[derive(Clone)]
struct Bundle {
    card: Option<Card>,
    versions: Vec<Version>,
}

impl Bundle {
    fn empty(&self) -> bool {
        self.card.is_none() && self.versions.is_empty()
    }
}

fn newest(mut order: Vec<Version>) -> Vec<Version> {
    order.truncate(CARD_VERSIONS_KEEP);
    order.reverse();
    order
}

/// 主卡优先最新，时间相同沿用输入顺序。还原时先切换到别处的主卡，再是自己的历史，最后才是别处的历史。
fn combine(bundles: &[Bundle], dead: Option<f64>, now: f64) -> Bundle {
    let mut current: Vec<_> = bundles
        .iter()
        .enumerate()
        .filter_map(|(i, b)| b.card.as_ref().map(|c| (i, c)))
        .collect();
    current.sort_by(|(_, a), (_, b)| b.updated_at.total_cmp(&a.updated_at));
    let mut texts = HashSet::<&str>::new();
    let mut order = Vec::new();
    let Some(&(winner, card)) = current
        .first()
        .filter(|(_, c)| dead.is_none_or(|t| c.updated_at > t))
    else {
        // 所有主卡均被全局删除记录挡住。只保留可由本人手动恢复的历史。
        if bundles.len() == 1 && bundles[0].card.is_none() {
            return Bundle {
                card: None,
                versions: bundles[0].versions.clone(),
            };
        }
        let mut pool: Vec<_> = current
            .into_iter()
            .map(|(_, c)| (c.updated_at, c.text.as_str(), now, false))
            .collect();
        pool.extend(
            bundles
                .iter()
                .flat_map(|b| b.versions.iter())
                .map(|v| (v.at, v.text.as_str(), v.at, v.merged)),
        );
        pool.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, text, at, merged) in pool {
            if texts.insert(text) {
                order.push(Version {
                    text: text.to_owned(),
                    at,
                    merged,
                });
            }
        }
        return Bundle {
            card: None,
            versions: newest(order),
        };
    };
    texts.insert(&card.text);
    for (_, other) in current.into_iter().skip(1) {
        if texts.insert(&other.text) {
            order.push(Version {
                text: other.text.clone(),
                at: now,
                merged: true,
            });
        }
    }
    // 自己的历史保留重复版本，只排除已作为另一张主卡保留的内容。
    let mut elsewhere = texts.clone();
    elsewhere.remove(card.text.as_str());
    for old in bundles[winner].versions.iter().rev() {
        if !elsewhere.contains(old.text.as_str()) {
            texts.insert(&old.text);
            order.push(old.clone());
        }
    }
    let mut rest: Vec<_> = bundles
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != winner)
        .flat_map(|(_, b)| b.versions.iter())
        .collect();
    rest.sort_by(|a, b| b.at.total_cmp(&a.at));
    for old in rest {
        if texts.insert(&old.text) {
            order.push(Version {
                merged: true,
                ..old.clone()
            });
        }
    }
    Bundle {
        card: Some(card.clone()),
        versions: newest(order),
    }
}

impl CardStore {
    pub fn shared(&self) -> Result<bool> {
        Ok(self
            .db
            .query_row(
                "SELECT value = '1' FROM card_meta WHERE key='shared'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// 已经共享时也检查各服有没有新卡，例如降级后再次升级。未恢复的旧组不能合并进来。
    pub fn set_shared(
        &self,
        shared: bool,
        scope_of: impl Fn(i64) -> Result<i64>,
        alive: &BTreeSet<i64>,
        now: f64,
    ) -> Result<Option<ShareChange>> {
        let tx = self.db.unchecked_transaction()?;
        let was = self.shared()?;
        if !shared && !was {
            return Ok(None);
        }
        let change = if shared {
            self.share(alive, now)?
        } else {
            self.split_shared(scope_of, now)?
        };
        tx.execute(
            "INSERT INTO card_meta (key,value) VALUES ('shared',?)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [if shared { "1" } else { "0" }],
        )?;
        tx.commit()?;
        Ok((was != shared || change.people > 0).then_some(change))
    }

    fn bundle(&self, scope: i64, user: i64) -> Result<Bundle> {
        let versions=self.db.prepare(
            "SELECT text,replaced_at,merged FROM card_versions WHERE guild_id = ? AND user_id = ? ORDER BY id"
        )?.query_map([scope,user],|r| Ok(Version{text:r.get(0)?,at:r.get(1)?,merged:r.get(2)?}))?.collect::<Result<_>>()?;
        Ok(Bundle {
            card: self.get(scope, user)?,
            versions,
        })
    }

    fn write_bundle(&self, scope: i64, user: i64, bundle: &Bundle) -> Result<()> {
        self.db.execute(
            "DELETE FROM cards WHERE guild_id = ? AND user_id = ?",
            [scope, user],
        )?;
        self.db.execute(
            "DELETE FROM card_versions WHERE guild_id = ? AND user_id = ?",
            [scope, user],
        )?;
        if let Some(c) = &bundle.card {
            self.insert_card(scope, c)?;
        }
        for old in &bundle.versions {
            self.add_version(scope, user, &old.text, old.at, old.merged)?;
        }
        Ok(())
    }

    fn places_for(&self, scope: i64, user: i64) -> Result<Vec<(i64, String)>> {
        self.db.prepare(
            "SELECT seen_in,name FROM card_seen WHERE guild_id = ? AND user_id = ? ORDER BY seen_in"
        )?.query_map([scope,user],|r|Ok((r.get(0)?,r.get(1)?)))?.collect()
    }

    fn share(&self, alive: &BTreeSet<i64>, now: f64) -> Result<ShareChange> {
        let mut places = BTreeMap::<i64, Vec<i64>>::new();
        {
            let mut stmt=self.db.prepare(
                "SELECT guild_id,user_id FROM cards WHERE guild_id != 0
                 UNION SELECT guild_id,user_id FROM card_versions WHERE guild_id != 0 ORDER BY user_id,guild_id"
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let scope: i64 = r.get(0)?;
                if scope > 0 || alive.contains(&scope) {
                    places.entry(r.get(1)?).or_default().push(scope);
                }
            }
        }
        let mut change = ShareChange {
            shared: true,
            people: places.len(),
            ..Default::default()
        };
        for (user, scopes) in places {
            let mut bundles = vec![self.bundle(SHARED, user)?];
            for scope in scopes {
                let bundle = self.bundle(scope, user)?;
                if scope > 0 {
                    if let Some(c) = &bundle.card {
                        self.note_seen(SHARED, user, scope, &c.name)?;
                    }
                } else {
                    for (guild, name) in self.places_for(scope, user)? {
                        self.note_seen(SHARED, user, guild, &name)?;
                    }
                }
                bundles.push(bundle);
                self.forget(scope, user)?;
            }
            bundles.retain(|b| !b.empty());
            if bundles.iter().filter(|b| b.card.is_some()).count() > 1 {
                change.merged += 1;
            }
            let combined = combine(&bundles, self.deleted_at(SHARED, user)?, now);
            self.write_bundle(SHARED, user, &combined)?;
        }
        Ok(change)
    }

    fn split_shared(&self, scope_of: impl Fn(i64) -> Result<i64>, now: f64) -> Result<ShareChange> {
        let mut change = ShareChange::default();
        for user in self.users(SHARED)? {
            let mut targets = BTreeMap::<i64, Vec<(i64, String)>>::new();
            for (guild, name) in self.places_for(SHARED, user)? {
                let target = scope_of(guild)?;
                if target != SHARED {
                    targets.entry(target).or_default().push((guild, name));
                }
            }
            if targets.is_empty() {
                change.stayed += 1;
                continue;
            }
            let mine = self.bundle(SHARED, user)?;
            let dead = self.deleted_at(SHARED, user)?;
            for (target, seen) in targets {
                let there = self.bundle(target, user)?;
                let mut combined = if there.empty() {
                    combine(std::slice::from_ref(&mine), dead, now)
                } else {
                    combine(&[mine.clone(), there], dead, now)
                };
                if let Some(c) = &mut combined.card
                    && c.guild_id == SHARED
                {
                    // 只有私信记录时没有本服昵称，禁止沿用别服昵称。
                    c.name = seen
                        .iter()
                        .find(|(_, n)| !n.is_empty())
                        .map(|(_, n)| n.clone())
                        .unwrap_or_default();
                }
                self.write_bundle(target, user, &combined)?;
                if target < 0 {
                    for (guild, name) in seen {
                        self.note_seen(target, user, guild, &name)?;
                    }
                }
            }
            self.forget(SHARED, user)?;
            change.people += 1;
        }
        Ok(change)
    }
}
