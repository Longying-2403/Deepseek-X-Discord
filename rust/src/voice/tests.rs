//! 只验证控制消息。以 mpsc 接收两端指令，不启动真实 Gateway、音频解码或子进程。
use super::*;
use tempfile::{TempDir, tempdir};

mod music_scope;

const SCOPE: Scope = Scope {
    application: 900,
    guild: 1,
    channel: 20,
    text: 10,
};

#[tokio::test]
async fn chat_music_uses_only_current_callers_voice_and_local_library()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        config::AppConfig,
        engine::{Engine, Step, tools::Services},
        files::Parser,
        models::{ChannelInfo, Completion, IncomingMessage},
        net::HttpClient,
        store::Store,
    };
    let mut m = Mock::new(true);
    m.guild(2);
    let (db, cfg, parser, client) = (
        Store::in_memory()?,
        AppConfig::default(),
        Parser::default(),
        HttpClient::new()?,
    );
    let svc = Services::new(&client, &cfg, &parser, "dummy", None).with_voice(m.voice.clone());
    let mut e = Engine::new(&db, &cfg, None)?.with_tools(&svc);
    let now = 1_791_374_400.;
    e.handle_message(
        IncomingMessage {
            message_id: 1,
            author_id: 7,
            channel_id: 10,
            guild_id: 1,
            author_name: "测试成员".into(),
            mentions_bot: true,
            text: "帮我点样例甲".into(),
            ..Default::default()
        },
        now,
    )?;
    let Step::Request(ask) = e.start(10, &ChannelInfo::default(), now)? else {
        panic!("应请求模型")
    };
    let prompt = serde_json::to_value(ask.payload())?["messages"].to_string();
    assert!(prompt.contains("仅限本地曲库") && !prompt.contains("只能放 B站的视频"));
    let reply = Completion {
        content: json!({"actions":[{"type":"music","op":"play","query":"样例甲","to":1}]})
            .to_string(),
        ..Default::default()
    };
    let Step::Tools(task) = e.finish(ask, Ok(reply), now + 1.)? else {
        panic!("应交给队列")
    };
    let prepared = task.run(&svc, || now + 2.).await?;
    let Step::Request(follow) = e.finish_tools(prepared, now + 3.)? else {
        panic!("应向模型返回工具结果")
    };
    let messages = serde_json::to_value(follow.payload())?["messages"].take();
    assert!(
        messages.as_array().unwrap().last().unwrap()["content"]
            .to_string()
            .contains("（点歌：")
    );
    assert_eq!(m.receive("join")["channel_id"], 20);
    assert!(m.worker.try_recv().is_err());
    Ok(())
}

struct Mock {
    voice: Voice,
    worker: mpsc::Receiver<Value>,
    gateway: mpsc::Receiver<VoiceState>,
    _root: TempDir,
}
impl Mock {
    fn new(tracks: bool) -> Self {
        let root = tempdir().unwrap();
        if tracks {
            for name in ["样例甲.flac", "样例乙.ogg"] {
                std::fs::write(root.path().join(name), []).unwrap();
            }
        }
        let (a, worker) = mpsc::channel(64);
        let (b, gateway) = mpsc::channel(32);
        let voice = Voice::new(SCOPE, a, b, Player::new(root.path()));
        voice.observe("READY", &json!({"user":{"id":"900"}}), 0.);
        Self {
            voice,
            worker,
            gateway,
            _root: root,
        }
    }
    fn guild(&self, kind: u8) {
        self.voice.observe("GUILD_CREATE",&json!({
            "id":"1","channels":[{"id":"10","type":0},{"id":"20","type":kind},{"id":"21","type":2}],
            "voice_states":[{"channel_id":"20","user_id":"7"},{"channel_id":"20","user_id":"8","bot":true},{"channel_id":"21","user_id":"9"}]
        }),1.);
    }
    fn receive(&mut self, op: &str) -> Value {
        let msg = self.worker.try_recv().expect("语音端应有控制指令");
        assert_eq!(msg["op"], op);
        assert_eq!(msg["guild_id"], 1);
        msg
    }
    fn join(&mut self) {
        assert_eq!(self.receive("join")["channel_id"], 20);
        self.voice.observe(
            "VOICE_WORKER",
            &json!({"guild_id":1,"op":"gateway","channel_id":20}),
            2.,
        );
        assert_eq!(
            self.gateway.try_recv().unwrap(),
            VoiceState {
                guild: 1,
                channel: Some(20)
            }
        );
        self.voice.observe(
            "VOICE_STATE_UPDATE",
            &json!({
                "guild_id":"1","channel_id":"20","session_id":"own-session","user_id":"900",
                "member":{"nick":"不需要的字段"},"token":"unrelated"
            }),
            2.,
        );
        assert_eq!(
            self.receive("state")["data"],
            json!({"guild_id":"1","channel_id":"20","session_id":"own-session","user_id":"900"})
        );
        self.voice.observe(
            "VOICE_SERVER_UPDATE",
            &json!({
                "guild_id":"1","token":"test","endpoint":"example.invalid","secret":"ignored"
            }),
            2.,
        );
        assert_eq!(
            self.receive("server")["data"],
            json!({"guild_id":"1","token":"test","endpoint":"example.invalid"})
        );
        self.voice.observe(
            "VOICE_WORKER",
            &json!({"guild_id":1,"op":"connected","channel_id":20}),
            3.,
        );
        assert!(self.voice.connected());
    }
    fn play(&mut self) -> u64 {
        self.guild(2);
        self.voice
            .request(1, 10, 7, &[MusicOp::Play("样例甲".into())], 2.);
        self.join();
        let msg = self.receive("play");
        assert_eq!(msg["path"], "样例甲.flac");
        msg["id"].as_u64().unwrap()
    }
    fn quiet(&self) {
        assert!(self.gateway.is_empty() && self.worker.is_empty());
    }
}

