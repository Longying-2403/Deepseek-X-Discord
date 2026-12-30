//! 工具调用和聊天请求一样分两步执行。等待网络或解析时，事件循环仍可处理编辑和隐私变更。
mod controls;
mod emoji;
mod media;
mod meter;
mod run;
mod songs;

use super::{
    Callers, Engine, Round, Step,
    budget::{Call, Limits},
    channel::{Channel, sql_id},
    proactive::{Mode, Policy, SearchPlan},
};
use crate::{
    actions::{self, Action},
    config::{AppConfig, EngineConfig},
    files::{MemeLibrary, Parser},
    llm::DeepSeekClient,
    models::{ChatMessage, CustomEmoji, Picture, Role},
    net::Http,
    prompts::SystemPrompt,
    render::{RoundOptions, ToolOptions, neutralize, render_round, render_tool_result},
    settings::View,
    store::{Store, chat::Conversation},
    textutil::one_line,
    web::Web,
};
pub(super) use emoji::{Listed, Palette};
pub(super) use media::Recent;
use meter::Meter;
use rusqlite::{Error, Result};
use serde_json::Value;
use std::collections::VecDeque;

pub struct Services<'a, H: Http> {
    pub(crate) voice: Option<crate::voice::Voice>,
    /// 点歌用不了的原因，状态里会写。
    music_problem: String,
    desktop: Option<crate::desktop::Hub>,
    pub chat: DeepSeekClient<'a, H>,
    web: Web<'a, H>,
    pub(crate) parser: &'a Parser,
}

pub struct Features {
    pub(super) voice: Option<crate::voice::Voice>,
    pub(super) music_problem: String,
    pub(super) desktop: Option<crate::desktop::Hub>,
    mode: &'static str,
    search: bool,
    pictures: bool,
    memes: MemeLibrary,
}

impl Features {
    /// 这里能不能上网搜。当天的次数由调用方再看。
    pub(super) fn can_search<S>(&self, view: &crate::settings::View<'_, S>) -> bool {
        self.search
            && view.get("web_search").and_then(Value::as_bool) == Some(true)
            && view.get("daily_search_limit").and_then(Value::as_u64) != Some(0)
    }

    /// 只写这里装了什么。开关和当天的次数由调用方再看。
    pub(super) fn describe(&self, guild: u64, s: &mut super::status::Status) {
        s.can_search = self.search;
        s.can_find_images = self.pictures;
        s.links_mode = self.mode;
        s.memes = self.memes.counts(guild);
    }
}

impl<'a, H: Http> Services<'a, H> {
    pub(crate) fn http(&self) -> &H {
        self.web.http()
    }
    pub(crate) fn paid_search(&self) -> bool {
        self.web.paid_search()
    }
    pub(crate) fn music_problem(&self) -> &str {
        &self.music_problem
    }

    pub fn new(
        http: &'a H,
        cfg: &'a AppConfig,
        parser: &'a Parser,
        key: &'a str,
        tavily: Option<&'a str>,
    ) -> Self {
        let web = Web::new(
            http,
            Some(key),
            &cfg.deepseek.base_url,
            tavily,
            &cfg.bot.timezone,
        )
        .with_parser(parser);
        Self {
            desktop: None,
            voice: None,
            music_problem: "没有启动".into(),
            chat: DeepSeekClient::new(http, &cfg.deepseek, key),
            web,
            parser,
        }
    }

