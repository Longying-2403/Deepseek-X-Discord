use super::{
    Action, ChatMessage, Http, Mode, Prepared, Role, Round, RoundTools, Services, Stage, Task,
    media::{self, Plan, Reader},
    meter::Refused,
};
use crate::{
    engine::{Callers, DispatchGuard},
    models::{Picture, Usage},
    net::FetchError,
    prompts::{
        IMAGE_BLOCKED, IMAGE_BUDGET, IMAGE_COOLDOWN, IMAGE_FAILED, IMAGE_LIMIT, IMAGE_NONE,
        IMAGE_OFF, format_prompt,
    },
    render::{Gallery, ToolOptions, neutralize, render_search, render_tool_result},
    store::Store,
    textutil::one_line,
};
use futures_util::future::join_all;
use rusqlite::Result;
use serde_json::Value;

// 已提交的请求继续等待回执，以便按实际费用结算。只阻止撤回后新增的外发，
// 包括同一工具内的重试、备用服务和后续图片下载。
struct GuardedHttp<'a, H> {
    http: &'a H,
    guard: &'a DispatchGuard,
    store: &'a Store,
}

fn revoked() -> FetchError {
    FetchError {
        message: "本轮授权已失效".into(),
        ..Default::default()
    }
}

impl<H: Http> Http for GuardedHttp<'_, H> {
    async fn api(
        &self,
        method: &str,
        url: &str,
        payload: Option<&Value>,
        bearer: Option<&str>,
        timeout: f64,
    ) -> std::result::Result<(u16, Value), FetchError> {
        if !self.guard.current(self.store) {
            return Err(FetchError {
                not_sent: true,
                ..revoked()
            });
        }
        self.http.api(method, url, payload, bearer, timeout).await
    }
    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> std::result::Result<(Vec<u8>, String), FetchError> {
        media::download(self.guard, self.http.fetch(url, max_bytes, allowed_hosts))
            .await
            .ok_or_else(revoked)?
    }
    async fn redirect_target(&self, url: &str) -> std::result::Result<Option<String>, FetchError> {
        media::download(self.guard, self.http.redirect_target(url))
            .await
            .ok_or_else(revoked)?
    }
}

const ANSWER_ANYWAY: &str = "凭你已有的知识回答，拿不准就直说。）";

impl<H: Http> Reader<'_, '_, H> {
    /// 返回给模型看的结果，以及有没有搜到东西。
    async fn search(&self, query: &str, t: &RoundTools, auto: bool) -> Result<(String, bool)> {
        let shown = neutralize(&one_line(query, 60));
        let refuse = |why: String| {
            Ok((
                format!("（想搜「{shown}」，但{why}。{ANSWER_ANYWAY}"),
                false,
            ))
        };
        if !(t.search || auto) {
            return refuse("这里不能上网搜".into());
        }
        let (kind, limit) = if auto {
            ("autosearch", t.auto_limit)
        } else {
            ("search", t.search_limit)
        };
        let w = &self.web;
        let ticket = match self.meter.begin(
            kind,
            limit,
            w.paid_search(),
            w.free_search(),
            (self.clock)(),
        )? {
            Ok(ticket) => ticket,
            Err(Refused::Limit) => {
                return refuse(format!("今天这个服务器的搜索次数用完了（{limit} 次）"));
            }
            Err(_) => return refuse("今天的预算用完了".into()),
        };
        let cap = self.cfg.search_max_chars;
        let result = w
            .metered(ticket.paid.clone())
            .search(query, cap, ticket.pay)
            .await;
        match result {
            Ok(got) => {
                ticket.finish(true, got.paid, got.usage, (self.clock)())?;
                let ok = !got.sources.is_empty() || !got.summary.trim().is_empty();
                Ok((render_search(query, &got.summary, &got.sources, cap), ok))
            }
            Err(err) => {
                ticket.finish(false, err.paid, Usage::default(), (self.clock)())?;
                Ok((format!("（搜「{shown}」失败了。{ANSWER_ANYWAY}"), false))
            }
        }
    }

    /// 找到了返回候选图，没找成返回给模型看的说明。
    async fn pictures(
        &self,
        query: &str,
        t: &RoundTools,
    ) -> Result<std::result::Result<Vec<Picture>, String>> {
        let limit = t.image_limit.to_string();
        let shown = neutralize(&one_line(query, 60));
        let note = |text| {
            Ok(Err(format_prompt(
                text,
                &[("query", &shown), ("limit", &limit)],
            )))
        };
        if t.blocked {
            return note(IMAGE_BLOCKED);
        }
        if !t.images {
            return note(IMAGE_OFF);
        }
        let begun = self
            .meter
            .begin("image", t.image_limit, false, true, (self.clock)())?;
        let ticket = match begun {
            Ok(ticket) => ticket,
            Err(Refused::Limit) => return note(IMAGE_LIMIT),
            Err(Refused::Cooldown) => return note(IMAGE_COOLDOWN),
            Err(Refused::Budget) => return note(IMAGE_BUDGET),
        };
        let ec = self.cfg;
        let result = self
            .web
            .find(
                query,
                ec.image_candidates,
                ec.image_max_bytes,
                ec.low_detail_max_side,
            )
            .await;
        ticket.finish(result.is_ok(), 0, Usage::default(), (self.clock)())?;
        match result {
            Ok(found) if found.is_empty() => note(IMAGE_NONE),
            Ok(found) => Ok(Ok(found)),
            Err(_) => note(IMAGE_FAILED),
        }
    }
}

