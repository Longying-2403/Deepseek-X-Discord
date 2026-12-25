//! 伪造 Discord 上传和外部 HTTP 响应，真实走引擎、受限解析进程、二次请求和发送确认。
use base64::{Engine as _, engine::general_purpose::STANDARD};
use dsbot::{
    config::AppConfig,
    engine::{Engine, Failure, Outgoing, Request, Step, tools::Services},
    files::{MemeLibrary, Parser},
    models::{ChannelInfo, Completion, FileAttachment, ImageAttachment, IncomingMessage},
    net::{FetchError, Http},
    settings::Scope,
    store::Store,
};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::{TempDir, tempdir};

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
// 两张 8×4 的纯色 PNG，用于核对返回给 Discord 的就是被选中的原图。
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAECAIAAAA8r+mnAAAAEklEQVR4nGP8z4AdMOEQJ0MCAGSRAQfIidsoAAAAAElFTkSuQmCC";
const BLUE: &str = "iVBORw0KGgoAAAANSUhEUgAAAAgAAAAECAIAAAA8r+mnAAAAFElEQVR4nGNkYPjPgA0wYRUlSwIAYpMBByLdZ1QAAAAASUVORK5CYII=";
const A: &str = "https://images.example.com/red.png";
const B: &str = "https://images.example.com/blue.png";

#[derive(Default)]
struct Mock {
    searches: Cell<usize>,
    downloads: Cell<usize>,
}
impl Http for Mock {
    async fn api(
        &self,
        method: &str,
        url: &str,
        payload: Option<&Value>,
        bearer: Option<&str>,
        _: f64,
    ) -> Result<(u16, Value), FetchError> {
        assert_eq!(
            (method, url, bearer),
            ("POST", "https://api.tavily.com/search", Some("fake"))
        );
        let body = payload.unwrap();
        assert_eq!(body["query"], "找色卡");
        assert_eq!(body["include_images"], true);
        self.searches.set(self.searches.get() + 1);
        Ok((
            200,
            json!({"images":[
                {"url":"http://127.0.0.1/a.jpg"},
                {"url":A,"description":"红色样本"},
                {"url":B,"description":"蓝色样本"}
            ]}),
        ))
    }
    async fn fetch(
        &self,
        url: &str,
        max_bytes: usize,
        allowed_hosts: Option<&[&str]>,
    ) -> Result<(Vec<u8>, String), FetchError> {
        assert!(allowed_hosts.is_none());
        assert_eq!(max_bytes, 8_000_000);
        self.downloads.set(self.downloads.get() + 1);
        let bytes = match url {
            A => RED,
            B => BLUE,
            _ => panic!("不应下载 {url}"),
        };
        Ok((STANDARD.decode(bytes).unwrap(), "image/png".into()))
    }
    async fn redirect_target(&self, _: &str) -> Result<Option<String>, FetchError> {
        unreachable!()
    }
}

