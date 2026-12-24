//! 已提交历史的删改和私信换服。消息内容、映射和撤回索引使用同一个 SQLite 事务。
use super::{Store, chat::Turn, now};
use crate::{
    models::IncomingMessage,
    prompts::{EDIT_NOTE, EDITED_MARK, format_prompt},
    render::{
        content_text, deleted_line, drop_dm_memory, is_deleted_line, message_block, message_line,
        neutralize, render_line, rewrite_message,
    },
    textutil::one_line,
};
use rusqlite::{Error, Result, params};
use std::collections::{BTreeSet, HashMap};

const RECENT_EDIT_TURNS: usize = 8;

fn edit_note(sid: i32, message: &IncomingMessage) -> String {
    let author = if message.author_name.is_empty() {
        "某人"
    } else {
        &message.author_name
    };
    format_prompt(
        EDIT_NOTE,
        &[
            ("sid", &sid.to_string()),
            ("name", &neutralize(&one_line(author, 32))),
            ("text", &neutralize(&one_line(&message.text, 300))),
        ],
    )
}

/// 只在正式消息行匹配。压进摘要的原话、已删除的行和文件里的伪编号不能被重建。
fn revise(
    turns: &mut [Turn],
    sid: i32,
    message: &IncomingMessage,
    replies: &HashMap<u64, i32>,
    max_chars: usize,
    dirty: &mut BTreeSet<i64>,
    immediate: bool,
) -> Option<String> {
    let marker = format!("#{sid} ");
    let (index, old) = turns.iter().enumerate().find_map(|(i, t)| {
        if t.role != "user" || !content_text(&t.content).contains(&marker) {
            return None;
        }
        message_block(&t.content, sid).map(|lines| (i, lines))
    })?;
    if is_deleted_line(old.first()?) {
        return None;
    }
    let rendered = render_line(message, sid, replies, max_chars);
    let original = old.join("\n");
    if original.strip_suffix(EDITED_MARK).unwrap_or(&original) == rendered {
        return None;
    }
    if !immediate && index < turns.len().saturating_sub(RECENT_EDIT_TURNS) {
        return Some(edit_note(sid, message));
    }
    let lines: Vec<_> = format!("{rendered}{EDITED_MARK}")
        .split('\n')
        .map(str::to_owned)
        .collect();
    for t in turns.iter_mut().filter(|t| t.role == "user") {
        if !content_text(&t.content).contains(&marker) {
            continue;
        }
        let (new, changed) = rewrite_message(
            &t.content,
            sid,
            Some(&lines),
            message.images.is_empty(),
            message.files.is_empty() && message.links.is_empty(),
            false,
        );
        if changed {
            t.content = new;
            dirty.insert(t.id);
        }
    }
    None
}