    pub fn with_desktop(mut self, hub: crate::desktop::Hub) -> Self {
        self.desktop = Some(hub);
        self
    }
    pub fn with_voice(mut self, voice: crate::voice::Voice) -> Self {
        self.voice = Some(voice);
        self
    }
    pub fn without_voice(mut self, why: impl Into<String>) -> Self {
        self.music_problem = why.into();
        self
    }
    /// 驱动到待发送、等待下一 tick 或空闲为止。事件循环也可以分别运行各 Step。
    pub async fn drive<'s>(
        &self,
        engine: &mut Engine<'s>,
        mut step: Step<'s>,
        clock: impl Fn() -> f64,
    ) -> Result<Step<'s>> {
        loop {
            step = match step {
                Step::Tools(task) => {
                    if !engine.current(&task.round, clock())? {
                        return Ok(Step::Idle);
                    }
                    let ready = task.run(self, &clock).await?;
                    engine.finish_tools(ready, clock())?
                }
                Step::Request(req) => {
                    if !engine.current(&req.round, clock())? {
                        return Ok(Step::Idle);
                    }
                    let guard = req.guard();
                    let res = self
                        .chat
                        .complete_checked(
                            &req.payload(),
                            1.,
                            || guard.current(engine.store),
                            &req.hold,
                            &clock,
                        )
                        .await;
                    engine.finish(req, res, clock())?
                }
                out => return Ok(out),
            };
        }
    }
}

#[derive(Default)]
pub(super) struct RoundTools {
    controls: controls::Controls,
    pub documents: crate::store::documents::Documents,
    pub discovery: Option<Box<Discovery>>,
    pub search: bool,
    auto_search: bool,
    links: bool,
    files: bool,
    pastes: bool,
    vision: bool,
    /// 表情名单里还不认得的，看图的名额有空就顺便看。
    pub listed: Vec<CustomEmoji>,
    /// 名单上附了说明的，这是没附的那份系统提示。
    pub bare: Option<String>,
    /// 去掉了表情的说明再问的。
    pub muted: bool,
    images: bool,
    /// 最近连着发不出图：先不找，找到了也发不了。
    blocked: bool,
    memes: bool,
    search_limit: u64,
    auto_limit: u64,
    image_limit: u64,
    left: media::Remaining,
    recent: Recent,
    /// 办最近一步之前，哪些文件和链接已经看过。
    before: Option<Recent>,
    gallery: Vec<Picture>,
    pub outgoing: VecDeque<(Vec<u8>, String)>,
    retry_used: bool,
    first: usize,
}

impl RoundTools {
    pub fn has_file(&self, mid: u64) -> bool {
        self.recent.has_file(mid)
    }
    pub fn begin_step(&mut self) {
        self.before = Some(self.recent.clone());
    }
    /// 这一步没能答上来，读到的不算看过。
    pub fn undo_step(&mut self, step: usize) {
        if let Some(before) = self.before.take() {
            self.recent = before;
        }
        self.documents.forget(step);
    }
    pub fn disable_desktop(&mut self) {
        self.controls.desktop = None;
    }
    pub fn prepare(
        e: &Engine<'_>,
        st: &Channel,
        view: &View<'_, &Store>,
        sys: &mut SystemPrompt,
        conv: &Conversation,
        mode: Mode,
        at: f64,
    ) -> Self {
        let Some(f) = &e.tools else {
            return Self::default();
        };
        let cfg = &e.cfg.engine;
        let on = |key| view.get(key).and_then(Value::as_bool) == Some(true);
        let limit = |key| view.get(key).and_then(Value::as_u64).unwrap_or(0);
        let search_limit = limit("daily_search_limit");
        let image_limit = limit("daily_image_limit");
        let guild = st.room.dm.is_none();
        let controls = controls::Controls::prepare(e, st, view, sys, f, mode);
        sys.search =
            f.search && on("web_search") && search_limit > 0 && cfg.max_searches_per_round > 0;
        sys.auto_search = sys.search && guild && on("proactive_search");
        let links = on("links") && cfg.max_links_per_round > 0 && cfg.daily_link_limit > 0;
        sys.links = if links { f.mode } else { "off" }.into();
        sys.auto_links = links && guild && on("proactive_links");
        let memes = on("images") && at >= st.media_blocked_until;
        sys.images =
            memes && f.pictures && image_limit > 0 && on("vision") && cfg.image_candidates > 0;
        if memes {
            let names = f.memes.names(st.room.guild);
            sys.more_memes = names.len().saturating_sub(cfg.meme_list_limit);
            sys.memes = names
                .iter()
                .take(cfg.meme_list_limit)
                .map(|name| neutralize(&one_line(name, 40)))
                .collect();
        }
        let mention = mode == Mode::Mention;
        let auto = mode == Mode::Proactive;
        let vision = on("vision");
        Self {
            controls,
            search: sys.search,
            auto_search: auto && sys.auto_search,
            links: if mention {
                links
            } else {
                auto && sys.auto_links
            },
            files: mention && on("files"),
            pastes: on("files"),
            vision,
            images: sys.images,
            blocked: at < st.media_blocked_until,
            memes,
            search_limit,
            image_limit,
            auto_limit: limit("daily_proactive_search_limit"),
            left: media::Remaining::new(cfg, mention, vision),
            recent: st.media.snapshot(conv),
            ..Default::default()
        }
    }

