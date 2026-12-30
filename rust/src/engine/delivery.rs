//! 在打字等待之后才决定是否引用和提醒用户。模型不能直接指定 Discord 消息 ID。
use super::{
    Engine,
    channel::{Lease, sql_id},
    privacy::Quote,
    proactive::{Mode, Policy},
    reminders::Card,
    round::Round,
};
use crate::{
    actions::{Action, MAX_MESSAGES_PER_ROUND, Target},
    config::EngineConfig,
    prompts::DM_LIMIT_TEXT,
    render::neutralize,
    textutil::{one_line, typing_delay},
};
use rusqlite::{Error, Result};
use std::collections::{HashSet, VecDeque};

#[derive(Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum Outgoing {
    Text {
        text: String,
        reply_to: Option<u64>,
        ping: bool,
    },
    React {
        message_id: u64,
        emoji: String,
    },
    Sticker {
        name: String,
        reply_to: Option<u64>,
        ping: bool,
    },
    File {
        filename: String,
        #[serde(skip_serializing)]
        data: Vec<u8>,
        reply_to: Option<u64>,
        ping: bool,
    },
    Card {
        text: String,
        confirm: Option<i64>,
    },
}

enum Sent {
    // 保留模型原本的短编号，供撤回时匹配助手记录。未指定编号也要原样保留。
    Text(Option<i32>),
    Sticker,
    File,
    React,
    Notice(u64),
    Card(Option<i64>),
}

struct Item {
    message: Outgoing,
    sent: Sent,
    // 多段回复只引用第一条，但后续各段仍然依赖同一个未被删除的目标。
    depends_on: Option<u64>,
    // 没说回谁的，叫它的人里还有一个在就照发。
    anyone: bool,
    auto_dm: bool,
    delay: f64,
}

impl Item {
    fn text(&self) -> Option<&str> {
        match &self.message {
            Outgoing::Text { text, .. } | Outgoing::Card { text, .. } => Some(text),
            _ => None,
        }
    }
}

struct Attempt {
    ping: Option<u64>,
}

/// 出队时的筛选和提交前的核对本该一致。万一对不上，同一条最多退回这么多次，不能一直空转。
const MAX_RETURNS: u32 = 20;

pub struct Outbox {
    lease: Box<Lease>,
    // 叫它的那几条，按先后。
    callers: Vec<u64>,
    mode: Mode,
    queue: VecDeque<Item>,
    // 收到回执才移走队首。被 REST 提交前校验拦下时可以原样重新检查。
    pending: Option<Attempt>,
    // 队首这条连着几次在提交前被拦下。
    returned: u32,
    pinged: HashSet<u64>,
    // 多条消息共享同一轮的按名提醒额度，引用提醒仍单独计算。
    pub(crate) name_pings_left: usize,
    // REST 排队时名字已变，不可将这条消息重新指向同名的另一个人。
    pub(crate) skip_links: bool,
    attempted: bool,
    spoke: bool,
    /// 发成了哪怕一样，叫它的人看得到。
    seen: bool,
    /// 没发成的里面有话。
    lost: bool,
    upload_failure: Option<bool>,
    prepared_at: f64,
    fallback: Option<u64>,
    // 有话因为撤回而没发。
    withheld: bool,
}

impl Outbox {
    pub(crate) fn guard(&self) -> super::DispatchGuard {
        self.lease.window_guard()
    }

    pub(super) fn new(lease: Lease, mode: Mode) -> Self {
        // 有话要说了，就不再因为别处的变化作废。
        lease.batch.settled.set(true);
        Self {
            callers: Vec::new(),
            lease: Box::new(lease),
            mode,
            queue: VecDeque::new(),
            pending: None,
            returned: 0,
            pinged: HashSet::new(),
            name_pings_left: if mode == Mode::Mention { 3 } else { 0 },
            skip_links: false,
            attempted: false,
            spoke: false,
            seen: false,
            lost: false,
            upload_failure: None,
            prepared_at: 0.,
            fallback: None,
            withheld: false,
        }
    }
    pub fn channel(&self) -> u64 {
        self.lease.room.id
    }

