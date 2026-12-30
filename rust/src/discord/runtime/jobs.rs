use super::*;
use crate::discord::rest::Submission;
use crate::engine::{
    Callers, DispatchGuard, Failure, Outbox, Request, compact, proactive::Mode, reminders::Outcome,
    tools::Prepared,
};
use crate::models::Completion;
use std::result::Result as StdResult;

// 消息积压的默认保留时间可达数小时，已生成的回复只等短暂的网关重连。
const MAX_RESUME_SECONDS: f64 = 120.;

/// 一个事件里最多为一次提交等这么久。没办完的转到后台接着办，不让一个请求拖住所有频道。
const WRITE_WAIT: Duration = Duration::from_secs(3);

/// 一次提交的结果。
pub(super) enum Written {
    Done(Option<u64>),
    /// 还没等到回话，转到后台接着办了。多半已经送到，不能当成失败。
    Pending,
}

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

/// 办事期间一直显示“正在输入”。没人叫它时不显示，还没决定要不要说话。
async fn while_typing<T>(
    api: &impl Api,
    channel: u64,
    on: bool,
    live: impl Fn() -> bool,
    work: impl Future<Output = T>,
) -> T {
    tokio::pin!(work);
    let mut timer = tokio::time::interval(Duration::from_secs(8));
    loop {
        tokio::select! {
            result = &mut work => return result,
            _ = timer.tick(), if on && live() => {
                tokio::select! {
                    result = &mut work => return result,
                    _ = delivery::typing(api, channel) => {}
                }
            }
        }
    }
}

