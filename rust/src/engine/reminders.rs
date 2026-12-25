//! 提醒从模型动作进入待确认状态。按钮和到点投递只读写本地记录，不再调用模型。
//! 点击按钮与发送均通过数据库中的前置状态判定胜者。
mod delivery;
mod text;
mod when;

pub use delivery::{Delivery, Destination, Dispatch, Outcome};
pub use text::{button_id, clean, describe, fire_text, parse_button, where_text, whom_text};
pub use when::{MAX_AHEAD, MIN_AHEAD, check_when, parse_when, span_text, when_text};

use crate::{
    actions::{Action, ReminderOp},
    config::AppConfig,
    models::IncomingMessage,
    prompts::{self as p, format_prompt as fmt},
    render::neutralize,
    store::{
        Store,
        reminders::{Reminder, ReminderScope},
    },
    textutil::{is_space, one_line},
};
use rusqlite::{Error, Result};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

pub const MAX_TEXT_CHARS: usize = 200;
pub const MAX_SAY_CHARS: usize = 300;
pub const PENDING_SECONDS: f64 = 600.;
pub const KEEP_SECONDS: f64 = 3. * 86400.;
const MAX_NOTES: usize = 5;

/// 只提供当前频道允许解析的成员名，不把其他连通频道的人加入目录。
pub struct ReminderRound<'a> {
    pub guild_id: i64,
    pub channel_id: i64,
    pub private: bool,
    pub enabled: bool,
    pub kind: &'a str,
    pub now: f64,
    pub numbered: &'a [(i32, IncomingMessage)],
    pub targets: &'a [i32],
    /// 没 @ 它、接着聊的时候说的那几条。这样只能设新的，查看和取消要明确叫它。
    pub chat: &'a [i32],
    pub deleted: &'a [u64],
    pub people: &'a [(u64, String)],
}

/// confirm 为 Some 时必须发送带按钮的卡片，无法发送时调用 card_failed。
pub struct Card {
    pub text: String,
    pub confirm: Option<i64>,
    // 按原始点名绑定。卡片本身不引用消息，也不能借用同轮另一人的点名。
    pub(super) request_id: u64,
}

impl Card {
    pub(super) fn plain(asker: &IncomingMessage, text: String) -> Self {
        Self {
            text,
            confirm: None,
            request_id: asker.message_id,
        }
    }
}

#[derive(Clone)]
pub struct Reminders<'a> {
    store: &'a Store,
    cfg: &'a AppConfig,
    notes: Rc<RefCell<HashMap<i64, ChannelNotes>>>,
    scheduled: Rc<RefCell<HashSet<i64>>>,
}

// 私信换服后频道号不变。提醒按原记录投递，模型提示只属于创建时的归属。
#[derive(Clone, Copy, PartialEq, Eq)]
struct NoteScope {
    channel: i64,
    guild: i64,
    dm_user: Option<i64>,
}

impl From<&Reminder> for NoteScope {
    fn from(r: &Reminder) -> Self {
        Self {
            channel: r.channel_id,
            guild: r.guild_id,
            dm_user: r.private.then_some(r.owner_id),
        }
    }
}

impl NoteScope {
    fn current(self, store: &Store) -> bool {
        self.dm_user.is_none_or(|user| {
            store.dm_home(user).ok().flatten() == Some((self.guild, Some(self.channel)))
        })
    }
}

struct ChannelNotes {
    scope: NoteScope,
    entries: Vec<String>,
}

fn id(user: u64) -> Result<i64> {
    i64::try_from(user).map_err(|e| Error::ToSqlConversionFailure(Box::new(e)))
}

fn name_forms(name: &str) -> [String; 2] {
    [one_line(name, usize::MAX), neutralize(&one_line(name, 32))]
}

