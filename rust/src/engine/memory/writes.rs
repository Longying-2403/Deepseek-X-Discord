//! 先筛除不能进入历史的原文，再按消息作者、可见编号和版本执行修改。
use super::{
    Env, MemoryRound, apply_dm_ops, batch_secrets, copies_card, memory_op, reveals, screen_texts,
};
use crate::{
    actions::{Action, dump_actions, parse_actions},
    memory::MemoryOp,
    models::IncomingMessage,
    store::{Store, cards::clean_card},
    textutil::{Said, quotes_card},
};
use rusqlite::{OptionalExtension, Result};
use std::collections::BTreeSet;

fn body(op: &MemoryOp) -> Option<&str> {
    match op {
        MemoryOp::Add { text, .. }
        | MemoryOp::Edit {
            text: Some(text), ..
        } => Some(text),
        _ => None,
    }
}

fn shown(op: &MemoryOp, visible: &BTreeSet<i64>) -> bool {
    match op {
        MemoryOp::Add { .. } => true,
        MemoryOp::Edit { no, .. } | MemoryOp::Delete(no) => visible.contains(&i64::from(*no)),
    }
}

impl MemoryRound {
    pub(in crate::engine) fn note_lookup(&mut self, card: &crate::store::cards::Card, local: bool) {
        self.versions.insert(card.user_id, card.updated_at);
        if local {
            self.card_marks.insert(card.user_id, Some(card.updated_at));
        }
        self.seen.push(card.text.clone());
        self.untrusted();
    }

    pub fn untrusted(&mut self) {
        self.trusted = false;
    }

    pub fn recited(&self, actions: &[Action]) -> bool {
        if self.seen.is_empty() {
            return false;
        }
        let mut text = Vec::new();
        for a in actions {
            if let Action::Reply { messages, .. } = a {
                text.extend(messages.iter().map(String::as_str));
            }
        }
        if text.is_empty() {
            return false;
        }
        let cards: Vec<_> = self.seen.iter().map(String::as_str).collect();
        quotes_card(&text.join("\n"), &cards, &Said::new(|| &self.said))
    }

    /// 要存进管理员看得到的地方的文字，照抄了这一轮看得到的人设卡。
    pub fn quotes_seen_card(&self, text: &str, said: &[String]) -> bool {
        let cards: Vec<_> = self.seen.iter().map(String::as_str).collect();
        !cards.is_empty() && quotes_card(text, &cards, &Said::new(|| said))
    }

    fn secrets(&self, actions: &[Action]) -> Vec<String> {
        if self.snapshot.dm.is_none() {
            return Vec::new();
        }
        batch_secrets(
            &self.private,
            actions.iter().filter_map(|a| match a {
                Action::DmMemory(op) => Some(op),
                _ => None,
            }),
        )
    }

    /// 返回是否必须重建历史 JSON，避免被拦截的原文留在记录内。
    pub fn screen(&self, actions: &mut Vec<Action>, targets: &[i32]) -> bool {
        let original = actions.len();
        let mut changed = false;
        if self.snapshot.dm.is_some() {
            for a in actions.iter_mut() {
                if let Action::Memory(
                    op @ MemoryOp::Add {
                        sensitive: Some(true),
                        ..
                    },
                ) = a
                {
                    *a = Action::DmMemory(op.clone());
                    changed = true;
                }
            }
        }
        let secrets = self.secrets(actions);
        actions.retain(|a| match a {
            Action::Memory(op) => {
                self.snapshot.long_on
                    && !targets.is_empty()
                    && shown(op, &self.visible)
                    && !(self.snapshot.dm.is_some()
                        && matches!(
                            op,
                            MemoryOp::Edit {
                                sensitive: Some(true),
                                ..
                            }
                        ))
                    && !body(op).is_some_and(|t| reveals(t, &secrets, ""))
            }
            Action::DmMemory(op) => {
                self.snapshot.dm.is_some()
                    && self.snapshot.dm_on
                    && !targets.is_empty()
                    && shown(op, &self.visible_dm)
            }
            Action::Card { to, text } => {
                self.snapshot.cards_on
                    && targets.contains(to)
                    && (!self.snapshot.foreign || self.snapshot.shared_cards)
                    && !reveals(text, &secrets, self.own.first().map_or("", String::as_str))
            }
            _ => true,
        });
        if !self.seen.is_empty()
            && actions
                .iter()
                .any(|a| matches!(a, Action::Memory(_) | Action::DmMemory(_)))
        {
            let public: Vec<_> = actions
                .iter()
                .map(|a| match a {
                    Action::Memory(op) => body(op),
                    _ => None,
                })
                .collect();
            let private: Vec<_> = actions
                .iter()
                .map(|a| match a {
                    Action::DmMemory(op) => body(op),
                    _ => None,
                })
                .collect();
            let others: Vec<_> = self
                .seen
                .iter()
                .filter(|c| !self.own.contains(c))
                .cloned()
                .collect();
            let base = self
                .entries
                .iter()
                .map(|e| e.text.clone())
                .collect::<Vec<_>>();
            let base_dm = self
                .private
                .iter()
                .map(|e| e.text.clone())
                .collect::<Vec<_>>();
            let keep = screen_texts(&base, &public, &self.seen, &self.said);
            let dm = screen_texts(&base_dm, &private, &others, &self.said);
            let mut safe = keep.into_iter().zip(dm);
            actions.retain(|_| safe.next() == Some((true, true)));
        }
        changed |= original != actions.len();
        if self.recited(actions) {
            actions.retain(|a| !matches!(a, Action::Reply { .. }));
            if let Some(&to) = targets.last()
                && !actions.iter().any(|a| {
                    matches!(
                        a,
                        Action::React { .. }
                            | Action::Sticker { .. }
                            | Action::Pick { .. }
                            | Action::Meme { .. }
                    )
                })
            {
                actions.push(Action::React {
                    to: Some(to),
                    emoji: "🤐".into(),
                });
            }
            changed = true;
        }
        changed
    }

