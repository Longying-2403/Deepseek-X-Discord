//! 连通前的独立历史片段，以及编辑、拒绝后的记录修正。
use super::{
    super::{
        Engine,
        channel::{Channel, Room, sql_id},
    },
    SyncContext,
};
use crate::{
    models::{ChatMessage, IncomingMessage, Role},
    prompts::{EDIT_NOTE, EDIT_NOTE_LOST, PASSIVE_REJECTED, format_prompt},
    render::history_lines,
};
use rusqlite::{Error, Result};
use serde_json::Value;
use std::collections::BTreeSet;

const SYNC_PAST_CHARS: usize = 3000;

fn lost_edit(line: &str) -> Option<String> {
    let text = line.strip_prefix("（#")?;
    let (sid, text) = text.split_once(' ')?;
    sid.parse::<i32>().ok()?;
    let middle = EDIT_NOTE.split_once("{name}")?.1.split_once("{text}")?.0;
    let (name, _) = text.split_once(middle)?;
    Some(format_prompt(
        EDIT_NOTE_LOST,
        &[("name", name), ("sid", sid)],
    ))
}

impl Engine<'_> {
    /// 只给来源频道看它自己的摘要和最近 3000 字，不把原编号带入共用历史。
    pub(in crate::engine) fn past_digest(
        &self,
        ctx: &mut SyncContext,
        bot_name: &str,
    ) -> Result<()> {
        let Some(id) = ctx.origin else { return Ok(()) };
        let (guild, _) = self.store.sync_place(id)?.ok_or(Error::InvalidQuery)?;
        let conv = self.store.load_conversation(id, guild)?;
        let (pending, _) = self.store.load_unvetted(id)?;
        let first = pending.iter().min();
        let mut lines = Vec::new();
        let mut size = 0;
        let mut complete = true;
        'history: for turn in conv.turns.into_iter().rev() {
            let role = match turn.role.as_str() {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => return Err(Error::InvalidQuery),
            };
            let recent = history_lines(&[ChatMessage::new(role, turn.content)], bot_name);
            for line in recent.into_iter().rev() {
                size += line.chars().count() + 1;
                if size > SYNC_PAST_CHARS {
                    complete = first.is_some_and(|&min| turn.id < min);
                    break 'history;
                }
                lines.push(line);
            }
        }
        ctx.past_vetted = first.is_some() && complete;
        let mut parts = Vec::new();
        if let Some(summary) = conv.summary.filter(|s| !s.is_empty()) {
            parts.push(format!("更早的摘要：{}", summary.trim()));
        }
        if !lines.is_empty() {
            lines.reverse();
            parts.push(format!("最后聊的：\n{}", lines.join("\n")));
        }
        ctx.past = (!parts.is_empty()).then(|| parts.join("\n"));
        Ok(())
    }

    pub(in crate::engine) fn sync_edit(
        &mut self,
        update: &IncomingMessage,
        edited: bool,
    ) -> Result<()> {
        if !edited || update.is_bot || update.private {
            return Ok(());
        }
        let room = Room::from_message(update);
        let cid = sql_id(room.id)?;
        let public = self.public_at(room.id, room.guild) && self.allowed(room)?;
        let note =
            self.store
                .revise_copies(cid, update, self.cfg.engine.max_chars_per_message, public)?;
        // 已断开频道的新内容只允许写回能核实来源的同一条消息。
        let st = self
            .channels
            .entry(room.id)
            .or_insert_with(|| Channel::new(room));
        st.invalidate();
        if let Some(note) = note {
            st.edit_notes.insert(update.message_id, note);
        } else {
            st.edit_notes.remove(&update.message_id);
        }
        Ok(())
    }

    /// 请求成功才承认其中的被动发言和改写。只有模型明确拒绝内容时才撤回，超时和临时错误保留标记。
    pub(in crate::engine) fn vet(&self, key: i64, accepted: bool) -> Result<()> {
        let (turns, edits) = self.store.load_unvetted(key)?;
        if turns.is_empty() && edits.is_empty() {
            return Ok(());
        }
        if accepted {
            return self.store.save_unvetted(key, &[], &[]);
        }
        let db = self.store;
        let tx = db.connection().unchecked_transaction()?;
        if key < 0 && !edits.is_empty() {
            let ids = edits.into_iter().collect::<Vec<_>>();
            let sids = db
                .message_rows(key, &ids)?
                .values()
                .flatten()
                .map(|(sid, _)| *sid)
                .collect::<Vec<_>>();
            let origins = db
                .msg_origins(key, &sids)?
                .into_values()
                .collect::<BTreeSet<_>>();
            for origin in origins {
                db.redact(key, origin, &ids)?;
            }
        }
        if !turns.is_empty() {
            let pending = turns.into_iter().collect::<BTreeSet<_>>();
            for turn in db.record_turns(key)? {
                if turn.role != "user" || !pending.contains(&turn.id) {
                    continue;
                }
                let text = turn.content.as_str().unwrap_or_default();
                let mut lines = text.lines();
                let mut kept = Vec::new();
                if let Some(head) = lines
                    .next()
                    .filter(|s| s.starts_with('【') && s.ends_with('】'))
                {
                    kept.push(head.to_owned());
                }
                kept.push(PASSIVE_REJECTED.to_owned());
                kept.extend(lines.filter_map(lost_edit));
                db.update_turn(turn.id, &Value::String(kept.join("\n")))?;
            }
        }
        db.save_unvetted(key, &[], &[])?;
        tx.commit()
    }
}
