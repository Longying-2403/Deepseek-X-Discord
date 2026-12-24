//! 工具调用和聊天请求一样分两步执行。等待网络或解析时，事件循环仍可处理编辑和隐私变更。
mod controls;
mod media;
pub(super) use controls::local_prompt;
mod meter;
mod run;

use super::{
    Engine, Round, Step,
    budget::{Call, Limits},
    channel::{Channel, sql_id},
    proactive::{Mode, Policy, SearchPlan},
};
use crate::{
    actions::{self, Action},
    config::{AppConfig, EngineConfig},
    files::{MemeLibrary, Parser},
    llm::DeepSeekClient,
    models::{ChatMessage, Picture, Role},
    net::Http,
    prompts::SystemPrompt,
    render::{RoundOptions, neutralize, render_round},
    settings::View,
    store::{Store, chat::Conversation},
    textutil::one_line,
    web::Web,
};
pub(super) use media::Recent;
use meter::Meter;
use rusqlite::{Error, Result};
use serde_json::Value;
use std::collections::VecDeque;

pub struct Services<'a, H: Http> {
    pub(crate) voice: Option<crate::voice::Voice>,
    desktop: Option<crate::desktop::Hub>,
    pub chat: DeepSeekClient<'a, H>,
    web: Web<'a, H>,
    pub(crate) parser: &'a Parser,
}

pub struct Features {
    pub(super) voice: Option<crate::voice::Voice>,
    pub(super) desktop: Option<crate::desktop::Hub>,
    mode: &'static str,
    search: bool,
    pictures: bool,
    memes: MemeLibrary,
}

impl<'a, H: Http> Services<'a, H> {
    pub(crate) fn http(&self) -> &H {
        self.web.http()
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
    pub discovery: Option<Box<Discovery>>,
    pub search: bool,
    auto_search: bool,
    links: bool,
    files: bool,
    vision: bool,
    images: bool,
    memes: bool,
    search_limit: u64,
    auto_limit: u64,
    image_limit: u64,
    left: media::Remaining,
    recent: Recent,
    gallery: Vec<Picture>,
    pub outgoing: VecDeque<(Vec<u8>, String)>,
    retry_used: bool,
    first: usize,
}

impl RoundTools {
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
            vision,
            images: sys.images,
            memes,
            search_limit,
            image_limit,
            auto_limit: limit("daily_proactive_search_limit"),
            left: media::Remaining::new(cfg, mention, vision),
            recent: st.media.snapshot(conv),
            ..Default::default()
        }
    }

    pub fn external(&self, actions: &[Action]) -> bool {
        actions.iter().any(|a| match a {
            Action::Read { .. } => self.links || self.files,
            Action::Search { .. } => self.auto_search || self.search && self.left.mention,
            Action::Image { .. } => self.images,
            Action::Music { .. } | Action::Desktop { .. } => self.left.mention,
            _ => false,
        })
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
                    .collect::<Vec<_>>()
                    .join("\n");
                text.push_str("\n（图片没能传上来，这次只能看文字）");
                msg.content = Value::String(text);
            }
        }
    }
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

impl<'a> Engine<'a> {
    pub fn with_tools(mut self, services: &Services<'_, impl Http>) -> Self {
        let w = &services.web;
        self.tools = Some(Features {
            voice: services.voice.clone().filter(|_| self.cfg.bot.music),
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
            if scout.is_some() || plan.needed(&round) {
                return self.tool_task(
                    round,
                    input,
                    Stage::Initial {
                        render: Box::new(render),
                        plan,
                        scout,
                        dm_with,
                    },
                );
            }
        }
        let thinking = round.thinking;
        self.request(round, input, thinking, at)
    }
    pub(super) fn followup(
        &mut self,
        mut round: Round,
        mut input: Vec<ChatMessage>,
        mut actions: Vec<Action>,
        row: i64,
        at: f64,
    ) -> Result<Step<'a>> {
        let mention = round.mode == Mode::Mention;
        let t = &round.tools;
        let mut reads = if mention { 3 } else { 1 };
        let mut searches = if mention {
            self.cfg.engine.max_searches_per_round
        } else {
            1
        };
        let mut image = 1;
        let mut who = 2;
        let mut recalls = 2;
        actions.retain(|a| {
            let left = match a {
                Action::Read { .. } if t.files || t.links => &mut reads,
                Action::Search { .. } if t.auto_search || mention && t.search => &mut searches,
                Action::Image { .. } if t.images => &mut image,
                Action::Who { .. } if mention => &mut who,
                Action::Recall { .. } if mention => &mut recalls,
                Action::Music { .. } | Action::Desktop { .. } if mention => return true,
                _ => return false,
            };
            if *left == 0 {
                return false;
            }
            *left -= 1;
            true
        });
        let kinds = actions
            .iter()
            .map(Action::kind)
            .collect::<std::collections::BTreeSet<_>>();
        self.store
            .set_outcome(row, &kinds.into_iter().collect::<Vec<_>>().join("+"))?;
        let sections = if who < 2 || recalls < 2 {
            self.lookup(&mut round, &actions)?
        } else {
            Vec::new()
        };
        // 只把允许的工具参数放回上下文。丢掉模型同批夹带的写记忆、写卡及原始 JSON 额外字段。
        let raw = actions::dump_actions(&actions);
        round.lookup = Some((
            input.last().ok_or(Error::InvalidQuery)?.content.clone(),
            raw.clone(),
        ));
        input.push(ChatMessage::new(Role::Assistant, raw));
        round.memory.untrusted();
        round.retried = false;
        if !self.current(&round, at)? {
            return Ok(self.stopped(round));
        }
        self.tool_task(round, input, Stage::Followup { actions, sections })
    }
    pub fn finish_tools(&mut self, ready: Prepared<'a>, at: f64) -> Result<Step<'a>> {
        let Task {
            round,
            mut input,
            stage,
            ..
        } = *ready.task;
        if !self.current(&round, at)? {
            return Ok(self.stopped(round));
        }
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
            input.last_mut().ok_or(Error::InvalidQuery)?.content =
                render_round(&round.numbered, &render).map_err(|_| Error::InvalidQuery)?;
        }
        let thinking = round.thinking;
        self.request(round, input, thinking, at)
    }
}
