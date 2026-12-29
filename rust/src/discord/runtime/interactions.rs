//! 交互令牌只用于这一次回调或编辑原回复，不进聊天记录、确认状态或日志。
use super::*;
use crate::actions::MusicOp;
use crate::discord::{
    admin::{self, AdminInput, upload::Board},
    announce::{self, Plan},
    commands::{Effect, Interaction, Need, reply},
    naming::safe,
    owner::with_warnings,
    rest::Submission,
    songs::{self, Press},
    state::GuildQuery,
    ui::{self, Style, Tone},
};
use crate::voice::Ask;
use serde_json::json;

#[derive(Default)]
pub(super) struct Notices {
    pub(super) current: Option<Notice>,
}
pub(super) struct Notice {
    token: String,
    guild: Option<u64>,
    channel: u64,
    expires: f64,
    scope: String,
    content: Option<(String, String, Plan)>,
}
fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() < 512
        && token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

impl<'a, A: Api + 'a, H: Http + 'a> Bot<'a, A, H> {
    async fn interaction_write(
        &mut self,
        method: &'static str,
        iid: u64,
        path: String,
        body: Value,
    ) -> bool {
        let api = self.api.clone();
        let done = self
            .write_now(
                async move { Ok(api.call(method, &path, Some(body)).await.ok().map(|_| iid)) },
            )
            .await;
        matches!(done, Ok(Written::Done(Some(_)) | Written::Pending))
    }
    async fn callback(&mut self, iid: u64, token: &str, body: Value) -> bool {
        let path = format!("/interactions/{iid}/{token}/callback");
        let result = self.interaction_write("POST", iid, path, body).await;
        if !result {
            crate::warning!("Discord 交互没能回应，对方会看到“应用没有响应”");
        }
        result
    }
    fn plan(&self, scope: &str, at: f64) -> Result<Plan> {
        let mut plan = Plan::new(scope, self.db, &self.engine, &self.state.guilds, at)?;
        plan.restrict(&self.policy.channels, self.policy.direct_messages);
        Ok(plan)
    }
    async fn announce(&mut self, i: &Interaction, token: &str, at: f64) -> Result<Option<Value>> {
        let page = |text: &str| {
            Ok(Some(ui::panel(
                true,
                Tone::Normal,
                announce::page(text, vec![], vec![]),
            )))
        };
        const GONE: &str =
            "没有发：这次公告过期了，或者已经处理过。要发的话回上一页重新点「发公告」。";
        if let Some(scope) = i.custom_id.strip_prefix("news:open:") {
            if !matches!(scope, "server" | "dm" | "all") {
                return page(GONE);
            }
            let key = format!("{:016x}", rand::random::<u64>());
            self.notices.current = Some(Notice {
                token: key.clone(),
                guild: i.guild,
                channel: i.channel,
                scope: scope.to_owned(),
                expires: at + 1800.,
                content: None,
            });
            let title = ui::input(
                "title",
                &announce::default_title(),
                announce::MAX_TITLE_CHARS,
                false,
            );
            let body = ui::paragraph("body", &announce::draft(scope), announce::MAX_CHARS, true);
            return Ok(Some(ui::form(
                format!("news:compose:{key}"),
                "编辑更新公告",
                vec![ui::field("标题", "", title), ui::field("正文", "", body)],
            )));
        }
        let Some(mut notice) = self.notices.current.take() else {
            return page(GONE);
        };
        let key = notice.token.clone();
        if i.channel != notice.channel
            || i.guild != notice.guild
            || !i.custom_id.ends_with(&format!(":{key}"))
        {
            self.notices.current = Some(notice);
            return page(GONE);
        }
        if notice.expires < at {
            return page(GONE);
        }
        if i.kind == 5 && i.custom_id == format!("news:compose:{key}") && notice.content.is_none() {
            let (Some(title), Some(body)) =
                (i.options["title"].as_str(), i.options["body"].as_str())
            else {
                return page(GONE);
            };
            if body.trim().is_empty()
                || body.chars().count() > announce::MAX_CHARS
                || title.chars().count() > announce::MAX_TITLE_CHARS
            {
                return page("没有发：正文不能是空的，也不能太长。");
            }
            let plan = self.plan(&notice.scope, at)?;
            if plan.empty() {
                return page(&format!("没有可用的收件人。\n{}", plan.preview()));
            }
            let sample = announce::compose(title, body, notice.scope == "dm");
            let blocks = announce::page(
                &plan.preview(),
                vec![ui::rule(), ui::text(sample)],
                vec![ui::button(
                    format!("news:send:{key}"),
                    "确认发送",
                    Style::Danger,
                )],
            );
            notice.content = Some((title.into(), body.into(), plan));
            notice.expires = at + 600.;
            self.notices.current = Some(notice);
            return Ok(Some(ui::panel(true, Tone::Danger, blocks)));
        }
        if i.kind != 3 || i.custom_id != format!("news:send:{key}") {
            return page(GONE);
        }
        let Some((title, body, plan)) = notice.content else {
            return page(GONE);
        };
        if self.announcing {
            return page("已有公告正在发送，等它发完再发。");
        }
        if plan != self.plan(&notice.scope, at)? {
            return page("没有发：收件范围刚变过。请重新点「发公告」，再看一遍。");
        }
        self.announcing = true;
        let (db, api) = (self.db, self.api.clone());
        let back = Box::new(Notice {
            content: Some((title.clone(), body.clone(), plan.clone())),
            ..notice
        });
        let callback = format!("/interactions/{}/{token}/callback", i.id);
        let sending = vec![ui::text("正在发送公告…")];
        let ack = ui::panel(true, Tone::Normal, sending);
        let path = format!(
            "/webhooks/{}/{token}/messages/@original",
            self.policy.application
        );
        let stop = self.stopping.subscribe();
        self.jobs.push(Box::pin(async move {
            if *stop.borrow() {
                return Ok(Done::Announced(None));
            }
            let show = |text: &str| ui::body(Tone::Normal, announce::page(text, vec![], vec![]));
            // 确实收下了这次点击才发。没收下的话按钮还在，主人会再点一次，不能发两遍。
            if api.call("POST", &callback, Some(ack)).await.is_err() {
                crate::warning!("Discord 没收下发公告的确认，公告没有发");
                // 也可能收下了，只是回话丢了：那边的按钮已经没了，说一声要重新来。
                let lost = show("没能确认这次点击，公告没有发。请重新点「发公告」。");
                let _ = api.call("PATCH", &path, Some(lost)).await;
                return Ok(Done::Announced(Some(back)));
            }
            let text = plan
                .send_until(&title, &body, db, &api, at, || *stop.borrow())
                .await
                .unwrap_or_else(|_| "公告未全部完成，请先核对已发送的内容。".into());
            if *stop.borrow() {
                return Ok(Done::Announced(None));
            }
            let _ = api.call("PATCH", &path, Some(show(&text))).await;
            Ok(Done::Announced(None))
        }));
        Ok(None)
    }