fn parser() -> Option<Parser> {
    let python = std::env::var_os("DSBOT_TEST_PYTHON")?;
    let project = std::env::var_os("DSBOT_TEST_PROJECT")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."));
    Some(Parser::new(python, project, Duration::from_secs(30)))
}
fn config(tmp: &TempDir) -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.bot.meme_dir = tmp.path().join("shared").to_string_lossy().into();
    cfg.bot.server_meme_dir = tmp.path().join("servers").to_string_lossy().into();
    cfg
}
fn message(id: u64) -> IncomingMessage {
    IncomingMessage {
        message_id: id,
        channel_id: 100,
        guild_id: 1,
        author_id: 11,
        author_name: "甲".into(),
        mentions_bot: true,
        text: "帮我看看".into(),
        ..Default::default()
    }
}
fn attachment(name: &str, bytes: Vec<u8>, hits: &Arc<AtomicUsize>) -> FileAttachment {
    let hits = hits.clone();
    FileAttachment {
        filename: name.into(),
        size: bytes.len() as u64,
        fetch: Some(Arc::new(move || {
            hits.fetch_add(1, Ordering::Relaxed);
            let bytes = bytes.clone();
            Box::pin(async move { Ok(bytes) })
        })),
        ..Default::default()
    }
}
fn request(step: Step<'_>) -> Box<Request<'_>> {
    let Step::Request(req) = step else {
        panic!("预期一次模型请求")
    };
    req
}
async fn tools<'a>(
    e: &mut Engine<'a>,
    s: &Services<'_, Mock>,
    step: Step<'a>,
) -> rusqlite::Result<Box<Request<'a>>> {
    let Step::Tools(task) = step else {
        panic!("预期一次工具调用")
    };
    assert_eq!(task.channel(), 100);
    let ready = task.run(s, || T + 2.).await?;
    Ok(request(e.finish_tools(ready, T + 2.)?))
}
fn last(req: &Request<'_>) -> Value {
    json!(req.payload())["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["content"]
        .clone()
}
fn reply(action: Value) -> Result<Completion, Failure> {
    Ok(Completion {
        content: json!({"actions":[action]}).to_string(),
        ..Default::default()
    })
}
fn reject_image() -> Result<Completion, Failure> {
    Err(Failure::Rejected {
        status: Some(400),
        usage: None,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn attachment_read_once_even_when_model_requests_same_message_again() -> Test {
    let Some(p) = parser() else { return Ok(()) };
    let tmp = tempdir()?;
    let cfg = config(&tmp);
    let db = Store::in_memory()?;
    let http = Mock::default();
    let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
    let hits = Arc::new(AtomicUsize::new(0));
    let mut m = message(70);
    m.files.push(attachment(
        "阅读.txt",
        "附件文字甲乙".as_bytes().to_vec(),
        &hits,
    ));
    m.files.push(attachment("不下载.exe", vec![1], &hits));
    e.handle_message(m, T)?;
    let first = e.start(100, &ChannelInfo::default(), T + 1.)?;
    assert_eq!(hits.load(Ordering::Relaxed), 0);
    let req = tools(&mut e, &services, first).await?;
    let content = last(&req).to_string();
    assert!(content.contains("附件文字甲乙") && content.contains("程序或安装包"));
    let step = e.finish(req, reply(json!({"type":"read","to":1})), T + 2.)?;
    let second = tools(&mut e, &services, step).await?;
    assert!(!last(&second).to_string().contains("附件文字甲乙"));
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    let Step::Send(mut out) = e.finish(
        second,
        reply(json!({"type":"reply","messages":["看完了"]})),
        T + 3.,
    )?
    else {
        panic!()
    };
    assert!(
        matches!(e.next_send(&mut out)?, Some(Outgoing::Text { text, .. }) if text == "看完了")
    );
    e.acknowledge(&mut out, true)?;
    assert_eq!(db.record_turns(100)?.len(), 4);
    Ok(())
}

/// 作废以后重新回答：叫它的那条带着的附件要照样看得到。
#[tokio::test(flavor = "current_thread")]
async fn asking_again_still_reads_the_attachment() -> Test {
    let Some(p) = parser() else { return Ok(()) };
    for edited in [true, false] {
        let tmp = tempdir()?;
        let cfg = config(&tmp);
        let db = Store::in_memory()?;
        let http = Mock::default();
        let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
        let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
        let hits = Arc::new(AtomicUsize::new(0));
        let body = "附件文字甲乙".as_bytes().to_vec();
        let mut m = message(70);
        m.files.push(attachment("阅读.txt", body, &hits));
        e.handle_message(m.clone(), T)?;
        let step = e.start(100, &ChannelInfo::default(), T + 1.)?;
        let req = tools(&mut e, &services, step).await?;
        assert!(last(&req).to_string().contains("附件文字甲乙"));
        if edited {
            m.text = "看完提醒我交作业".into();
            e.handle_edit(m, true, T + 2.)?;
        } else {
            e.settings.set(Scope::Guild(1), "vision", &json!(false))?;
        }
        let old = reply(json!({"type":"remind","to":1,"text":"看","minutes":5}));
        assert!(matches!(e.finish(req, old, T + 2.)?, Step::Idle));
        let step = e.start(100, &ChannelInfo::default(), T + 3.)?;
        let again = tools(&mut e, &services, step).await?;
        assert!(last(&again).to_string().contains("附件文字甲乙"));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_read_uses_visible_short_id_and_obeys_files_setting() -> Test {
    let Some(p) = parser() else { return Ok(()) };
    let tmp = tempdir()?;
    let cfg = config(&tmp);
    let http = Mock::default();
    let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
    for enabled in [true, false] {
        let db = Store::in_memory()?;
        let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
        e.settings.set(Scope::Guild(1), "files", &json!(enabled))?;
        let hits = Arc::new(AtomicUsize::new(0));
        let mut previous = IncomingMessage {
            author_id: 12,
            author_name: "乙".into(),
            mentions_bot: false,
            ..message(70)
        };
        previous.files.push(attachment(
            "旧文件.txt",
            "前一条的正文".as_bytes().to_vec(),
            &hits,
        ));
        e.handle_message(previous, T)?;
        e.handle_message(message(71), T + 1.)?;
        let req = request(e.start(100, &ChannelInfo::default(), T + 2.)?);
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        let step = e.finish(req, reply(json!({"type":"read","to":1})), T + 2.)?;
        let second = tools(&mut e, &services, step).await?;
        assert_eq!(last(&second).to_string().contains("前一条的正文"), enabled);
        assert_eq!(hits.load(Ordering::Relaxed), usize::from(enabled));
        let Step::Send(mut out) = e.finish(
            second,
            reply(json!({"type":"reply","messages":["收到"]})),
            T + 3.,
        )?
        else {
            panic!()
        };
        assert!(matches!(
            e.next_send(&mut out)?,
            Some(Outgoing::Text {
                reply_to: Some(71),
                ..
            })
        ));
        e.acknowledge(&mut out, true)?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn dm_recent_multiple_callers_and_image_tool_followups_keep_excerpts_out_of_history() -> Test
{
    let Some(p) = parser() else { return Ok(()) };
    let tmp = tempdir()?;
    let cfg = config(&tmp);
    let http = Mock::default();
    let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
    let notes = [(11, "阿明", "蓝色陶笛"), (12, "小雨", "绿色风筝")];
    for retry in [false, true] {
        let db = Store::in_memory()?;
        let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
        for (user, name, note) in notes {
            let mut m = message(500 + user);
            m.channel_id = 900 + user;
            m.author_id = user;
            m.author_name = name.into();
            m.private = true;
            m.authored_text = Some(note.into());
            m.text = format!("{note} 转发的附加文字");
            e.handle_message(m, T - 10.)?;
            let info = ChannelInfo {
                dm_user: Some(user),
                ..Default::default()
            };
            let req = request(e.start(900 + user, &info, T - 6.)?);
            drop(e.finish(
                req,
                reply(json!({"type":"reply","messages":["私聊回话"]})),
                T - 5.,
            )?);
        }
        let hits = Arc::new(AtomicUsize::new(0));
        for (user, name, _) in notes {
            let mut m = message(600 + user);
            m.author_id = user;
            m.author_name = name.into();
            if user == 11 {
                m.images.push(ImageAttachment {
                    file: attachment("上传.png", STANDARD.decode(RED)?, &hits),
                    ..Default::default()
                });
            }
            e.handle_message(m, T)?;
        }
        let first = e.start(100, &ChannelInfo::default(), T + 1.)?;
        let mut req = tools(&mut e, &services, first).await?;
        assert!(last(&req).is_array());
        if retry {
            req = request(e.finish(req, reject_image(), T + 3.)?);
        }
        let text = last(&req).to_string();
        for (_, _, note) in notes {
            assert_eq!(text.matches(note).count(), 1);
        }
        assert!(!text.contains("转发的附加文字") && !text.contains("私聊回话"));
        let second = request(e.finish(req, reply(json!({"type":"who","name":"小雨"})), T + 4.)?);
        drop(e.finish(
            second,
            reply(json!({"type":"reply","messages":["收到"]})),
            T + 5.,
        )?);
        let history = db.record_turns(100)?;
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].content.is_array(), !retry);
        assert!(history[0].content.to_string().contains("帮我看看"));
        for (_, _, note) in notes {
            assert!(
                history
                    .iter()
                    .all(|turn| !turn.content.to_string().contains(note))
            );
        }
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn image_400_retries_with_text_only_without_download_or_history_duplication() -> Test {
    let Some(p) = parser() else { return Ok(()) };
    let tmp = tempdir()?;
    let cfg = config(&tmp);
    let db = Store::in_memory()?;
    let http = Mock::default();
    let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
    let hits = Arc::new(AtomicUsize::new(0));
    let mut m = message(70);
    m.images.push(ImageAttachment {
        file: attachment("上传.png", STANDARD.decode(RED)?, &hits),
        ..Default::default()
    });
    e.handle_message(m, T)?;
    let first = e.start(100, &ChannelInfo::default(), T + 1.)?;
    let req = tools(&mut e, &services, first).await?;
    assert!(last(&req).to_string().contains("data:image/jpeg;base64,"));
    let retry = request(e.finish(req, reject_image(), T + 3.)?);
    let content = last(&retry);
    let text = content.as_str().unwrap();
    assert!(text.contains("帮我看看") && text.contains("只能看文字"));
    assert!(!json!(retry.payload()).to_string().contains("data:image/"));
    let Step::Send(mut out) = e.finish(
        retry,
        reply(json!({"type":"reply","messages":["收到文字"]})),
        T + 4.,
    )?
    else {
        panic!()
    };
    assert!(matches!(
        e.next_send(&mut out)?,
        Some(Outgoing::Text { .. })
    ));
    e.acknowledge(&mut out, true)?;
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    let turns = db.record_turns(100)?;
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].content, content);
    Ok(())
}

#[test]
fn guild_meme_is_selected_from_prompt_and_disabled_images_do_not_send() -> Test {
    let p = Parser::default();
    let tmp = tempdir()?;
    let cfg = config(&tmp);
    let db = Store::in_memory()?;
    let http = Mock::default();
    let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
    let lib = MemeLibrary::new(
        &cfg.bot.meme_dir,
        &cfg.bot.server_meme_dir,
        cfg.engine.image_max_bytes,
    );
    let bytes = STANDARD.decode(RED)?;
    lib.add(1, "本服专属图", &bytes)?;
    lib.add(2, "其他服专属图", &STANDARD.decode(BLUE)?)?;
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
    for (id, enabled) in [(70, true), (71, false)] {
        let now = T + (id - 70) as f64 * 60.;
        e.settings.set(Scope::Guild(1), "images", &json!(enabled))?;
        e.handle_message(message(id), now)?;
        let req = request(e.start(100, &ChannelInfo::default(), now + 1.)?);
        let prompt = json!(req.payload())["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(prompt.contains("本服专属图"), enabled);
        assert!(!prompt.contains("其他服专属图"));
        let Step::Send(mut out) = e.finish(
            req,
            reply(json!({"type":"meme","name":"本服专属图"})),
            now + 2.,
        )?
        else {
            panic!()
        };
        let sent = e.next_send(&mut out)?;
        if enabled {
            assert!(
                matches!(sent, Some(Outgoing::File { data, filename, reply_to: Some(70), ping: true })
                    if data == bytes && filename == "meme.png")
            );
        } else {
            assert!(
                matches!(sent, Some(Outgoing::React { message_id: 71, emoji }) if emoji == "👍")
            );
        }
        e.acknowledge(&mut out, true)?;
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn gallery_pick_sends_reviewed_image_but_retry_drops_unseen_candidates() -> Test {
    let Some(p) = parser() else { return Ok(()) };
    let tmp = tempdir()?;
    let cfg = config(&tmp);
    for rejected in [false, true] {
        let db = Store::in_memory()?;
        let http = Mock::default();
        let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
        let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
        e.handle_message(message(70), T)?;
        let req = request(e.start(100, &ChannelInfo::default(), T + 1.)?);
        let step = e.finish(req, reply(json!({"type":"image","query":"找色卡"})), T + 2.)?;
        let mut req = tools(&mut e, &services, step).await?;
        let gallery = last(&req).to_string();
        assert_eq!(gallery.matches("data:image/jpeg;base64,").count(), 2);
        assert!(gallery.find("红色样本").unwrap() < gallery.find("蓝色样本").unwrap());
        if rejected {
            req = request(e.finish(req, reject_image(), T + 3.)?);
            assert!(!last(&req).to_string().contains("data:image/"));
        }
        let Step::Send(mut out) = e.finish(req, reply(json!({"type":"pick","image":2})), T + 4.)?
        else {
            panic!()
        };
        let sent = e.next_send(&mut out)?;
        if rejected {
            assert!(
                matches!(sent, Some(Outgoing::React { message_id: 70, emoji }) if emoji == "👍")
            );
        } else {
            let blue = STANDARD.decode(BLUE)?;
            assert!(
                matches!(sent, Some(Outgoing::File { data, filename, reply_to: Some(70), ping: true })
                    if data == blue && filename == "image.png")
            );
        }
        e.acknowledge(&mut out, true)?;
        assert!(e.next_send(&mut out)?.is_none());
        assert_eq!((http.searches.get(), http.downloads.get()), (1, 2));
        assert_eq!(db.count_usage("2026-10-07", 1, "image")?, 1);
    }
    Ok(())
}

#[test]
fn two_failed_upload_rounds_pause_images_for_half_an_hour_without_blocking_chat() -> Test {
    let p = Parser::default();
    let tmp = tempdir()?;
    let cfg = config(&tmp);
    let db = Store::in_memory()?;
    let http = Mock::default();
    let services = Services::new(&http, &cfg, &p, "dummy", Some("fake"));
    MemeLibrary::new(
        &cfg.bot.meme_dir,
        &cfg.bot.server_meme_dir,
        cfg.engine.image_max_bytes,
    )
    .add(1, "休息一下", &STANDARD.decode(RED)?)?;
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&services);
    for (id, elapsed, blocked) in [
        (1, 0., false),
        (2, 75., false),
        (3, 180., true),
        (4, 1880., false),
    ] {
        let at = T + elapsed;
        e.handle_message(message(id), at)?;
        let req = request(e.start(100, &ChannelInfo::default(), at + 1.)?);
        assert_eq!(
            json!(req.payload())["messages"][0]["content"]
                .to_string()
                .contains("休息一下"),
            !blocked
        );
        let action = if blocked {
            json!({"type":"reply","messages":["还可以聊天"]})
        } else {
            json!({"type":"meme","name":"休息一下"})
        };
        let Step::Send(mut out) = e.finish(req, reply(action), at + 2.)? else {
            panic!()
        };
        let sent = e.next_send(&mut out)?;
        if blocked {
            assert!(matches!(sent,Some(Outgoing::Text{text,..}) if text=="还可以聊天"));
        } else {
            assert!(matches!(sent, Some(Outgoing::File { .. })));
        }
        e.acknowledge(&mut out, blocked || id == 4)?;
        if id <= 2 {
            assert!(matches!(
                e.next_send(&mut out)?,
                Some(Outgoing::React { .. })
            ));
            e.acknowledge(&mut out, true)?;
        }
    }
    Ok(())
}