pub(super) enum Deferred<'a> {
    Next(Step<'a>),
    Receipt(DispatchGuard, Box<Done<'a>>),
}

pub(super) enum Done<'a> {
    Cancelled,
    Channel(u64, StdResult<Value, DiscordError>),
    Voice(StdResult<mpsc::Sender<Value>, String>),
    Told(Vec<u64>),
    Upload(uploads::Progress),
    Verify(DispatchGuard, Box<Done<'a>>),
    // 已提交的模型调用仍须交还引擎结算。未派发的请求没有回执。
    Denied(DispatchGuard, Option<bool>, Option<Box<Done<'a>>>),
    Chat(Box<Request<'a>>, StdResult<Completion, Failure>),
    Tools(Prepared<'a>),
    /// 去办事的时候出了内部错误：哪个频道，这一轮叫它的是哪几条。
    Failed(u64, Callers, Error),
    Maintenance(Box<compact::Task<'a>>, StdResult<Completion, Failure>),
    Ready(Box<Outbox>),
    DeliveryChecked(Box<Outbox>, Option<bool>),
    Ack(Box<Outbox>, StdResult<Option<u64>, DiscordError>),
    Sent(Option<u64>),
    /// Discord 没收下那次确认的，把公告还回来，可以再点一次。
    Announced(Option<Box<interactions::Notice>>),
    Member(u64, u64, f64, Option<bool>),
}

impl<'a, A: Api + 'a, H: Http + 'a> Bot<'a, A, H> {
    pub(super) async fn write_now(
        &mut self,
        write: impl Future<Output = Result<Option<u64>>> + 'a,
    ) -> Result<Written> {
        self.immediate = Some(Box::pin(write));
        let write = self.immediate.as_mut().unwrap();
        let done = (self.jobs)
            .wait(tokio::time::timeout(WRITE_WAIT, write))
            .await;
        let write = self.immediate.take();
        if let Ok(result) = done {
            return result.map(Written::Done);
        }
        if let Some(write) = write {
            self.jobs
                .push(Box::pin(async move { Ok(Done::Sent(write.await?)) }));
        }
        Ok(Written::Pending)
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
    /// 已经作废的不再查成员。work 自己也会核对，什么都不发出去，原样交回引擎决定重新问还是收尾。
    fn protected(&self, guard: DispatchGuard, work: impl Future<Output = Result<Done<'a>>> + 'a) {
        let (api, db) = (self.api.clone(), self.db);
        let mut stop = self.stopping.subscribe();
        let known = self.confirmed(&guard);
        self.jobs.push(Box::pin(async move {
            if let Some((user, gid)) = guard.home().filter(|_| guard.current(db)) {
                let Some(ok) = until_stop(&mut stop, State::lookup(&api, gid, user)).await else {
                    return Ok(Done::Cancelled);
                };
                let ok = ok.or(known);
                if ok != Some(true) && guard.current(db) {
                    return Ok(Done::Denied(guard, ok, None));
                }
            }
            let Some(result) = until_stop(&mut stop, work).await else {
                return Ok(Done::Cancelled);
            };
            let done = result?;
            // 回到事件循环再决定何时复查成员，避免在网关断线期间凭旧授权写回。
            let guard = guard.for_receipt();
            if guard.home().is_some() && guard.current(db) {
                return Ok(Done::Verify(guard, Box::new(done)));
            }
            Ok(done)
        }));
    }

    /// 十分钟内确认过还在。一时问不到 Discord 时照样算数，不因为一次查询失败丢掉回复。
    fn confirmed(&self, guard: &DispatchGuard) -> Option<bool> {
        let (user, gid) = guard.home()?;
        self.state.cached_member(gid, user, now()).filter(|ok| *ok)
    }

    fn deny_member(&mut self, guard: &DispatchGuard, ok: Option<bool>, at: f64) {
        let cid = guard.channel();
        if let Some((user, gid)) = guard.home()
            && self.state.homes.get(&cid) == Some(&(user, gid))
            && guard.current(self.db)
        {
            self.state.record_member(gid, user, at, ok);
            // 不改变持久化归属和历史。只是问不到的，点名留着，确认以后再答。
            if ok == Some(false) || *self.stopping.borrow() {
                self.engine.suspend(cid);
            }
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
        let mut result = if self.disconnected_at.is_some() || !self.deferred.is_empty() {
            self.discard_deferred(now(), |_| true)
        } else {
            Ok(())
        };
        while let Some(outcome) = self.jobs.next().await {
            let finished = outcome.and_then(|done| self.completed(done, now()));
            // 任一回执记账失败，仍然要收完其余回执。
            result = result.and(finished);
        }
        result
    }

    /// 假装打字的时候也显示“正在输入”。
    fn waiting(&mut self, mut out: Box<Outbox>) {
        if let Some(delay) = out.take_delay() {
            let mut stop = self.stopping.subscribe();
            let api = self.api.clone();
            self.jobs.push(Box::pin(async move {
                if delay > 0. {
                    let (cid, guard, on) = (out.channel(), out.guard(), out.is_message());
                    let pause = tokio::time::sleep(Duration::from_secs_f64(delay));
                    let shown = while_typing(&api, cid, on, || guard.live(), pause);
                    until_stop(&mut stop, shown).await;
                }
                Ok(Done::Ready(out))
            }));
        }
    }
    // 长期断线时，仍在等待限流、打字或模型的旧授权也要按原服务器撤销。
    fn discard_deferred(&mut self, at: f64, expired: impl Fn(u64) -> bool) -> Result<()> {
        self.engine.expire_session(&expired);
        let mut result = Ok(());
        for (gid, pending) in std::mem::take(&mut self.deferred) {
            if !expired(gid) {
                self.deferred.push((gid, pending));
                continue;
            }
            result = result.and(match pending {
                Deferred::Next(Step::Send(mut out)) => self.engine.cancel_outbox(&mut out),
                Deferred::Next(_) => Ok(()),
                // 旧授权已经作废。仍交回引擎结算已发生的用量。
                Deferred::Receipt(_, done) => self.completed(*done, at),
            });
        }
        result
    }

    pub(super) fn expire_deferred(&mut self, at: f64) -> Result<()> {
        let limit = self
            .cfg
            .engine
            .pending_max_age_seconds
            .min(MAX_RESUME_SECONDS);
        let overdue = |start| at - start >= limit;
        if self.disconnected_at.is_some_and(overdue) {
            self.disconnected_at = None;
            self.paused_at.clear();
            return self.discard_deferred(at, |_| true);
        }
        let mut expired = HashSet::new();
        self.paused_at.retain(|&gid, since| {
            if overdue(*since) {
                expired.insert(gid);
                return false;
            }
            true
        });
        if !expired.is_empty() {
            self.discard_deferred(at, |gid| expired.contains(&gid))?;
        }
        Ok(())
    }

    pub(super) fn resume_deferred(&mut self, at: f64) -> Result<()> {
        let mut result = Ok(());
        for (gid, pending) in std::mem::take(&mut self.deferred) {
            if self.state.unavailable.contains(&gid) {
                self.deferred.push((gid, pending));
                continue;
            }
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
        // 停机清空等待队列后才返回的私信回执也必须立即结算。
        if !*self.stopping.borrow()
            && (self.state.paused(guard.channel())
                || !self.state.online && self.disconnected_at.is_some())
        {
            self.deferred
                .push((guard.guild(), Deferred::Receipt(guard, done)));
            return Ok(());
        }
        if !self.state.online {
            return self.completed(Done::Denied(guard, None, Some(done)), at);
        }
        let (user, gid) = guard.home().ok_or(Error::InvalidQuery)?;
        let known = self.confirmed(&guard);
        let api = self.api.clone();
        let mut stop = self.stopping.subscribe();
        let link = std::rc::Rc::downgrade(self.connections.entry(gid).or_default());
        self.jobs.push(Box::pin(async move {
            // 停机时没等到结果就不算确认过，免得写进记录却发不出去。
            let ok = until_stop(&mut stop, State::lookup(&api, gid, user))
                .await
                .and_then(|ok| ok.or(known));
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
        let paused = self.state.paused(cid);
        // 等着恢复的时候作废了的请求，也交回引擎收尾，已经办过的事不能从头再办一遍。
        let stale = matches!(step, Step::Send(_)) && !guard.current(self.db);
        if *self.stopping.borrow()
            || !paused && !self.in_scope(cid)
            || stale
            || self.state.homes.get(&cid).copied() != guard.home()
            || !self.state.online && self.disconnected_at.is_none()
        {
            if let Step::Send(mut out) = step {
                self.engine.cancel_outbox(&mut out)?;
            }
            return Ok(());
        }
        if paused || !self.state.online {
            self.deferred.push((guard.guild(), Deferred::Next(step)));
            return Ok(());
        }
        let svc = self.services;
        match step {
            Step::Idle | Step::WaitUntil(_) => {}
            Step::Tools(task) => {
                let api = self.api.clone();
                self.protected(guard.clone(), async move {
                    let on = task.mode() == Mode::Mention;
                    let live = || guard.live();
                    let calls = task.callers();
                    let ready = while_typing(&api, cid, on, live, task.run(svc, now)).await;
                    Ok(match ready {
                        Ok(ready) => Done::Tools(ready),
                        Err(err) => Done::Failed(cid, calls, err),
                    })
                });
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
                        let on = req.mode() == Mode::Mention;
                        while_typing(&api, cid, on, || guard.live(), request).await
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
            Done::Told(all) => {
                for mid in all {
                    self.state.own.insert(mid);
                }
            }
            Done::Cancelled | Done::Sent(None) => {}
            Done::Voice(result) => {
                if let Some(voice) = &self.services.voice {
                    voice.restarted(result, at);
                }
            }
            Done::Channel(cid, Err(err)) => {
                if err.hidden() {
                    self.state.refused(cid, at);
                } else {
                    self.state.ask_again(cid);
                }
            }
            Done::Channel(cid, Ok(channel)) => {
                let gid = id(&channel["guild_id"]).filter(|_| id(&channel["id"]) == Some(cid));
                if let Some(gid) = gid
                    && self.accepts_guild(gid)
                    && self.accepts_channel(cid)
                {
                    self.state.adopt(gid, channel, &mut self.engine)?;
                }
                if self.state.location(cid).is_none() {
                    if gid.is_some_and(|g| self.state.unavailable.contains(&g)) {
                        // 那个服务器的快照还没到，到了再查。
                        self.state.ask_again(cid);
                    } else {
                        self.state.refused(cid, at);
                    }
                }
            }
            Done::Verify(guard, done) => self.verify_receipt(guard, done, at)?,
            Done::Denied(guard, ok, receipt) => {
                self.deny_member(&guard, ok, at);
                if let Some(done) = receipt {
                    self.completed(*done, at)?;
                }
            }
            Done::Announced(back) => {
                self.announcing = false;
                if self.notices.current.is_none() {
                    self.notices.current = back.map(|notice| *notice);
                }
            }
            Done::Member(gid, user, start, ok) => {
                self.state
                    .finish_probe(&mut self.engine, gid, user, start, ok)
            }
            Done::Chat(req, res) => {
                let (cid, calls) = (req.channel(), req.callers());
                match self.engine.finish(req, res, at) {
                    Ok(step) => self.proceed(cid, step, at)?,
                    Err(err) => return self.stumble(cid, &calls, err, at),
                }
            }
            Done::Tools(ready) => {
                let (cid, calls) = (ready.channel(), ready.callers());
                match self.engine.finish_tools(ready, at) {
                    Ok(step) => self.proceed(cid, step, at)?,
                    Err(err) => return self.stumble(cid, &calls, err, at),
                }
            }
            Done::Failed(cid, calls, err) => return self.stumble(cid, &calls, err, at),
            Done::Maintenance(task, res) => {
                let cid = task.channel();
                match self.engine.finish_maintenance(*task, res, at) {
                    Ok(Some(next)) if self.permitted(next.channel()) => self.maintain(next),
                    Ok(_) => {}
                    Err(err) => return self.stumble(cid, &Callers::default(), err, at),
                }
            }
            Done::Ready(out) if !self.state.online || self.state.paused(out.channel()) => {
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
                    let known = self.confirmed(&guard);
                    let mut stop = self.stopping.subscribe();
                    let link = std::rc::Rc::downgrade(self.connections.entry(gid).or_default());
                    self.jobs.push(Box::pin(async move {
                        let ok = until_stop(&mut stop, State::lookup(&api, gid, user))
                            .await
                            .and_then(|ok| ok.or(known));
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
                if let Err(err) = &res {
                    let what = out.what();
                    crate::warning!("频道 {}：{what}失败，{err}", out.channel());
                }
                if let Ok(Some(mid)) = res {
                    self.state.own.insert(mid);
                    self.engine.said(&out, mid);
                }
                self.engine.acknowledge(&mut out, res.is_ok())?;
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
    /// 这个频道的一轮出了内部错误：让叫它的人知道，也不再自动重试，免得每次检查都再花一次钱。
    pub(super) fn stumble(&mut self, cid: u64, calls: &Callers, err: Error, at: f64) -> Result<()> {
        if let Some(mid) = self.engine.stumbled(cid, calls, at) {
            self.warn_caller(cid, mid);
        }
        Err(err)
    }

    /// 作废的那一轮把点名留了下来：马上按新的内容重新回答，不等下一次定时检查。
    fn proceed(&mut self, cid: u64, step: Step<'a>, at: f64) -> Result<()> {
        let idle = matches!(step, Step::Idle);
        self.enqueue(step)?;
        if idle {
            self.start(cid, at)?;
        }
        Ok(())
    }

    // 成员查询后回到事件循环，逐段取件。REST 等待限流结束后还要再查一次。
    fn dispatch(&mut self, mut out: Box<Outbox>) -> Result<()> {
        let cid = out.channel();
        if !self.state.online || self.state.paused(cid) {
            return self.enqueue(Step::Send(*out));
        }
        let guard = out.guard();
        if *self.stopping.borrow()
            || !self.permitted(cid)
            || self.state.homes.get(&cid).copied() != guard.home()
            || !guard.current(self.db)
        {
            return self.engine.cancel_outbox(&mut out);
        }
        if let Some(mut msg) = self.engine.next_send(&mut out)? {
            let guard = self.engine.submission_guard(&out);
            let assets = self.state.assets(cid);
            let at = now();
            let mut links = match &mut msg {
                Outgoing::Text { text, .. } => {
                    crate::discord::mentions::neutralize_ids(text);
                    let allowed = (!self.joined_guilds).then_some(self.policy.channels.as_slice());
                    if out.skip_links {
                        None
                    } else {
                        let known = if text.contains(['@', '＠']) {
                            self.engine.known_people(cid)?
                        } else {
                            Vec::new()
                        };
                        self.state.link_names(cid, text, &known, allowed, at)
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
            let link = std::rc::Rc::downgrade(self.connections.entry(guard.guild()).or_default());
            self.jobs.push(Box::pin(async move {
                // 仅提交前检查能证明请求未发出。超时、丢失回执等一律按已尝试处理。
                let skipped = std::cell::Cell::new(false);
                let result = delivery::send_checked(&api, cid, msg, &assets, &users, |state| {
                    let valid = !*stop.borrow()
                        && link.strong_count() != 0
                        && guard.current(db)
                        && links.as_ref().is_none_or(|names| names.current(now()));
                    skipped.set(!valid && state == Submission::Unsent);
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
        } else {
            // 队列撤空后不会再有回执。先释放本轮，再处理等待期间新来的点名。
            drop(out);
            self.start(cid, now())?;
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
            let (cid, home) = (r.channel_id as u64, r.guild_id as u64);
            // 服务器的快照还没到，或者 Discord 那边暂时出了故障：恢复以后再发。
            if !r.private && self.state.unavailable.contains(&home) {
                continue;
            }
            let place = self.state.location(cid);
            if place.is_none() && !r.private && self.accepts_channel(cid) {
                // 设提醒的帖子归档以后不在快照里。查到以后，下一次检查就能发。
                match self.state.ask(cid, at) {
                    Ask::Refused => {}
                    Ask::Waiting => continue,
                    Ask::Go => {
                        let api = self.api.clone();
                        self.background(async move {
                            let path = format!("/channels/{cid}");
                            Ok(Done::Channel(cid, api.call("GET", &path, None).await))
                        });
                        continue;
                    }
                }
            }
            // 群提醒绑定原来的服务器和频道。
            let here = self.permitted(cid) && place == Some((home, None));
            let by_dm = r.dm && !r.private;
            let gid = match place {
                // 私人提醒固定收件人和原私信频道，授权跟随当前归属。
                Some((gid, Some(owner)))
                    if r.private
                        && self.permitted(cid)
                        && owner == r.owner_id as u64
                        && self.policy.direct_messages
                        && crate::discord::state::dm_open(&self.engine, gid) =>
                {
                    gid
                }
                _ if r.private => continue,
                // 说好到点发私信的只看收件人，原来的频道没了、它不在那个服务器了也照样发。
                _ if by_dm
                    && self.policy.direct_messages
                    && (self.joined_guilds || self.policy.guild(home)) =>
                {
                    home
                }
                _ if !by_dm && here => home,
                _ => continue,
            };
            let name = match self.state.guilds.get(&gid) {
                Some(guild) => guild["name"].as_str().unwrap_or_default().to_owned(),
                None if by_dm => self.engine.guild_name(gid),
                None => continue,
            };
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
                if r.private
                    && (until_stop(&mut stop, State::lookup(&api, gid, r.owner_id as u64)).await
                        != Some(Some(true))
                        || !current())
                {
                    return Ok(Done::Sent(None));
                }
                let mut dispatch = if by_dm && r.targets.len() == 1 {
                    match delivery::open_dm(&api, r.targets[0].0 as u64).await {
                        _ if *stop.borrow() => return Ok(Done::Cancelled),
                        Ok(channel) => {
                            dm = Some(channel);
                            task.begin(now(), &name)?
                        }
                        // 他关了私信，或者已经不和它在同一个服务器里：改在原来的频道说。
                        Err(e) if e.rejected() && !e.limited() => {
                            task.finish_with_fallback(Outcome::Rejected, now(), here)?
                        }
                        // 还什么都没发，下一次检查再来。
                        Err(_) => return Ok(Done::Sent(None)),
                    }
                } else {
                    task.begin(now(), &name)?
                };
                let mut sent = None;
                while let Some(msg) = dispatch {
                    // 只撤回被 REST 提交前检查拦下的投递。已提交的请求必须按回执结算。
                    let skipped = std::cell::Cell::new(false);
                    let (result, id) =
                        delivery::dispatch_checked(&api, msg, dm, &assets, |state| {
                            let valid = !*stop.borrow() && current();
                            skipped.set(!valid && state == Submission::Unsent);
                            valid
                        })
                        .await;
                    if skipped.get() {
                        task.unsent()?;
                        break;
                    }
                    sent = id;
                    dispatch = task.finish_with_fallback(result, now(), here && !*stop.borrow())?;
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
        // 一处出错不耽误其余的，最后报第一个错。
        let mut result = self.music_events(at);
        if let Some(voice) = &self.services.voice
            && let Some(work) = voice.restart(at)
        {
            // 关机时不等它启动完。
            self.background(async move { Ok(Done::Voice(work.await)) });
        }
        result = result.and(self.expire_deferred(at));
        if !self.state.online {
            return result;
        }
        result = result.and(self.wake(at));
        let found = self.retry_strays(at).await;
        result = result.and(found);
        let bound = self.retry_dms(at).await;
        result = result.and(bound);
        if at - self.last_prune >= 60. {
            self.last_prune = at;
            result = result.and(self.engine.housekeep(at));
            self.state.prune(at);
            self.name_limits.prune(at);
            self.active.retain(|cid| self.engine.tracked(*cid));
        }
        result = result.and(self.reminders(at));
        let ids = self.active.iter().copied().collect::<Vec<_>>();
        let mut checked = HashSet::new();
        for cid in ids {
            result = result.and(self.check(cid, at, &mut checked));
        }
        result
    }

    /// 定时看一眼一个频道：该说话就说话，该整理就整理。
    fn check(&mut self, cid: u64, at: f64, checked: &mut HashSet<i64>) -> Result<()> {
        if !self.permitted(cid) {
            return Ok(());
        }
        if let Some(&(user, gid)) = self.state.homes.get(&cid) {
            if !crate::discord::state::dm_open(&self.engine, gid) {
                return Ok(());
            }
            match self.state.cached_member(gid, user, at) {
                Some(true) => {}
                Some(false) => {
                    self.engine.suspend(cid);
                    return Ok(());
                }
                None => {
                    // 按批复核旧私信，限流和断线时不阻塞其他频道或斜杠命令。
                    if self.state.begin_probe(gid, user, at) {
                        let api = self.api.clone();
                        self.background(async move {
                            let ok = State::lookup(&api, gid, user).await;
                            Ok(Done::Member(gid, user, at, ok))
                        });
                    }
                    return Ok(());
                }
            }
        }
        self.start(cid, at)?;
        let Some(info) = self.state.info(cid) else {
            return Ok(());
        };
        let due = compact::Mode::Due;
        match self.engine.maintain_once(cid, &info, due, at, checked) {
            Ok(Some(job)) => self.maintain(job),
            Ok(None) => {}
            Err(err) => return self.stumble(cid, &Callers::default(), err, at),
        }
        Ok(())
    }
}
