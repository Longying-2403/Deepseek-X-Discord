use dsbot::{
    actions::{Action, parse_actions},
    config::AppConfig,
    engine::proactive::{Mode, Policy, Schedule, parse_topics, wake_channels},
    models::IncomingMessage,
    render::{render_cards, render_dm_memory},
    settings::{Context, Scope, Settings},
    store::{Store, preferences::Reach, usage::UsageRecord},
};
use serde_json::json;

type Test = Result<(), Box<dyn std::error::Error>>;
const HOUR: f64 = 3600.;
const MIDNIGHT: f64 = 1_735_689_600.; // 2025-01-01 UTC
const NOW: f64 = MIDNIGHT + 10. * HOUR;
const CHANNEL: i64 = 10;

fn setup() -> rusqlite::Result<(Store, AppConfig, Settings)> {
    let mut cfg = AppConfig::default();
    cfg.bot.timezone = "UTC".into();
    let settings = Settings::new(&cfg.defaults);
    Ok((Store::in_memory()?, cfg, settings))
}

fn policy<'a>(
    db: &'a Store,
    cfg: &'a AppConfig,
    settings: &Settings,
    private: bool,
) -> rusqlite::Result<Policy<'a>> {
    let context = Context {
        guild_id: Some(1),
        channel_id: (!private).then_some(CHANNEL as u64),
        parent_id: (!private).then_some(9),
        category_id: None,
    };
    Policy::new(db, cfg, &settings.view(context), CHANNEL, private)
}

fn human(at: f64) -> IncomingMessage {
    IncomingMessage {
        channel_id: CHANNEL as u64,
        author_name: "甲".into(),
        text: "聊新游戏".into(),
        received_at: at,
        ..Default::default()
    }
}
fn reply() -> Vec<Action> {
    parse_actions(
        r#"{"actions":[{"type":"reply","messages":["新消息 https://example.org/test。"]}]}"#,
    )
    .0
}

fn reach(db: &Store, start: Option<i64>, end: Option<i64>) -> rusqlite::Result<()> {
    db.set_dm_home(11, 1, Some(CHANNEL))?;
    db.set_dm_reach(
        11,
        Some(&Reach {
            level: "high".into(),
            from_hour: start,
            until_hour: end,
        }),
    )
}

#[test]
fn ordinary_glances_need_recent_humans_and_a_lull() -> Test {
    let (db, cfg, mut settings) = setup()?;
    settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    let p = policy(&db, &cfg, &settings, false)?;
    let mut s = Schedule::default();
    assert_eq!(s.ready(&p, &[], NOW, 0.)?, None);
    assert_eq!(
        s.ready(
            &p,
            &[IncomingMessage {
                is_bot: true,
                ..human(NOW)
            }],
            NOW + 31.,
            0.
        )?,
        None
    );
    s.heard(&p, NOW, 0.)?;
    let pending = [human(NOW)];
    assert_eq!(s.ready(&p, &pending, NOW + 29., 0.)?, None);
    assert_eq!(s.ready(&p, &pending, NOW + 30., 0.)?, Some(Mode::Proactive));
    s.finish(&p, Mode::Proactive, &[], NOW + 30., 0.)?;
    assert_eq!(s.next_check_at, NOW + 330.);
    assert_eq!(s.ready(&p, &pending, NOW + 331., 1.)?, None);
    assert_eq!(s.next_check_at, NOW + 331. + 8. * 60.);
    assert_eq!(s.ready(&p, &[], NOW + 2000., 0.)?, None);
    let mut busy = Schedule::default();
    for i in 0..=18 {
        let at = NOW + 10. * i as f64;
        busy.heard(&p, at, 0.)?;
        assert_eq!(
            busy.ready(&p, &[human(at)], at, 0.)?,
            (i == 18).then_some(Mode::Proactive)
        );
    }
    Ok(())
}