    /// 正在发的是什么，写日志用。
    pub(crate) fn what(&self) -> String {
        match self.queue.front().map(|item| &item.message) {
            Some(Outgoing::React { emoji, .. }) => format!("点表情 {} ", one_line(emoji, 40)),
            Some(Outgoing::Sticker { name, .. }) => format!("发贴图 {} ", one_line(name, 40)),
            Some(Outgoing::File { .. }) => "发图".into(),
            _ => "发消息".into(),
        }
    }

    /// 没说回谁的，本来跟着最后叫它的那条。那条删了就改跟前面还在的一条，全删了才不说。
    fn retarget(&mut self, deleted: impl Fn(u64) -> bool) {
        for item in self.queue.iter_mut().filter(|item| item.anyone) {
            if item.depends_on.is_some_and(&deleted)
                && let Some(mid) = self
                    .callers
                    .iter()
                    .rev()
                    .copied()
                    .find(|&mid| !deleted(mid))
            {
                item.depends_on = Some(mid);
                if let Outgoing::Text { reply_to, .. }
                | Outgoing::File { reply_to, .. }
                | Outgoing::Sticker { reply_to, .. } = &mut item.message
                    && reply_to.is_some()
                {
                    *reply_to = Some(mid);
                }
            }
        }
    }

    /// 适配器先等待该时长，再请求下一项。等待期间仍然可以向引擎投递事件。
    pub fn delay(&self) -> Option<f64> {
        self.queue
            .get(usize::from(self.pending.is_some()))
            .map(|item| item.delay)
    }

    /// 刚发出去的是哪一条，写给它自己看，只取开头几个字。提到私信里的事、别的频道里的话的不取：
    /// 那边撤回以后，这里不能还留着。
    pub(super) fn excerpt(&self) -> Option<String> {
        Some(match &self.queue.front()?.message {
            Outgoing::Text { text, .. } | Outgoing::Card { text, .. } => {
                let lease = &self.lease;
                let mut private = lease.people.iter().map(|(_, texts)| texts);
                if private.any(|texts| super::memory::quotes_dm(text, texts))
                    || Quote::mentioned(&lease.quotes, text, &lease.asked)
                        .next()
                        .is_some()
                {
                    return None;
                }
                format!("你说的「{}」", neutralize(&one_line(text, 20)))
            }
            Outgoing::Sticker { name, .. } => {
                format!("你发的贴图「{}」", neutralize(&one_line(name, 30)))
            }
            Outgoing::File { .. } => "你发的图".into(),
            Outgoing::React { .. } => return None,
        })
    }

    /// 下一项是要打字、要发图的消息，不是表情或提醒卡。
    pub(crate) fn is_message(&self) -> bool {
        self.queue.front().is_some_and(|item| {
            !matches!(item.message, Outgoing::React { .. } | Outgoing::Card { .. })
        })
    }

    /// 每段只模拟一次打字。完成等待后断线重连时直接复核授权。
    pub(crate) fn take_delay(&mut self) -> Option<f64> {
        self.queue
            .front_mut()
            .map(|item| std::mem::take(&mut item.delay))
    }

    /// 仅当 REST 提交前的校验明确拦下请求时调用。保留原目标和引用规则。
    pub(crate) fn unsubmitted(&mut self) -> Result<()> {
        self.pending.take().ok_or(Error::InvalidQuery)?;
        self.returned += 1;
        Ok(())
    }

    pub(super) fn react(&mut self, mid: u64, emoji: &str) {
        self.queue.push_back(Item {
            message: Outgoing::React {
                message_id: mid,
                emoji: emoji.to_owned(),
            },
            sent: Sent::React,
            depends_on: Some(mid),
            anyone: false,
            auto_dm: false,
            delay: 0.,
        });
    }

    pub(super) fn notice(&mut self, mid: u64) {
        self.queue.push_back(Item {
            message: Outgoing::Text {
                text: DM_LIMIT_TEXT.into(),
                reply_to: None,
                ping: false,
            },
            sent: Sent::Notice(mid),
            depends_on: Some(mid),
            anyone: false,
            auto_dm: false,
            delay: 0.,
        });
    }