impl ReminderRound<'_> {
    fn here(&self, m: &IncomingMessage) -> bool {
        i64::try_from(m.channel_id) == Ok(self.channel_id)
            && !m.is_bot
            && !self.deleted.contains(&m.message_id)
    }

    fn resolve(
        &self,
        who: &[String],
        asker: &IncomingMessage,
        name: &str,
    ) -> std::result::Result<Vec<(i64, String)>, String> {
        let owner = asker.author_id;
        let mut directory: HashMap<String, HashSet<u64>> = HashMap::new();
        let mut labels = HashMap::new();
        let mut register = |uid: u64, label: &str| {
            if label.trim_matches(is_space).is_empty() {
                return;
            }
            labels.insert(uid, one_line(label, 32));
            for form in name_forms(label) {
                directory.entry(form).or_default().insert(uid);
            }
        };
        for (uid, label) in self.people {
            register(*uid, label);
        }
        for (_, msg) in self.numbered.iter().filter(|(_, m)| self.here(m)) {
            register(msg.author_id, &msg.author_name);
            for (uid, label) in &msg.mentioned {
                register(*uid, label);
            }
        }
        let mut out = Vec::new();
        for raw in who {
            let (uid, label) = if matches!(raw.as_str(), "我" | "自己" | "本人" | "me") {
                (owner, name.to_owned())
            } else {
                // 只让发起这条提醒的原消息里的 @ 消歧。同名时不能优先认作发起人。
                let forms = name_forms(raw);
                let mut ids: HashSet<u64> = asker
                    .mentioned
                    .iter()
                    .filter(|(_, label)| name_forms(label).iter().any(|s| forms.contains(s)))
                    .map(|(uid, _)| *uid)
                    .collect();
                if ids.is_empty() {
                    ids.extend(
                        forms
                            .iter()
                            .filter_map(|s| directory.get(s))
                            .flatten()
                            .copied(),
                    );
                }
                let who = one_line(raw, 32);
                let Some(&uid) = ids.iter().next() else {
                    return Err(fmt(p::REMIND_NO_ONE, &[("who", &who)]));
                };
                if ids.len() != 1 {
                    return Err(fmt(p::REMIND_AMBIGUOUS, &[("who", &who)]));
                }
                (uid, labels.get(&uid).cloned().unwrap_or(who))
            };
            let uid = id(uid).map_err(|_| "目标编号无效")?;
            if !out.iter().any(|(other, _)| *other == uid) {
                out.push((uid, label));
            }
        }
        Ok(out)
    }
}

impl<'a> Reminders<'a> {
    pub fn new(store: &'a Store, cfg: &'a AppConfig) -> Self {
        Self {
            store,
            cfg,
            notes: Default::default(),
            scheduled: Default::default(),
        }
    }

    fn tz(&self) -> &str {
        &self.cfg.bot.timezone
    }

    fn note(&self, scope: NoteScope, text: String) {
        // 旧按钮、错过的提醒和在途投递都可能晚于换服，不能挤掉新服的提示。
        if !scope.current(self.store) {
            return;
        }
        let mut all = self.notes.borrow_mut();
        let notes = all.entry(scope.channel).or_insert_with(|| ChannelNotes {
            scope,
            entries: Vec::new(),
        });
        if notes.scope != scope {
            notes.entries.clear();
            notes.scope = scope;
        }
        notes.entries.push(text);
        notes
            .entries
            .drain(..notes.entries.len().saturating_sub(MAX_NOTES));
    }

    pub fn notes(&self, channel: i64) -> Vec<String> {
        self.notes_if(channel, |scope| scope.current(self.store))
    }

    pub(super) fn notes_for(&self, channel: i64, guild: i64, dm_user: Option<i64>) -> Vec<String> {
        self.notes_if(channel, |scope| {
            scope.guild == guild && scope.dm_user == dm_user
        })
    }

    fn notes_if(&self, channel: i64, visible: impl FnOnce(NoteScope) -> bool) -> Vec<String> {
        self.notes
            .borrow()
            .get(&channel)
            .filter(|notes| visible(notes.scope))
            .map(|notes| notes.entries.clone())
            .unwrap_or_default()
    }

    /// 仅确认本轮确实已放进提示词的部分。换服或清空时可传入 usize::MAX。
    pub fn ack_notes(&self, channel: i64, count: usize) {
        let mut all = self.notes.borrow_mut();
        if let Some(notes) = all.get_mut(&channel) {
            notes.entries.drain(..count.min(notes.entries.len()));
            if notes.entries.is_empty() {
                all.remove(&channel);
            }
        }
    }

    fn failed(&self, scope: NoteScope, name: &str, reason: &str) -> String {
        let fields = [("name", name), ("reason", reason)];
        self.note(scope, fmt(p::REMIND_NOTE_FAILED, &fields));
        fmt(p::REMIND_FAILED, &fields)
    }

    pub fn card_failed(&self, rid: i64) -> Result<()> {
        if let Some(r) = self.store.reminder(rid)?
            && self.store.move_reminder(rid, "pending", "cancelled")?
        {
            self.failed((&r).into(), &r.owner_name, "确认的消息发不出去");
        }
        Ok(())
    }

    /// 撤回指令只取消尚未提交的确认卡，无需向下一轮报告投递失败。
    pub(super) fn withdraw_card(&self, rid: i64) -> Result<()> {
        self.store.move_reminder(rid, "pending", "cancelled")?;
        Ok(())
    }

    fn full(&self, owner: i64, guild: i64, in_channel: bool) -> Result<Option<String>> {
        let limits = &self.cfg.engine;
        let n = self.store.reminders_of(owner, None)?.len();
        if n >= limits.remind_max_per_person {
            return Ok(Some(fmt(
                p::REMIND_FULL_PERSON,
                &[
                    ("n", &n.to_string()),
                    ("limit", &limits.remind_max_per_person.to_string()),
                ],
            )));
        }
        if in_channel && self.store.guild_reminders(guild)?.len() >= limits.remind_max_per_server {
            return Ok(Some(fmt(
                p::REMIND_FULL_SERVER,
                &[("limit", &limits.remind_max_per_server.to_string())],
            )));
        }
        Ok(None)
    }

