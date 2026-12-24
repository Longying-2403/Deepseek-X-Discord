use dsbot::{
    actions::{Action, Target, dump_actions},
    config::{AppConfig, EngineConfig},
    engine::{
        Engine, Outgoing, Step,
        memory::{self, Env, MemoryRound, Shown, apply_dm_ops, copies_card, screen_texts},
    },
    memory::MemoryOp,
    models::{ChannelInfo, Completion, IncomingMessage},
    prompts::SystemPrompt,
    settings::{Context, Settings},
    store::{CardStore, MemoryStore, Store, cards::SHARED},
};
use serde_json::json;
use std::collections::BTreeMap;

type Test = Result<(), Box<dyn std::error::Error>>;
const T: f64 = 1_791_374_400.;
const ORIGINAL: &str = "喜欢在夏夜的湖边弹一首古老的民谣再静静地看着星光";
fn msg(id: u64, author: u64, called: bool) -> (i32, IncomingMessage) {
    (
        id as i32,
        IncomingMessage {
            guild_id: 1,
            channel_id: 100,
            message_id: id,
            author_id: author,
            text: "请记住".into(),
            author_name: format!("群友{author}"),
            trigger: called,
            mentions_bot: called,
            received_at: T,
            ..Default::default()
        },
    )
}
fn add(s: &str, sensitive: Option<bool>) -> MemoryOp {
    MemoryOp::Add {
        text: s.into(),
        sensitive,
    }
}
fn flag(no: i32, sensitive: bool) -> MemoryOp {
    MemoryOp::Edit {
        no,
        text: None,
        sensitive: Some(sensitive),
    }
}
fn speech(s: &str) -> Action {
    Action::Reply {
        target: Target {
            to: Some(1),
            quote: false,
        },
        messages: vec![s.into()],
    }
}
struct Data {
    cfg: AppConfig,
    db: Store,
    cards: CardStore,
    mem: MemoryStore,
    guilds: BTreeMap<i64, String>,
}
impl Data {
    fn new() -> rusqlite::Result<Self> {
        Ok(Self {
            cfg: AppConfig::default(),
            db: Store::in_memory()?,
            cards: CardStore::in_memory()?,
            mem: MemoryStore::in_memory()?,
            guilds: BTreeMap::from([(2, "乙服".into())]),
        })
    }