    /// 在追加历史之前剔除未授权的卡片。其他数据库在预检后仍可变化，真正写入时还要核对版本。
    pub fn screen_cards(
        &self,
        env: Env<'_>,
        numbered: &[(i32, IncomingMessage)],
        actions: &mut Vec<Action>,
    ) -> Result<bool> {
        if !actions.iter().any(|a| matches!(a, Action::Card { .. })) {
            return Ok(false);
        }
        let secrets = self.secrets(actions);
        let mut denied = BTreeSet::new();
        for a in actions.iter() {
            if let Action::Card { to, text } = a {
                let m = numbered.iter().find(|(sid, _)| sid == to);
                if let Some((_, m)) = m
                    && !matches!(
                        self.card_change(env, m, text, &secrets, None)?,
                        CardChange::Denied
                    )
                {
                    continue;
                }
                denied.insert(*to);
            }
        }
        actions.retain(|a| !matches!(a,Action::Card{to,..} if denied.contains(to)));
        Ok(!denied.is_empty())
    }

    fn card_change(
        &self,
        env: Env<'_>,
        m: &IncomingMessage,
        text: &str,
        secrets: &[String],
        at: Option<f64>,
    ) -> Result<CardChange> {
        let snap = &self.snapshot;
        let Some(db) = env
            .cards
            .filter(|_| snap.cards_on && (!snap.foreign || snap.shared_cards))
        else {
            return Ok(CardChange::Denied);
        };
        // 要本人明确叫它。没 @ 它、接着聊的时候说的不算，免得旁人一句话就改了他的卡。
        if !m.trigger || m.is_bot || (!m.addressed() && !m.private) {
            return Ok(CardChange::Denied);
        }
        let uid = m.author_id as i64;
        let text = clean_card(text);
        let scope = snap.card_scope;
        let current = db.get(scope, uid)?;
        let already = current.as_ref().map_or("", |c| c.text.as_str());
        if text == already {
            return Ok(CardChange::Same);
        }
        let expect = self.versions.get(&uid).copied();
        if text.chars().count() > env.cfg.engine.card_max_chars
            || current.as_ref().map(|c| c.updated_at) != expect
            || reveals(&text, secrets, already)
        {
            return Ok(CardChange::Denied);
        }
        let mut others = db.others(scope, uid)?;
        let mine = db.own_texts(scope, uid)?;
        let drafts = self.drafts.get(&uid);
        others.extend(
            self.seen
                .iter()
                .filter(|t| !drafts.is_some_and(|d| d.contains(t)))
                .cloned(),
        );
        if copies_card(&text, &others, &mine, &self.said) {
            return Ok(CardChange::Denied);
        }
        let Some(at) = at else {
            return Ok(CardChange::Ready);
        };
        let name = match current.as_ref() {
            Some(card) if !snap.names_here => &card.name,
            _ => &m.author_name,
        };
        if !db.put_if_unchanged(scope, uid, name, &text, "chat", at, expect)? {
            return Ok(CardChange::Denied);
        }
        if scope != env.guild {
            db.note_seen(
                scope,
                uid,
                env.guild,
                if env.dm.is_some() { "" } else { &m.author_name },
            )?
        }
        Ok(CardChange::Saved)
    }

