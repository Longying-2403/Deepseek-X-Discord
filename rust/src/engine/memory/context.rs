//! 每一轮仅附加本频道可见且版本已变化的内容。
use super::{Env, MemoryRound, Shown, Snapshot};
use crate::{
    models::{ChannelInfo, IncomingMessage},
    prompts::SystemPrompt,
    render::{neutralize, neutralize_record, render_cards, render_dm_memory},
    store::{Store, memories::DmMemory},
    textutil::one_line,
};
use rusqlite::Result;
use std::collections::{BTreeSet, HashSet};

const DM_MEMORY_ATTACH_CHARS: usize = 2000;

/// 先按最近修改时间挑选，再按固定编号排列。第一条超长时仍可见。
fn newest<T>(
    rows: &[T],
    chars: usize,
    count: usize,
    key: impl Fn(&T) -> (i64, f64, &str),
) -> Vec<&T> {
    let mut rows: Vec<_> = rows.iter().collect();
    rows.sort_by(|a, b| {
        let (n, t, _) = key(a);
        let (m, u, _) = key(b);
        u.total_cmp(&t).then(m.cmp(&n))
    });
    let mut used = 0;
    let mut picked = Vec::new();
    for row in rows.into_iter().take(count) {
        let size = key(row).2.chars().count();
        if !picked.is_empty() && used + size > chars {
            break;
        }
        used += size;
        picked.push(row);
    }
    picked.sort_by_key(|r| key(r).0);
    picked
}

fn dm_key(m: &DmMemory) -> (i64, f64, &str) {
    (m.no, m.updated_at, &m.text)
}