#[test]
fn following_waits_then_resets_on_reaction_and_stops_after_three_passes() -> Test {
    let (db, cfg, mut settings) = setup()?;
    settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    let p = policy(&db, &cfg, &settings, false)?;
    let mut s = Schedule::default();
    s.finish(&p, Mode::Mention, &reply(), NOW, 1.)?;
    assert!(s.following);
    assert_eq!(s.gap_until, NOW + 45.);
    s.heard(&p, NOW + 44., 0.)?;
    let pending = [human(NOW + 44.)];
    assert_eq!(s.ready(&p, &pending, NOW + 48., 0.)?, None);
    assert_eq!(s.ready(&p, &pending, NOW + 49., 0.)?, Some(Mode::Proactive));
    let react = [Action::React {
        to: Some(1),
        emoji: "👍".into(),
    }];
    for i in 0..6 {
        let at = NOW + 49. + 31. * i as f64;
        s.finish(
            &p,
            Mode::Proactive,
            if i == 2 { &react } else { &[] },
            at,
            0.,
        )?;
        assert_eq!(s.following, i < 5);
    }
    s.finish(&p, Mode::Mention, &reply(), NOW + 240., 0.)?;
    s.last_activity_at = NOW + 240.;
    assert_eq!(s.ready(&p, &[human(NOW + 240.)], NOW + 540., 0.)?, None);
    assert!(!s.following);
    Ok(())
}

#[test]
fn direct_channel_opt_in_only_and_shared_channels_never_bubble() -> Test {
    let (db, cfg, mut settings) = setup()?;
    for scope in [Scope::Guild(1), Scope::Channel(9)] {
        settings.set(scope, "bubble", &json!("high"))?;
        assert!(!policy(&db, &cfg, &settings, false)?.bubble_on());
    }
    settings.set(Scope::Channel(10), "bubble", &json!(true))?;
    let p = policy(&db, &cfg, &settings, false)?;
    let mut s = Schedule::default();
    assert_eq!(s.ready(&p, &[], NOW, 0.)?, None);
    assert_eq!(s.bubble_due_at, NOW + 4. * HOUR);
    db.link_channels((10, 1, "甲"), (11, 1, "乙"), NOW)?;
    assert_eq!(s.ready(&p, &[], s.bubble_due_at, 0.)?, None);
    assert!(!p.wants_news(1, NOW, 0.)?);
    settings.set(Scope::Channel(10), "enabled", &json!(false))?;
    assert!(!policy(&db, &cfg, &settings, false)?.bubble_on());
    Ok(())
}

#[test]
fn bubbles_count_only_speech_preserve_waiting_and_allow_followups() -> Test {
    let (db, cfg, mut settings) = setup()?;
    settings.set(Scope::Channel(10), "bubble", &json!("high"))?;
    let p = policy(&db, &cfg, &settings, false)?;
    let mut s = Schedule::default();
    s.heard(&p, NOW, 0.)?;
    assert_eq!(s.ready(&p, &[], NOW + 2. * HOUR, 0.)?, Some(Mode::Bubble));
    assert!(
        s.greeting(&p, None, NOW + 2. * HOUR)
            .contains("安静了 2 个小时")
    );
    s.finish(&p, Mode::Bubble, &[], NOW + 2. * HOUR, 0.)?;
    assert_eq!(db.bubble_state(CHANNEL)?.1, 0);
    assert_eq!(s.ready(&p, &[], NOW + 4. * HOUR, 0.)?, Some(Mode::Bubble));
    s.finish(&p, Mode::Bubble, &reply(), NOW + 4. * HOUR, 0.)?;
    assert!(s.following);
    assert_eq!(db.bubble_links(CHANNEL, 8)?, ["https://example.org/test"]);
    let mut restart = Schedule::default();
    assert_eq!(restart.ready(&p, &[], NOW + 5. * HOUR, 0.)?, None);
    assert_eq!(restart.ready(&p, &[], NOW + 7. * HOUR, 0.)?, None);
    assert!(
        restart
            .bubble_status(&p, NOW + 7. * HOUR, 0.)?
            .unwrap()
            .waiting
    );
    let at = NOW + 4. * HOUR + 60.;
    s.heard(&p, at, 0.)?;
    assert_eq!(
        s.ready(&p, &[human(at)], at + 5., 0.)?,
        Some(Mode::Proactive)
    );
    assert_eq!(db.bubble_state(CHANNEL)?.1, 0);
    Ok(())
}