#[test]
fn silent_probe_is_limited_to_a_valid_voice_channel_and_one_bot() {
    let mut mock = Mock::new(false);
    assert!(mock.voice.probe().is_err());
    mock.guild(13);
    assert!(mock.voice.probe().is_err());
    mock.voice.observe("DISCONNECTED", &Value::Null, 1.);
    mock.voice.observe("RESUMED", &Value::Null, 1.);
    assert!(mock.voice.probe().is_err());
    mock.guild(2);
    assert!(!mock.voice.enabled(1, 10));
    mock.voice.probe().unwrap();
    mock.join();
    mock.quiet();
    mock.voice.leave();
    mock.receive("leave");
    mock.voice.observe(
        "VOICE_WORKER",
        &json!({"op":"gateway","guild_id":"1","channel_id":null}),
        4.,
    );
    assert_eq!(
        mock.gateway.try_recv().unwrap(),
        VoiceState {
            guild: 1,
            channel: None
        }
    );
    mock.voice.observe(
        "VOICE_STATE_UPDATE",
        &json!({"guild_id":"1","user_id":"900","channel_id":null}),
        5.,
    );
    mock.receive("state");
    assert!(!mock.voice.active() && !mock.voice.connected());
    mock.quiet();
    let wrong = Mock::new(false);
    wrong
        .voice
        .observe("READY", &json!({"user":{"id":"901"}}), 3.);
    wrong.guild(2);
    assert!(wrong.voice.failed() && wrong.voice.probe().is_err());
    wrong.quiet();
}

#[test]
fn refuses_foreign_guild_rooms_third_party_sessions_and_unrelated_tokens() {
    let mut m = Mock::new(true);
    m.guild(2);
    assert!(m.voice.probe().is_err());
    assert!(m.voice.enabled(1, 10));
    assert!(!m.voice.enabled(1, 11) && !m.voice.enabled(2, 10));
    for (g, c, u) in [(1, 11, 7), (2, 10, 7), (1, 10, 8), (1, 10, 9), (1, 10, 77)] {
        m.voice
            .request(g, c, u, &[MusicOp::Play("样例甲".into())], 2.);
    }
    m.voice.observe(
        "VOICE_SERVER_UPDATE",
        &json!({"guild_id":"1","token":"unsolicited"}),
        2.,
    );
    m.quiet();
    m.play();
    for (kind, msg) in [
        (
            "VOICE_SERVER_UPDATE",
            json!({"guild_id":"2","token":"other-server"}),
        ),
        (
            "VOICE_STATE_UPDATE",
            json!({"guild_id":"2","user_id":"900","channel_id":"20","session_id":"foreign"}),
        ),
        (
            "VOICE_STATE_UPDATE",
            json!({"guild_id":"1","user_id":"11","channel_id":"20","session_id":"third-party"}),
        ),
        (
            "VOICE_WORKER",
            json!({"op":"gateway","guild_id":"1","channel_id":"21"}),
        ),
        (
            "VOICE_WORKER",
            json!({"op":"gateway","guild_id":"2","channel_id":"20"}),
        ),
        (
            "VOICE_WORKER",
            json!({"op":"gateway","guild_id":"1","channel_id":"malformed"}),
        ),
    ] {
        m.voice.observe(kind, &msg, 3.)
    }
    m.quiet();
    m.voice.observe(
        "VOICE_STATE_UPDATE",
        &json!({"guild_id":"1","user_id":"900","channel_id":"21","session_id":"moved"}),
        4.,
    );
    m.receive("leave");
    assert_eq!(
        m.gateway.try_recv().unwrap(),
        VoiceState {
            guild: 1,
            channel: None
        }
    );
    assert!(m.voice.status(1).is_none());
    m.quiet();
}