pub(super) fn attached(store: &Store, channel: i64) -> Result<Vec<(i64, i64, String)>> {
    store.connection().prepare_cached(
        "SELECT turn_id, user_id, name FROM dm_memory_attached WHERE channel_id=? ORDER BY turn_id,user_id"
    )?.query_map([channel], |row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?.collect()
}

impl Snapshot {
    pub(super) fn public_memory(&self, env: Env<'_>, user: i64) -> Result<Option<Vec<String>>> {
        let Some(db) = env
            .memory
            .filter(|_| self.dm_on && env.dm.is_none() && !env.synced)
        else {
            return Ok(None);
        };
        if !self.cross
            && !env
                .store
                .dm_home(user)?
                .is_some_and(|(g, _)| self.guilds.contains(&g))
        {
            return Ok(None);
        }
        let public: Vec<_> = db
            .dm_entries(user)?
            .into_iter()
            .filter(|e| !e.sensitive)
            .collect();
        Ok(Some(
            newest(
                &public,
                DM_MEMORY_ATTACH_CHARS,
                env.cfg.engine.dm_memory_attach_entries,
                dm_key,
            )
            .into_iter()
            .map(|e| e.text.clone())
            .collect(),
        ))
    }

    pub(super) fn shared(&self, env: Env<'_>) -> Result<Vec<(i64, DmMemory)>> {
        let max = env.cfg.engine.dm_shared_prompt_chars;
        let Some(memory) = env
            .memory
            .filter(|_| max > 0 && self.dm_on && env.dm.is_none() && !env.foreign)
        else {
            return Ok(Vec::new());
        };
        let users = env.store.dm_users_for_guild(env.guild)?;
        let mut picked = Vec::new();
        let mut used = 0;
        for (uid, entry) in memory.dm_shared(Some(&users))? {
            let size = entry.text.chars().count();
            if !picked.is_empty() && used + size > max {
                break;
            }
            used += size;
            picked.push((uid, entry));
        }
        Ok(picked)
    }

    pub(super) fn list_cards(
        &self,
        env: Env<'_>,
        info: &ChannelInfo,
        system: &mut SystemPrompt,
    ) -> Result<()> {
        system.cards_shared = self.shared_cards;
        system.sync_cards = self.shared_cards || !self.cards_on;
        let Some(db) = env.cards.filter(|_| self.cards_on) else {
            return Ok(());
        };
        let scope = self.card_scope;
        let partner = env
            .dm
            .zip(info.dm_with.as_deref().filter(|s| !s.is_empty()));
        let mut names = BTreeSet::new();
        if scope != env.guild {
            let mut here = BTreeSet::new();
            for (uid, name) in db.named_here(scope, env.guild)? {
                names.insert(name);
                here.insert(uid);
            }
            if let Some((user, name)) = partner
                && !here.contains(&user)
                && db.get(scope, user)?.is_some()
            {
                names.insert(name.to_owned());
                here.insert(user);
            }
            system.cards_elsewhere = if self.shared_cards {
                let nearby = self
                    .guilds
                    .iter()
                    .copied()
                    .filter(|&id| id != env.guild)
                    .collect();
                db.owners_near(scope, env.guild, &nearby)?
                    .difference(&here)
                    .count()
            } else {
                db.count(scope)?.saturating_sub(here.len())
            };
        } else {
            names.extend(db.names(scope)?);
            if let Some((user, name)) = partner
                && db
                    .get(scope, user)?
                    .is_some_and(|card| card.name.is_empty())
            {
                names.insert(name.to_owned());
            }
        }
        let limit = env.cfg.engine.card_list_limit;
        system.more_cards = names.len().saturating_sub(limit);
        system.cards = Some(
            names
                .into_iter()
                .take(limit)
                .map(|name| neutralize(&one_line(&name, 30)))
                .collect(),
        );
        Ok(())
    }
}

impl MemoryRound {
    pub(super) fn system(&mut self, env: Env<'_>, system: &mut SystemPrompt) -> Result<()> {
        let snap = &self.snapshot;
        let ec = &env.cfg.engine;
        let others: Vec<_> = snap
            .guilds
            .iter()
            .copied()
            .filter(|&g| g != env.guild)
            .collect();
        if !others.is_empty() {
            system.group = Some(
                others
                    .iter()
                    .map(|g| match env.guild_names.get(g).filter(|s| !s.is_empty()) {
                        Some(name) => neutralize(&one_line(name, 40)),
                        None => g.to_string(),
                    })
                    .collect(),
            );
        }
        let Some(db) = env.memory else { return Ok(()) };
        // 启用卡片时也保留旧记忆作为照抄检测的基线，不将停用的内容装入提示词。
        if snap.long_on || !self.seen.is_empty() {
            self.entries = db.entries(snap.scope)?;
        }
        if snap.long_on {
            let picked = newest(
                &self.entries,
                ec.memory_prompt_chars,
                self.entries.len(),
                |e| (e.no, e.updated_at, &e.text),
            );
            system.memory_more = self.entries.len() - picked.len();
            system.memory_foreign = self
                .entries
                .iter()
                .filter(|m| m.origin.is_some_and(|g| others.contains(&g)))
                .count();
            self.visible.extend(picked.iter().map(|m| m.no));
            system.memories = Some(
                picked
                    .iter()
                    .map(|m| {
                        (
                            m.no as usize,
                            neutralize_record(&one_line(&m.text, ec.memory_entry_chars + 20)),
                        )
                    })
                    .collect(),
            );
        }
        if let Some(user) = env.dm {
            self.private = db.dm_entries(user)?;
            self.cleared = db.dm_cleared_at(user)?;
            if let Some(cards) = env.cards {
                self.own = cards.own_texts(snap.card_scope, user)?;
            }
            if snap.dm_on {
                let picked = newest(
                    &self.private,
                    ec.dm_memory_prompt_chars,
                    self.private.len(),
                    dm_key,
                );
                system.dm_memory_more = self.private.len() - picked.len();
                self.visible_dm.extend(picked.iter().map(|m| m.no));
                system.dm_memories = Some(
                    picked
                        .into_iter()
                        .map(|m| {
                            let mut text = neutralize_record(&one_line(
                                &m.text,
                                ec.dm_memory_entry_chars + 20,
                            ));
                            if !m.sensitive && m.shared_as.as_ref().is_some_and(|s| !s.is_empty()) {
                                text.push_str("〔可共享〕");
                            }
                            (m.no as usize, text, m.sensitive)
                        })
                        .collect(),
                );
            }
        }
        self.shared = snap.shared(env)?;
        system.shared_notes = self
            .shared
            .iter()
            .map(|(_, e)| {
                let name = e
                    .shared_as
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("某人");
                (
                    neutralize(&one_line(name, 32)),
                    neutralize_record(&one_line(&e.text, ec.dm_memory_entry_chars + 20)),
                )
            })
            .collect();
        system.shared_notes.sort();
        Ok(())
    }

    pub(super) fn card_lines(
        &mut self,
        env: Env<'_>,
        shown: &Shown,
        oldest: Option<i64>,
        numbered: &[(i32, IncomingMessage)],
    ) -> Result<()> {
        let snap = &self.snapshot;
        let Some(db) = env.cards.filter(|_| snap.cards_on) else {
            return Ok(());
        };
        let grouped = snap.card_scope != env.guild;
        let mut done = HashSet::new();
        let mut items = Vec::new();
        let triggers = numbered.iter().filter(|(_, m)| m.trigger);
        for (_, m) in triggers.chain(numbered.iter().rev()) {
            let uid = m.author_id as i64;
            if m.is_bot || !done.insert(uid) {
                continue;
            }
            let full = items.len() >= env.cfg.engine.cards_per_round;
            if full && !grouped {
                break;
            }
            let name = &m.author_name;
            let current = db.get(snap.card_scope, uid)?;
            if grouped && current.is_some() {
                db.note_seen(
                    snap.card_scope,
                    uid,
                    env.guild,
                    if env.dm.is_some() { "" } else { name },
                )?;
            }
            if full || (env.foreign && !snap.shared_cards) {
                continue;
            }
            let seen = shown
                .cards
                .get(&uid)
                .filter(|(_, _, scope)| *scope == snap.card_scope);
            let still = seen.is_some_and(|(id, _, _)| oldest.is_some_and(|min| *id >= min));
            match current {
                None if seen.is_some() => {
                    if still {
                        items.push((name.clone(), None));
                    }
                    self.card_marks.insert(uid, None);
                }
                None => {}
                Some(card) => {
                    if snap.names_here && !name.is_empty() && card.name != *name {
                        db.touch_name(snap.card_scope, uid, name)?;
                    }
                    self.versions.insert(uid, card.updated_at);
                    if still && seen.is_some_and(|(_, v, _)| *v == card.updated_at) {
                        continue;
                    }
                    self.card_marks.insert(uid, Some(card.updated_at));
                    items.push((
                        if name.is_empty() {
                            card.name
                        } else {
                            name.clone()
                        },
                        Some(card.text),
                    ));
                }
            }
        }
        self.cards = render_cards(&items);
        Ok(())
    }

    pub(super) fn dm_lines(
        &mut self,
        env: Env<'_>,
        shown: &Shown,
        conv: &crate::store::chat::Conversation,
        numbered: &[(i32, IncomingMessage)],
    ) -> Result<()> {
        if env.synced || env.dm.is_some() || !self.snapshot.dm_on {
            return Ok(());
        }
        let oldest = conv.turns.first().map(|t| t.id);
        self.attached = attached(env.store, env.channel)?;
        for &(turn, uid, ref name) in &self.attached {
            if let Ok(i) = conv.turns.binary_search_by_key(&turn, |t| t.id)
                && let Some(texts) =
                    crate::engine::privacy::attached_texts(&conv.turns[i].content, name)
            {
                self.history_dm.entry(uid).or_default().extend(texts);
            }
            if !self.sources.contains_key(&uid) {
                self.sources
                    .insert(uid, self.snapshot.public_memory(env, uid)?);
            }
        }
        let mut done = HashSet::new();
        for (_, m) in numbered {
            let uid = m.author_id as i64;
            // 说好了他叫它时才用上。没 @ 它、接着让它办事的不带。
            if m.is_bot || !m.trigger || !m.addressed() || !done.insert(uid) {
                continue;
            }
            let source = self.snapshot.public_memory(env, uid)?;
            self.sources.insert(uid, source.clone());
            let Some(entries) = source else { continue };
            let seen = shown.dm.get(&uid);
            let still = seen.is_some_and(|(id, _)| oldest.is_some_and(|min| *id >= min));
            let name = neutralize(&one_line(&m.author_name, 32));
            if entries.is_empty() {
                if seen.is_some() {
                    if still {
                        self.context.extend(render_dm_memory(&m.author_name, &[]));
                    }
                    self.dm_marks.insert(uid, (None, name));
                }
                continue;
            }
            let text = entries.join("\n");
            if still && seen.is_some_and(|(_, s)| *s == text) {
                continue;
            }
            self.context
                .extend(render_dm_memory(&m.author_name, &entries));
            self.dm_marks.insert(uid, (Some(text), name));
        }
        Ok(())
    }
}
