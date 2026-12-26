//! 默认离线。测试、限定范围的升级演练和正式服务分别启动，不靠缺失测试参数扩大范围。
#![forbid(unsafe_code)]
mod command_sync;
mod deployment;
mod launch;
use dsbot::{
    config::{self, AppConfig, Secrets},
    discord::{
        self, Bot, Restrictions, commands, delivery, gateway, id, now,
        rest::{Api, Rest},
    },
    engine::{Engine, Outgoing, tools::Services},
    files::{self, Parser},
    llm::{DeepSeekClient, RequestOptions, build_payload},
    models::{ChatMessage, Role},
    net::HttpClient,
    snapshot,
    store::{CardStore, MemoryStore, Store},
    voice::{self, Voice},
};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};
use tokio::sync::mpsc;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn required(name: &str) -> Result<u64> {
    id(&Value::String(env::var(name).unwrap_or_default()))
        .ok_or_else(|| format!("请指定有效的 {name}").into())
}

/// 正式环境里是 /app，开发时是仓库的最外层。
fn root() -> PathBuf {
    let here = Path::new("config.toml").is_file();
    let here = env::current_dir().ok().filter(|_| here);
    here.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
}

fn config(deployed: bool) -> Result<(AppConfig, Parser)> {
    let path = root().join("config.toml");
    if !path.is_file() {
        return Err("缺少 config.toml，请检查只读配置挂载".into());
    }
    let mut cfg = config::load_config(Some(&path))?;
    // 必须在覆盖为测试专用路径之前核对部署配置。离线模式不打开实际数据库。
    deployment::check_layout(&cfg, Path::new("data"))?;
    if let Some(note) = config::unknown_note(&cfg) {
        eprintln!("{note}");
    }
    if !deployed {
        cfg.bot.database = "test-data/dsbot.sqlite3".into();
        cfg.bot.cards_database = "test-data/cards.sqlite3".into();
        cfg.bot.memory_database = "test-data/memory.sqlite3".into();
        cfg.bot.meme_dir = "test-data/memes".into();
        cfg.bot.server_meme_dir = "test-data/servers".into();
    }
    let parser = Parser::new(
        env::current_exe()?,
        Duration::try_from_secs_f64(cfg.engine.file_timeout_seconds)
            .map_err(|_| "config.toml 里 [engine] file_timeout_seconds 无效")?,
    );
    if parser.probe().is_none() {
        return Err("读附件的子进程启动不了，请检查 dsbot 程序的权限，要让所有用户都能运行".into());
    }
    Ok((cfg, parser))
}

async fn verified(
    api: &Rest,
    s: &Secrets,
    app: u64,
    guild: u64,
    channel: u64,
) -> Result<Restrictions> {
    let me = api.call("GET", "/users/@me", None).await?;
    if id(&me["id"]) != Some(app) || me["bot"] != true {
        return Err("凭据与指定测试 Bot 不符".into());
    }
    let room = api
        .call("GET", &format!("/channels/{channel}"), None)
        .await?;
    if id(&room["id"]) != Some(channel) || id(&room["guild_id"]) != Some(guild) || room["type"] != 0
    {
        return Err("测试频道必须是指定服务器内的文字频道".into());
    }
    Ok(Restrictions {
        application: app,
        owner: s.owner_id,
        controls: s
            .control_guild_ids
            .iter()
            .copied()
            .filter(|g| *g == guild)
            .collect(),
        guilds: vec![guild],
        channels: vec![channel],
        direct_messages: false,
    })
}