#[test]
fn slash_and_chat_share_a_queue_and_stale_callbacks_are_inert() {
    let mut m = Mock::new(true);
    let first = m.play();
    let slash = |path: &str, q: &str, kind: u64| Interaction {
        id: 801,
        kind,
        user: 7,
        guild: Some(1),
        channel: 10,
        display_name: "小林".into(),
        command: "ds-music".into(),
        path: path.into(),
        options: json!({"歌":q}),
        focus: None,
        custom_id: String::new(),
    };
    let reply = m.voice.slash(&slash("播放", "样例乙", 2), 4.);
    assert_eq!(reply["data"]["flags"], 64);
    let choices = m.voice.slash(&slash("删除", "乙", 4), 4.);
    assert_eq!(choices["type"], 8);
    let token = choices["data"]["choices"][0]["value"].as_str().unwrap();
    assert!(token.starts_with("id:"));
    assert!(
        m.voice
            .request(1, 10, 7, &[MusicOp::Queue], 4.)
            .contains("样例乙")
    );
    m.voice.request(1, 10, 7, &[MusicOp::Pause], 5.);
    m.receive("pause");
    m.voice.slash(&slash("继续", "", 2), 5.);
    m.receive("resume");
    m.voice.slash(&slash("切歌", "", 2), 5.);
    m.receive("stop");
    let next = m.receive("play");
    assert_eq!(next["path"], "样例乙.ogg");
    m.voice.observe(
        "VOICE_WORKER",
        &json!({"op":"ended","id":first,"guild_id":1,"ok":true}),
        6.,
    );
    assert!(m.voice.status(1).unwrap().contains("样例乙"));
    m.quiet();
    m.voice.slash(&slash("删除", token, 2), 7.);
    m.receive("stop");
    assert!(m.voice.status(1).is_none());
    assert!(m.voice.tick(308.).is_empty());
    m.receive("leave");
    m.quiet();
}

#[test]
fn voice_reconnect_retains_queue_and_abandoned_room_leaves_once() {
    let mut m = Mock::new(true);
    let old = m.play();
    m.voice.observe(
        "VOICE_WORKER",
        &json!({"op":"reconnecting","guild_id":1}),
        5.,
    );
    m.receive("stop");
    assert!(!m.voice.connected());
    m.voice.observe(
        "VOICE_WORKER",
        &json!({"op":"connected","guild_id":1,"channel_id":20}),
        6.,
    );
    let resumed = m.receive("play");
    assert_ne!(resumed["id"], old);
    m.voice.observe(
        "VOICE_WORKER",
        &json!({"op":"ended","guild_id":1,"id":old,"ok":false}),
        7.,
    );
    m.voice.observe(
        "VOICE_STATE_UPDATE",
        &json!({"guild_id":"1","user_id":"7","channel_id":null}),
        8.,
    );
    m.voice.request(1, 10, 7, &[MusicOp::Stop], 8.);
    assert!(m.voice.tick(8.).is_empty() && m.voice.tick(127.).is_empty());
    m.quiet();
    let notices = m.voice.tick(128.);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].0, 10);
    m.receive("stop");
    m.receive("leave");
    assert!(m.voice.tick(129.).is_empty());
    m.quiet();
}

#[test]
fn gateway_outage_blocks_commands_until_resume_and_invalidates_changed_channels() {
    let mut m = Mock::new(true);
    let id = m.play();
    m.voice.observe("DISCONNECTED", &Value::Null, 4.);
    m.receive("stop");
    assert!(!m.voice.enabled(1, 10) && !m.voice.connected());
    m.voice.observe(
        "VOICE_WORKER",
        &json!({"op":"connected","guild_id":"1","channel_id":"20"}),
        5.,
    );
    m.voice
        .request(1, 10, 7, &[MusicOp::Play("样例乙".into())], 5.);
    m.quiet();
    m.voice.observe("RESUMED", &Value::Null, 6.);
    assert!(m.voice.connected());
    let restarted = m.receive("play");
    assert_ne!(restarted["id"], id);
    assert_eq!(restarted["path"], "样例甲.flac");
    m.voice.observe(
        "CHANNEL_UPDATE",
        &json!({"guild_id":"1","id":"20","type":13}),
        7.,
    );
    m.receive("leave");
    assert!(!m.voice.enabled(1, 10) && !m.voice.connected());
    m.voice.observe("DISCONNECTED", &Value::Null, 8.);
    m.voice.observe("RESUMED", &Value::Null, 9.);
    assert!(!m.voice.enabled(1, 10));
    m.quiet();
}

#[test]
fn worker_failure_drops_queue_and_requests_disconnect_without_retry() {
    let mut m = Mock::new(true);
    m.play();
    m.voice.observe("VOICE_WORKER_EXIT", &Value::Null, 10.);
    assert!(m.voice.failed());
    assert!(!m.voice.enabled(1, 10));
    assert!(m.voice.status(1).is_none());
    assert_eq!(
        m.gateway.try_recv().unwrap(),
        VoiceState {
            guild: 1,
            channel: None
        }
    );
    assert_eq!(m.voice.tick(11.).len(), 1);
    m.voice.observe("VOICE_WORKER_EXIT", &Value::Null, 12.);
    assert!(m.voice.tick(13.).is_empty());
    for user_id in [7, SCOPE.application] {
        m.voice.observe(
            "VOICE_STATE_UPDATE",
            &json!({"guild_id":1,"user_id":user_id,"channel_id":null}),
            14.,
        );
        assert_eq!(m.voice.active(), user_id != SCOPE.application);
    }
    m.quiet();
}