#[test]
fn reach_needs_binding_open_dms_and_room_in_the_per_user_budget() -> Test {
    let (db, cfg, mut settings) = setup()?;
    settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    db.set_dm_reach(
        11,
        Some(&Reach {
            level: "mid".into(),
            from_hour: None,
            until_hour: None,
        }),
    )?;
    assert!(wake_channels(&db, &settings)?.is_empty());
    assert!(!policy(&db, &cfg, &settings, true)?.bubble_on());
    reach(&db, None, None)?;
    assert_eq!(wake_channels(&db, &settings)?, [10]);
    settings.set(Scope::Guild(1), "dm", &json!(false))?;
    assert!(!policy(&db, &cfg, &settings, true)?.bubble_on());
    settings.set(Scope::Guild(1), "dm", &json!(true))?;
    let p = policy(&db, &cfg, &settings, true)?;
    let mut s = Schedule::default();
    s.heard(&p, NOW, 0.)?;
    assert_eq!(s.ready(&p, &[human(NOW)], NOW + 40., 0.)?, None);
    db.record_usage(&UsageRecord {
        day: "2025-01-01",
        ts: NOW,
        kind: "mention",
        outcome: "reply",
        channel_id: 10,
        guild_id: 1,
        cost: 0.2,
        ..Default::default()
    })?;
    assert_eq!(s.ready(&p, &[], NOW + 2. * HOUR, 0.)?, None);
    assert_eq!(s.ready(&p, &[], NOW + 24. * HOUR, 0.)?, Some(Mode::Bubble));
    let greeting = s.greeting(&p, Some("甲{what}"), NOW + 2. * HOUR);
    assert!(greeting.contains("甲｛what｝」已经 2 个小时没找你了"));
    Ok(())
}

#[test]
fn overnight_window_caps_strikes_and_repeated_delivery_failures() -> Test {
    let (db, cfg, settings) = setup()?;
    reach(&db, Some(22), Some(2))?;
    let p = policy(&db, &cfg, &settings, true)?;
    let mut s = Schedule::default();
    s.heard(&p, NOW, 0.)?;
    assert_eq!(s.ready(&p, &[], NOW + 3. * HOUR, 0.)?, None);
    assert_eq!(s.bubble_due_at, MIDNIGHT + 22. * HOUR);
    assert_eq!(
        s.ready(&p, &[], MIDNIGHT + 22. * HOUR, 0.)?,
        Some(Mode::Bubble)
    );
    assert_eq!(
        s.ready(&p, &[], MIDNIGHT + 25. * HOUR, 0.)?,
        Some(Mode::Bubble)
    );
    assert_eq!(s.ready(&p, &[], MIDNIGHT + 26. * HOUR, 0.)?, None);
    assert_eq!(s.bubble_due_at, MIDNIGHT + 46. * HOUR);
    reach(&db, None, None)?;
    let p = policy(&db, &cfg, &settings, true)?;
    let mut s = Schedule::default();
    s.heard(&p, NOW, 0.)?;
    for i in 1..=3 {
        let at = NOW + i as f64 * 1.5 * HOUR;
        assert_eq!(s.ready(&p, &[], at, 0.)?, Some(Mode::Bubble));
        s.finish(&p, Mode::Bubble, &reply(), at, 0.)?;
    }
    assert_eq!(s.ready(&p, &[], NOW + 7. * HOUR, 0.)?, None);
    assert_eq!(s.bubble_status(&p, NOW + 7. * HOUR, 1.)?.unwrap().limit, 5);
    s.heard(&p, NOW + 7. * HOUR, 0.)?;
    db.set_bubble_state(CHANNEL, NOW, 0, "2025-01-01", 5)?;
    assert_eq!(s.ready(&p, &[], NOW + 10. * HOUR, 0.)?, None);
    assert_eq!(s.bubble_status(&p, NOW + 24. * HOUR, 1.)?.unwrap().limit, 7);
    for i in 1..=2 {
        let at = NOW + 24. * HOUR + i as f64 * 2. * HOUR;
        assert_eq!(s.ready(&p, &[], at, 0.)?, Some(Mode::Bubble));
        s.finish(&p, Mode::Bubble, &reply(), at, 0.)?;
        s.sent(&p, Mode::Bubble, false)?;
    }
    assert!(db.dm_reach(11)?.is_none());
    Ok(())
}

