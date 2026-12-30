//! Discord Gateway v10。心跳和接收独立于模型、REST 及数据库操作。
use super::id;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashSet;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::{Duration, Instant, interval_at, sleep, timeout},
};
use tokio_tungstenite::{WebSocketStream, connect_async, tungstenite::Message};
use url::Url;

const DEFAULT: &str = "wss://gateway.discord.gg/";
const INTENTS: u32 =
    1 | 1 << 3 | 1 << 7 | 1 << 9 | 1 << 10 | 1 << 11 | 1 << 12 | 1 << 13 | 1 << 14 | 1 << 15;
const IO: Duration = Duration::from_secs(15);

pub struct Event {
    pub kind: String,
    pub data: Value,
}
/// 语音进程只能通过经校验的频道切换请求使用主网关，不能构造其他网关操作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceState {
    pub guild: u64,
    pub channel: Option<u64>,
}
impl VoiceState {
    fn packet(self) -> Value {
        json!({"op":4,"d":{"guild_id":self.guild.to_string(),"channel_id":self.channel.map(|n|n.to_string()),"self_mute":false,"self_deaf":true}})
    }
}
#[derive(Default)]
struct Session {
    id: Option<String>,
    bot: Option<u64>,
    sequence: Option<u64>,
    resume_url: Option<String>,
}
impl Session {
    fn url(&self) -> String {
        let base = self
            .resume_url
            .as_deref()
            .and_then(|s| Url::parse(s).ok())
            .filter(|u| {
                u.scheme() == "wss"
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.port().is_none()
                    && u.host_str().is_some_and(|s| s.ends_with(".discord.gg"))
            });
        let mut url = base.unwrap_or_else(|| Url::parse(DEFAULT).unwrap());
        url.set_query(Some("v=10&encoding=json"));
        url.set_fragment(None);
        url.into()
    }
    fn auth(&self, token: &str) -> Value {
        if let (Some(session), Some(seq)) = (&self.id, self.sequence) {
            json!({"op":6,"d":{"token":token,"session_id":session,"seq":seq}})
        } else {
            json!({"op":2,"d":{"token":token,"intents":INTENTS,"properties":{
                "os":std::env::consts::OS,"browser":"dsbot","device":"dsbot"}}})
        }
    }
}
enum Exit {
    Reconnect,
    /// 心跳没有回应：网络悄悄断了。
    Silent,
    Stop(&'static str),
}

// 移走所需字段，释放原始对象和多余容量。保留权限覆盖、身份组标签和频道父级，
// 供 incoming::place、Bot 身份组点名和管理命令共用。
fn keep_fields(value: &mut Value, fields: &[&str]) {
    if let Some(map) = value.as_object_mut() {
        *map = fields
            .iter()
            .filter_map(|&key| map.swap_remove_entry(key))
            .collect();
    }
}

fn guild_snapshot(guild: &mut Value, bot: Option<u64>) {
    keep_fields(
        guild,
        &[
            "id",
            "name",
            "owner_id",
            "unavailable",
            "channels",
            "threads",
            "roles",
            "emojis",
            "stickers",
            "members",
            "voice_states",
        ],
    );
    // 快照里的语音状态不带成员资料，谁是机器人只写在成员表里。
    let bots = (guild["members"].as_array().into_iter().flatten())
        .filter(|m| m["user"]["bot"] == true)
        .filter_map(|m| id(&m["user"]["id"]))
        .collect::<HashSet<_>>();
    // 不能只 retain 一个成员，原数组的容量可能仍足以容纳整个服务器。
    if let Some(members) = guild.get_mut("members") {
        let me = bot.and_then(|uid| {
            let member = members
                .as_array_mut()?
                .iter_mut()
                .find(|m| id(&m["user"]["id"]) == Some(uid))?;
            keep_fields(member, &["user", "roles", "nick"]);
            keep_fields(&mut member["user"], &["id"]);
            Some(member.take())
        });
        *members = Value::Array(me.into_iter().collect());
    }
    if let Some(states) = guild.get_mut("voice_states").and_then(Value::as_array_mut) {
        states.retain_mut(|s| {
            let Some(user) = id(&s["user_id"]).filter(|_| id(&s["channel_id"]).is_some()) else {
                return false;
            };
            let bot = bots.contains(&user) || s["member"]["user"]["bot"] == true;
            keep_fields(s, &["user_id", "channel_id"]);
            s["bot"] = bot.into();
            true
        });
        if states.is_empty() {
            guild.as_object_mut().unwrap().remove("voice_states");
        }
    }
    let channel = &[
        "id",
        "guild_id",
        "name",
        "type",
        "parent_id",
        "position",
        "nsfw",
        "user_limit",
        "permission_overwrites",
    ][..];
    for (key, fields) in [
        ("channels", channel),
        ("threads", channel),
        ("roles", &["id", "name", "permissions", "tags"]),
        ("emojis", &["id", "name", "roles", "available", "animated"]),
        ("stickers", &["id", "name", "available"]),
    ] {
        if let Some(items) = guild.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                keep_fields(item, fields);
            }
        }
    }
}