    /// 连通、断开以后在各频道发一条说明。有没发出去的，另外告诉主人。
    fn tell_linked(&mut self, token: &str) {
        let mut sends = Vec::new();
        for (cid, name, text) in self.owner.take_notices() {
            let public = self.state.channels.get(&cid).is_some_and(|p| p.public);
            let open = self.permitted(cid) && public;
            let valid = self.state.link_guard(cid, &self.engine);
            sends.push((cid, name, text, move || open && valid()));
        }
        if sends.is_empty() {
            return;
        }
        let hook = format!("/webhooks/{}/{token}", self.policy.application);
        let (api, stop) = (self.api.clone(), self.stopping.subscribe());
        self.jobs.push(Box::pin(async move {
            let (mut told, mut warnings) = (Vec::new(), Vec::new());
            for (cid, name, text, valid) in sends {
                let text = Outgoing::Text {
                    text,
                    reply_to: None,
                    ping: false,
                };
                // 排队中失效和请求超时的处理不同，后者可能已经送达。
                let skipped = std::cell::Cell::new(false);
                let sent = delivery::send_checked(&api, cid, text, &Default::default(), &[], |state| {
                    let ok = !*stop.borrow() && valid();
                    skipped.set(!ok && state == Submission::Unsent);
                    ok
                })
                .await;
                match sent {
                    Ok(Some(mid)) => told.push(mid),
                    Err(_) if skipped.get() => warnings.push(format!(
                        "⚠️ 在{name}没发说明（发送前频道状态或权限已变化）。请手动告知频道成员。"
                    )),
                    Err(err) if err.rejected() => warnings.push(format!(
                        "⚠️ 在{name}没能发出说明（Discord 拒绝了请求）。请检查发送权限并手动告知频道成员。"
                    )),
                    _ => warnings.push(format!("⚠️ 无法确认{name}的说明是否送达。请先检查该频道。")),
                }
            }
            if !warnings.is_empty() && !*stop.borrow() {
                let text = with_warnings("说明没有全部发出去：".into(), warnings);
                let only_you = reply(text)["data"].take();
                let _ = api.call("POST", &hook, Some(only_you)).await;
            }
            Ok(Done::Told(told))
        }));
    }