    /// 搜索、找图只看开关和名额，不和同时进行的读取抢同一份状态。
    fn rules(&self) -> Self {
        Self {
            search: self.search,
            auto_search: self.auto_search,
            images: self.images,
            blocked: self.blocked,
            search_limit: self.search_limit,
            auto_limit: self.auto_limit,
            image_limit: self.image_limit,
            ..Default::default()
        }
    }

    pub fn select(&mut self, a: &Action, guild: u64, features: Option<&Features>) -> bool {
        let file = match a {
            Action::Meme { name, .. } if self.memes => {
                features.and_then(|f| f.memes.find(guild, name).and_then(|m| f.memes.load(&m)))
            }
            Action::Pick { image, .. } if self.images => usize::try_from(*image)
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| self.gallery.get_mut(i))
                .filter(|pic| !pic.data.is_empty())
                .map(|pic| (std::mem::take(&mut pic.data), pic.filename().into())),
            _ => None,
        };
        if let Some(file) = file {
            self.outgoing.push_back(file);
            true
        } else {
            false
        }
    }

    pub fn can_retry(&self, input: &[ChatMessage]) -> bool {
        !self.retry_used
            && self.first > 0
            && input.iter().skip(self.first).any(|m| m.content.is_array())
    }
    pub fn without_images(&mut self, input: &mut [ChatMessage]) {
        self.retry_used = true;
        self.gallery.clear();
        for msg in input.iter_mut().skip(self.first) {
            if let Some(parts) = msg.content.as_array() {
                let mut text = parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .flat_map(|s| s.split('\n'))
                    .filter(|s| !is_picture_note(s))
                    .collect::<Vec<_>>()
                    .join("\n");
                text.push_str("\n（图片没能传上来，这次只能看文字）");
                msg.content = Value::String(text);
            }
        }
    }
}

/// 要先去办、办完再回话的动作。
/// 跟在图片后面、说明是谁的图的那一行。图拿掉了，它也没用了。
fn is_picture_note(line: &str) -> bool {
    line.starts_with("（以上是 ")
        && ["的图片）", "里的图）", "的页面）"]
            .iter()
            .any(|end| line.ends_with(end))
}

pub(super) fn is_tool(a: &Action) -> bool {
    matches!(
        a,
        Action::Read { .. }
            | Action::Search { .. }
            | Action::Recall { .. }
            | Action::Persona { .. }
            | Action::Image { .. }
            | Action::Who { .. }
            | Action::Music { .. }
            | Action::Desktop { .. }
    )
}

pub(super) struct Discovery {
    pub input: Vec<ChatMessage>,
    pub render: RoundOptions,
    pub dm_with: Option<String>,
}

pub struct Task<'a> {
    round: Round,
    input: Vec<ChatMessage>,
    meter: Meter<'a>,
    cfg: &'a EngineConfig,
    stage: Stage,
}
enum Stage {
    Initial {
        render: Box<RoundOptions>,
        plan: media::Plan,
        /// 还没看过图的服务器表情。
        looks: Vec<Vec<CustomEmoji>>,
        scout: Option<SearchPlan>,
        dm_with: Option<String>,
    },
    Followup {
        actions: Vec<Action>,
        sections: Vec<String>,
    },
}
pub struct Prepared<'a> {
    task: Box<Task<'a>>,
    news: Option<(String, String)>,
}
impl Prepared<'_> {
    pub fn channel(&self) -> u64 {
        self.task.channel()
    }
    pub(crate) fn callers(&self) -> Callers {
        self.task.callers()
    }
}