    pub(super) fn responses(
        round: Round,
        ec: &EngineConfig,
        actions: Vec<Action>,
        cards: Vec<Card>,
        at: f64,
    ) -> Self {
        enum Body {
            Text(String),
            Sticker(String),
            File(Vec<u8>, String),
        }
        let mut out = Self::new(round.lease, round.mode);
        out.prepared_at = at;
        let mut files = round.tools.outgoing;
        let mid = |sid: i32| {
            round
                .messages
                .get(&i64::from(sid))
                .and_then(|n| u64::try_from(*n).ok())
        };
        let last = round.targets.last().copied();
        out.fallback = last.and_then(mid);
        out.callers = round.targets.iter().filter_map(|&sid| mid(sid)).collect();
        let mut count = 0;
        let mut push = |out: &mut Self, target: Target, first: bool, body: Body| {
            if count >= MAX_MESSAGES_PER_ROUND {
                return;
            }
            let to = target.to.or(last);
            let depends_on = to.and_then(mid);
            let reply_to = if first { depends_on } else { None };
            let ping = first && to.is_some_and(|sid| round.targets.contains(&sid));
            let auto_dm =
                out.lease.room.dm.is_some() && !target.quote && (target.to.is_none() || to == last);
            let mut delay = match &body {
                Body::Text(text) => typing_delay(
                    text,
                    ec.typing_chars_per_second,
                    ec.typing_min_seconds,
                    ec.typing_max_seconds,
                ),
                Body::Sticker(_) | Body::File(..) => ec.typing_min_seconds,
            };
            if count == 0 {
                delay = (delay - (at - round.started).max(0.)).max(0.5);
            }
            count += 1;
            let (message, sent) = match body {
                Body::Text(text) => (
                    Outgoing::Text {
                        text,
                        reply_to,
                        ping,
                    },
                    Sent::Text(target.to),
                ),
                Body::Sticker(name) => (
                    Outgoing::Sticker {
                        name,
                        reply_to,
                        ping,
                    },
                    Sent::Sticker,
                ),
                Body::File(data, filename) => (
                    Outgoing::File {
                        filename,
                        data,
                        reply_to,
                        ping,
                    },
                    Sent::File,
                ),
            };
            out.queue.push_back(Item {
                message,
                sent,
                depends_on,
                anyone: target.to.is_none(),
                auto_dm,
                delay,
            });
        };
        for action in actions {
            match action {
                Action::React {
                    to: Some(sid),
                    emoji,
                } => {
                    if let Some(id) = mid(sid) {
                        out.react(id, &emoji);
                    }
                }
                Action::Reply { target, messages } => {
                    for (i, text) in messages.into_iter().enumerate() {
                        push(&mut out, target, i == 0, Body::Text(text));
                    }
                }
                Action::Sticker { target, name } => {
                    push(&mut out, target, true, Body::Sticker(name))
                }
                Action::Meme { target, .. } | Action::Pick { target, .. } => {
                    // 仅消费本轮已校验成功的文件，模型提供的名称不作为发送文件名。
                    if let Some((data, filename)) = files.pop_front() {
                        push(&mut out, target, true, Body::File(data, filename));
                    }
                }
                _ => {}
            }
        }
        for card in cards {
            out.queue.push_back(Item {
                message: Outgoing::Card {
                    text: card.text,
                    confirm: card.confirm,
                },
                sent: Sent::Card(card.confirm),
                depends_on: Some(card.request_id),
                anyone: false,
                auto_dm: false,
                delay: 0.,
            });
        }
        out
    }
}

