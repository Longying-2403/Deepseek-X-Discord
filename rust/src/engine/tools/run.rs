use super::{
    Action, ChatMessage, Http, Prepared, Role, RoundTools, Services, Stage, Task,
    media::{self, Plan, Reader},
};
use crate::{
    engine::DispatchGuard,
    models::{DocSource, Usage},
    net::FetchError,
    render::{Gallery, ToolOptions, neutralize, render_search, render_tool_result},
    store::Store,
    textutil::one_line,
};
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

impl<H: Http> Reader<'_, '_, H> {
    async fn search(&self, query: &str, t: &RoundTools, auto: bool) -> Result<(String, bool)> {
        let (kind, limit) = if auto {
            ("autosearch", t.auto_limit)
        } else {
            ("search", t.search_limit)
        };
        let w = &self.web;
        let Some(ticket) = self.meter.begin(
            kind,
            limit,
            w.paid_search(),
            w.free_search(),
            (self.clock)(),
        )?
        else {
            return Ok(("（今天的搜索次数或预算已用完，拿不准就直说）".into(), false));
        };
        let cap = self.cfg.search_max_chars;
        let result = w
            .metered(ticket.paid.clone())
            .search(query, cap, ticket.pay)
            .await;
        match result {
            Ok(got) => {
                ticket.finish(true, got.paid, got.usage, (self.clock)())?;
                let ok = !got.summary.trim().is_empty() || !got.sources.is_empty();
                Ok((render_search(query, &got.summary, &got.sources, cap), ok))
            }
            Err(err) => {
                ticket.finish(false, err.paid, Usage::default(), (self.clock)())?;
                Ok((
                    format!(
                        "（这次没搜成：{}。拿不准就直说）",
                        neutralize(&one_line(&err.message, 140))
                    ),
                    false,
                ))
            }
        }
    }

    async fn pictures(
        &self,
        query: &str,
        t: &mut RoundTools,
        notes: &mut Vec<String>,
    ) -> Result<Option<Gallery>> {
        let Some(ticket) = self
            .meter
            .begin("image", t.image_limit, false, true, (self.clock)())?
        else {
            notes.push("（频道还在找图冷却中，或今天的次数已用完）".into());
            return Ok(None);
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
        t.gallery = result.unwrap_or_default();
        if t.gallery.is_empty() {
            notes.push("（这次没找到能发的图片）".into());
            return Ok(None);
        }
        Ok(Some(Gallery {
            query: query.to_owned(),
            items: t
                .gallery
                .iter()
                .map(|pic| (pic.description.clone(), pic.uri.clone()))
                .collect(),
        }))
    }
}

impl<'a> Task<'a> {
    pub fn channel(&self) -> u64 {
        self.round.lease.room.id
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
        let r = &mut self.round;
        let mut news = None;
        match &mut self.stage {
            Stage::Initial {
                render,
                scout,
                plan,
                ..
            } => {
                let plan = std::mem::take(plan);
                let blocks = reader.read(&mut r.tools, plan).await?;
                if !blocks.is_empty() {
                    r.memory.untrusted();
                }
                for (mid, block) in blocks {
                    render.docs.entry(mid).or_default().push(block);
                }
                media::images(r, render, services.parser, self.cfg).await;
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
                super::controls::execute(r, actions, sections, &clock).await;
                let mut plan = Plan::requested(r, actions);
                let file_notes = std::mem::take(&mut plan.notes);
                let blocks = reader
                    .read(&mut r.tools, plan)
                    .await?
                    .into_iter()
                    .map(|(_, b)| b)
                    .collect::<Vec<_>>();
                let mut notes = Vec::new();
                let mut gallery = None;
                for a in actions.iter() {
                    if !guard.current(store) {
                        break;
                    }
                    match a {
                        Action::Search { query } => {
                            let (section, _) =
                                reader.search(query, &r.tools, r.tools.auto_search).await?;
                            sections.push(section);
                        }
                        Action::Image { query } => {
                            gallery = reader.pictures(query, &mut r.tools, &mut notes).await?
                        }
                        _ => {}
                    }
                }
                let files = actions.iter().any(|a| matches!(a, Action::Read { .. }));
                let links = blocks.iter().any(|b| b.source == DocSource::Link);
                let header = if !links {
                    None
                } else if blocks.iter().any(|b| b.source == DocSource::File) {
                    Some("（你要看的文件和链接：）")
                } else {
                    Some("（你要打开的链接：）")
                };
                let next = render_tool_result(
                    &blocks,
                    &file_notes,
                    sections,
                    &notes,
                    &ToolOptions {
                        files,
                        targets: &r.targets,
                        kind: r.kind(),
                        gallery: gallery.as_ref(),
                        header,
                        hint: None,
                    },
                );
                self.input.push(ChatMessage::new(Role::User, next));
            }
        }
        Ok(Prepared { task: self, news })
    }
}