    /// 成功的写入在所指的消息上加一次 📝。返回更改后需撤回群聊附件的用户。
    pub fn apply(
        &self,
        env: Env<'_>,
        numbered: &[(i32, IncomingMessage)],
        actions: &mut Vec<Action>,
        at: f64,
    ) -> Result<Vec<i64>> {
        if !actions.iter().any(|a| {
            matches!(
                a,
                Action::Card { .. } | Action::Memory(_) | Action::DmMemory(_)
            )
        }) {
            return Ok(Vec::new());
        }
        let targets: Vec<_> = numbered
            .iter()
            .filter(|(_, m)| m.trigger && !m.is_bot)
            .map(|(sid, _)| *sid)
            .collect();
        let mut marked = Vec::new();
        let mut mark = |sid| {
            if !marked.contains(&sid) {
                marked.push(sid)
            }
        };
        let mut refused = Vec::new();
        let mut dm_ops = Vec::new();
        let secrets = self.secrets(actions);
        let mut withdraw = Vec::new();
        for a in actions.iter() {
            match a {
                Action::Card { to, text } => {
                    let changed = match numbered.iter().find(|(sid, _)| sid == to) {
                        Some((_, m)) => self.card_change(env, m, text, &secrets, Some(at))?,
                        None => CardChange::Denied,
                    };
                    match changed {
                        CardChange::Saved => mark(*to),
                        CardChange::Denied => refused.push((*to, text.as_str())),
                        CardChange::Same | CardChange::Ready => {}
                    }
                }
                Action::Memory(op) => {
                    if let Some(db) = env.memory
                        && let Some(&last) = targets.last()
                        && self.snapshot.long_on
                        && shown(op, &self.visible)
                        && self.unchanged(env, op, false)?
                        && memory_op(
                            db,
                            &env.cfg.engine,
                            self.snapshot.scope,
                            op,
                            "chat",
                            at,
                            Some(env.guild),
                        )?
                    {
                        mark(last)
                    }
                }
                Action::DmMemory(op)
                    if shown(op, &self.visible_dm) && self.unchanged(env, op, true)? =>
                {
                    dm_ops.push(op.clone())
                }
                _ => {}
            }
        }
        if !refused.is_empty() {
            let key = env.store.conversation_key(env.channel)?;
            clean_refused(env.store, key, &refused)?;
        }
        if let Some(user) = env.dm
            && let Some(db) = env.memory
            && let Some(&last) = targets.last()
            && self.snapshot.dm_on
            && !dm_ops.is_empty()
        {
            let latest = numbered
                .iter()
                .filter(|(_, m)| m.trigger && m.author_id as i64 == user)
                .map(|(_, m)| m.received_at)
                .reduce(f64::max);
            if !db
                .dm_cleared_at(user)?
                .zip(latest)
                .is_some_and(|(cleared, t)| t > 0. && cleared >= t)
            {
                let result =
                    apply_dm_ops(db, &env.cfg.engine, user, &dm_ops, "chat", at, self.trusted)?;
                if result.done.contains(&true) {
                    mark(last)
                }
                if result.withdraw || result.secret {
                    withdraw.push(user)
                }
            }
        }
        actions.retain(|a| {
            !matches!(
                a,
                Action::Card { .. } | Action::Memory(_) | Action::DmMemory(_)
            )
        });
        actions.splice(
            0..0,
            marked.into_iter().map(|to| Action::React {
                to: Some(to),
                emoji: "📝".into(),
            }),
        );
        Ok(withdraw)
    }
}

enum CardChange {
    Ready,
    Saved,
    Same,
    Denied,
}

/// 因为撤回而没发出去的那一段，不能当成说过的话留在记录里。
pub(in crate::engine) fn unsay(
    store: &Store,
    turn: i64,
    to: Option<i32>,
    text: &str,
) -> Result<()> {
    rewrite_turn(store, turn, |all| {
        // 前面的同文分段可能已经发出，另一个人的答复也可能恰好一样。
        for a in all.iter_mut().rev() {
            if let Action::Reply { target, messages } = a
                && target.to == to
                && let Some(i) = messages.iter().rposition(|m| m == text)
            {
                messages.remove(i);
                break;
            }
        }
        all.retain(|a| !matches!(a, Action::Reply { messages, .. } if messages.is_empty()));
    })
}

fn clean_refused(store: &Store, key: i64, refused: &[(i32, &str)]) -> Result<()> {
    rewrite_last(store, key, |all| {
        all.retain(|a| !matches!(a,Action::Card{to,text} if refused.contains(&(*to,text.as_str()))))
    })
}

fn rewrite_last(store: &Store, key: i64, change: impl FnOnce(&mut Vec<Action>)) -> Result<()> {
    let id = store
        .connection()
        .query_row(
            "SELECT id FROM turns WHERE channel_id=? AND role='assistant' ORDER BY id DESC LIMIT 1",
            [key],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(()) };
    rewrite_turn(store, id, change)
}

fn rewrite_turn(store: &Store, id: i64, change: impl FnOnce(&mut Vec<Action>)) -> Result<()> {
    let Some(serde_json::Value::String(raw)) = store.turn_content(id)? else {
        return Ok(());
    };
    let (mut all, ok) = parse_actions(&raw);
    if ok {
        let before = dump_actions(&all);
        change(&mut all);
        let after = dump_actions(&all);
        if after != before {
            store.update_turn(id, &serde_json::Value::String(after))?;
        }
    }
    Ok(())
}
