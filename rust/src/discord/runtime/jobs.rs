use super::*;
use crate::engine::{
    DispatchGuard, Failure, Outbox, Request, compact, proactive::Mode, reminders::Outcome,
    tools::Prepared,
};
use crate::models::Completion;
use std::result::Result as StdResult;

// 消息积压的默认保留时间可达数小时，已生成的回复只等短暂的网关重连。
const MAX_RESUME_SECONDS: f64 = 120.;

// 只取消尚未产生 Discord 投递的工作。已提交的请求必须等到收到回执或外层关停超时。
async fn until_stop<T>(
    stop: &mut watch::Receiver<bool>,
    task: impl Future<Output = T>,
) -> Option<T> {
    if *stop.borrow() {
        return None;
    }
    tokio::select! {
        biased;
        _ = stop.changed() => None,
        result = task => Some(result),
    }
}

pub(super) enum Deferred<'a> {
    Next(Step<'a>),
    Receipt(DispatchGuard, Box<Done<'a>>),
}

pub(super) enum Done<'a> {
    Cancelled,
    Upload(uploads::Progress),
    Verify(DispatchGuard, Box<Done<'a>>),
    // 已提交的模型调用仍须交还引擎结算。未派发的请求没有回执。
    Denied(DispatchGuard, Option<bool>, Option<Box<Done<'a>>>),
    Chat(Box<Request<'a>>, StdResult<Completion, Failure>),
    Tools(Prepared<'a>),
    Maintenance(Box<compact::Task<'a>>, StdResult<Completion, Failure>),
    Ready(Box<Outbox>),
    DeliveryChecked(Box<Outbox>, Option<bool>),
    Ack(Box<Outbox>, StdResult<Option<u64>, DiscordError>),
    Sent(Option<u64>),
    Announced,
    Member(u64, u64, f64, Option<bool>),
}

impl<'a, A: Api + 'a, H: Http + 'a> Bot<'a, A, H> {
    pub(super) async fn write_now(
        &mut self,
        write: impl Future<Output = Result<Option<u64>>> + 'a,
    ) -> Result<Option<u64>> {
        self.immediate = Some(Box::pin(write));
        let result = self.immediate.as_mut().unwrap().await;
        self.immediate = None;
        result
    }

    pub(super) fn background(&self, work: impl Future<Output = Result<Done<'a>>> + 'a) {
        let mut stop = self.stopping.subscribe();
        self.jobs.push(Box::pin(async move {
            until_stop(&mut stop, work)
                .await
                .unwrap_or(Ok(Done::Cancelled))
        }));
    }

    /// 不依赖发言缓存授权。查询成员时事件循环仍可处理换服、撤回和停用。
    fn protected(&self, guard: DispatchGuard, work: impl Future<Output = Result<Done<'a>>> + 'a) {
        let (api, db) = (self.api.clone(), self.db);
        let mut stop = self.stopping.subscribe();
        self.jobs.push(Box::pin(async move {
            if !guard.current(db) {
                return Ok(Done::Cancelled);
            }
            if let Some((user, gid)) = guard.home() {
                let Some(ok) = until_stop(&mut stop, State::lookup(&api, gid, user)).await else {
                    return Ok(Done::Cancelled);
                };
                if !guard.current(db) {
                    return Ok(Done::Cancelled);
                }
                if ok != Some(true) {
                    return Ok(Done::Denied(guard, ok, None));
                }
            }
            let Some(result) = until_stop(&mut stop, work).await else {
                return Ok(Done::Cancelled);
            };
            let done = result?;
            // 回到事件循环再决定何时复查成员，避免在网关断线期间凭旧授权写回。
            if guard.home().is_some() && guard.current(db) {
                return Ok(Done::Verify(guard, Box::new(done)));
            }
            Ok(done)
        }));
    }

    fn deny_member(&mut self, guard: &DispatchGuard, ok: Option<bool>, at: f64) {
        let cid = guard.channel();
        if let Some((user, gid)) = guard.home()
            && self.state.homes.get(&cid) == Some(&(user, gid))
            && guard.current(self.db)
        {
            self.state.record_member(gid, user, at, ok);
            // 不改变持久化归属和历史，也不让不确定的结果产生新一轮请求。
            self.engine.suspend(cid);
        }
    }

    /// 终止事件循环后调用。禁止接新活，取消模型、工具和等待中的发送。
    /// 保留写入中的 Discord 请求及其本地确认，最迟由进程统一的截止时间中断。
    pub async fn shutdown(&mut self) -> Result<()> {
        self.stopping.send_replace(true);
        self.state.online = false;
        self.stop_uploads();
        if let Some(write) = self.immediate.take() {
            self.jobs
                .push(Box::pin(async move { Ok(Done::Sent(write.await?)) }));
        }
        let mut result = self.discard_deferred(now());
        while let Some(outcome) = self.jobs.next().await {
            let finished = outcome.and_then(|done| self.completed(done, now()));
            // 任一回执记账失败，仍然要收完其余回执。
            result = result.and(finished);
        }
        result
    }

    fn waiting(&mut self, mut out: Box<Outbox>) {
        if let Some(delay) = out.take_delay() {
            let mut stop = self.stopping.subscribe();
            self.jobs.push(Box::pin(async move {
                if delay > 0. {
                    until_stop(
                        &mut stop,
                        tokio::time::sleep(Duration::from_secs_f64(delay)),
                    )
                    .await;
                }
                Ok(Done::Ready(out))
            }));
        }
    }
    // 同一 Gateway 会话才可续发。长期断线时连仍在等待限流、打字或模型的旧授权也撤销。
    pub(super) fn discard_deferred(&mut self, at: f64) -> Result<()> {
        if self.disconnected_at.take().is_some() {
            self.engine.expire_session();
        }
        let mut result = Ok(());
        for pending in std::mem::take(&mut self.deferred) {
            result = result.and(match pending {
                Deferred::Next(Step::Send(mut out)) => self.engine.cancel_outbox(&mut out),
                Deferred::Next(_) => Ok(()),
                // 旧授权已经作废。仍交回引擎结算已发生的用量。
                Deferred::Receipt(_, done) => self.completed(*done, at),
            });
        }
        result
    }

    fn expire_deferred(&mut self, at: f64) -> Result<()> {
        let limit = self
            .cfg
            .engine
            .pending_max_age_seconds
            .min(MAX_RESUME_SECONDS);
        if self
            .disconnected_at
            .is_some_and(|start| at - start >= limit)
        {
            self.discard_deferred(at)?;
        }
        Ok(())
    }

    pub(super) fn resume_deferred(&mut self, at: f64) -> Result<()> {
        self.expire_deferred(at)?;
        self.disconnected_at = None;
        let mut result = Ok(());
        for pending in std::mem::take(&mut self.deferred) {
            result = result.and(match pending {
                Deferred::Next(step) => self.enqueue(step),
                Deferred::Receipt(guard, done) => self.verify_receipt(guard, done, at),
            });
        }
        result
    }

    fn verify_receipt(&mut self, guard: DispatchGuard, done: Box<Done<'a>>, at: f64) -> Result<()> {
        if !guard.current(self.db) {
            return self.completed(*done, at);
        }
        if !self.state.online {
            if self.disconnected_at.is_some() {
                self.deferred.push(Deferred::Receipt(guard, done));
                return Ok(());
            }
            return self.completed(Done::Denied(guard, None, Some(done)), at);
        }
        let (user, gid) = guard.home().ok_or(Error::InvalidQuery)?;
        let api = self.api.clone();
        let mut stop = self.stopping.subscribe();
        let link = std::rc::Rc::downgrade(&self.connection);
        self.jobs.push(Box::pin(async move {
            let ok = until_stop(&mut stop, State::lookup(&api, gid, user))
                .await
                .flatten();
            if link.strong_count() == 0 && ok != Some(false) {
                return Ok(Done::Verify(guard, done));
            }
            if ok != Some(true) {
                return Ok(Done::Denied(guard, ok, Some(done)));
            }
            Ok(*done)
        }));
        Ok(())
    }

    pub(super) fn enqueue(&mut self, step: Step<'a>) -> Result<()> {
        for (cid, message_id, emoji) in self.engine.take_marks() {
            let emoji = emoji.to_owned();
            self.aside(cid, Outgoing::React { message_id, emoji });
        }
        let guard = match &step {
            Step::Idle | Step::WaitUntil(_) => return Ok(()),
            Step::Tools(task) => task.guard(),
            Step::Request(req) => req.guard(),
            Step::Send(out) => out.guard(),
        };
        let cid = guard.channel();
        if *self.stopping.borrow()
            || !self.in_scope(cid)
            || !guard.current(self.db)
            || self.state.homes.get(&cid).copied() != guard.home()
            || !self.state.online && self.disconnected_at.is_none()
        {
            if let Step::Send(mut out) = step {
                self.engine.cancel_outbox(&mut out)?;
            }
            return Ok(());
        }
        if !self.state.online {
            self.deferred.push(Deferred::Next(step));
            return Ok(());
        }
        let svc = self.services;
        match step {
            Step::Idle | Step::WaitUntil(_) => {}
            Step::Tools(task) => {
                self.protected(
                    guard,
                    async move { Ok(Done::Tools(task.run(svc, now).await?)) },
                );
            }
            Step::Request(req) => {
                let api = self.api.clone();
                let db = self.db;
                self.protected(guard.clone(), async move {
                    let result = {
                        let payload = req.payload();
                        let request = svc.chat.complete_checked(
                            &payload,
                            1.,
                            || guard.current(db),
                            &req.hold,
                            now,
                        );
                        tokio::pin!(request);
                        let mut timer = tokio::time::interval(Duration::from_secs(8));
                        loop {
                            tokio::select! {
                                result=&mut request=>break result,
                                _=timer.tick(),if req.mode()==Mode::Mention && guard.live()=>{
                                    tokio::select!{
                                        result=&mut request=>break result,
                                        _=delivery::typing(&api,req.channel())=>{}
                                    }
                                }
                            }
                        }
                    };
                    Ok(Done::Chat(req, result))
                });
            }
            Step::Send(out) => self.waiting(Box::new(out)),
        }
        Ok(())
    }
    fn maintain(&mut self, task: compact::Task<'a>) {
        let svc = self.services;
        let guard = task.guard();
        let db = self.db;
        self.protected(guard.clone(), async move {
            let result = svc
                .chat
                .complete_checked(
                    &task.payload(),
                    task.timeout_scale(),
                    || guard.current(db),
                    &task.hold,
                    now,
                )
                .await;
            Ok(Done::Maintenance(Box::new(task), result))
        });
    }

    pub(super) fn completed(&mut self, done: Done<'a>, at: f64) -> Result<()> {
        match done {
            Done::Upload(progress) => self.upload_progress(progress),
            Done::Sent(Some(mid)) => {
                self.state.own.insert(mid);
            }
            Done::Cancelled | Done::Sent(None) => {}
            Done::Verify(guard, done) => self.verify_receipt(guard, done, at)?,
            Done::Denied(guard, ok, receipt) => {
                self.deny_member(&guard, ok, at);
                if let Some(done) = receipt {
                    self.completed(*done, at)?;
                }
            }
            Done::Announced => self.announcing = false,
            Done::Member(gid, user, start, ok) => {
                self.state
                    .finish_probe(&mut self.engine, gid, user, start, ok)
            }
            Done::Chat(req, res) => {
                let step = self.engine.finish(req, res, at)?;
                self.enqueue(step)?;
            }
            Done::Tools(ready) => {
                let step = self.engine.finish_tools(ready, at)?;
                self.enqueue(step)?;
            }
            Done::Maintenance(task, res) => {
                if let Some(next) = self.engine.finish_maintenance(*task, res, at)?
                    && self.permitted(next.channel())
                {
                    self.maintain(next);
                }
            }
            Done::Ready(out) if !self.state.online => {
                self.enqueue(Step::Send(*out))?;
            }
            Done::Ready(mut out) => {
                let guard = out.guard();
                if *self.stopping.borrow()
                    || !self.permitted(out.channel())
                    || !guard.current(self.db)
                {
                    return self.engine.cancel_outbox(&mut out);
                }
                if let Some((user, gid)) = guard.home() {
                    let api = self.api.clone();
                    let mut stop = self.stopping.subscribe();
                    let link = std::rc::Rc::downgrade(&self.connection);
                    self.jobs.push(Box::pin(async move {
                        let ok = until_stop(&mut stop, State::lookup(&api, gid, user))
                            .await
                            .flatten();
                        if link.strong_count() == 0 {
                            return Ok(Done::Ready(out));
                        }
                        Ok(Done::DeliveryChecked(out, ok))
                    }));
                } else {
                    self.dispatch(out)?;
                }
            }
            Done::DeliveryChecked(mut out, ok) => {
                let guard = out.guard();
                if ok != Some(true) {
                    self.deny_member(&guard, ok, at);
                    return self.engine.cancel_outbox(&mut out);
                }
                self.dispatch(out)?;
            }
            Done::Ack(mut out, res) => {
                eprintln!(
                    "Discord 回复投递{}",
                    if res.is_ok() { "成功" } else { "失败" }
                );
                self.engine.acknowledge(&mut out, res.is_ok())?;
                if let Ok(Some(mid)) = res {
                    self.state.own.insert(mid);
                }
                if *self.stopping.borrow() {
                    self.engine.cancel_outbox(&mut out)?;
                } else if out.delay().is_some() {
                    self.waiting(out);
                } else {
                    let cid = out.channel();
                    drop(out);
                    self.start(cid, at)?;
                }
            }
        }
        Ok(())
    }
    // 成员查询后回到事件循环，逐段取件。REST 等待限流结束后还要再查一次。
    fn dispatch(&mut self, mut out: Box<Outbox>) -> Result<()> {
        let cid = out.channel();
        let guard = out.guard();
        if *self.stopping.borrow()
            || !self.permitted(cid)
            || self.state.homes.get(&cid).copied() != guard.home()
            || !guard.current(self.db)
        {
            return self.engine.cancel_outbox(&mut out);
        }
        if let Some(mut msg) = self.engine.next_send(&mut out)? {
            let assets = self.state.assets(cid);
            let at = now();
            let mut links = match &mut msg {
                Outgoing::Text { text, .. } => {
                    crate::discord::mentions::neutralize_ids(text);
                    let allowed = (!self.joined_guilds).then_some(self.policy.channels.as_slice());
                    if out.skip_links {
                        None
                    } else {
                        self.state.link_names(cid, text, allowed, at)
                    }
                }
                _ => None,
            };
            let mut users = Vec::new();
            let reserved = links.as_mut().map(|link| {
                users = std::mem::take(&mut link.users);
                self.name_limits
                    .reserve(link.guild, &mut users, out.name_pings_left, at)
            });
            let (api, db) = (self.api.clone(), self.db);
            let stop = self.stopping.subscribe();
            let link = std::rc::Rc::downgrade(&self.connection);
            self.jobs.push(Box::pin(async move {
                // 仅提交前检查能证明请求未发出。超时、丢失回执等一律按已尝试处理。
                let skipped = std::cell::Cell::new(false);
                let result = delivery::send_checked(&api, cid, msg, &assets, &users, || {
                    let valid = !*stop.borrow()
                        && link.strong_count() != 0
                        && guard.current(db)
                        && links.as_ref().is_none_or(|names| names.current(now()));
                    skipped.set(!valid);
                    valid
                })
                .await;
                if skipped.get() {
                    if let Some(cancelled) = reserved {
                        cancelled.set(true);
                    }
                    out.skip_links |= links.is_some();
                    out.unsubmitted()?;
                    return Ok(Done::Ready(out));
                }
                out.name_pings_left -= users.len();
                Ok(Done::Ack(out, result))
            }));
        }
        Ok(())
    }
    /// 可在本地回放中逐批驱动并在中间插入撤回、删改等事件。
    pub async fn drain(&mut self) -> Result<()> {
        while let Some(outcome) = self.jobs.next().await {
            self.completed(outcome?, now())?;
        }
        Ok(())
    }
    fn reminders(&mut self, at: f64) -> Result<()> {
        for mut task in self.engine.reminders.due(at)? {
            let r = task.reminder();
            let cid = r.channel_id as u64;
            let Some((gid, owner)) = self.state.location(cid) else {
                continue;
            };
            // 私人提醒固定收件人和原私信频道，授权跟随当前归属。群提醒仍绑定原服。
            if !self.permitted(cid)
                || owner != r.private.then_some(r.owner_id as u64)
                || !r.private && gid != r.guild_id as u64
                || (r.dm || r.private) && !self.policy.direct_messages
                || r.private && !crate::discord::state::dm_open(&self.engine, gid)
            {
                continue;
            }
            let name = self.state.guilds[&gid]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let assets = self.state.assets(cid);
            let api = self.api.clone();
            let (db, owner_id) = (self.db, r.owner_id);
            let guard = r
                .private
                .then(|| self.state.notice_guard(cid, &self.engine));
            let mut stop = self.stopping.subscribe();
            self.jobs.push(Box::pin(async move {
                let current = || {
                    guard.as_ref().is_none_or(|live| {
                        live()
                            && db
                                .dm_home(owner_id)
                                .is_ok_and(|home| home == Some((gid as i64, Some(cid as i64))))
                    })
                };
                if *stop.borrow() || !current() {
                    return Ok(Done::Cancelled);
                }
                let r = task.reminder();
                let mut dm = None;
                if r.private || r.dm {
                    let target = if r.private {
                        r.owner_id
                    } else if let [(uid, _)] = r.targets.as_slice() {
                        *uid
                    } else {
                        return Ok(Done::Sent(None));
                    };
                    if until_stop(&mut stop, State::lookup(&api, gid, target as u64)).await
                        != Some(Some(true))
                        || !current()
                    {
                        return Ok(Done::Sent(None));
                    }
                }
                let mut dispatch = if r.dm && !r.private && r.targets.len() == 1 {
                    match delivery::open_dm(&api, r.targets[0].0 as u64).await {
                        _ if *stop.borrow() => return Ok(Done::Cancelled),
                        Ok(channel) => {
                            dm = Some(channel);
                            task.begin(now(), &name)?
                        }
                        Err(e) if e.rejected() => task.finish(Outcome::Rejected, now())?,
                        Err(_) => return Ok(Done::Sent(None)),
                    }
                } else {
                    task.begin(now(), &name)?
                };
                let mut sent = None;
                while let Some(msg) = dispatch {
                    // 只撤回被 REST 提交前检查拦下的投递。已提交的请求必须按回执结算。
                    let skipped = std::cell::Cell::new(false);
                    let (result, id) = delivery::dispatch_checked(&api, msg, dm, &assets, || {
                        let valid = !*stop.borrow() && current();
                        skipped.set(!valid);
                        valid
                    })
                    .await;
                    if skipped.get() {
                        task.unsent()?;
                        break;
                    }
                    sent = id;
                    dispatch = task.finish_with_fallback(result, now(), !*stop.borrow())?;
                }
                Ok(Done::Sent(sent))
            }));
        }
        Ok(())
    }
    pub async fn tick(&mut self, at: f64) -> Result<()> {
        if *self.stopping.borrow() {
            return Ok(());
        }
        if let Some(v) = &self.services.voice {
            for (cid, text) in v.tick(at) {
                if self.channel_enabled(cid)? {
                    self.note(cid, text);
                }
            }
        }
        if !self.state.online {
            return self.expire_deferred(at);
        }
        if at - self.last_prune >= 60. {
            self.engine.housekeep(at)?;
            self.state.prune(at);
            self.name_limits.prune(at);
            self.last_prune = at;
            self.active.retain(|cid| self.engine.tracked(*cid));
        }
        self.reminders(at)?;
        let ids = self.active.iter().copied().collect::<Vec<_>>();
        let mut checked = HashSet::new();
        for cid in ids {
            if !self.permitted(cid) {
                continue;
            }
            if let Some(&(user, gid)) = self.state.homes.get(&cid) {
                if !crate::discord::state::dm_open(&self.engine, gid) {
                    continue;
                }
                match self.state.cached_member(gid, user, at) {
                    Some(true) => {}
                    Some(false) => {
                        self.engine.suspend(cid);
                        continue;
                    }
                    None => {
                        // 按批复核旧私信，限流和断线时不阻塞其他频道或斜杠命令。
                        if self.state.begin_probe(gid, user, at) {
                            let api = self.api.clone();
                            self.background(async move {
                                Ok(Done::Member(
                                    gid,
                                    user,
                                    at,
                                    State::lookup(&api, gid, user).await,
                                ))
                            });
                        }
                        continue;
                    }
                }
            }
            self.start(cid, at)?;
            if let Some(info) = self.state.info(cid)
                && let Some(job) =
                    self.engine
                        .maintain_once(cid, &info, compact::Mode::Due, at, &mut checked)?
            {
                self.maintain(job);
            }
        }
        Ok(())
    }
}