    /// 点歌的结果和播放面板大家都看得到，只和点的人有关的话单独告诉他。
    fn music_command(&mut self, i: &Interaction, token: &str) -> Result<Option<Value>> {
        let refuse = |text: String| Ok(Some(reply(text)));
        let (Some(guild), Some(voice)) = (i.guild, self.services.voice.clone()) else {
            let why = self.services.music_problem();
            return refuse(format!("点歌没有启用：{why}"));
        };
        let Some(press) = songs::press(i) else {
            return refuse("这个按钮已经失效了，请重新输入 `/ds-music`。".into());
        };
        // 管理员不让它在这里说话以后，一起听歌的人仍然能叫停。
        let open = self.channel_enabled(i.channel)?;
        let stop = matches!(&press, Press::Look | Press::Do(MusicOp::Stop));
        if !open && !(stop && voice.listens_with(guild, i.user)) {
            return refuse("这个频道不在它回应的区域里，换个频道点歌。".into());
        }
        let adding = matches!(&press, Press::Ask | Press::Do(MusicOp::Play(_)));
        if adding && !voice.present(guild, i.user) {
            return refuse("先进一个语音频道再点歌，它才知道去哪里放。".into());
        }
        let (api, click, app) = (self.api.clone(), i.kind != 2, self.policy.application);
        let callback = format!("/interactions/{}/{token}/callback", i.id);
        let op = match press {
            Press::Ask => return Ok(Some(songs::form())),
            Press::Look => {
                self.background(async move {
                    let body = match voice.board(guild).await {
                        Ok(board) if !open => songs::only_stop(&board),
                        Ok(board) => {
                            json!({"type":if click { 7 } else { 4 },"data":songs::card(&board, "")})
                        }
                        Err(why) => reply(why),
                    };
                    let _ = api.call("POST", &callback, Some(body)).await;
                    Ok(Done::Sent(None))
                });
                return Ok(None);
            }
            Press::Do(op) => op,
        };
        let whole = click && !i.custom_id.contains(":undo:");
        let who = safe(&i.display_name);
        let looking = match &op {
            MusicOp::Play(song) if click => Some(songs::looking(&who, song)),
            _ => None,
        };
        let ask = Ask {
            user: i.user,
            name: i.display_name.clone(),
            said: String::new(),
            op,
        };
        let (channel, hook) = (i.channel, format!("/webhooks/{app}/{token}"));
        self.background(async move {
            // 找歌、进语音频道要几秒，先应一声，办完再换成结果。
            let ack = json!({"type":if click { 6 } else { 5 }});
            if api.call("POST", &callback, Some(ack)).await.is_err() {
                return Ok(Done::Sent(None));
            }
            let original = format!("{hook}/messages/@original");
            if let Some(text) = looking
                && let Ok(board) = voice.board(guild).await
            {
                let body = songs::card(&board, &text);
                let _ = api.call("PATCH", &original, Some(body)).await;
            }
            let body = match voice.press(guild, channel, ask).await {
                Ok(done) if click && done.outside => Err(done.text().to_owned()),
                Ok(done) if !open => Ok(songs::plain(done.text())),
                Ok(done) if whole => {
                    let text = format!("**{who}**：{}", discord_safe(done.text()));
                    Ok(songs::card(&done.board, &text))
                }
                Ok(done) => Ok(songs::result(done.text(), done.added.as_deref())),
                Err(why) if click => Err(why.to_owned()),
                Err(why) => Ok(songs::plain(why)),
            };
            let _ = match body {
                Ok(body) => api.call("PATCH", &original, Some(body)).await,
                Err(why) => {
                    let only_you = reply(why)["data"].take();
                    api.call("POST", &hook, Some(only_you)).await
                }
            };
            Ok(Done::Sent(None))
        });
        Ok(None)
    }

