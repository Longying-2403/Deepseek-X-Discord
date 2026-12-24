//! 可选通道。语音验证只用空曲库，桌面端需显式配置。
use super::Result;
use dsbot::{
    config::{AppConfig, Secrets},
    desktop::Hub,
    discord::{
        gateway::{Event, VoiceState},
        id, now,
        rest::Api,
    },
    voice::{Scope, Voice},
};
use std::{path::Path, time::Duration};
use tokio::{
    net::TcpListener,
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};

#[cfg(test)]
mod tests;

/// 仅正式服务允许关闭可选功能后继续。身份、权限和数据校验始终在重试范围之外。
async fn optional<T, E, F>(
    name: &str,
    production: bool,
    mut init: impl FnMut() -> F,
) -> Result<Option<T>>
where
    E: Into<Box<dyn std::error::Error>> + std::fmt::Display,
    F: Future<Output = std::result::Result<T, E>>,
{
    match init().await {
        Ok(value) => return Ok(Some(value)),
        Err(e) if !production => return Err(e.into()),
        Err(e) => eprintln!("{name}启动失败，稍后重试一次，{e}"),
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    match init().await {
        Ok(value) => Ok(Some(value)),
        Err(e) => {
            eprintln!("{name}本次运行保持关闭，文字服务继续启动，{e}");
            Ok(None)
        }
    }
}

pub async fn desktop(
    cfg: &AppConfig,
    s: &Secrets,
    owner_dm: bool,
    production: bool,
) -> Result<Option<(Hub, TcpListener)>> {
    let Some(key) = s
        .desktop_token
        .as_deref()
        .filter(|_| owner_dm && cfg.bot.desktop_port > 0)
    else {
        return Ok(None);
    };
    if key.trim().chars().count() < 16 {
        return Err("桌面令牌过短，已拒绝启动桌面入口".into());
    }
    let listener = optional("桌面入口", production, || {
        TcpListener::bind(("0.0.0.0", cfg.bot.desktop_port))
    })
    .await?;
    Ok(listener.map(|listener| (Hub::new(key), listener)))
}

pub async fn serve(desktop: Option<(Hub, TcpListener)>) -> Result<()> {
    if let Some((hub, listener)) = desktop {
        hub.serve(listener).await?;
        Ok(())
    } else {
        std::future::pending().await
    }
}

pub async fn voice(
    api: &impl Api,
    scope: Scope,
    root: Option<&Path>,
    production: bool,
    gateway: mpsc::Sender<VoiceState>,
    events: mpsc::Sender<Event>,
) -> Result<Option<Voice>> {
    let channel = scope.channel;
    let room = api
        .call("GET", &format!("/channels/{channel}"), None)
        .await?;
    if id(&room["id"]) != Some(channel)
        || id(&room["guild_id"]) != Some(scope.guild)
        || room["type"] != 2
    {
        return Err("需要指定同一服务器内的普通语音频道".into());
    }
    optional("语音组件", production && root.is_some(), || {
        Voice::launch(scope, root, gateway.clone(), events.clone())
    })
    .await
}

/// 验证同一个应用的身份、语音会话就绪和主网关的离开回执。不会处理聊天或使用模型。
pub async fn probe(v: &Voice, rx: &mut mpsc::Receiver<Event>, app: u64, guild: u64) -> Result<()> {
    let mut verified = false;
    let mut requested = false;
    let mut leaving = false;
    let mut until = None;
    let deadline = Instant::now() + Duration::from_secs(75);
    loop {
        let e = tokio::select! {
            _=sleep_until(deadline)=>{v.leave();return Err("语音测试超时".into())}
            _=sleep_until(until.unwrap_or(deadline)),if until.is_some()=>{
                if !v.connected(){return Err("语音会话未保持连接".into())}
                v.leave();
                leaving=true;
                until=None;
                continue
            }
            e=rx.recv()=>e.ok_or("测试网关已停止")?,
        };
        if e.kind == "READY" {
            verified = id(&e.data["user"]["id"]) == Some(app);
            if !verified {
                return Err("测试应用身份不符".into());
            }
        }
        v.observe(&e.kind, &e.data, now());
        if v.failed() {
            return Err("语音子进程已退出".into());
        }
        if e.kind == "GUILD_CREATE" && verified && id(&e.data["id"]) == Some(guild) && !requested {
            v.probe()?;
            requested = true;
            println!("测试语音频道已核对，开始静音连接测试");
        }
        if e.kind == "VOICE_STATE_UPDATE"
            && id(&e.data["guild_id"]) == Some(guild)
            && id(&e.data["user_id"]) == Some(app)
        {
            if leaving
                && e.data
                    .get("channel_id")
                    .is_some_and(serde_json::Value::is_null)
            {
                println!("已收到主网关退出回执，语音测试通过");
                return Ok(());
            }
            if id(&e.data["channel_id"]).is_some() {
                println!("主网关已确认进入语音频道");
            }
        }
        if e.kind == "VOICE_WORKER" && e.data["op"] == "disconnected" && requested && !leaving {
            return Err("语音会话建立失败或意外断开".into());
        }
        if v.connected() && until.is_none() && !leaving {
            println!("语音会话已就绪，保持连接 5 秒");
            until = Some(Instant::now() + Duration::from_secs(5));
        }
    }
}

pub async fn close(v: &Voice, mut rx: mpsc::Receiver<Event>) -> Result<()> {
    if !v.active() {
        return Ok(());
    }
    v.leave();
    timeout(Duration::from_secs(5), async {
        while let Some(e) = rx.recv().await {
            v.observe(&e.kind, &e.data, now());
            if !v.active() {
                println!("已确认退出语音频道");
                return Ok(());
            }
        }
        Err("语音退出前网关已停止".into())
    })
    .await
    .map_err(|_| "退出语音频道超时")?
}
