//! 主人在聊天里改人设。只认这一轮里他本人叫它的那条消息，改完把结果告诉模型，它再回话。
use super::{Engine, channel::Room, round::Round};
use crate::{
    actions::{self, Action},
    models::IncomingMessage,
    prompts::{
        DEFAULT_PERSONA, PERSONA_CARD, PERSONA_DONE, PERSONA_MAX_CHARS, PERSONA_NO_ASKER,
        PERSONA_NO_HISTORY, PERSONA_NO_TEXT, PERSONA_NOT_HERE, PERSONA_NOT_OWNER, PERSONA_RESET,
        PERSONA_TOO_LONG, PERSONA_UNCHANGED, PERSONA_UNDONE, clean_persona, format_prompt,
    },
    settings::{Context, Scope, Settings},
    store::preferences::PersonaChange,
    textutil::one_line,
};
use rusqlite::{Error, Result};
use serde_json::{Value, json};

/// 这一级不单独设置时，该看哪些上级的设置。
pub fn above(place: Context, scope: Scope) -> Context {
    match scope {
        Scope::Channel(id) if place.channel_id == Some(id) => Context {
            channel_id: None,
            ..place
        },
        Scope::Channel(_) => Context {
            channel_id: None,
            parent_id: None,
            ..place
        },
        Scope::Category(_) => Context {
            guild_id: place.guild_id,
            ..Default::default()
        },
        Scope::Guild(_) | Scope::Global => Context::default(),
    }
}

/// 这一级不单独设置时会用的人设。
pub fn inherited<S>(settings: &Settings<S>, place: Context, scope: Scope) -> String {
    settings
        .get("persona", above(place, scope))
        .and_then(Value::as_str)
        .map(clean_persona)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PERSONA.into())
}

fn calls_it(m: &IncomingMessage) -> bool {
    m.from_owner && (m.addressed() || m.private && !m.is_bot)
}