impl<'a> Engine<'a> {
    pub fn with_tools(mut self, services: &Services<'_, impl Http>) -> Self {
        let w = &services.web;
        self.tools = Some(Features {
            voice: services.voice.clone(),
            music_problem: services.music_problem.clone(),
            desktop: services
                .desktop
                .clone()
                .filter(|_| self.cfg.bot.desktop_port > 0),
            mode: w.mode(),
            search: w.paid_search() || w.free_search(),
            pictures: w.free_search(),
            memes: MemeLibrary::new(
                &self.cfg.bot.meme_dir,
                &self.cfg.bot.server_meme_dir,
                self.cfg.engine.image_max_bytes,
            ),
        });
        self
    }
    pub(super) fn round_live(&self, round: &Round, at: f64) -> Result<bool> {
        if !self.live(&round.lease)? {
            return Ok(false);
        }
        let room = self.channels[&round.lease.room.id].room;
        let view = self.settings.view(room.context());
        round
            .memory
            .live(self.memory_env(room, &round.sync, &view, at))
    }
    /// 失效时点名留在队列里，下一次检查时重新回答，调用方用 stopped 收尾。
    pub(super) fn current(&mut self, round: &Round, at: f64) -> Result<bool> {
        let live = self.round_live(round, at);
        if !matches!(live, Ok(true)) {
            let last = self.retire(round, &live);
            if let Some(st) = self.channels.get_mut(&round.lease.room.id) {
                st.spent = last;
            }
        }
        live
    }