    async fn personal_guilds(
        &mut self,
        i: &Interaction,
        at: f64,
    ) -> Result<Option<Vec<(u64, String)>>> {
        let need = commands::need(i);
        let home = self.db.dm_home(i.user as i64)?.map(|(gid, _)| gid as u64);
        let (query, fallback) = match (need, home) {
            (Need::Nothing, _) | (Need::Home | Need::Card, None) => return Ok(Some(Vec::new())),
            (Need::Home | Need::Card, Some(gid)) if self.state.unavailable.contains(&gid) => {
                return Ok(None);
            }
            (Need::Home, Some(gid)) => (GuildQuery::ById(gid), Some(gid)),
            (Need::Card, Some(gid)) => (GuildQuery::Card(gid), None),
            (Need::Server(gid), _) => (GuildQuery::ById(gid), None),
            (Need::List(words), home) => (GuildQuery::Suggest { words, home }, None),
        };
        let state = &mut self.state;
        let ask = state.candidates(&self.api, &mut self.engine, i.user, i.guild, at, query);
        let found = self.jobs.wait(ask).await;
        if let Some(old) = fallback
            && found.as_ref().is_some_and(Vec::is_empty)
        {
            let others = GuildQuery::NextAfter(old);
            let ask = state.candidates(&self.api, &mut self.engine, i.user, i.guild, at, others);
            return Ok(self.jobs.wait(ask).await);
        }
        Ok(found)
    }

    async fn respond(
        &mut self,
        i: &Interaction,
        event: &Value,
        token: &str,
        at: f64,
    ) -> Result<Option<Value>> {
        let owner = i.command == "dsowner"
            || i.custom_id.starts_with("p8owner:")
            || i.custom_id.starts_with("news:");
        if owner {
            if self.policy.owner != i.user
                || !i.guild.is_some_and(|g| self.policy.controls.contains(&g))
            {
                return Ok(Some(reply("需要控制服务器的 Bot 主人操作。")));
            }
            if i.custom_id.starts_with("news:") {
                return self.announce(i, token, at).await;
            }
        }
        if i.command == "ds-music" || i.custom_id.starts_with(songs::PREFIX) {
            return self.music_command(i, token);
        }
        let candidates = self.personal_guilds(i, at).await?;
        let ctx = commands::Context {
            db: self.db,
            cfg: self.cfg,
            owner: Some(self.policy.owner),
            guilds: candidates.as_deref(),
            now: at,
        };
        if owner {
            let filtered;
            let guilds = if self.policy.channels.is_empty() {
                &self.state.guilds
            } else {
                filtered = self
                    .state
                    .guilds
                    .iter()
                    .map(|(&id, g)| (id, self.policy.command_guild(g).into_owned()))
                    .collect();
                &filtered
            };
            let v = self.owner.handle(i, &mut self.engine, &ctx, guilds)?;
            self.tell_linked(token);
            return Ok(Some(v));
        }
        if i.command == "dsadmin" || i.custom_id.starts_with("p8admin:") {
            if !commands::manages(event) {
                return Ok(Some(reply("需要管理服务器权限。")));
            }
            let Some(guild) = i.guild.and_then(|gid| self.state.guilds.get(&gid)) else {
                return Ok(Some(reply("找不到这个服务器。")));
            };
            if admin::announcing(i).is_some_and(|n| !self.accepts_channel(n)) {
                return Ok(Some(reply("该频道不在允许的测试范围内。")));
            }
            let visible = self.policy.command_guild(guild);
            let input = AdminInput {
                guild: &visible,
                event,
            };
            let answer = self.admin.handle(i, &mut self.engine, &ctx, input)?;
            self.restore()?;
            return Ok(Some(answer));
        }
        let Some((answer, effect)) = commands::personal(i, &mut self.engine, &ctx)? else {
            return Ok(Some(reply("这个按钮已经失效了，请重新输入命令。")));
        };
        // 操作完成后、回执发出前，连同还没进入引擎的私信一起处理。
        let waiting = &mut self.state.waiting_dms;
        match effect {
            Effect::None => {}
            Effect::Wiped => waiting
                .retain(|_, w| w.user != i.user || i.guild.is_none() && w.channel != i.channel),
            Effect::Moved => {
                let home = self.db.dm_home(i.user as i64)?.map(|(g, _)| g as u64);
                waiting.retain(|_, w| w.user != i.user || w.retry.guild == home);
            }
        }
        self.state.refresh_homes(self.db)?;
        self.restore()?;
        Ok(Some(answer))
    }