async fn smoke(api: &Rest, r: &Restrictions, mut rx: mpsc::Receiver<gateway::Event>) -> Result<()> {
    let (g, c) = (r.guilds[0], r.channels[0]);
    let mut ready = false;
    while let Some(gateway::Event { kind, data }) = rx.recv().await {
        match kind.as_str() {
            "READY" => ready = id(&data["user"]["id"]) == Some(r.application),
            "GUILD_CREATE"
                if ready
                    && id(&data["id"]) == Some(g)
                    && data["channels"]
                        .as_array()
                        .is_some_and(|list| list.iter().any(|v| id(&v["id"]) == Some(c))) =>
            {
                break;
            }
            _ => continue,
        }
    }
    if !ready || rx.is_closed() {
        return Err("未收到测试服务器的就绪事件".into());
    }
    println!("网关和测试频道已就绪");
    let out = Outgoing::Text {
        text: "Rust 联调中，正在验证消息收发。这条测试消息会自动撤回。".into(),
        reply_to: None,
        ping: false,
    };
    let mid = delivery::send(api, c, out, &Default::default())
        .await?
        .ok_or("测试消息未返回 ID")?;
    let path = format!("/channels/{c}/messages/{mid}");
    let edited = "Rust 测试消息已收到，正在验证编辑和撤回。";
    let mut created = false;
    let received = tokio::time::timeout(Duration::from_secs(18), async {
        while let Some(gateway::Event { kind, data }) = rx.recv().await {
            if id(&data["channel_id"]) != Some(c)
                || id(&data["id"]) != Some(mid)
                || id(&data["guild_id"]) != Some(g)
            {
                continue;
            }
            if kind == "MESSAGE_CREATE"
                && !created
                && id(&data["author"]["id"]) == Some(r.application)
            {
                created = true;
                api.call(
                    "PATCH",
                    &path,
                    Some(json!({"content":edited,"allowed_mentions":{"parse":[]}})),
                )
                .await?;
            } else if created && kind == "MESSAGE_UPDATE" && data["content"] == edited {
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
        }
        Err("网关已断开".into())
    })
    .await;
    api.call("DELETE", &path, None).await?;
    received.map_err(|_| "测试消息收发或编辑超时")??;
    while let Some(e) = rx.recv().await {
        if e.kind == "MESSAGE_DELETE"
            && id(&e.data["channel_id"]) == Some(c)
            && id(&e.data["id"]) == Some(mid)
        {
            println!("发送、网关回收、编辑、删除通过");
            return Ok(());
        }
    }
    Err("未收到删除事件".into())
}

async fn stop() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn run(mut shutdown: tokio::sync::oneshot::Receiver<()>) -> Result<()> {
    let mut args = env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "--check".into());
    if args.next().is_some()
        || !matches!(
            mode.as_str(),
            "--check"
                | "--sync"
                | "--run"
                | "--smoke"
                | "--voice-check"
                | "--serve"
                | "--migrate"
                | "--init-data"
                | "--rehearse"
        )
    {
        return Err("用法 dsbot [--check|--init-data|--migrate|--serve|--rehearse|--sync|--smoke|--voice-check|--run]".into());
    }
    let production = mode == "--serve";
    let deployed = matches!(
        mode.as_str(),
        "--serve" | "--rehearse" | "--init-data" | "--migrate"
    );
    let (cfg, parser) = config(deployed)?;
    if mode == "--check" {
        let (db, cards, memory) = (
            Store::in_memory()?,
            CardStore::in_memory()?,
            MemoryStore::in_memory()?,
        );
        Engine::new(&db, &cfg, None)?.with_memory(&cards, &memory, now())?;
        if commands::global(cfg.bot.shared_cards)
            .as_array()
            .map(Vec::len)
            != Some(4)
            || commands::control(cfg.bot.shared_cards)
                .as_array()
                .map(Vec::len)
                != Some(1)
        {
            return Err("命令清单不完整".into());
        }
        // 点歌缺东西不影响聊天，只说明原因。真的把辅助进程启动起来，才知道它在这个镜像里能不能用。
        if cfg.bot.music {
            let folder = env::temp_dir().join("dsbot-music-check");
            let (gateway, events) = (mpsc::channel(1).0, mpsc::channel(8));
            match Voice::launch(1, &env::current_exe()?, &folder, gateway, events.0).await {
                Ok(_) => println!("点歌可以用，只能放 B站的"),
                Err(why) => println!("点歌用不了：{why}"),
            }
        } else {
            println!("点歌在 config.toml 里关掉了（[bot] music = false）");
        }
        println!(
            "Rust 离线检查通过，配置、路径布局、解析器、内存三库和命令清单正常。实际挂载与数据库完整性需在迁移时核验。"
        );
        return Ok(());
    }
    if matches!(mode.as_str(), "--init-data" | "--migrate") {
        // 升级时改动了哪些旧数据，要写出来。
        dsbot::log::init(&cfg.bot.log_level, &cfg.bot.timezone);
        let d = deployment::Data::open(&cfg, Path::new("data"), mode == "--init-data")?;
        Engine::new(&d.db, &cfg, None)?.with_memory(&d.cards, &d.memory, now())?;
        d.check()?;
        println!("离线三库初始化、启动恢复与完整性检查通过");
        return Ok(());
    }
    let app = if production {
        if [
            "DSBOT_TEST_APP_ID",
            "DSBOT_TEST_GUILD_ID",
            "DSBOT_TEST_CHANNEL_ID",
            "DSBOT_TEST_VOICE_ID",
            "DSBOT_TEST_OWNER_DM",
        ]
        .iter()
        .any(|k| env::var_os(k).is_some())
        {
            return Err("正式服务不能混用测试范围，请使用 --rehearse".into());
        }
        // 不填就用 Token 所属的应用。填了就核对，免得拿错 Token 启动了别的 Bot。
        match env::var("DSBOT_APP_ID") {
            Ok(v) if !v.trim().is_empty() => Some(required("DSBOT_APP_ID")?),
            _ => None,
        }
    } else {
        Some(required("DSBOT_TEST_APP_ID")?)
    };
    if mode == "--voice-check" {
        required("DSBOT_TEST_VOICE_ID")?;
        if !cfg.bot.music {
            return Err("配置已禁用语音功能".into());
        }
    }
    let s = config::load_secrets(None)?;
    if s.discord_proxy.is_some() {
        return Err("不支持 DISCORD_PROXY，请在 .env 里把它清空".into());
    }
    let api = Rest::new(&s.discord_token)?;
    let r = tokio::select! {
        biased;
        _=&mut shutdown=>return Ok(()),
        r=async {
            if production {
                let hint = if app.is_some() { "，以及它和 DSBOT_APP_ID 是不是同一个应用" } else { "" };
                discord::production(&api, app, s.owner_id, &s.control_guild_ids).await.map_err(|e| match e.status {
                    Some(400 | 401) => format!("{e}。请检查 DISCORD_TOKEN{hint}").into(),
                    _ => e.into(),
                })
            } else {
                verified(&api,&s,required("DSBOT_TEST_APP_ID")?,required("DSBOT_TEST_GUILD_ID")?,required("DSBOT_TEST_CHANNEL_ID")?).await
            }
        }=>r?,
    };
    if mode == "--sync" {
        return command_sync::sync(&api, &r, cfg.bot.shared_cards, command_sync::Mode::Explicit)
            .await;
    }
    dsbot::log::init(&cfg.bot.log_level, &cfg.bot.timezone);
    dsbot::info!("dsbot {}（Rust）启动中", dsbot::VERSION);
    if let Ok(time) = dsbot::render::now_text(now(), &cfg.bot.timezone) {
        dsbot::info!("时区：{}，它看到的现在是 {time}", cfg.bot.timezone);
    }
    let http = HttpClient::new().map_err(|_| "HTTP 客户端初始化失败")?;
    let (tx, rx) = mpsc::channel(512);
    let (voice_tx, voice_rx) = mpsc::channel(16);
    let check_voice = mode == "--voice-check";
    // 演练不连语音，免得和正式的抢同一个语音会话。
    let start_voice = async |events: mpsc::Sender<gateway::Event>| {
        if !cfg.bot.music {
            return Err("config.toml 里关掉了（[bot] music = false）".to_owned());
        }
        if mode == "--rehearse" {
            return Err("演练时不连语音".into());
        }
        let cache = Path::new(if deployed { "data" } else { "test-data" }).join("music-cache");
        let program = env::current_exe().map_err(|e| e.to_string())?;
        Voice::launch(r.application, &program, &cache, voice_tx, events).await
    };
    let events = tx.clone();
    let mut rx = rx;
    let listener = gateway::listen_with_voice(&s.discord_token, tx, voice_rx);
    tokio::pin!(listener);
    if check_voice {
        let channel = required("DSBOT_TEST_VOICE_ID")?;
        launch::voice_channel(&api, r.guilds[0], channel).await?;
        let v = tokio::select! {
            biased;
            _=&mut shutdown=>return Ok(()),
            v=start_voice(events)=>v.map_err(|why| format!("语音验证未启动：{why}"))?,
        };
        return tokio::select! {
            out=&mut listener=>out.map_err(Into::into),
            out=launch::probe(&v,&mut rx,r.application,r.guilds[0],channel)=>out,
            _=&mut shutdown=>tokio::select! {
                out=&mut listener=>out.map_err(Into::into),
                out=launch::close(&v,rx)=>out
            }
        };
    }
    if mode == "--smoke" {
        let opts = RequestOptions {
            max_tokens: Some(32),
            ..Default::default()
        };
        let messages = [ChatMessage::new(Role::User, "连接测试。请只回复 OK")];
        let mut settings = cfg.deepseek.clone();
        settings.max_retries = 0;
        let answer = DeepSeekClient::new(&http, &settings, &s.deepseek_api_key)
            .complete(&build_payload(&settings.model, &messages, &opts), 1.)
            .await
            .map_err(|_| "DeepSeek 测试请求失败")?;
        if answer.content.trim().is_empty() {
            return Err("DeepSeek 测试响应为空".into());
        }
        println!("DeepSeek 独立短请求通过");
        return tokio::select! {
            v=listener=>v.map_err(Into::into),
            v=tokio::time::timeout(Duration::from_secs(85),smoke(&api,&r,rx))=>v.map_err(|_|"网关联调超时")?,
        };
    }
    let data = if deployed {
        deployment::Data::open(&cfg, Path::new("data"), false)?
    } else {
        fs::create_dir_all("test-data")?;
        deployment::Data::open(
            &cfg,
            Path::new("test-data"),
            !Path::new(&cfg.bot.database).try_exists()?,
        )?
    };
    let engine = Engine::new(&data.db, &cfg, Some(s.owner_id))?.with_memory(
        &data.cards,
        &data.memory,
        now(),
    )?;
    let owner_dm =
        production || (mode == "--run" && env::var("DSBOT_TEST_OWNER_DM").as_deref() == Ok("1"));
    let desktop = launch::desktop(&cfg, &s, owner_dm, production).await?;
    let mut services = Services::new(
        &http,
        &cfg,
        &parser,
        &s.deepseek_api_key,
        s.tavily_api_key.as_deref(),
    );
    if let Some((hub, _)) = &desktop {
        services = services.with_desktop(hub.clone());
    }
    // 点歌的程序启动时会清空下载目录，所以等拿到数据目录的独占锁以后再启动。
    let synced = async {
        if production && cfg.bot.sync_commands_on_start {
            let mode = command_sync::Mode::Startup;
            command_sync::sync(&api, &r, cfg.bot.shared_cards, mode).await?;
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let voice = tokio::select! {
        biased;
        _=&mut shutdown=>return Ok(()),
        (synced, voice)=async { tokio::join!(synced, start_voice(events)) }=>{
            synced?;
            voice
        }
    };
    services = match &voice {
        Ok(v) => {
            dsbot::info!("点歌：开（B站）");
            services.with_voice(v.clone())
        }
        Err(why) => {
            dsbot::warning!("点歌用不了：{why}");
            services.without_voice(why.as_str())
        }
    };
    let mut bot = Bot::new(engine, &data.db, &cfg, &services, &http, api, r)?;
    if production {
        bot = bot.with_joined_guilds();
    } else if owner_dm {
        bot = bot.with_owner_dm();
    }
    dsbot::info!(
        "{}，主人私信 {}，桌面 {}，语音 {}",
        if production {
            "正式服务身份已校验"
        } else {
            "测试 Bot 已校验，单服务器、单文字频道"
        },
        owner_dm,
        desktop.is_some(),
        voice.is_ok()
    );
    let (done, gateway_open): (Result<()>, bool) = tokio::select! {
        biased;
        _=&mut shutdown=>(Ok(()),true),
        v=&mut listener=>(v.map_err(Into::into),false),
        v=bot.run_events(&mut rx)=>(v.map_err(Into::into),true),
        v=launch::serve(desktop)=>(v,true),
    };
    let leave = async {
        if let Ok(v) = &voice {
            if gateway_open {
                return tokio::select! {
                    out=&mut listener=>out.map_err(Into::into),
                    out=launch::close(v,rx)=>out,
                };
            }
            v.leave();
        }
        Ok(())
    };
    let (sent, left) = tokio::time::timeout(Duration::from_secs(35), async {
        tokio::join!(bot.shutdown(), leave)
    })
    .await
    .map_err(|_| "等待投递结束超时，结果不明的提醒将标为待核对，不自动重发")?;
    sent?;
    left?;
    drop(bot);
    drop(data);
    println!("投递收尾完成，三库已关闭");
    done
}

fn main() -> ExitCode {
    // 读附件、点歌的子进程，备份和还原，也都是这个程序。它们不读配置
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mode = args.first().and_then(|mode| mode.to_str());
    if mode == Some(files::DECODE) {
        return files::serve();
    }
    if mode == Some(voice::MODE) {
        return voice::serve(&args[1..]);
    }
    let done = mode.and_then(|mode| snapshot::command(mode, &args[1..]));
    done.unwrap_or_else(start)
}

#[tokio::main(flavor = "current_thread")]
async fn start() -> ExitCode {
    let (notify, shutdown) = tokio::sync::oneshot::channel();
    let task = run(shutdown);
    tokio::pin!(task);
    let result = tokio::select! {
        biased;
        _=stop()=>{
            println!("收到停止信号");
            let _ = notify.send(());
            tokio::time::timeout(Duration::from_secs(40),task).await
                .unwrap_or_else(|_| Err("关停超时".into()))
        }
        out=&mut task=>out,
    };
    if let Err(e) = result {
        eprintln!("启动或运行失败，{e}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