    /// 只处理点名轮。to 不在本轮点名列表时归到最后一次点名，不能替被引用的人设提醒。
    pub fn actions(&self, ctx: &ReminderRound<'_>, actions: &[Action]) -> Result<Vec<Card>> {
        let mut cards = Vec::new();
        let Some(&last) = ctx.targets.last().filter(|_| ctx.kind == "mention") else {
            return Ok(cards);
        };
        for action in actions {
            let Action::Remind { to, op } = action else {
                continue;
            };
            let sid = to.filter(|s| ctx.targets.contains(s)).unwrap_or(last);
            let Some((_, asker)) = ctx.numbered.iter().find(|(n, _)| *n == sid) else {
                continue;
            };
            if !ctx.here(asker) {
                continue;
            }
            let name = if asker.author_name.is_empty() {
                "某人".into()
            } else {
                one_line(&asker.author_name, 32)
            };
            if !ctx.enabled {
                cards.push(Card::plain(
                    asker,
                    fmt(
                        p::REMIND_FAILED,
                        &[("name", &name), ("reason", p::REMIND_OFF)],
                    ),
                ));
            } else if matches!(op, ReminderOp::Add { .. }) {
                cards.push(self.add(ctx, asker, &name, op)?);
            } else if ctx.chat.contains(&sid) {
                let text = fmt(p::REMIND_CALL, &[("name", &name)]);
                cards.push(Card::plain(asker, text));
            } else {
                cards.push(Card::plain(
                    asker,
                    self.list_or_cancel(ctx, id(asker.author_id)?, &name, op)?,
                ));
            }
        }
        Ok(cards)
    }

    fn add(
        &self,
        ctx: &ReminderRound<'_>,
        asker: &IncomingMessage,
        name: &str,
        op: &ReminderOp,
    ) -> Result<Card> {
        let ReminderOp::Add {
            text,
            at,
            minutes,
            who,
            dm,
            say,
        } = op
        else {
            unreachable!()
        };
        let owner_id = id(asker.author_id)?;
        let scope = NoteScope {
            channel: ctx.channel_id,
            guild: ctx.guild_id,
            dm_user: ctx.private.then_some(owner_id),
        };
        let failed = |reason: &str| Ok(Card::plain(asker, self.failed(scope, name, reason)));
        let text = clean(text, MAX_TEXT_CHARS);
        if text.is_empty() {
            return failed("没写要提醒什么");
        }
        let due_at = match check_when(
            parse_when(at.as_deref(), *minutes, ctx.now, self.tz()),
            ctx.now,
        ) {
            Ok(ts) => ts,
            Err(reason) => return failed(reason),
        };
        let targets = if ctx.private || who.is_empty() {
            vec![(owner_id, name.to_owned())]
        } else {
            match ctx.resolve(who, asker, name) {
                Ok(people) => people,
                Err(reason) => return failed(&reason),
            }
        };
        let dm = ctx.private || *dm;
        if dm && targets.len() != 1 {
            return failed("私信提醒一次只能给一个人");
        }
        if !ctx.private && targets.len() > self.cfg.engine.remind_max_targets {
            return failed(&format!(
                "一条提醒最多 @ {} 个人",
                self.cfg.engine.remind_max_targets
            ));
        }
        if let Some(reason) = self.full(owner_id, ctx.guild_id, !dm)? {
            return failed(&reason);
        }
        let r = Reminder {
            id: 0,
            owner_id,
            owner_name: name.into(),
            guild_id: ctx.guild_id,
            channel_id: ctx.channel_id,
            dm,
            private: ctx.private,
            targets,
            text,
            say: say
                .as_ref()
                .map(|s| clean(s, MAX_SAY_CHARS))
                .filter(|s| !s.is_empty()),
            due_at,
            created_at: ctx.now,
            status: "pending".into(),
        };
        let rid = self.store.add_reminder(&r)?;
        let what = describe(&r, ctx.now, self.tz(), Some(owner_id));
        let minutes = (PENDING_SECONDS as u64 / 60).to_string();
        Ok(Card {
            text: fmt(
                p::REMIND_CONFIRM,
                &[("what", &what), ("name", name), ("minutes", &minutes)],
            ),
            confirm: Some(rid),
            request_id: asker.message_id,
        })
    }