    pub(super) fn stopped(&mut self, round: Round) -> Step<'a> {
        let last = self
            .channels
            .get_mut(&round.lease.room.id)
            .and_then(|st| st.spent.take());
        super::give_up(round, last)
    }
    fn tool_task(&self, round: Round, input: Vec<ChatMessage>, stage: Stage) -> Result<Step<'a>> {
        let room = round.lease.room;
        let call = Call {
            guild_id: sql_id(room.guild)?,
            channel_id: sql_id(room.id)?,
            kind: round.kind(),
            private: room.dm.is_some(),
            owner: round.owner,
            hard: Some(false),
        };
        let limits = Limits::from_settings(&self.settings, room.context())?;
        let meter = Meter::new(self.budget.clone(), self.store, self.cfg, limits, call);
        Ok(Step::Tools(Box::new(Task {
            round,
            input,
            meter,
            cfg: &self.cfg.engine,
            stage,
        })))
    }
    // 兴趣提取独立计费，发给模型的只有当前频道自己的发言，不带卡、工具输出或私信附注。
    pub(super) fn start_news(
        &mut self,
        mut round: Round,
        next: Discovery,
        prompt: Option<Vec<ChatMessage>>,
        at: f64,
    ) -> Result<Step<'a>> {
        if let Some(input) = prompt {
            let room = round.lease.room;
            let mut options = round.options(self.cfg, crate::llm::Thinking::Off);
            options.max_tokens = Some(300);
            let limits = Limits::from_settings(&self.settings, room.context())?;
            let call = Call {
                guild_id: sql_id(room.guild)?,
                channel_id: sql_id(room.id)?,
                kind: "bubble",
                owner: false,
                private: room.dm.is_some(),
                hard: Some(false),
            };
            if let Some(hold) = self
                .budget
                .reserve(call, limits, &input, options.max_tokens, at)?
            {
                round.tools.discovery = Some(Box::new(next));
                return Ok(Step::Request(Box::new(super::Request {
                    model: &self.cfg.deepseek.model,
                    input,
                    options,
                    round,
                    hold,
                })));
            }
        }
        self.news(round, next, None, at)
    }

    pub(super) fn news(
        &mut self,
        round: Round,
        next: Discovery,
        topics: Option<String>,
        at: f64,
    ) -> Result<Step<'a>> {
        let room = round.lease.room;
        let view = self.settings.view(room.context());
        let policy = Policy::new(
            self.store,
            self.cfg,
            &view,
            sql_id(room.id)?,
            room.dm.is_some(),
        )?;
        if let Some(raw) = topics {
            policy.note_topics(&raw, at)?;
        }
        let plan = policy.plan_search(at, (self.roll)(), (self.roll)())?;
        self.prepare_tools(round, next.input, next.render, plan, next.dm_with, at)
    }

    pub(super) fn prepare_tools(
        &mut self,
        mut round: Round,
        input: Vec<ChatMessage>,
        render: RoundOptions,
        scout: Option<SearchPlan>,
        dm_with: Option<String>,
        at: f64,
    ) -> Result<Step<'a>> {
        if self.tools.is_some() {
            round.tools.first = input.len().saturating_sub(1);
            let plan = media::Plan::initial(&round);
            let looks = emoji::unseen(self.store, &round, &render, at)?;
            if scout.is_some() || plan.needed(&round) || !looks.is_empty() {
                return self.tool_task(
                    round,
                    input,
                    Stage::Initial {
                        render: Box::new(render),
                        plan,
                        looks,
                        scout,
                        dm_with,
                    },
                );
            }
        }
        let thinking = round.thinking;
        self.request(round, input, thinking, at)
    }
    /// 这一次先去办哪些动作。被叫到时都去办，用不了的会照实告诉它，不能让叫它的人什么都等不到。
    /// 没人叫它时只有现在就能办的几种，各一个，不为办不成的多问一次模型。
    pub(super) fn pick(&self, round: &Round, actions: &[Action], at: f64) -> Result<Vec<Action>> {
        let take = |kind: &str, limit: usize| {
            actions
                .iter()
                .filter(|a| a.kind() == kind)
                .take(limit)
                .cloned()
                .collect::<Vec<_>>()
        };
        if !round.steps.is_empty() {
            return Ok(take("persona", usize::from(round.persona_next)));
        }
        let mention = round.mode == Mode::Mention;
        let mut picked = Vec::new();
        for (kind, limit) in [
            ("read", 3),
            ("search", self.cfg.engine.max_searches_per_round.max(1)),
            ("recall", 2),
            ("who", 2),
            ("image", 1),
            ("music", usize::MAX),
            ("desktop", usize::MAX),
        ] {
            let found = take(kind, if mention { limit } else { 1 });
            let outside = !matches!(kind, "recall" | "who");
            if found.is_empty()
                || outside && self.tools.is_none()
                || !mention && !self.ready(round, kind, at)?
            {
                continue;
            }
            picked.extend(found);
        }
        // 改人设要单独来。和看文件放在一起时先不改，看完那一步还能改。和搜索、翻记录一起时不改，
        // 免得照着没看过的内容，或者网页、别的频道里别人写的东西去改。
        if picked.is_empty() && mention {
            picked = take("persona", 1);
        }
        Ok(picked)
    }

    fn ready(&self, round: &Round, kind: &str, at: f64) -> Result<bool> {
        let t = &round.tools;
        let (on, usage, limit) = match kind {
            "image" => (t.images, "image", t.image_limit),
            "search" => (t.auto_search, "autosearch", t.auto_limit),
            "read" => (t.links, "link", self.cfg.engine.daily_link_limit as u64),
            _ => return Ok(false),
        };
        let room = round.lease.room;
        let gid = sql_id(room.guild)?;
        if !on || limit > 0 && self.store.count_usage(&self.budget.day(at)?, gid, usage)? >= limit {
            return Ok(false);
        }
        Ok(match kind {
            "image" => !meter::image_cooling(
                self.store,
                &self.budget,
                self.cfg,
                gid,
                sql_id(room.id)?,
                at,
            )?,
            "search" => {
                let limits = Limits::from_settings(&self.settings, room.context())?;
                !self.budget.over(gid, limits, at)?.0
            }
            _ => true,
        })
    }

    /// 先去办，办完再问它一次。历史里只记真正去办的动作，同批夹带的写卡、写记忆和说的话都不算。
    pub(super) fn tool_step(
        &mut self,
        mut round: Round,
        mut input: Vec<ChatMessage>,
        actions: Vec<Action>,
        row: i64,
        at: f64,
    ) -> Result<Step<'a>> {
        let kinds = actions
            .iter()
            .map(Action::kind)
            .collect::<std::collections::BTreeSet<_>>();
        self.store
            .set_outcome(row, &kinds.into_iter().collect::<Vec<_>>().join("+"))?;
        self.decided(
            round.lease.room,
            match (&actions[0], round.mode) {
                (Action::Music { .. }, _) => "被点名，先去点歌",
                (_, Mode::Mention) => "被点名，先去查资料",
                (Action::Search { .. }, _) => "想接话，先去搜一下",
                (Action::Read { .. }, _) => "想接话，先打开链接看看",
                _ => "想发图，先去找",
            }
            .into(),
        );
        round.persona_next = round.steps.is_empty()
            && round.owner
            && actions.iter().any(|a| matches!(a, Action::Read { .. }));
        round.tools.begin_step();
        round.memory.begin_step();
        round.wanted.clone_from(&actions);
        let mut sections = self.lookup(&mut round, &actions)?;
        if let Some(change @ Action::Persona { .. }) = actions.first() {
            sections.push(self.change_persona(&mut round, change, at)?);
        }
        let raw = actions::dump_actions(&actions);
        round.steps.push((
            input.last().ok_or(Error::InvalidQuery)?.content.clone(),
            raw.clone(),
        ));
        input.push(ChatMessage::new(Role::Assistant, raw));
        round.memory.untrusted();
        round.retried = false;
        if actions.iter().any(|a| {
            matches!(
                a,
                Action::Read { .. }
                    | Action::Search { .. }
                    | Action::Image { .. }
                    | Action::Music { .. }
                    | Action::Desktop { .. }
            )
        }) {
            if !self.current(&round, at)? {
                return Ok(self.stopped(round));
            }
            return self.tool_task(round, input, Stage::Followup { actions, sections });
        }
        let next = render_tool_result(
            &[],
            &[],
            &sections,
            &[],
            &ToolOptions {
                targets: &round.targets,
                kind: round.kind(),
                ..Default::default()
            },
        );
        input.push(ChatMessage::new(Role::User, next));
        let thinking = round.thinking;
        self.request(round, input, thinking, at)
    }
    pub fn finish_tools(&mut self, ready: Prepared<'a>, at: f64) -> Result<Step<'a>> {
        let Task {
            mut round,
            mut input,
            stage,
            ..
        } = *ready.task;
        if !self.current(&round, at)? {
            return Ok(self.stopped(round));
        }
        round.begun = true;
        if let Stage::Initial {
            mut render,
            dm_with,
            ..
        } = stage
        {
            if let Some((topic, section)) = ready.news {
                let room = round.lease.room;
                let view = self.settings.view(room.context());
                let policy = Policy::new(
                    self.store,
                    self.cfg,
                    &view,
                    sql_id(room.id)?,
                    room.dm.is_some(),
                )?;
                render.hint = Some(self.channels[&room.id].schedule.with_search(
                    &policy,
                    dm_with.as_deref(),
                    at,
                    &topic,
                    &section,
                )?);
            }
            // 刚看过图的表情，这一次就带上说明。
            let messages = round.numbered.iter_mut().flat_map(|(_, m)| &mut m.emojis);
            let reactions = render.reactions.iter_mut().map(|r| &mut r.emoji);
            self.store.note_emojis(messages.chain(reactions))?;
            input.last_mut().ok_or(Error::InvalidQuery)?.content =
                render_round(&round.numbered, &render).map_err(|_| Error::InvalidQuery)?;
        }
        let thinking = round.thinking;
        self.request(round, input, thinking, at)
    }
}
