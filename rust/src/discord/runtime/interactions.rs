//! 交互令牌只用于这一次回调或编辑原回复，不进聊天记录、确认状态或日志。
use super::*;
use crate::actions::{MusicOp, Removal};
use crate::discord::{
    admin::AdminInput,
    announce::{self, Plan},
    commands::{Interaction, reply},
    owner::with_warnings,
    rest::Submission,
    state::GuildQuery,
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
        let invalid = || Some(reply("这次公告确认已经过期，请重新使用 /dsowner 公告。"));
        if i.command == "dsowner" {
            let Some(scope) = i.options["范围"]
                .as_str()
                .filter(|s| matches!(*s, "server" | "dm" | "all"))
            else {
                return Ok(invalid());
            };
            let key = format!("{:016x}", rand::random::<u64>());
            self.notices.current = Some(Notice {
                token: key.clone(),
                guild: i.guild,
                channel: i.channel,
                scope: scope.to_owned(),
                expires: at + 1800.,
                content: None,
            });
            return Ok(Some(
                json!({"type":9,"data":{"title":"编辑更新公告","custom_id":format!("news:compose:{key}"),
                "components":[
                    {"type":18,"label":"标题","component":{"type":4,"style":1,"custom_id":"title","max_length":80,"value":announce::default_title(),"required":false}},
                    {"type":18,"label":"正文","component":{"type":4,"style":2,"custom_id":"body","max_length":1700,"value":announce::draft(scope),"required":true}}
                ]}}),
            ));
        }
        let Some(mut notice) = self.notices.current.take() else {
            return Ok(invalid());
        };
        let key = notice.token.clone();
        if i.channel != notice.channel
            || i.guild != notice.guild
            || !i.custom_id.ends_with(&format!(":{key}"))
        {
            self.notices.current = Some(notice);
            return Ok(invalid());
        }
        if notice.expires < at {
            return Ok(invalid());
        }
        if i.kind == 5 && i.custom_id == format!("news:compose:{key}") && notice.content.is_none() {
            let (Some(title), Some(body)) =
                (i.options["title"].as_str(), i.options["body"].as_str())
            else {
                return Ok(invalid());
            };
            if body.trim().is_empty() || body.chars().count() > 1700 || title.chars().count() > 80 {
                return Ok(invalid());
            }
            let plan = self.plan(&notice.scope, at)?;
            if plan.empty() {
                return Ok(Some(reply(format!(
                    "没有可用的收件人。\n{}",
                    plan.preview()
                ))));
            }
            let mut response = reply(plan.preview());
            response["data"]["embeds"] =
                json!([{"description":announce::compose(title,body,notice.scope == "dm")}]);
            response["data"]["components"] = json!([{"type":1,"components":[
                {"type":2,"style":4,"label":"确认发送","custom_id":format!("news:send:{key}")},
                {"type":2,"style":2,"label":"取消","custom_id":format!("news:cancel:{key}")}
            ]}]);
            notice.content = Some((title.into(), body.into(), plan));
            notice.expires = at + 600.;
            self.notices.current = Some(notice);
            return Ok(Some(response));
        }
        if i.kind != 3 {
            return Ok(invalid());
        }
        if i.custom_id == format!("news:cancel:{key}") {
            return Ok(Some(
                json!({"type":7,"data":{"content":"已取消公告。","components":[],"embeds":[]}}),
            ));
        }
        if i.custom_id != format!("news:send:{key}") {
            return Ok(invalid());
        }
        let Some((title, body, plan)) = notice.content else {
            return Ok(invalid());
        };
        if self.announcing {
            return Ok(Some(reply("已有公告正在发送。")));
        }
        if plan != self.plan(&notice.scope, at)? {
            return Ok(Some(reply("收件范围已改变，请重新预览公告。")));
        }
        self.announcing = true;
        let (db, api) = (self.db, self.api.clone());
        let back = Box::new(Notice {
            content: Some((title.clone(), body.clone(), plan.clone())),
            ..notice
        });
        let callback = format!("/interactions/{}/{token}/callback", i.id);
        let ack = json!({"type":7,"data":{"content":"正在发送公告…","components":[],"embeds":[]}});
        let path = format!(
            "/webhooks/{}/{token}/messages/@original",
            self.policy.application
        );
        let stop = self.stopping.subscribe();
        self.jobs.push(Box::pin(async move {
            if *stop.borrow() {
                return Ok(Done::Announced(None));
            }
            // 确实收下了这次点击才发。没收下的话按钮还在，主人会再点一次，不能发两遍。
            if api.call("POST", &callback, Some(ack)).await.is_err() {
                crate::warning!("Discord 没收下发公告的确认，公告没有发");
                // 也可能收下了，只是回话丢了：那边的按钮已经没了，说一声要重新来。
                let lost = "没能确认这次点击，公告没有发。请重新使用 /dsowner 公告。";
                let _ = api
                    .call("PATCH", &path, Some(json!({"content":lost})))
                    .await;
                return Ok(Done::Announced(Some(back)));
            }
            let text = plan
                .send_until(&title, &body, db, &api, at, || *stop.borrow())
                .await
                .unwrap_or_else(|_| "公告未全部完成，请先核对已发送的内容。".into());
            if *stop.borrow() {
                return Ok(Done::Announced(None));
            }
            let mut body = reply(text)["data"].take();
            body.as_object_mut().unwrap().remove("flags");
            let _ = api.call("PATCH", &path, Some(body)).await;
            Ok(Done::Announced(None))
        }));
        Ok(None)
    }

    /// 连通、断开以后在各频道发一条说明。有没发出去的，在给主人的结果后面补一句。
    fn tell_linked(&mut self, answer: &Value, token: &str) {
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
        let done = answer["data"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let path = format!(
            "/webhooks/{}/{token}/messages/@original",
            self.policy.application
        );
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
                let text = with_warnings(done, warnings);
                let mut body = reply(text)["data"].take();
                body.as_object_mut().unwrap().remove("flags");
                let _ = api.call("PATCH", &path, Some(body)).await;
            }
            Ok(Done::Told(told))
        }));
    }

    /// 点歌的结果大家都看得到。找歌、进语音频道要几秒，先回一个“正在想”，办完再换成结果。
    fn music_command(&mut self, i: &Interaction, token: &str) -> Result<Option<Value>> {
        let list = i.kind == 4;
        let refuse = |text: String| {
            Ok(Some(if list {
                commands::choices(vec![])
            } else {
                reply(text)
            }))
        };
        let (Some(guild), Some(voice)) = (i.guild, self.services.voice.clone()) else {
            let why = self.services.music_problem();
            return refuse(format!("点歌没有启用：{why}"));
        };
        // 管理员不让它在这里说话以后，一起听歌的人仍然能叫停。
        let stop = i.path == "停止" && voice.listens_with(guild, i.user);
        if !self.channel_enabled(i.channel)? && !stop {
            return refuse("这个频道不在它回应的区域里，换个频道点歌。".into());
        }
        let typed = i.options["歌"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let (api, iid, token) = (self.api.clone(), i.id, token.to_owned());
        let callback = format!("/interactions/{iid}/{token}/callback");
        if list {
            self.background(async move {
                let all = voice.choices(guild, &typed).await;
                let all = all
                    .into_iter()
                    .map(|(name, value)| json!({"name":name,"value":value}));
                let body = commands::choices(all.collect());
                let _ = api.call("POST", &callback, Some(body)).await;
                Ok(Done::Sent(None))
            });
            return Ok(None);
        }
        let op = match i.path.as_str() {
            "播放" => MusicOp::Play(typed),
            "切歌" => MusicOp::Skip,
            "暂停" => MusicOp::Pause,
            "继续" => MusicOp::Resume,
            "停止" => MusicOp::Stop,
            "队列" => MusicOp::Queue,
            "清空" => MusicOp::Clear,
            "删除" if typed.is_empty() => MusicOp::Remove(Removal::Latest),
            "删除" => MusicOp::Remove(Removal::Query(typed)),
            _ => return refuse("请重新选择点歌命令。".into()),
        };
        let queue = op == MusicOp::Queue;
        let ask = Ask {
            user: i.user,
            name: i.display_name.clone(),
            said: String::new(),
            op,
        };
        let channel = i.channel;
        let original = format!(
            "/webhooks/{}/{token}/messages/@original",
            self.policy.application
        );
        self.background(async move {
            if api
                .call("POST", &callback, Some(json!({"type":5})))
                .await
                .is_err()
            {
                return Ok(Done::Sent(None));
            }
            let (texts, queued) = voice.request(guild, channel, &[ask], false).await;
            let mut text: String = discord_safe(&texts.join("\n")).chars().take(1900).collect();
            if queue && queued > 0 {
                text.push_str("\n-# 删掉某一首：`/ds-music 删除`（会列出队列里的歌）；清空后面排着的：`/ds-music 清空`");
            }
            let body = json!({"content":text,"allowed_mentions":{"parse":[]}});
            let _ = api.call("PATCH", &original, Some(body)).await;
            Ok(Done::Sent(None))
        });
        Ok(None)
    }

    async fn personal_guilds(
        &mut self,
        i: &Interaction,
        at: f64,
    ) -> Result<Option<Vec<(u64, String)>>> {
        let card =
            i.guild.is_none() && (i.command == "ds-rp" || i.custom_id.starts_with("ds:card:"));
        // 只验证本次操作依赖的服务器。列候选和按名称消歧时才需要查多服。
        let query = if i.command == "ds-dm" && i.path == "服务器" {
            let name = i.options["服务器"].as_str().unwrap_or_default().trim();
            if i.kind == 4 {
                GuildQuery::Suggest {
                    words: name,
                    home: self.db.dm_home(i.user as i64)?.map(|(gid, _)| gid as u64),
                }
            } else if name.is_empty() {
                let Some(gid) = i.guild else {
                    return Ok(Some(Vec::new()));
                };
                GuildQuery::ById(gid)
            } else if let Ok(gid) = name.parse() {
                GuildQuery::ById(gid)
            } else {
                GuildQuery::ByName(name)
            }
        } else if card
            || (i.command == "ds-dm" && matches!(i.path.as_str(), "状态" | "个人提示词"))
            || i.custom_id.starts_with("ds:prompt:")
        {
            let Some((gid, _)) = self.db.dm_home(i.user as i64)? else {
                return Ok(Some(Vec::new()));
            };
            if self.state.unavailable.contains(&(gid as u64)) {
                return Ok(None);
            }
            if card {
                GuildQuery::Card(gid as u64)
            } else {
                GuildQuery::ById(gid as u64)
            }
        } else {
            return Ok(Some(Vec::new()));
        };
        let fallback = match query {
            GuildQuery::ById(gid) if i.command == "ds-dm" && i.path == "状态" => Some(gid),
            _ => None,
        };
        let state = &mut self.state;
        let ask = state.candidates(&self.api, &mut self.engine, i.user, at, query);
        let found = self.jobs.wait(ask).await;
        if let Some(old) = fallback
            && found.as_ref().is_some_and(Vec::is_empty)
        {
            let others = GuildQuery::NextAfter(old);
            let ask = state.candidates(&self.api, &mut self.engine, i.user, at, others);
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
            if i.path == "公告" || i.custom_id.starts_with("news:") {
                return self.announce(i, token, at).await;
            }
        }
        if i.command == "ds-music" {
            return self.music_command(i, token);
        }
        let Some(candidates) = self.personal_guilds(i, at).await? else {
            return Ok(Some(reply(if i.path == "服务器" {
                "暂时无法确认目标服务器，未切换私信服务器。请从列表中选择、输入服务器 ID 或稍后重试。"
            } else if i.path == "状态" {
                "暂时无法确认可用的私信服务器，私信归属和聊天记录没有改变。请稍后重试，或用 `/ds-dm 服务器` 指定服务器。"
            } else {
                "暂时无法确认服务器成员资格，本次未作更改。请稍后重试。"
            })));
        };
        let ctx = commands::Context {
            db: self.db,
            cfg: self.cfg,
            owner: Some(self.policy.owner),
            guilds: &candidates,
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
            self.tell_linked(&v, token);
            return Ok(Some(v));
        }
        if i.command == "dsadmin" || i.custom_id.starts_with("p8admin:") {
            if !commands::manages(event) {
                return Ok(Some(reply("需要管理服务器权限。")));
            }
            let Some(guild) = i.guild.and_then(|gid| self.state.guilds.get(&gid)) else {
                return Ok(Some(reply("找不到这个服务器。")));
            };
            if i.path == "公告频道 设为"
                && id(&i.options["频道"]).is_some_and(|n| !self.accepts_channel(n))
            {
                return Ok(Some(reply("该频道不在允许的测试范围内。")));
            }
            let visible = self.policy.command_guild(guild);
            let input = AdminInput {
                guild: &visible,
                event,
                http: self.http,
                parser: self.services.parser,
            };
            let answer = self.admin.handle(i, &mut self.engine, &ctx, input).await?;
            self.restore()?;
            return Ok(Some(answer));
        }
        let result = commands::personal(i, &mut self.engine, &ctx)?;
        if i.command == "ds-dm" && i.kind == 2 {
            // 操作完成后、回执发出前，连同还没进入引擎的私信一起处理。
            if i.path == "清空" {
                self.state
                    .waiting_dms
                    .retain(|_, w| w.user != i.user || i.guild.is_none() && w.channel != i.channel);
            } else if i.path == "服务器" {
                let home = self.db.dm_home(i.user as i64)?.map(|(g, _)| g as u64);
                self.state
                    .waiting_dms
                    .retain(|_, w| w.user != i.user || w.retry.guild == home);
            }
            self.state.refresh_homes(self.db)?;
            self.restore()?;
        }
        Ok(result.or_else(|| Some(reply("此按钮已失效，请重新运行命令。"))))
    }

    pub(super) async fn interaction(&mut self, event: Value, at: f64) -> Result<()> {
        if !self.state.online || id(&event["application_id"]) != Some(self.policy.application) {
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
        if i.command == "dsadmin"
            && i.kind == 2
            && matches!(i.path.as_str(), "表情包 上传" | "表情包 删除")
        {
            if let Some(error) = self.queue_upload(&i, &event, token) {
                self.callback(iid, token, error).await;
            }
            return Ok(());
        }
        let res = self
            .respond(&i, &event, token, at)
            .await
            .unwrap_or_else(|err| {
                // 只写是哪个命令，不写参数和按钮编号。
                crate::error!("斜杠命令 /{} {} 出错：{err}", i.command, i.path);
                Some(if i.kind == 4 {
                    commands::choices(vec![])
                } else {
                    reply("操作未完成，请先检查当前状态。")
                })
            });
        if let Some(response) = res {
            self.callback(iid, token, response).await;
        }
        Ok(())
    }
}