    fn list_or_cancel(
        &self,
        ctx: &ReminderRound<'_>,
        owner: i64,
        name: &str,
        op: &ReminderOp,
    ) -> Result<String> {
        let mut mine = self.store.reminders_of(owner, None)?;
        if !ctx.private {
            mine.retain(|r| r.guild_id == ctx.guild_id && !r.private && !r.dm);
        }
        if mine.is_empty() {
            return Ok(fmt(p::REMIND_NONE, &[("name", name)]));
        }
        let describe_for_owner = |r: &Reminder| describe(r, ctx.now, self.tz(), Some(owner));
        let template = if let ReminderOp::Cancel(term) = op {
            let key = term
                .as_deref()
                .unwrap_or("")
                .trim_matches(is_space)
                .to_lowercase();
            let mut hits = mine.iter().filter(|r| r.text.to_lowercase().contains(&key));
            if let Some(r) = hits.next()
                && hits.next().is_none()
                && self.store.move_reminder(r.id, "set", "cancelled")?
            {
                self.note(
                    NoteScope {
                        channel: ctx.channel_id,
                        guild: r.guild_id,
                        dm_user: ctx.private.then_some(owner),
                    },
                    fmt(
                        p::REMIND_NOTE_CANCELLED,
                        &[
                            ("name", name),
                            ("what", &describe(r, ctx.now, self.tz(), None)),
                        ],
                    ),
                );
                return Ok(fmt(
                    p::REMIND_CANCELLED,
                    &[("name", name), ("what", &describe_for_owner(r))],
                ));
            }
            p::REMIND_WHICH
        } else {
            p::REMIND_LIST
        };
        let entries = mine
            .iter()
            .enumerate()
            .map(|(i, r)| format!("({}) {}", i + 1, describe_for_owner(r)))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(fmt(template, &[("name", name), ("entries", &entries)]))
    }

    /// 返回按钮结果和是否应替换原消息。非本人点击时只应私下回应点击者。
    pub fn decide(&self, rid: i64, user: i64, ok: bool, now: f64) -> Result<(String, bool)> {
        let stale = || Ok((p::REMIND_STALE.to_owned(), true));
        let Some(r) = self.store.reminder(rid)?.filter(|r| r.status == "pending") else {
            return stale();
        };
        let name = r.owner_name.as_str();
        if r.owner_id != user {
            return Ok((fmt(p::REMIND_NOT_YOURS, &[("name", name)]), false));
        }
        if !ok {
            if !self.store.move_reminder(rid, "pending", "cancelled")? {
                return stale();
            }
            self.note(
                (&r).into(),
                fmt(
                    p::REMIND_NOTE_DECLINED,
                    &[("name", name), ("text", &r.text)],
                ),
            );
            return Ok((fmt(p::REMIND_DECLINED, &[("text", &r.text)]), true));
        }
        let problem = if now - r.created_at > PENDING_SECONDS {
            Some("确认得太晚了，再跟我说一次".into())
        } else if !(now < r.due_at && r.due_at <= now + MAX_AHEAD) {
            // 最少提前 30 秒只在创建时要求，确认时只要还没到点即可。
            Some("这个时间已经过了".into())
        } else {
            self.full(user, r.guild_id, !r.dm)?
        };
        if let Some(reason) = problem {
            if !self.store.move_reminder(rid, "pending", "cancelled")? {
                return stale();
            }
            return Ok((self.failed((&r).into(), name, &reason), true));
        }
        if !self.store.move_reminder(rid, "pending", "set")? {
            return stale();
        }
        self.note(
            (&r).into(),
            fmt(
                p::REMIND_NOTE_SET,
                &[
                    ("name", name),
                    ("what", &describe(&r, now, self.tz(), None)),
                ],
            ),
        );
        Ok((
            fmt(
                p::REMIND_SET,
                &[("what", &describe(&r, now, self.tz(), Some(user)))],
            ),
            true,
        ))
    }

    pub fn cancel(&self, rid: i64, scope: ReminderScope, now: f64) -> Result<Option<Reminder>> {
        let Some(r) = self.store.reminder(rid)? else {
            return Ok(None);
        };
        let allowed = match scope {
            ReminderScope::Owner(uid) => uid == r.owner_id,
            ReminderScope::Guild(guild) => guild == r.guild_id && !r.private && !r.dm,
        };
        if !allowed
            || !matches!(r.status.as_str(), "set" | "missed")
            || !self.store.move_reminder(rid, &r.status, "cancelled")?
        {
            return Ok(None);
        }
        if r.status == "set" {
            self.note(
                (&r).into(),
                fmt(
                    p::REMIND_NOTE_CANCELLED,
                    &[
                        ("name", &r.owner_name),
                        ("what", &describe(&r, now, self.tz(), None)),
                    ],
                ),
            );
        }
        Ok(Some(r))
    }

    pub fn housekeep(&self, now: f64) -> Result<()> {
        self.store
            .tidy_reminders(now - PENDING_SECONDS, now - 7. * 86400.)
    }
}