#[test]
fn interest_scout_omits_cards_attachments_memory_and_foreign_messages() -> Test {
    let (db, cfg, settings) = setup()?;
    reach(&db, None, None)?;
    let p = policy(&db, &cfg, &settings, true)?;
    let mut s = Schedule::default();
    for _ in 0..4 {
        s.heard(&p, NOW, 0.)?;
    }
    assert!(!s.scout_ready(&p, NOW + 599.)?);
    assert!(s.scout_ready(&p, NOW + 600.)?);
    let mut conv = db.load_conversation(10, 1)?;
    let mut lines = render_cards(&[("某某".into(), Some("不透露1".into()))]);
    lines.extend(render_dm_memory("甲", &["不透露2".into()]));
    lines.extend(["#1 甲：公开发言", "<<<", "不透露3", ">>>"].map(String::from));
    db.append_round(&mut conv, json!(lines.join("\n")), "{}", &[], NOW, None)?;
    let other = IncomingMessage {
        channel_id: 11,
        text: "不透露4".into(),
        ..human(NOW)
    };
    let messages = s
        .scout_prompt(&p, &conv, "小D", &[other, human(NOW)], NOW + 601.)?
        .unwrap();
    let system = messages[0].content.as_str().unwrap();
    let input = messages[1].content.as_str().unwrap();
    assert!(system.contains("这是它和一个人的私信"));
    assert!(input.contains("公开发言") && input.contains("聊新游戏"));
    assert!(!input.contains("不透露"));
    assert!(!s.scout_ready(&p, NOW + HOUR)?);
    Ok(())
}

#[test]
fn repeated_delivery_failures_cool_both_automatic_modes_and_defer_avoids_tick_retries() -> Test {
    let (db, cfg, mut settings) = setup()?;
    settings.set(Scope::Guild(1), "proactive", &json!(true))?;
    settings.set(Scope::Channel(10), "bubble", &json!("high"))?;
    let p = policy(&db, &cfg, &settings, false)?;
    let mut s = Schedule::default();
    for i in 0..3 {
        s.finish(&p, Mode::Mention, &reply(), NOW + i as f64, 0.)?;
        s.sent(&p, Mode::Mention, false)?;
    }
    s.heard(&p, NOW + 200., 0.)?;
    assert_eq!(s.ready(&p, &[human(NOW + 200.)], NOW + 220., 0.)?, None);
    s.bubble_due_at = NOW + 100.;
    assert_eq!(s.ready(&p, &[], NOW + 220., 0.)?, None);
    assert_eq!(s.ready(&p, &[], NOW + 1802., 0.)?, Some(Mode::Bubble));
    s.defer(&p, Mode::Bubble, NOW + 1802., 0.);
    assert_eq!(s.ready(&p, &[], NOW + 1803., 0.)?, None);
    assert_eq!(s.bubble_due_at, NOW + 1802. + 2. * HOUR);
    Ok(())
}

#[test]
fn search_plans_strip_operators_respect_blocked_topics_and_freshness() -> Test {
    let (db, cfg, mut settings) = setup()?;
    settings.set(Scope::Channel(10), "bubble", &json!("mid"))?;
    let p = policy(&db, &cfg, &settings, false)?;
    let topics =
        r#"{"topics":["Straße","STRASSE","游戏   推荐 site:example.net after:2010", "F1","第四"]}"#;
    assert_eq!(parse_topics(topics), ["Straße", "游戏 推荐", "F1"]);
    assert!(parse_topics("invalid").is_empty());
    db.set_interest(CHANNEL, "F1", "blocked", NOW)?;
    p.note_topics(topics, NOW)?;
    assert!(p.wants_news(1, NOW, 0.)?);
    assert!(!p.wants_news(1, NOW, 0.8)?);
    let plan = p.plan_search(NOW, 0., 0.)?.unwrap();
    assert_eq!(plan.topic, "游戏 推荐");
    assert_eq!(
        plan.queries,
        [
            "游戏 推荐 site:x.com after:2024-12-29",
            "游戏 推荐 after:2024-12-29"
        ]
    );
    assert_eq!(
        p.plan_search(NOW, 0., 1.)?.unwrap().queries,
        ["Straße after:2024-12-29"]
    );
    assert!(p.plan_search(NOW + 86400., 0., 0.)?.is_none());
    let s = Schedule::default();
    assert_eq!(
        s.with_search(&p, None, NOW, "游戏", "")?,
        s.greeting(&p, None, NOW)
    );
    assert!(
        s.with_search(&p, None, NOW, "游戏", "候选")?
            .starts_with("候选\n（冒泡")
    );
    settings.set(Scope::Guild(1), "web_search", &json!(false))?;
    let p = policy(&db, &cfg, &settings, false)?;
    assert!(!p.wants_news(1, NOW, 0.)?);
    assert!(p.plan_search(NOW + 3. * 86400., 0., 0.)?.is_none());
    Ok(())
}