impl Store {
    /// 换服时保留用户自己的提示词、私信记忆和下一编号，禁止在新服依据旧编号引用消息。
    /// 返回被撤回记忆影响的频道，以便引擎使尚未发出的回复失效。
    pub fn switch_dm(&self, channel: i64, user: i64, guild: i64) -> Result<BTreeSet<i64>> {
        if channel <= 0 || user <= 0 || guild <= 0 {
            return Err(Error::InvalidQuery);
        }
        let tx = self.db.unchecked_transaction()?;
        let home = self.dm_home(user)?;
        let bound = home.and_then(|(_, id)| id);
        let recorded = self.record_guild(channel)?;
        let occupied: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM dm_homes WHERE channel_id=? AND user_id!=?)",
            [channel, user],
            |r| r.get(0),
        )?;
        if occupied
            || bound.is_some_and(|id| id != channel)
            || (recorded.is_some() && bound != Some(channel))
            || self.sync_of(channel)?.is_some()
            || !self.origin_syncs(channel)?.is_empty()
        {
            return Err(Error::InvalidQuery);
        }

        let mut changed = BTreeSet::new();
        if home != Some((guild, Some(channel))) {
            self.set_dm_home(user, guild, Some(channel))?;
        }
        if home.is_some_and(|(g, _)| g != guild) || recorded.is_some_and(|g| g != guild) {
            // 转服和清空历史不同。旧映射也要删除，但不能让已用过的短编号指向新消息。
            tx.execute("UPDATE conversations SET guild_id=?1,summary=NULL,updated_at=?2,
                next_short_id=MAX(next_short_id,COALESCE((SELECT MAX(short_id)+1 FROM msgmap WHERE channel_id=?3),1))
                WHERE channel_id=?3",params![guild,now(),channel])?;
            tx.execute("DELETE FROM turns WHERE channel_id=?", [channel])?;
            tx.execute("DELETE FROM chat_unvetted WHERE channel_id=?", [channel])?;
            tx.execute("DELETE FROM msgmap WHERE channel_id=?", [channel])?;
            tx.execute("DELETE FROM channel_notes WHERE channel_id=?", [channel])?;
            for (turn, affected, _, name) in self.dm_memory_turns(Some(user), None)? {
                changed.insert(affected);
                if let Some(content) = self.turn_content(turn)? {
                    let new = drop_dm_memory(&content, &name);
                    if new != content {
                        self.update_turn(turn, &new)?;
                    }
                }
            }
            tx.execute("DELETE FROM dm_memory_attached WHERE user_id=?", [user])?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// 返回需在下一轮附上的旧消息编辑提示。最近八条记录直接改写。
    pub fn revise_message(
        &self,
        channel: i64,
        updated: &IncomingMessage,
        max_chars: usize,
    ) -> Result<Option<String>> {
        self.revise_copies(channel, updated, max_chars, false)
    }

    /// 只有引擎确认来源仍然公开且允许回应后，才能把新正文写入连通副本。
    pub(crate) fn revise_copies(
        &self,
        channel: i64,
        updated: &IncomingMessage,
        max_chars: usize,
        public: bool,
    ) -> Result<Option<String>> {
        if channel <= 0 || updated.channel_id != channel as u64 || updated.is_bot {
            return Ok(None);
        }
        let mid = i64::try_from(updated.message_id).map_err(|_| Error::InvalidQuery)?;
        let tx = self.db.unchecked_transaction()?;
        if self
            .record_guild(channel)?
            .is_some_and(|g| g as u64 != updated.guild_id)
        {
            return Ok(None);
        }
        let mut note = None;
        let current = self.conversation_key(channel)?;
        for key in self.message_keys(&[mid])? {
            if key != channel && key >= 0 {
                continue;
            }
            let hits = self
                .message_rows(key, &[mid])?
                .remove(&mid)
                .unwrap_or_default();
            let sids: Vec<_> = hits.iter().map(|(sid, _)| *sid).collect();
            let authors = self.load_authors(key, &sids)?;
            if sids.iter().any(|sid| {
                authors
                    .get(sid)
                    .is_some_and(|(id, _)| *id as u64 != updated.author_id)
            }) {
                continue;
            }
            // 连通层未确认公开权限时，组副本只做撤回，不把改后的正文带入其他频道。
            if key < 0 && !public {
                self.redact(key, channel, &[mid])?;
                continue;
            }
            let origins = self.msg_origins(key, &sids)?;
            let replies = self
                .load_msgmap(key)?
                .into_iter()
                .filter_map(|(sid, id)| Some((u64::try_from(id).ok()?, i32::try_from(sid).ok()?)))
                .collect::<HashMap<_, _>>();
            let mut turns = self.record_turns(key)?;
            let mut dirty = BTreeSet::new();
            for sid in sids {
                if origins.get(&sid).copied().unwrap_or(key) != channel {
                    continue;
                }
                let sid = i32::try_from(sid).map_err(|_| Error::InvalidQuery)?;
                if let Some(text) = revise(
                    &mut turns,
                    sid,
                    updated,
                    &replies,
                    max_chars,
                    &mut dirty,
                    key != current,
                ) {
                    note = Some(text);
                }
            }
            if key < 0 && !dirty.is_empty() {
                let (unvetted, mut edits) = self.load_unvetted(key)?;
                edits.insert(mid);
                self.save_unvetted(key, &unvetted, &edits.into_iter().collect::<Vec<_>>())?;
            }
            for t in turns {
                if dirty.contains(&t.id) {
                    self.update_turn(t.id, &t.content)?;
                }
            }
        }
        tx.commit()?;
        Ok(note)
    }

    /// 按来源频道核对每份副本。只撤回本人频道和明确标记该来源的连通记录。
    pub fn delete_messages(&self, channel: i64, ids: &[i64]) -> Result<()> {
        if channel <= 0 || ids.is_empty() {
            return Ok(());
        }
        let tx = self.db.unchecked_transaction()?;
        for key in self.message_keys(ids)? {
            if key == channel || key < 0 {
                self.redact(key, channel, ids)?;
            }
        }
        tx.commit()
    }

    pub(crate) fn redact(&self, key: i64, channel: i64, ids: &[i64]) -> Result<()> {
        let hits: Vec<_> = self
            .message_rows(key, ids)?
            .into_values()
            .flatten()
            .collect();
        let sids: Vec<_> = hits.iter().map(|(sid, _)| *sid).collect();
        let origins = self.msg_origins(key, &sids)?;
        let mut targets = Vec::new();
        for (sid, name) in hits {
            if origins.get(&sid).copied().unwrap_or(key) == channel {
                targets.push((
                    i32::try_from(sid).map_err(|_| Error::InvalidQuery)?,
                    name,
                    format!("#{sid} "),
                ));
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        for mut turn in self
            .record_turns(key)?
            .into_iter()
            .filter(|t| t.role == "user")
        {
            let mut changed = false;
            let text = content_text(&turn.content);
            let present: Vec<_> = targets
                .iter()
                .filter(|(_, _, marker)| text.contains(marker))
                .collect();
            for (sid, name, _) in present {
                let lines = message_line(&turn.content, *sid)
                    .map(|old| [deleted_line(*sid, name.as_deref(), &old)]);
                let (new, did) = rewrite_message(
                    &turn.content,
                    *sid,
                    lines.as_ref().map(|a| a.as_slice()),
                    true,
                    true,
                    true,
                );
                if did {
                    turn.content = new;
                    changed = true;
                }
            }
            if changed {
                self.update_turn(turn.id, &turn.content)?;
            }
        }
        Ok(())
    }
}