impl<'a> Task<'a> {
    pub fn channel(&self) -> u64 {
        self.round.lease.room.id
    }
    pub fn mode(&self) -> Mode {
        self.round.mode
    }
    pub(crate) fn callers(&self) -> Callers {
        self.round.callers()
    }

    pub(crate) fn guard(&self) -> DispatchGuard {
        self.round.lease.guard()
    }

    /// 不持有引擎可变借用或 SQLite 事务。完成后交给 finish_tools 复核权限。
    pub async fn run(
        mut self: Box<Self>,
        services: &Services<'_, impl Http>,
        clock: impl Fn() -> f64,
    ) -> Result<Prepared<'a>> {
        let guard = self.guard();
        let guild = guard.guild();
        let store = self.meter.store;
        if !guard.current(store) {
            return Ok(Prepared {
                task: self,
                news: None,
            });
        }
        let http = GuardedHttp {
            http: services.web.http(),
            guard: &guard,
            store,
        };
        let reader = Reader {
            web: services.web.with_http(&http),
            parser: services.parser,
            guard: &guard,
            cfg: self.cfg,
            meter: &self.meter.with_clock(&clock),
            clock: &clock,
        };
        let Round {
            tools, numbered, ..
        } = &mut self.round;
        let mut news = None;
        match &mut self.stage {
            Stage::Initial {
                render,
                scout,
                plan,
                looks,
                ..
            } => {
                // 看图、认表情和读文件、打开链接互不相干，同时办。
                let vision = tools.vision;
                let pictures = async {
                    if vision {
                        media::images(numbered, &guard, services.parser, self.cfg).await
                    } else {
                        Vec::new()
                    }
                };
                let groups = std::mem::take(looks).into_iter();
                let looks = join_all(groups.map(|g| reader.look(&services.chat, guild, g)));
                let (blocks, pictures, looks) = futures_util::join!(
                    reader.read(tools, std::mem::take(plan), 0),
                    pictures,
                    looks
                );
                looks.into_iter().collect::<Result<()>>()?;
                let blocks = blocks?;
                let r = &mut self.round;
                if !blocks.is_empty() {
                    r.memory.untrusted();
                }
                for (mid, block) in blocks {
                    render.docs.entry(mid).or_default().push(block);
                }
                for (mid, picture) in pictures {
                    render.images.entry(mid).or_default().push(picture);
                }
                if let Some(plan) = scout {
                    for query in plan.queries.iter().take(self.cfg.max_searches_per_round) {
                        if !guard.current(store) {
                            break;
                        }
                        let (section, ok) = reader.search(query, &r.tools, false).await?;
                        if ok {
                            news = Some((plan.topic.clone(), section));
                            r.memory.untrusted();
                            break;
                        }
                    }
                }
            }
            Stage::Followup { actions, sections } => {
                // 先核对当前对话的授权，再读取网络或附件，外部内容不能授权这一轮的操作。
                let r = &mut self.round;
                let mut done = Vec::new();
                super::controls::execute(r, actions, &mut done).await;
                let mut plan = Plan::requested(r, &reader.web, actions);
                let file_notes = std::mem::take(&mut plan.notes);
                let wanted = plan.wanted;
                let auto = r.mode == Mode::Proactive;
                let mut tools = std::mem::take(&mut r.tools);
                // 上网搜、找图只是去拿资料，和读文件、打开链接互不相干，同时去办。
                // 名额仍照它写的顺序先占。
                let rules = tools.rules();
                let searches = join_all(actions.iter().filter_map(|a| {
                    let Action::Search { query } = a else {
                        return None;
                    };
                    Some(reader.search(query, &rules, auto))
                }));
                let wanted_image = actions.iter().find_map(|a| match a {
                    Action::Image { query } => Some(query.as_str()),
                    _ => None,
                });
                let pictures = async {
                    match wanted_image {
                        Some(query) => reader.pictures(query, &rules).await.map(Some),
                        None => Ok(None),
                    }
                };
                let (blocks, searches, pictures) = futures_util::join!(
                    reader.read(&mut tools, plan, r.steps.len()),
                    searches,
                    pictures
                );
                let blocks: Vec<_> = blocks?.into_iter().map(|(_, b)| b).collect();
                let mut all = Vec::new();
                for found in searches {
                    all.push(found?.0);
                }
                all.append(sections);
                let mut gallery = None;
                match pictures? {
                    Some(Ok(found)) => {
                        gallery = Some(Gallery {
                            query: wanted_image.unwrap_or_default().to_owned(),
                            items: found
                                .iter()
                                .map(|pic| (pic.description.clone(), pic.uri.clone()))
                                .collect(),
                        });
                        tools.gallery = found;
                    }
                    Some(Err(note)) => all.push(note),
                    None => {}
                }
                all.append(&mut done);
                r.tools = tools;
                let files = actions.iter().any(|a| matches!(a, Action::Read { .. }));
                let next = render_tool_result(
                    &blocks,
                    &file_notes,
                    &all,
                    &[],
                    &ToolOptions {
                        files,
                        targets: &r.targets,
                        kind: r.kind(),
                        gallery: gallery.as_ref(),
                        header: match wanted {
                            (false, true) => Some("（你要打开的链接：）"),
                            (true, true) => Some("（你要看的文件和链接：）"),
                            _ => None,
                        },
                        hint: None,
                    },
                );
                self.input.push(ChatMessage::new(Role::User, next));
            }
        }
        Ok(Prepared { task: self, news })
    }
}
