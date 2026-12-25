//! 找人和打开频道期间保持 set，真正开始发送后才进入 sending。
//! 发送中断且未明确收到拒绝时不能重试，更不能把私信内容再发去频道。
use super::{Reminders, fire_text, whom_text};
use crate::{
    prompts::{self as p, format_prompt as fmt},
    store::reminders::Reminder,
    textutil::one_line,
};
use rusqlite::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    Channel(i64),
    Dm(i64),
}

pub struct Dispatch {
    pub destination: Destination,
    pub text: String,
    /// 发送端必须限制为这些用户，不允许角色、全体或回复提及。
    pub mentions: Vec<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// 对方明确没收下，再发也是一样。
    Rejected,
    /// 只是发得太快，还没发出去。过一会儿再来，不算失败，也不改到别处说。
    Later,
    Uncertain,
}

enum Phase {
    Queued,
    Sending { at: f64, here: Option<String> },
    Finished,
}

#[must_use = "定位目标后调用 begin，在发送结束时调用 finish"]
pub struct Delivery<'a> {
    engine: Reminders<'a>,
    reminder: Reminder,
    phase: Phase,
}

impl<'a> Reminders<'a> {
    pub fn due(&self, now: f64) -> Result<Vec<Delivery<'a>>> {
        let mut tasks = Vec::new();
        for r in self.store.reminders_due(now)? {
            if self.scheduled.borrow().contains(&r.id) {
                continue;
            }
            if now - r.due_at > self.cfg.engine.remind_late_hours * 3600. {
                if self.store.move_reminder(r.id, "set", "missed")? {
                    self.note(
                        (&r).into(),
                        fmt(
                            p::REMIND_NOTE_MISSED,
                            &[("name", &r.owner_name), ("text", &r.text)],
                        ),
                    );
                }
                continue;
            }
            self.scheduled.borrow_mut().insert(r.id);
            tasks.push(Delivery {
                engine: self.clone(),
                reminder: r,
                phase: Phase::Queued,
            });
        }
        Ok(tasks)
    }
}

impl Delivery<'_> {
    pub fn reminder(&self) -> &Reminder {
        &self.reminder
    }

    /// 仅在收件人定位后、向传输层提交消息之前调用。返回 None 表示已取消或已被处理。
    pub fn begin(&mut self, now: f64, guild_name: &str) -> Result<Option<Dispatch>> {
        if !matches!(self.phase, Phase::Queued) {
            return Ok(None);
        }
        let r = &self.reminder;
        if r.dm && !r.private && r.targets.len() != 1 {
            self.engine.store.move_reminder(r.id, "set", "failed")?;
            self.phase = Phase::Finished;
            return Ok(None);
        }
        self.claim(now, guild_name, false)
    }

    fn claim(&mut self, now: f64, guild_name: &str, fallback: bool) -> Result<Option<Dispatch>> {
        let r = &self.reminder;
        let to_dm = r.dm && !r.private && !fallback;
        let destination = if to_dm {
            Destination::Dm(r.targets[0].0)
        } else {
            Destination::Channel(r.channel_id)
        };
        let mentions = if to_dm || r.private {
            Vec::new()
        } else {
            r.targets.iter().map(|(id, _)| *id).collect()
        };
        let text = fire_text(r, now, to_dm || r.private, guild_name, fallback);
        if !self.engine.store.move_reminder(r.id, "set", "sending")? {
            self.phase = Phase::Finished;
            return Ok(None);
        }
        self.phase = Phase::Sending {
            at: now,
            here: (!to_dm).then(|| text.clone()),
        };
        Ok(Some(Dispatch {
            destination,
            text,
            mentions,
        }))
    }

    /// 仅在传输层确认尚未提交时释放本次投递。结果不明时必须使用 Uncertain。
    pub(crate) fn unsent(&mut self) -> Result<()> {
        if matches!(self.phase, Phase::Sending { .. }) {
            self.engine
                .store
                .move_reminder(self.reminder.id, "sending", "set")?;
            self.phase = Phase::Finished;
        }
        Ok(())
    }

    /// 如果只能确定找不到目标而还没执行 begin，可直接提交 Rejected。
    /// 仅群聊内指定私信且明确拒收时返回下一次投递。回退投递也需要 finish。
    pub fn finish(&mut self, outcome: Outcome, now: f64) -> Result<Option<Dispatch>> {
        self.finish_with_fallback(outcome, now, true)
    }

    pub(crate) fn finish_with_fallback(
        &mut self,
        outcome: Outcome,
        now: f64,
        allow_fallback: bool,
    ) -> Result<Option<Dispatch>> {
        let r = &self.reminder;
        let store = self.engine.store;
        let (sending, here) = match &self.phase {
            Phase::Finished => return Ok(None),
            Phase::Queued if outcome == Outcome::Rejected => (false, None),
            Phase::Queued => return Ok(None),
            Phase::Sending { here, .. } => (true, here.as_deref()),
        };
        match outcome {
            Outcome::Sent => {
                if store.move_reminder(r.id, "sending", "done")? {
                    let note = match here {
                        Some(text) => fmt(p::REMIND_NOTE_FIRED, &[("text", &one_line(text, 400))]),
                        None => fmt(
                            p::REMIND_NOTE_FIRED_DM,
                            &[("who", &whom_text(r, None)), ("text", &r.text)],
                        ),
                    };
                    self.engine.note(r.into(), note);
                }
            }
            Outcome::Uncertain => store.mark_delivery_uncertain(r.id, now)?,
            Outcome::Later => {
                if sending {
                    store.move_reminder(r.id, "sending", "set")?;
                }
            }
            Outcome::Rejected
                if allow_fallback
                    && !r.private
                    && r.dm
                    && here.is_none()
                    && r.targets.len() == 1 =>
            {
                self.phase = Phase::Finished;
                if sending && !store.move_reminder(r.id, "sending", "set")? {
                    return Ok(None);
                }
                return self.claim(now, "", true);
            }
            Outcome::Rejected => {
                store.move_reminder(r.id, if sending { "sending" } else { "set" }, "failed")?;
            }
        }
        self.phase = Phase::Finished;
        Ok(None)
    }
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        let id = self.reminder.id;
        if let Phase::Sending { at, .. } = self.phase {
            // 异步发送任务被取消时也要留下待核对状态。数据库故障时，下次启动还会恢复 sending。
            let _ = self.engine.store.mark_delivery_uncertain(id, at);
        }
        self.engine.scheduled.borrow_mut().remove(&id);
    }
}
