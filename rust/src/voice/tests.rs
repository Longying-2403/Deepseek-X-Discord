use super::*;

fn ask(user: u64, op: MusicOp) -> Ask {
    Ask {
        user,
        name: "阿明".into(),
        said: String::new(),
        op,
    }
}
fn sent(rx: &mut mpsc::Receiver<Value>) -> Vec<Value> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

struct Rig {
    voice: Voice,
    worker: mpsc::Receiver<Value>,
    gateway: mpsc::Receiver<VoiceState>,
    _events: mpsc::Receiver<Event>,
}
/// 甲服（1）里 7 在客厅（10），9 是客厅里的别的 bot。
fn rig() -> Rig {
    let (worker, worker_rx) = mpsc::channel(64);
    let (gateway, gateway_rx) = mpsc::channel(16);
    let (events, events_rx) = mpsc::channel(16);
    let voice = Voice::attached(42, worker, gateway, events);
    voice.observe(
        "GUILD_CREATE",
        &json!({"id":"1","voice_states":[
            {"user_id":"7","channel_id":"10"},{"user_id":"9","channel_id":"10","bot":true}]}),
        0.,
    );
    voice.set_places(
        1,
        vec![
            Place {
                id: 10,
                name: "客厅".into(),
                ..Default::default()
            },
            Place {
                id: 11,
                name: "小房间".into(),
                limit: 1,
                ..Default::default()
            },
            Place {
                id: 12,
                name: "密室".into(),
                problem: Some("我没有进「密室」的权限".into()),
                ..Default::default()
            },
        ],
    );
    Rig {
        voice,
        worker: worker_rx,
        gateway: gateway_rx,
        _events: events_rx,
    }
}
fn moved(user: u64, channel: Option<u64>) -> Value {
    json!({"guild_id":"1","user_id":user.to_string(),"channel_id":channel.map(|c| c.to_string()),
        "session_id":"会话","member":{"nick":"不该传出去","user":{"bot":false}}})
}

#[test]
fn the_helper_learns_who_is_where_but_nothing_else_about_them() {
    let mut r = rig();
    let first = sent(&mut r.worker);
    assert_eq!(first[0]["op"], "people");
    assert_eq!(first[0]["people"].as_array().unwrap().len(), 2);
    assert_eq!(first[2]["op"], "places");
    assert_eq!(first[2]["names"].as_array().unwrap().len(), 3);
    // 只有权限变了、名字没变：不用再告诉它。
    let place = Place {
        id: 10,
        name: "客厅".into(),
        problem: Some("没权限".into()),
        ..Default::default()
    };
    r.voice.set_places(1, vec![place]);
    assert!(sent(&mut r.worker).is_empty());
    r.voice
        .observe("VOICE_STATE_UPDATE", &moved(8, Some(11)), 1.);
    r.voice
        .observe("VOICE_STATE_UPDATE", &moved(42, Some(10)), 1.);
    assert!(r.voice.active() && r.voice.listens_with(1, 7) && !r.voice.listens_with(1, 8));
    let msgs = sent(&mut r.worker);
    assert_eq!(
        msgs[0],
        json!({"op":"person","guild_id":1,"user_id":8,"channel_id":11,"bot":false})
    );
    assert_eq!(msgs[1]["op"], "state");
    assert_eq!(msgs[1]["data"]["session_id"], "会话");
    assert!(!json!(msgs).to_string().contains("不该传出去"));
    // 服务器暂时故障不算退出，歌接着放。真的退出才离开。
    r.voice
        .observe("GUILD_DELETE", &json!({"id":"1","unavailable":true}), 2.);
    assert!(r.voice.active() && sent(&mut r.worker).is_empty());
    r.voice.observe("VOICE_STATE_UPDATE", &moved(42, None), 2.);
    assert!(!r.voice.active());
    // 别的服务器的语音事件不理。
    let other = json!({"guild_id":"5","user_id":"7","channel_id":"10"});
    sent(&mut r.worker);
    r.voice.observe("VOICE_STATE_UPDATE", &other, 3.);
    assert!(sent(&mut r.worker).is_empty() && !r.voice.enabled(5));
}