    pub(super) async fn interaction(&mut self, event: Value, at: f64) -> Result<()> {
        // 现在的命令都不用自动补全（4），只有旧菜单还会问。
        if !self.state.online
            || event["type"] == 4
            || id(&event["application_id"]) != Some(self.policy.application)
        {
            return Ok(());
        }
        let (Some(iid), Some(token)) = (
            id(&event["id"]),
            event["token"].as_str().filter(|s| valid_token(s)),
        ) else {
            return Ok(());
        };
        let guild = id(&event["guild_id"]);
        let Some(cid) = id(&event["channel_id"]).or_else(|| id(&event["channel"]["id"])) else {
            return Ok(());
        };
        if let Some(g) = guild
            && self.accepts_guild(g)
            && self.accepts_channel(cid)
            && id(&event["channel"]["id"]) == Some(cid)
        {
            // 归档的帖子不在快照里，交互自带这个频道的资料。
            let channel = event["channel"].clone();
            self.state.adopt(g, channel, &mut self.engine)?;
        }
        let allowed = match guild {
            Some(g) => {
                self.accepts_guild(g)
                    && self.accepts_channel(cid)
                    && self.state.location(cid) == Some((g, None))
            }
            None => {
                let user = id(&event["user"]["id"]);
                user.is_some()
                    && self.accepts_dm(user)
                    && !self.state.channels.contains_key(&cid)
                    && self.state.homes.get(&cid).is_none_or(|h| Some(h.0) == user)
                    && (event["channel"]["type"].is_null() || event["channel"]["type"] == 1)
            }
        };
        if !allowed || !self.state.interactions.insert(iid) {
            return Ok(());
        }
        let control = guild.filter(|g| self.policy.controls.contains(g));
        let parsed = commands::parse(&event, Some(self.policy.owner), control);
        let i = match parsed {
            Ok(i) => i,
            Err(body) => {
                self.callback(iid, token, body).await;
                return Ok(());
            }
        };
        if let Some(board) = Board::of(&i) {
            if let Some(answer) = self.queue_upload(board, &i, &event, token) {
                self.callback(iid, token, answer).await;
            }
            return Ok(());
        }
        let res = self
            .respond(&i, &event, token, at)
            .await
            .unwrap_or_else(|err| {
                // 只写是哪个命令、哪个面板，不写参数和按钮编号。
                let panel = i.custom_id.split(':').next().unwrap_or("");
                crate::error!("斜杠命令 /{}{panel} 出错：{err}", i.command);
                Some(reply("操作未完成，请先检查当前状态。"))
            });
        if let Some(response) = res {
            self.callback(iid, token, response).await;
        }
        Ok(())
    }
}