async fn dispatch(
    mut packet: Value,
    state: &mut Session,
    tx: &mpsc::Sender<Event>,
) -> Result<(), Exit> {
    let kind = packet["t"].as_str().ok_or(Exit::Reconnect)?.to_owned();
    let seq = packet["s"].as_u64().ok_or(Exit::Reconnect)?;
    // 漏掉 RESUMED 就会一直当作还没连上。
    let session = matches!(kind.as_str(), "READY" | "RESUMED");
    if !session && state.sequence.is_some_and(|s| seq <= s) {
        return Ok(());
    }
    let mut data = packet.get_mut("d").ok_or(Exit::Reconnect)?.take();
    let ready = (kind == "READY").then(|| Session {
        id: data["session_id"].as_str().map(str::to_owned),
        bot: id(&data["user"]["id"]),
        resume_url: data["resume_gateway_url"].as_str().map(str::to_owned),
        sequence: Some(seq),
    });
    if kind == "GUILD_CREATE" {
        guild_snapshot(&mut data, state.bot);
    }
    // 队列满时保留上一条已接收的序号，重连后由网关补发。
    timeout(Duration::from_secs(3), tx.send(Event { kind, data }))
        .await
        .map_err(|_| Exit::Reconnect)?
        .map_err(|_| Exit::Stop("事件接收器已关闭"))?;
    if let Some(new_session) = ready {
        *state = new_session;
    } else {
        state.sequence = state.sequence.max(Some(seq));
    }
    Ok(())
}