    fn run<T>(&self, f: impl FnOnce(Env<'_>) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        let settings = Settings::with_store(&self.cfg.defaults, &self.db).unwrap();
        let view = settings.view(Context {
            guild_id: Some(1),
            channel_id: Some(100),
            ..Default::default()
        });
        f(Env {
            store: &self.db,
            cards: Some(&self.cards),
            memory: Some(&self.mem),
            cfg: &self.cfg,
            guild: 1,
            channel: 100,
            dm: None,
            view: &view,
            synced: false,
            foreign: false,
            guild_names: &self.guilds,
            now: T,
        })
    }
}

fn prepare(
    env: Env<'_>,
    shown: &Shown,
    numbered: &[(i32, IncomingMessage)],
) -> rusqlite::Result<(MemoryRound, SystemPrompt)> {
    let mut prompt = SystemPrompt::default();
    let info = ChannelInfo {
        dm_with: env.dm.map(|_| "私信名字".into()),
        dm_user: env.dm.map(|u| u as u64),
        ..Default::default()
    };
    let conv = env.store.load_conversation(env.channel, env.guild)?;
    let round = memory::prepare(env, shown, &conv, &info, numbered, &mut prompt)?;
    Ok((round, prompt))
}

#[test]
fn attach_only_current_and_public_versions_and_note_the_source() -> Test {
    let d = Data::new()?;
    d.cards.put(1, 11, "旧名", ORIGINAL, "chat", T)?;
    d.db.set_dm_home(11, 1, Some(200))?;
    d.mem.dm_add(11, "学吉他", false, "chat", T)?;
    d.mem.dm_add(11, "私事", true, "chat", T)?;
    let mut shown = Shown::default();
    d.run(|env| {
        let (r, p) = prepare(env, &shown, &[msg(1, 11, true)])?;
        assert_eq!(p.cards.unwrap(), ["旧名"]);
        assert!(r.cards.join("").contains(ORIGINAL));
        assert!(r.context.join("").contains("学吉他") && !r.context.join("").contains("私事"));
        let mut conv = d.db.load_conversation(100, 1)?;
        d.db.append_round(
            &mut conv,
            json!(format!("{}\n{}", r.context.join("\n"), r.cards.join("\n"))),
            &dump_actions(&[]),
            &[],
            T,
            None,
        )?;
        r.mark(&d.db, &mut shown, conv.turns[0].id)?;
        assert_eq!(
            d.db.dm_memory_turns(Some(11), None)?,
            [(conv.turns[0].id, 100, 11, "群友11".into())]
        );
        let (r, _) = prepare(env, &shown, &[msg(2, 11, true)])?;
        assert!(r.cards.is_empty() && r.context.is_empty());
        assert!(r.recited(&[speech(ORIGINAL)]));
        d.mem.dm_edit(11, 1, None, Some(true), "chat", T + 1.)?;
        assert!(!r.live(env)?);
        d.cards.delete(1, 11, T + 1.)?;
        let (r, _) = prepare(env, &shown, &[msg(3, 11, true)])?;
        assert!(r.cards.join("").contains("已") && !r.cards.join("").contains(ORIGINAL));
        assert!(!r.context.is_empty() && !r.context.join("").contains("学吉他"));
        assert!(r.recited(&[speech(ORIGINAL)]));
        Ok(())
    })?;
    Ok(())
}

#[test]
fn restart_tracks_preexisting_dm_attachments_without_a_new_mention() -> Test {
    let d = Data::new()?;
    d.db.set_dm_home(11, 1, Some(200))?;
    d.mem.dm_add(11, "喜欢泡茶", false, "chat", T)?;
    let mut conv = d.db.load_conversation(100, 1)?;
    d.db.append_round(&mut conv, json!("之前附过的内容"), "回复", &[], T, None)?;
    d.db.note_dm_memory(conv.turns[0].id, 100, 11, "甲")?;
    d.run(|env| {
        let (r, _) = prepare(env, &Shown::default(), &[msg(2, 12, true)])?;
        assert!(r.live(env)?);
        d.mem.dm_delete(11, 1)?;
        assert!(!r.live(env)?);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn group_and_shared_notes_are_isolated_from_foreign_sync_and_third_guilds() -> Test {
    let d = Data::new()?;
    d.db.join_group(1, -1, T)?;
    d.db.join_group(2, -1, T)?;
    d.db.set_dm_home(11, 2, Some(200))?;
    d.db.set_dm_home(12, 3, Some(201))?;
    d.mem.dm_add(11, "共同爱好", false, "chat", T)?;
    d.mem.dm_add(12, "其他服务器", false, "chat", T)?;
    d.mem.dm_share(11, 1, Some("小甲"))?;
    d.mem.dm_share(12, 1, Some("小乙"))?;
    d.mem.add(-1, "组内长期记忆", "chat", T, Some(2))?;
    d.cards.put(-1, 11, "小甲", "分别保存的卡", "chat", T)?;
    d.run(|env| {
        let (r, p) = prepare(
            env,
            &Shown::default(),
            &[msg(1, 11, true), msg(2, 12, true)],
        )?;
        assert_eq!(p.group.unwrap(), ["乙服"]);
        assert_eq!(p.memory_foreign, 1);
        assert_eq!(
            p.shared_notes,
            vec![("小甲".to_owned(), "共同爱好".to_owned())]
        );
        assert!(
            r.context.join("").contains("共同爱好") && !r.context.join("").contains("其他服务器")
        );
        let (sync, p) = prepare(
            Env {
                synced: true,
                foreign: true,
                ..env
            },
            &Shown::default(),
            &[msg(1, 11, true)],
        )?;
        assert!(sync.cards.is_empty() && sync.context.is_empty() && p.shared_notes.is_empty());
        let mut edits = vec![Action::Card {
            to: 1,
            text: "不可写".into(),
        }];
        assert!(sync.screen(&mut edits, &[1]) && edits.is_empty());
        let (unrelated, _) = prepare(env, &Shown::default(), &[msg(3, 15, true)])?;
        d.mem.dm_share(11, 1, None)?;
        assert!(!unrelated.live(env)?);
        let (group, _) = prepare(env, &Shown::default(), &[msg(4, 15, true)])?;
        d.db.join_group(1, -1, T + 1.)?;
        assert!(!group.live(env)?);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn shared_cards_list_local_names_and_only_count_nearby_users() -> Test {
    let d = Data::new()?;
    d.db.join_group(1, -1, T)?;
    d.db.join_group(2, -1, T)?;
    d.cards.set_shared(true, Ok, &Default::default(), T)?;
    for (uid, guild) in [(11, 1), (12, 2), (13, 3)] {
        d.cards.put(SHARED, uid, "全局名", "正文", "chat", T)?;
        d.cards
            .note_seen(SHARED, uid, guild, &format!("昵称{uid}"))?;
    }
    d.run(|env| {
        let (r, p) = prepare(
            Env {
                synced: true,
                foreign: true,
                ..env
            },
            &Shown::default(),
            &[msg(1, 11, true)],
        )?;
        assert_eq!(p.cards.unwrap(), ["昵称11"]);
        assert!(p.cards_shared);
        assert_eq!(p.cards_elsewhere, 1);
        assert!(r.cards.join("").contains("正文"));
        assert_eq!(d.cards.get(SHARED, 11)?.unwrap().name, "全局名");
        Ok(())
    })?;
    Ok(())
}

#[test]
fn newest_visible_memory_numbers_only_and_sensitive_dm_label() -> Test {
    let mut d = Data::new()?;
    d.cfg.engine.memory_prompt_chars = 3;
    d.cfg.engine.dm_memory_prompt_chars = 3;
    d.mem.add(1, "旧条目", "chat", T, Some(1))?;
    d.mem.add(1, "已更新过的条目", "chat", T + 1., Some(1))?;
    d.mem.dm_add(11, "旧私信", false, "chat", T)?;
    d.mem.dm_add(11, "新私信", true, "chat", T + 1.)?;
    d.run(|env| {
        let env = Env {
            dm: Some(11),
            ..env
        };
        let numbered = [msg(1, 11, true)];
        let (r, p) = prepare(env, &Shown::default(), &numbered)?;
        assert_eq!(p.memories.unwrap(), [(2, "已更新过的条目".into())]);
        assert_eq!(p.dm_memories.unwrap(), [(2, "新私信".into(), true)]);
        assert_eq!((p.memory_more, p.dm_memory_more), (1, 1));
        let mut actions = vec![
            Action::Memory(MemoryOp::Delete(1)),
            Action::Memory(MemoryOp::Delete(2)),
            Action::DmMemory(MemoryOp::Delete(1)),
        ];
        assert!(r.screen(&mut actions, &[1]));
        r.apply(env, &numbered, &mut actions, T + 2.)?;
        assert!(d.mem.get(1, 1)?.is_some() && d.mem.get(1, 2)?.is_none());
        assert!(d.mem.dm_get(11, 1)?.is_some());
        Ok(())
    })?;
    Ok(())
}

#[test]
fn batch_dm_operations_never_lower_sensitive_via_rewriting_or_untrusted_tools() -> Test {
    let cfg = EngineConfig::default();
    let db = MemoryStore::in_memory()?;
    let secret = "准备搬到台北市大安区";
    db.dm_add(11, secret, true, "chat", T)?;
    let newer = add("搬到台北市 大安区", Some(false));
    let result = apply_dm_ops(
        &db,
        &cfg,
        11,
        &[MemoryOp::Delete(1), newer, add("私信里提到的事", None)],
        "chat",
        T + 1.,
        true,
    )?;
    assert_eq!(result.done, [true, true, true]);
    assert!(
        result.secret
            && db.dm_get(11, 2)?.unwrap().sensitive
            && db.dm_get(11, 3)?.unwrap().sensitive
    );
    for (via, allow, changed) in [
        ("review", true, false),
        ("chat", false, false),
        ("chat", true, true),
    ] {
        let result = apply_dm_ops(&db, &cfg, 11, &[flag(2, false)], via, T + 2., allow)?;
        assert_eq!(result.done, [changed]);
    }
    db.dm_share(11, 2, Some("小甲"))?;
    let result = apply_dm_ops(&db, &cfg, 11, &[flag(2, true)], "chat", T + 3., true)?;
    assert!(result.secret && result.withdraw);
    assert!(db.dm_get(11, 2)?.unwrap().shared_as.is_none());
    Ok(())
}

#[test]
fn making_a_note_sensitive_protects_its_old_text_in_the_same_batch() -> Test {
    let d = Data::new()?;
    let secret = "周五去医院复查";
    d.mem.dm_add(11, secret, false, "chat", T - 1.)?;
    d.run(|env| {
        let env = Env {
            dm: Some(11),
            ..env
        };
        let numbered = [msg(1, 11, true)];
        let (round, _) = prepare(env, &Shown::default(), &numbered)?;
        let mut actions = vec![
            Action::Card {
                to: 1,
                text: secret.into(),
            },
            Action::Memory(add(secret, Some(false))),
            Action::DmMemory(flag(1, true)),
            Action::DmMemory(add("这周五去医院复查", Some(false))),
        ];
        assert!(round.screen(&mut actions, &[1]));
        assert!(actions.iter().all(|a| matches!(a, Action::DmMemory(_))));
        assert_eq!(round.apply(env, &numbered, &mut actions, T + 2.)?, [11]);
        assert!(d.mem.dm_entries(11)?.iter().all(|e| e.sensitive));
        Ok(())
    })?;
    Ok(())
}

#[test]
fn dm_write_failure_rolls_back_the_entire_batch_and_its_counter() -> Test {
    let cfg = EngineConfig::default();
    let db = MemoryStore::in_memory()?;
    db.dm_add(11, "原文", false, "chat", T)?;
    db.connection().execute_batch("CREATE TRIGGER fail_write BEFORE INSERT ON dm_memories BEGIN SELECT RAISE(ABORT,'test'); END;")?;
    assert!(
        apply_dm_ops(
            &db,
            &cfg,
            11,
            &[MemoryOp::Delete(1), add("新记忆", None)],
            "chat",
            T + 1.,
            true
        )
        .is_err()
    );
    assert_eq!(db.dm_get(11, 1)?.unwrap().text, "原文");
    db.connection().execute_batch("DROP TRIGGER fail_write")?;
    assert_eq!(db.dm_add(11, "继续", false, "chat", T + 2.)?, 2);
    Ok(())
}

#[test]
fn segmented_card_quotes_and_public_exceptions_are_checked_together() -> Test {
    let d = Data::new()?;
    let cards = [ORIGINAL.to_owned()];
    let a = "喜欢在夏夜的湖边弹一首古";
    let b = "老的民谣再静静地看着星光";
    assert_eq!(
        screen_texts(&[], &[Some(a), Some(b)], &cards, &[]),
        [true, false]
    );
    assert_eq!(screen_texts(&[a.into()], &[Some(b)], &cards, &[]), [false]);
    assert!(!copies_card(ORIGINAL, &cards, &cards, &[]));
    assert!(!copies_card(ORIGINAL, &cards, &[], &cards));
    assert!(copies_card(ORIGINAL, &cards, &[], &[]));
    d.cards.put(1, 11, "甲", ORIGINAL, "chat", T)?;
    d.run(|env| {
        let (r, _) = prepare(env, &Shown::default(), &[msg(1, 11, true)])?;
        let mut actions = vec![speech(a), speech(b), Action::Memory(add(ORIGINAL, None))];
        assert!(r.recited(&actions));
        assert!(r.screen(&mut actions, &[1]));
        assert!(matches!(actions.as_slice(), [Action::React{to:Some(1),emoji}] if emoji=="🤐"));
        let mut public = msg(2, 11, true);
        public.1.text = ORIGINAL.into();
        let (r, _) = prepare(env, &Shown::default(), &[public])?;
        assert!(!r.recited(&[speech(ORIGINAL)]));
        Ok(())
    })?;
    Ok(())
}

#[test]
fn private_secret_does_not_enter_a_server_card_or_long_memory() -> Test {
    let d = Data::new()?;
    let secret = "一直住在台北市大安区";
    let mut m = msg(1, 11, true);
    m.1.private = true;
    let numbered = [m];
    d.run(|env| {
        let env = Env {
            dm: Some(11),
            ..env
        };
        let (r, _) = prepare(env, &Shown::default(), &numbered)?;
        let mut actions = vec![
            Action::Card {
                to: 1,
                text: secret.into(),
            },
            Action::Memory(add(secret, Some(true))),
            Action::Memory(add(secret, None)),
        ];
        assert!(r.screen(&mut actions, &[1]));
        r.apply(env, &numbered, &mut actions, T + 2.)?;
        assert!(d.cards.get(1, 11)?.is_none());
        assert!(d.mem.entries(1)?.is_empty());
        assert!(d.mem.dm_get(11, 1)?.unwrap().sensitive);
        assert!(matches!(actions.as_slice(),[Action::React{to:Some(1),emoji}] if emoji=="📝"));
        Ok(())
    })?;
    Ok(())
}

#[test]
fn other_users_card_cannot_be_saved_or_copied_into_assistant_history() -> Test {
    let d = Data::new()?;
    d.cards.put(1, 12, "乙", ORIGINAL, "chat", T)?;
    let mut e = Engine::new(&d.db, &d.cfg, None)?.with_memory(&d.cards, &d.mem, T)?;
    e.handle_message(msg(1, 11, true).1, T)?;
    let Step::Request(req) = e.start(100, &ChannelInfo::default(), T)? else {
        panic!()
    };
    let result=Completion{content:json!({"actions":[{"type":"card","to":1,"text":ORIGINAL},{"type":"memory","add":"乐队周五练习"}]}).to_string(),..Default::default()};
    let Step::Send(mut out) = e.finish(req, Ok(result), T + 1.)? else {
        panic!()
    };
    assert!(
        matches!(e.next_send(&mut out)?,Some(Outgoing::React{message_id:1,emoji}) if emoji=="📝")
    );
    assert!(d.cards.get(1, 11)?.is_none());
    assert_eq!(d.mem.get(1, 1)?.unwrap().origin, Some(1));
    assert!(
        !d.db.record_turns(100)?[1]
            .content
            .to_string()
            .contains(ORIGINAL)
    );
    Ok(())
}

#[test]
fn in_flight_card_modification_cannot_recreate_deleted_card() -> Test {
    let d = Data::new()?;
    d.cards.put(1, 11, "甲", ORIGINAL, "chat", T)?;
    let mut e = Engine::new(&d.db, &d.cfg, None)?.with_memory(&d.cards, &d.mem, T)?;
    e.handle_message(msg(1, 11, true).1, T)?;
    let Step::Request(req) = e.start(100, &ChannelInfo::default(), T)? else {
        panic!()
    };
    d.cards.delete(1, 11, T + 1.)?;
    let result = Completion {
        content: json!({"actions":[{"type":"card","to":1,"text":"旧版本修改"}]}).to_string(),
        ..Default::default()
    };
    // 这一轮照常结束，但照旧卡写的修改不能落库，也不留在记录里。
    assert!(matches!(e.finish(req, Ok(result), T + 2.)?, Step::Idle));
    assert!(d.cards.get(1, 11)?.is_none());
    let turns = d.db.record_turns(100)?;
    assert_eq!(turns.len(), 2);
    assert!(!turns[1].content.to_string().contains("旧版本修改"));
    Ok(())
}