impl Engine<'_> {
    /// 改哪一级。不写范围：改这里现在用的那份，模型照着改的就是它。
    /// 指明全服务器，但这里用的是更具体的一级时不改，免得把那一份抄到全服务器去。
    fn persona_target(
        &self,
        room: Room,
        level: Option<actions::Scope>,
    ) -> std::result::Result<(Scope, &'static str), String> {
        if level == Some(actions::Scope::Channel) {
            return Ok((Scope::Channel(room.id), "这个频道"));
        }
        let (scope, name) = match self.settings.origin("persona", room.context()) {
            Some(own @ Scope::Channel(id)) if id == room.id => (own, "这个频道"),
            Some(parent @ Scope::Channel(_)) => (parent, "所在频道"),
            Some(category @ Scope::Category(_)) => (category, "所在类别"),
            _ => return Ok((Scope::Guild(room.guild), "全服务器")),
        };
        if level == Some(actions::Scope::Server) {
            return Err(format_prompt(PERSONA_NOT_HERE, &[("origin", name)]));
        }
        Ok((scope, name))
    }

    /// 改完、没改成、撤销，都返回给模型看的说明。真的改了才写库、留记录，并在他那条消息上打 📝。
    pub(super) fn change_persona(
        &mut self,
        r: &mut Round,
        action: &Action,
        at: f64,
    ) -> Result<String> {
        let Action::Persona {
            to,
            text,
            scope: level,
            undo,
        } = action
        else {
            return Err(Error::InvalidQuery);
        };
        let room = r.lease.room;
        let find = |sid: i32| r.numbered.iter().find(|(n, _)| *n == sid).map(|(_, m)| m);
        let sid = if let Some(sid) = to {
            *sid
        } else {
            // 没写是哪条：这一轮只有主人叫了它一次，就是那条。还有别人在叫它时分不清是谁要改，不猜。
            let called: Vec<_> = r
                .targets
                .iter()
                .filter_map(|&sid| Some((sid, find(sid)?)))
                .collect();
            match called.as_slice() {
                [(sid, m)] if calls_it(m) => *sid,
                _ => return Ok(PERSONA_NO_ASKER.into()),
            }
        };
        let to = sid.to_string();
        let Some(asker) = find(sid).filter(|m| r.targets.contains(&sid) && calls_it(m)) else {
            return Ok(format_prompt(PERSONA_NOT_OWNER, &[("to", &to)]));
        };
        if !r.source_current(asker.message_id) {
            return Ok("（没改人设：原话已编辑或撤回，这次不执行。）".into());
        }

        let (scope, new, note) = if *undo {
            let ctx = room.context();
            let mut chain = vec![Scope::Channel(room.id), Scope::Guild(room.guild)];
            chain.extend(ctx.parent_id.map(Scope::Channel));
            chain.extend(ctx.category_id.map(Scope::Category));
            let Some((id, last)) = self.store.last_persona_change(&chain)? else {
                return Ok(PERSONA_NO_HISTORY.into());
            };
            // 撤过的不再撤。再说一次“改回去”就再往前撤一次。
            self.store.mark_persona_reverted(id)?;
            let place = match last.scope {
                Scope::Channel(id) if id == room.id => "这个频道",
                Scope::Channel(_) => "所在频道",
                Scope::Category(_) => "所在类别",
                Scope::Guild(_) | Scope::Global => "全服务器",
            };
            let note = format_prompt(PERSONA_UNDONE, &[("to", &to), ("where", place)]);
            (last.scope, last.old, note)
        } else {
            let Some(text) = text else {
                return Ok(PERSONA_NO_TEXT.into());
            };
            let text = clean_persona(text);
            if text.chars().count() > PERSONA_MAX_CHARS {
                let limit = PERSONA_MAX_CHARS.to_string();
                return Ok(format_prompt(PERSONA_TOO_LONG, &[("limit", &limit)]));
            }
            let (scope, place) = match self.persona_target(room, *level) {
                Ok(target) => target,
                Err(note) => return Ok(note),
            };
            let base = inherited(&self.settings, room.context(), scope);
            // 人设管理员看得到，不能把人设卡的原文搬进来。本来就在人设里的、主人自己说的不算。
            let said = [
                asker.text.clone(),
                self.own_persona(scope).unwrap_or_default(),
                base.clone(),
            ];
            if r.memory.quotes_seen_card(&text, &said) {
                return Ok(PERSONA_CARD.into());
            }
            if text.is_empty() || text == base {
                // 和上一级一样就不单独存，以后上一级改了这里也会跟着变。
                let what = if matches!(scope, Scope::Guild(_)) {
                    "恢复了默认人设（全服务器）".to_owned()
                } else {
                    format!("让{place}改回沿用上一级的人设")
                };
                let note = format_prompt(PERSONA_RESET, &[("to", &to), ("what", &what)]);
                (scope, None, note)
            } else {
                let note = format_prompt(PERSONA_DONE, &[("to", &to), ("where", place)]);
                (scope, Some(text), note)
            }
        };

        let old = self.own_persona(scope);
        if old == new && !undo {
            return Ok(PERSONA_UNCHANGED.into());
        }
        if let Some(text) = &new {
            self.settings.set(scope, "persona", &json!(text)).map(drop)
        } else {
            self.settings.unset(scope, "persona")
        }
        .map_err(|_| Error::InvalidQuery)?;
        let change = PersonaChange {
            ts: at,
            scope,
            old,
            new,
            by_user: asker.author_id as i64,
            via: if *undo { "undo" } else { "chat" }.into(),
        };
        self.store
            .add_persona_change(&change, &one_line(&asker.text, 300))?;
        self.marks.push((room.id, asker.message_id, "📝"));
        r.lease.batch.settled.set(true);
        let handled = &r.lease.batch.handled;
        handled.borrow_mut().insert(asker.message_id);
        Ok(note)
    }

    fn own_persona(&self, scope: Scope) -> Option<String> {
        let own = self.settings.overrides(scope);
        own.get("persona").and_then(Value::as_str).map(Into::into)
    }
}