async fn write<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    data: Value,
) -> Result<(), Exit> {
    timeout(IO, ws.send(Message::text(data.to_string())))
        .await
        .map_err(|_| Exit::Reconnect)?
        .map_err(|_| Exit::Reconnect)
}
async fn connection<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: WebSocketStream<S>,
    token: &str,
    state: &mut Session,
    tx: &mpsc::Sender<Event>,
    voice: &mut mpsc::Receiver<VoiceState>,
) -> Result<(), Exit> {
    let hello = timeout(IO, ws.next())
        .await
        .ok()
        .flatten()
        .and_then(Result::ok)
        .and_then(|v| v.into_text().ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v["op"] == 10)
        .ok_or(Exit::Reconnect)?;
    let period = hello["d"]["heartbeat_interval"]
        .as_u64()
        .filter(|n| (100..=300000).contains(n))
        .ok_or(Exit::Reconnect)?;
    let mut heartbeat = interval_at(
        Instant::now() + Duration::from_millis(rand::random_range(0..period)),
        Duration::from_millis(period),
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    write(&mut ws, state.auth(token)).await?;
    let mut waiting = false;
    let mut ready = false;
    loop {
        tokio::select! {
            _=tx.closed()=>return Ok(()),
            Some(change)=voice.recv(),if ready && !voice.is_closed()=>{
                write(&mut ws,change.packet()).await?;
            }
            _=heartbeat.tick()=>{
                if waiting {return Err(Exit::Silent)}
                write(&mut ws,json!({"op":1,"d":state.sequence})).await?;
                waiting=true;
            },
            msg=ws.next()=>{
                let msg=msg.and_then(Result::ok).ok_or(Exit::Reconnect)?;
                let data=match msg{
                    Message::Text(s)=>serde_json::from_str::<Value>(&s).map_err(|_|Exit::Reconnect)?,
                    Message::Close(frame)=>{
                        match frame.map(|f|u16::from(f.code)){
                            Some(4004)=>return Err(Exit::Stop("Discord 拒绝登录，请检查 DISCORD_TOKEN")),
                            Some(4010..=4014)=>return Err(Exit::Stop("Discord 拒绝网关配置，请核对 Message Content Intent 和分片要求")),
                            Some(4007|4009)=>*state=Session::default(),
                            _=>{}
                        }
                        return Err(Exit::Reconnect)
                    },
                    Message::Ping(_)=>{ws.flush().await.map_err(|_|Exit::Reconnect)?;continue}
                    _=>continue
                };
                match data["op"].as_u64(){
                    Some(0)=>{
                        ready |= matches!(data["t"].as_str(),Some("READY"|"RESUMED"));
                        dispatch(data,state,tx).await?;
                    }
                    Some(1)=>{write(&mut ws,json!({"op":1,"d":state.sequence})).await?;waiting=true;}
                    Some(7)=>return Err(Exit::Reconnect),
                    Some(9)=>{if data["d"]!=true{*state=Session::default();}return Err(Exit::Reconnect)}
                    Some(11)=>waiting=false,
                    _=>{}
                }
            }
        }
    }
}

pub async fn listen(token: &str, tx: mpsc::Sender<Event>) -> Result<(), &'static str> {
    listen_with_voice(token, tx, mpsc::channel(1).1).await
}
pub async fn listen_with_voice(
    token: &str,
    tx: mpsc::Sender<Event>,
    mut voice: mpsc::Receiver<VoiceState>,
) -> Result<(), &'static str> {
    let mut state = Session::default();
    let mut failures = 0;
    while !tx.is_closed() {
        let start = Instant::now();
        let mut silent = false;
        if let Ok(Ok((ws, _))) = timeout(IO, connect_async(state.url())).await {
            match connection(ws, token, &mut state, &tx, &mut voice).await {
                Ok(()) => return Ok(()),
                Err(Exit::Stop(reason)) => return Err(reason),
                Err(Exit::Silent) => silent = true,
                Err(Exit::Reconnect) => {}
            }
        }
        if tx
            .send(Event {
                kind: "DISCONNECTED".into(),
                data: json!({"silent":silent}),
            })
            .await
            .is_err()
        {
            break;
        }
        failures = if start.elapsed() > Duration::from_secs(60) {
            0
        } else {
            (failures + 1).min(4)
        };
        let delay = (1u64 << failures).max(if state.id.is_some() { 1 } else { 5 });
        crate::info!("Discord 网关已断开，{delay} 秒后重连");
        sleep(Duration::from_secs(delay)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::incoming::{channel_info, place};
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[tokio::test(flavor = "current_thread")]
    async fn large_guild_keeps_only_bot_and_resources_for_commands_and_routing() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut session = Session::default();
        let bot = json!({"id":"9090","username":"Bot"});
        assert!(
            dispatch(
                json!({"t":"READY","s":1,"d":{"user":bot,"session_id":"a"}}),
                &mut session,
                &tx
            )
            .await
            .is_ok()
        );
        assert_eq!(rx.try_recv().unwrap().data["user"], bot);
        let mut guild = json!({
            "id":"1","name":"公园","unavailable":false,
            "voice_states":[{"user_id":"99"},{"user_id":"98","channel_id":"40"},{"user_id":"97","channel_id":"40"}],
            "presences":[{"status":"away"}],
            "roles":[{"id":"1","permissions":"1024"},{"id":"12","name":"助手","permissions":"2048","tags":{"bot_id":"9090"}}],
            "channels":[
                {"id":"10","type":0,"guild_id":"1","name":"广场","parent_id":"9","position":3,"nsfw":false,"topic":"忽略",
                    "permission_overwrites":[{"type":1,"id":"9090","allow":"2048","deny":"0"}]},
                {"id":"20","type":0,"name":"秘密","permission_overwrites":[{"type":0,"id":"1","allow":"0","deny":"1024"}]}
            ],
            "threads":[{"id":"30","type":11,"name":"帖子","parent_id":"10","member":{"user_id":"99"}}],
            "emojis":[{"name":"hi","id":"5","roles":["12"],"animated":true,"user":{"id":"99"}}],
            "stickers":[{"name":"晴天","id":"6","available":true,"user":{"id":"99"}}]
        });
        let mut members = vec![json!({"user":{"id":"99","username":"其他人"}}); 4096];
        members.push(json!({"user":bot,"nick":"小助手","roles":["12"],"joined_at":"忽略"}));
        members.push(json!({"user":{"id":"97","username":"另一个 Bot","bot":true}}));
        guild["members"] = Value::Array(members);
        // 将原始对象直接放入信封，接收方应复用字符串原有的分配。
        let name = guild["name"].as_str().unwrap().as_ptr();
        let mut packet = json!({"t":"GUILD_CREATE","s":2});
        packet["d"] = guild;
        assert!(dispatch(packet, &mut session, &tx).await.is_ok());
        let guild = rx.try_recv().unwrap().data;
        assert_eq!(guild["name"].as_str().unwrap().as_ptr(), name);
        assert_eq!(
            guild["members"],
            json!([{"user":{"id":"9090"},"nick":"小助手","roles":["12"]}])
        );
        assert!(guild["members"].as_array().unwrap().capacity() < 10);
        for dropped in [
            &guild["presences"],
            &guild["channels"][0]["topic"],
            &guild["threads"][0]["member"],
            &guild["emojis"][0]["user"],
            &guild["stickers"][0]["user"],
        ] {
            assert!(dropped.is_null());
        }
        // 语音频道里剩下的都是机器人时要自己离开，所以要认得出谁是机器人。
        assert_eq!(
            guild["voice_states"],
            json!([{"user_id":"98","channel_id":"40","bot":false},{"user_id":"97","channel_id":"40","bot":true}])
        );
        assert_eq!(guild["channels"][0]["position"], 3);
        assert_eq!(guild["roles"][1]["permissions"], "2048");
        assert_eq!(guild["roles"][1]["tags"]["bot_id"], "9090");
        assert_eq!(
            guild["channels"][0]["permission_overwrites"][0]["allow"],
            "2048"
        );
        let thread = place(&guild, &guild["threads"][0]).unwrap();
        assert!(thread.public);
        assert_eq!((thread.parent_id, thread.category_id), (Some(10), Some(9)));
        assert!(!place(&guild, &guild["channels"][1]).unwrap().public);
        let info = channel_info(&guild, &guild["channels"][0], &bot, None);
        assert_eq!(info.bot_name, "小助手");
        assert_eq!(info.emojis, ["hi"]);
        assert_eq!(info.stickers, ["晴天"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_guild_create_is_reduced_and_failed_delivery_preserves_session() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut session = Session::default();
        let payload = json!({"id":"1","members":[{"user":{"id":"22"}}],"member":{"permissions":"32"},"mentions":[{"id":"42"}]});
        for (kind, seq) in [
            ("GUILD_CREATE", 1),
            ("MESSAGE_CREATE", 2),
            ("INTERACTION_CREATE", 3),
        ] {
            assert!(
                dispatch(json!({"t":kind,"s":seq,"d":payload}), &mut session, &tx)
                    .await
                    .is_ok()
            );
            let event = rx.try_recv().unwrap();
            if kind == "GUILD_CREATE" {
                assert_eq!(event.data["members"], json!([]));
            } else {
                assert_eq!(event.data, payload);
            }
        }
        drop(rx);
        assert!(
            dispatch(
                json!({"t":"READY","s":4,"d":{"user":{"id":"22"}}}),
                &mut session,
                &tx
            )
            .await
            .is_err()
        );
        assert_eq!(session.sequence, Some(3));
        assert!(session.bot.is_none());
    }

    /// 续上旧会话的那条通知漏掉了，就会一直当作还没连上，谁叫都不回。
    #[tokio::test(flavor = "current_thread")]
    async fn a_resumed_session_is_announced_even_with_an_old_number() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut session = Session {
            sequence: Some(9),
            ..Default::default()
        };
        for (kind, seq) in [("MESSAGE_CREATE", 9), ("RESUMED", 9), ("RESUMED", 4)] {
            let packet = json!({"t":kind,"s":seq,"d":{}});
            assert!(dispatch(packet, &mut session, &tx).await.is_ok());
        }
        assert_eq!(rx.try_recv().unwrap().kind, "RESUMED");
        assert_eq!(rx.try_recv().unwrap().kind, "RESUMED");
        assert!(rx.try_recv().is_err());
        assert_eq!(session.sequence, Some(9));
    }

    /// 心跳没有回应，和 Discord 叫它重连不是一回事：别的连接多半也断了。
    #[tokio::test(flavor = "current_thread")]
    async fn a_heartbeat_without_an_answer_means_the_network_is_gone() {
        let (a, b) = tokio::io::duplex(65536);
        let mut mock = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
        let client = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        let hello = r#"{"op":10,"d":{"heartbeat_interval":100}}"#;
        mock.send(Message::text(hello)).await.unwrap();
        let (tx, _rx) = mpsc::channel(3);
        let (mut state, mut voice) = (Session::default(), mpsc::channel(1).1);
        let result = connection(client, "test", &mut state, &tx, &mut voice).await;
        assert!(matches!(result, Err(Exit::Silent)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handshake_dispatch_replay_and_resume_over_real_frames() {
        let (a, b) = tokio::io::duplex(65536);
        let mut mock = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
        let client = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        let (tx, mut rx) = mpsc::channel(3);
        let mut state = Session::default();
        let server = async {
            mock.send(Message::text(
                r#"{"op":10,"d":{"heartbeat_interval":10000}}"#,
            ))
            .await
            .unwrap();
            let v: Value =
                serde_json::from_str(&mock.next().await.unwrap().unwrap().into_text().unwrap())
                    .unwrap();
            assert_eq!(v["op"], 2);
            let intents = v["d"]["intents"].as_u64().unwrap();
            assert_eq!(intents & (1 << 1), 0);
            // 服务器里和私信里的反应都要收得到。
            assert_eq!(intents >> 10 & 0b1001, 0b1001);
            for s in [
                r#"{"op":0,"t":"READY","s":1,"d":{"session_id":"fake","resume_gateway_url":"wss://gateway-us.discord.gg/"}}"#,
                r#"{"op":0,"t":"MESSAGE_CREATE","s":2,"d":{}}"#,
                r#"{"op":0,"t":"MESSAGE_CREATE","s":2,"d":{}}"#,
                r#"{"op":1}"#,
                r#"{"op":7}"#,
            ] {
                mock.send(Message::text(s)).await.unwrap();
            }
            let beat = mock.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&beat.into_text().unwrap()).unwrap()["op"],
                1
            );
        };
        let mut voice = mpsc::channel(1).1;
        let (result, ()) = tokio::join!(
            connection(client, "test", &mut state, &tx, &mut voice),
            server
        );
        assert!(matches!(result, Err(Exit::Reconnect)));
        assert_eq!(rx.try_recv().unwrap().kind, "READY");
        assert_eq!(rx.try_recv().unwrap().kind, "MESSAGE_CREATE");
        assert!(rx.try_recv().is_err());
        assert_eq!(state.auth("test")["d"]["seq"], 2);
        assert_eq!(state.auth("test")["op"], 6);
        assert_eq!(
            state.url(),
            "wss://gateway-us.discord.gg/?v=10&encoding=json"
        );
        state.resume_url = Some("wss://discord.gg.example.org".into());
        assert_eq!(state.url(), "wss://gateway.discord.gg/?v=10&encoding=json");
    }
}