impl Engine<'_> {
    pub(crate) fn submission_guard(&self, out: &Outbox) -> super::DispatchGuard {
        let item = out.queue.front();
        let target = item
            .and_then(|item| item.depends_on)
            .map(|mid| self.sources.watch_message(out.channel(), mid));
        out.lease.submission_guard(
            &self.channels[&out.channel()],
            &self.settings.privacy_revision,
            item.and_then(Item::text),
            target,
        )
    }

    fn remove_withdrawn(&self, out: &mut Outbox) -> Result<()> {
        let sources_gone = out.lease.sources.iter().any(|source| !source.live());
        let st = self.channels.get(&out.channel());
        out.retarget(|mid| st.is_some_and(|st| st.target_deleted(mid)));
        let room = st.map_or(out.lease.room, |st| st.room);
        let revoked = !out.lease.people.is_empty() && self.dm_revoked(room, &out.lease.batch);
        let mut index = 0;
        while let Some(item) = out.queue.get(index) {
            let deleted = item
                .depends_on
                .is_some_and(|mid| st.is_some_and(|st| st.target_deleted(mid)));
            let withdrawn = item.text().is_some_and(|text| {
                sources_gone
                    || out.lease.leaks(text)
                    || out.lease.people.iter().any(|(token, private)| {
                        (revoked || !token.live()) && super::memory::quotes_dm(text, private)
                    })
            });
            if !deleted && !withdrawn {
                index += 1;
                continue;
            }
            // 本人撤回不需要警告。只改还在队列中的分段，已经提交的回执照常处理。
            out.withheld |= !deleted;
            match item.sent {
                Sent::Card(Some(id)) if deleted => self.reminders.withdraw_card(id)?,
                Sent::Card(Some(id)) => self.reminders.card_failed(id)?,
                Sent::Text(to) => {
                    if let (Some(turn), Some(text)) = (out.lease.reply_turn, item.text()) {
                        super::memory::unsay(self.store, turn, to, text)?;
                    }
                }
                _ => {}
            }
            if index == 0 {
                out.skip_links = false;
            }
            out.queue.remove(index);
        }
        Ok(())
    }

    /// 正常停机时移除尚未提交的确认卡，避免重启后让用户等待从未发出的确认按钮。
    pub(crate) fn cancel_outbox(&self, out: &mut Outbox) -> Result<()> {
        out.pending = None;
        self.remove_withdrawn(out)?;
        for item in out.queue.drain(..) {
            if let Sent::Card(Some(id)) = item.sent {
                self.reminders.card_failed(id)?;
            }
        }
        Ok(())
    }

    /// 取出一条待发消息。调用方必须先确认上一条的发送结果。普通正文不开放任意 @ 提及。
    pub fn next_send(&self, out: &mut Outbox) -> Result<Option<Outgoing>> {
        if out.pending.is_some() {
            return Err(Error::InvalidQuery);
        }
        if out.returned >= MAX_RETURNS {
            crate::error!("频道 {}：有一条消息怎么都提交不了，不发了", out.channel());
        }
        if out.returned >= MAX_RETURNS || !self.deliverable(&out.lease)? {
            self.cancel_outbox(out)?;
            return Ok(None);
        }
        self.remove_withdrawn(out)?;
        let st = &self.channels[&out.channel()];
        if out.withheld
            && out.queue.is_empty()
            && !out.seen
            && let Some(mid) = out.fallback.take()
            && !st.target_deleted(mid)
        {
            // 要说的话全都不能发了，也要让叫它的人知道。
            out.react(mid, "⚠️");
        }
        if let Some(item) = out.queue.front() {
            let mut message = item.message.clone();
            let mut attempt = Attempt { ping: None };
            if let Outgoing::Text { reply_to, ping, .. }
            | Outgoing::File { reply_to, ping, .. }
            | Outgoing::Sticker { reply_to, ping, .. } = &mut message
            {
                if item.auto_dm && !st.queue.messages.iter().any(|m| !m.is_bot) {
                    *reply_to = None;
                }
                *ping = *ping && reply_to.is_some_and(|mid| !out.pinged.contains(&mid));
                if *ping {
                    attempt.ping = *reply_to;
                }
            }
            out.pending = Some(attempt);
            return Ok(Some(message));
        }
        Ok(None)
    }

    pub fn acknowledge(&mut self, out: &mut Outbox, success: bool) -> Result<()> {
        let attempt = out.pending.take().ok_or(Error::InvalidQuery)?;
        out.returned = 0;
        out.skip_links = false;
        if let Some(mid) = attempt.ping {
            out.pinged.insert(mid);
        }
        let sent = out.queue.pop_front().ok_or(Error::InvalidQuery)?.sent;
        out.seen |= success;
        match sent {
            Sent::Text(_) => {
                out.attempted = true;
                out.spoke |= success;
                out.lost |= !success;
            }
            media @ (Sent::Sticker | Sent::File) => {
                if matches!(media, Sent::File) {
                    *out.upload_failure.get_or_insert(false) |= !success;
                }
                out.spoke |= success;
            }
            Sent::Card(id) if !success => {
                out.lost = true;
                if let Some(id) = id {
                    self.reminders.card_failed(id)?;
                }
            }
            Sent::Notice(mid) if !success => out.react(mid, "💤"),
            _ => {}
        }
        if out.queue.is_empty() && self.deliverable(&out.lease)? {
            // 一轮只计一次。连着两轮传图失败时，暂停半小时，避免重复消耗找图次数。
            if let Some(failed) = out.upload_failure.take() {
                let st = self.channels.get_mut(&out.channel()).unwrap();
                if failed && st.last_upload_failed {
                    st.media_blocked_until = out.prepared_at + 1800.;
                    st.last_upload_failed = false;
                } else {
                    st.last_upload_failed = failed;
                }
            }
            // 一样都没发成，也要让叫它的人知道。话没发出去是出了问题，别的就当看到了。
            if !out.seen
                && let Some(mid) = out.fallback.take()
            {
                out.react(mid, if out.lost { "⚠️" } else { "👍" });
            }
            if out.attempted || out.spoke {
                let room = out.lease.room;
                let view = self.settings.view(room.context());
                let policy = Policy::new(
                    self.store,
                    self.cfg,
                    &view,
                    sql_id(room.id)?,
                    room.dm.is_some(),
                )?;
                self.channels
                    .get_mut(&room.id)
                    .unwrap()
                    .schedule
                    .sent(&policy, out.mode, out.spoke)?;
                out.attempted = false;
            }
            if out.queue.is_empty() {
                self.channels.get_mut(&out.channel()).unwrap().busy = std::rc::Weak::new();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AppConfig,
        engine::Step,
        models::{ChannelInfo, IncomingMessage},
        store::Store,
    };

    const NOW: f64 = 1_791_374_400.;

    fn round(engine: &mut Engine<'_>, private: bool) -> Result<Round> {
        engine.handle_message(
            IncomingMessage {
                message_id: 70,
                channel_id: 100,
                guild_id: 1,
                author_id: 11,
                author_name: "甲".into(),
                text: "发张图片".into(),
                private,
                mentions_bot: !private,
                ..Default::default()
            },
            NOW,
        )?;
        let info = ChannelInfo {
            dm_user: private.then_some(11),
            dm_with: private.then(|| "甲".into()),
            ..Default::default()
        };
        let Step::Request(req) = engine.start(100, &info, NOW + 5.)? else {
            panic!("预期一次对话请求");
        };
        // 直接构造发送队列时也要像 Engine::commit 一样消费本轮消息。
        engine
            .channels
            .get_mut(&100)
            .unwrap()
            .queue
            .messages
            .clear();
        Ok(req.round)
    }

    #[test]
    fn files_keep_order_skip_binary_serialization_and_share_ping_and_limit() -> Result<()> {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = Engine::new(&db, &cfg, None)?;
        let mut round = round(&mut e, false)?;
        round.tools.outgoing.extend([
            (vec![11], "meme.gif".into()),
            (vec![22], "image.jpg".into()),
        ]);
        let target = Target::default();
        let actions = vec![
            Action::Meme {
                target,
                name: "本地名".into(),
            },
            Action::Pick { target, image: 1 },
            Action::Reply {
                target,
                messages: vec!["文字".into(); MAX_MESSAGES_PER_ROUND],
            },
        ];
        let mut out = Outbox::responses(round, &cfg.engine, actions, Vec::new(), NOW + 6.);
        for (bytes, name, notify) in [(11, "meme.gif", true), (22, "image.jpg", false)] {
            let file = e.next_send(&mut out)?.unwrap();
            assert!(serde_json::json!(file).get("data").is_none());
            assert!(
                matches!(file, Outgoing::File { data, filename, reply_to: Some(70), ping }
                if data == [bytes] && filename == name && ping == notify)
            );
            e.acknowledge(&mut out, true)?;
        }
        for _ in 2..MAX_MESSAGES_PER_ROUND {
            assert!(matches!(
                e.next_send(&mut out)?,
                Some(Outgoing::Text { ping: false, .. })
            ));
            e.acknowledge(&mut out, true)?;
        }
        assert!(e.next_send(&mut out)?.is_none());
        Ok(())
    }

    #[test]
    fn failed_file_in_dm_avoids_quote_and_reacts_once() -> Result<()> {
        let cfg = AppConfig::default();
        let db = Store::in_memory()?;
        let mut e = Engine::new(&db, &cfg, None)?;
        let mut round = round(&mut e, true)?;
        round
            .tools
            .outgoing
            .push_back((vec![11], "image.jpg".into()));
        let actions = vec![Action::Pick {
            target: Target::default(),
            image: 1,
        }];
        let mut out = Outbox::responses(round, &cfg.engine, actions, Vec::new(), NOW + 6.);
        assert!(matches!(
            e.next_send(&mut out)?,
            Some(Outgoing::File {
                reply_to: None,
                ping: false,
                ..
            })
        ));
        assert_eq!(out.what(), "发图");
        e.acknowledge(&mut out, false)?;
        assert!(
            matches!(e.next_send(&mut out)?, Some(Outgoing::React { message_id: 70, emoji }) if emoji == "👍")
        );
        e.acknowledge(&mut out, false)?;
        assert!(e.next_send(&mut out)?.is_none());
        Ok(())
    }

    /// 说的、贴的、点的一样都没发成，叫它的人也得看到点什么，而且只补这一次。
    #[test]
    fn whoever_called_sees_something_even_when_nothing_could_be_sent() -> Result<()> {
        let cfg = AppConfig::default();
        let react = || Action::React {
            to: Some(1),
            emoji: "🫩".into(),
        };
        let sticker = || Action::Sticker {
            target: Target::default(),
            name: "晴天".into(),
        };
        let text = || Action::Reply {
            target: Target::default(),
            messages: vec!["在".into()],
        };
        let card = || {
            let asker = IncomingMessage {
                message_id: 70,
                ..Default::default()
            };
            vec![Card::plain(&asker, "要提醒谁？".into())]
        };
        for (actions, cards, sent, mark) in [
            (vec![react()], vec![], vec![("点表情 🫩 ", false)], "👍"),
            (vec![sticker()], vec![], vec![("发贴图 晴天 ", false)], "👍"),
            (vec![text()], vec![], vec![("发消息", false)], "⚠️"),
            (vec![], card(), vec![("发消息", false)], "⚠️"),
            (
                vec![text(), react()],
                vec![],
                vec![("发消息", false), ("点表情 🫩 ", false)],
                "⚠️",
            ),
            // 有一样发成了就不用补。
            (
                vec![text(), react()],
                vec![],
                vec![("发消息", false), ("点表情 🫩 ", true)],
                "",
            ),
            (
                vec![react()],
                card(),
                vec![("点表情 🫩 ", false), ("发消息", true)],
                "",
            ),
        ] {
            let db = Store::in_memory()?;
            let mut e = Engine::new(&db, &cfg, None)?;
            let round = round(&mut e, false)?;
            let mut out = Outbox::responses(round, &cfg.engine, actions, cards, NOW + 6.);
            for (what, success) in sent {
                assert!(e.next_send(&mut out)?.is_some());
                assert_eq!(out.what(), what);
                e.acknowledge(&mut out, success)?;
            }
            if !mark.is_empty() {
                assert!(
                    matches!(e.next_send(&mut out)?, Some(Outgoing::React { message_id: 70, emoji }) if emoji == mark)
                );
                e.acknowledge(&mut out, false)?;
            }
            assert!(e.next_send(&mut out)?.is_none());
        }
        Ok(())
    }

    /// 提交前总被拦下的一条，退回几次就放弃，频道不能一直占着。
    #[test]
    fn a_message_that_can_never_be_submitted_is_given_up() -> Result<()> {
        let (store, cfg) = (Store::in_memory()?, AppConfig::default());
        let mut engine = Engine::new(&store, &cfg, None)?;
        let mut round = round(&mut engine, false)?;
        round.targets = round.numbered.iter().map(|(sid, _)| *sid).collect();
        let mut out = Outbox::new(round.lease, round.mode);
        out.react(70, "👀");
        let mut tries = 0;
        while engine.next_send(&mut out)?.is_some() {
            out.unsubmitted()?;
            tries += 1;
            assert!(tries <= MAX_RETURNS);
        }
        assert_eq!(tries, MAX_RETURNS);
        assert!(out.queue.is_empty());
        Ok(())
    }
}