#[tokio::test(flavor = "current_thread")]
async fn a_round_is_sent_as_one_request_with_merged_removals_and_channel_facts() {
    let mut r = rig();
    for (user, channel) in [(8, 11), (6, 11), (5, 12)] {
        r.voice
            .observe("VOICE_STATE_UPDATE", &moved(user, Some(channel)), 1.);
    }
    sent(&mut r.worker);
    let link = Ask {
        said: "放这个 https://b23.tv/abc".into(),
        ..ask(7, MusicOp::Play("https://b23.tv/abd".into()))
    };
    let plain = Ask {
        said: "放首晴天".into(),
        ..ask(8, MusicOp::Play("晴天".into()))
    };
    let asks = [
        link,
        ask(7, MusicOp::Remove(Removal::Index(2))),
        ask(7, MusicOp::Remove(Removal::Query("稻香".into()))),
        ask(8, MusicOp::Remove(Removal::Latest)),
        plain,
        ask(5, MusicOp::Play("七里香".into())),
    ];
    let work = r.voice.request(1, 100, &asks, true);
    let msg = sent(&mut r.worker).pop().unwrap();
    assert_eq!(
        (&msg["op"], &msg["round"]),
        (&json!("request"), &json!(true))
    );
    let items = msg["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["said"], "放这个 https://b23.tv/abc");
    assert_eq!(items[0]["voice"]["name"], "客厅");
    assert!(items[0]["voice"]["problem"].is_null());
    assert_eq!(items[1]["targets"], json!(["2", "稻香"]));
    assert_eq!(items[2]["targets"], json!([""]));
    // 没有链接的话不带原文。满员的、没权限的写明原因。
    assert!(items[3].get("said").is_none());
    assert_eq!(items[3]["voice"]["problem"], "「小房间」满员了，我进不去");
    assert_eq!(items[4]["voice"]["problem"], "我没有进「密室」的权限");

    let done = json!({"op":"done","key":msg["key"],"texts":["甲","乙"],"queued":3});
    r.voice.observe("VOICE_WORKER", &done, 2.);
    assert_eq!(work.await, (vec!["甲".to_owned(), "乙".into()], 3));
}

#[tokio::test(flavor = "current_thread")]
async fn a_dead_helper_answers_everyone_leaves_voice_and_is_started_again_later() {
    let mut r = rig();
    r.voice
        .observe("VOICE_STATE_UPDATE", &moved(42, Some(10)), 1.);
    let playing = json!({"op":"status","guild_id":1,"text":"语音频道「客厅」正在放：《晴天》"});
    r.voice.observe("VOICE_WORKER", &playing, 1.);
    assert!(r.voice.status(1).unwrap().contains("晴天"));
    let work = r.voice.request(1, 100, &[ask(7, MusicOp::Skip)], false);
    r.voice.observe("VOICE_WORKER_EXIT", &Value::Null, 10.);
    assert_eq!(work.await.0, [BROKEN]);
    assert!(r.voice.status(1).is_none() && r.voice.failed());
    let left = r.gateway.try_recv().unwrap();
    assert_eq!((left.guild, left.channel), (1, None));
    let again = r.voice.request(1, 100, &[ask(7, MusicOp::Skip)], false);
    assert_eq!(again.await.0, [BROKEN]);

    assert!(r.voice.restart(12.).is_none(), "别马上重启");
    assert!(r.voice.restart(16.).is_some());
    assert!(r.voice.restart(16.).is_none(), "一次只启动一个");
    r.voice.restarted(Err("缺少 ffmpeg".into()), 17.);
    assert!(r.voice.restart(40.).is_none(), "越失败隔得越久");
    assert!(r.voice.restart(48.).is_some());
    let (tx, mut rx) = mpsc::channel(8);
    r.voice.restarted(Ok(tx), 50.);
    assert_eq!(sent(&mut rx)[0]["op"], "people");
    assert!(!r.voice.failed());
}

/// 真的启动一次辅助进程。装齐了就问一句、再关掉，缺东西就说清楚缺什么。没指定解释器时跳过。
#[tokio::test(flavor = "current_thread")]
async fn the_real_helper_answers_and_exits_or_says_what_is_missing() {
    if std::env::var_os("DSBOT_TEST_PYTHON").is_none() {
        return;
    }
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let cache = std::env::temp_dir().join(format!("dsbot-music-test-{}", std::process::id()));
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("上次剩下的.m4a"), "old").unwrap();
    let (events, mut rx) = mpsc::channel(16);
    match process::launch(42, &project, &cache, events).await {
        Err(why) => assert!(why.starts_with("缺少"), "{why}"),
        Ok(worker) => {
            assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
            let ask = json!({"op":"choices","guild_id":1,"key":7,"typed":""});
            worker.send(ask).await.unwrap();
            let reply = rx.recv().await.unwrap();
            assert_eq!(reply.kind, "VOICE_WORKER");
            assert_eq!(reply.data, json!({"op":"done","key":7,"choices":[]}));
            drop(worker);
            assert_eq!(rx.recv().await.unwrap().kind, "VOICE_WORKER_EXIT");
        }
    }
    let _ = std::fs::remove_dir_all(&cache);
}

#[tokio::test(flavor = "current_thread")]
async fn a_stuck_helper_is_replaced_only_after_it_has_exited() {
    let mut r = rig();
    // 一条都不读：塞满以后就不再给它发。
    for _ in 0..80 {
        r.voice
            .observe("VOICE_STATE_UPDATE", &moved(8, Some(11)), 1.);
    }
    assert!(r.voice.failed());
    assert!(r.voice.restart(500.).is_none(), "旧的还没退出");
    r.voice.observe("VOICE_WORKER_EXIT", &Value::Null, 500.);
    assert!(r.voice.restart(506.).is_some());
    r.voice.observe("GUILD_DELETE", &json!({"id":"1"}), 507.);
    assert!(!r.voice.enabled(1));
    assert!(r.gateway.try_recv().is_err());
}

#[test]
fn requests_from_the_helper_are_limited_to_known_guilds() {
    let mut r = rig();
    for guild in [1, 5] {
        for msg in [
            json!({"op":"gateway","guild_id":guild,"channel_id":10}),
            json!({"op":"search","guild_id":guild,"channel_id":100,"user_id":7,"key":3,"query":"周杰伦\n晴天"}),
        ] {
            r.voice.observe("VOICE_WORKER", &msg, 1.);
        }
    }
    let join = r.gateway.try_recv().unwrap();
    assert_eq!((join.guild, join.channel), (1, Some(10)));
    assert!(r.gateway.try_recv().is_err());
    let searches = r.voice.take_searches();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].query, "周杰伦 晴天");
    r.voice
        .found(3, Ok(vec![("https://x".into(), "标题".into())]));
    r.voice.found(3, Err("次数用完了".into()));
    let msgs = sent(&mut r.worker);
    let tail = &msgs[msgs.len() - 2..];
    assert_eq!(tail[0]["results"], json!([["https://x", "标题"]]));
    assert_eq!(tail[1]["refused"], "次数用完了");
    let say = json!({"op":"say","channel_id":100,"text":"🎵 现在放：《晴天》"});
    r.voice.observe("VOICE_WORKER", &say, 1.);
    assert_eq!(
        r.voice.take_notices(),
        [(100, "🎵 现在放：《晴天》".into())]
    );
}
