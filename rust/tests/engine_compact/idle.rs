//! 只用内存库。用 SQLite 行事件计数，耗时另在未开启跟踪时采集，避免回调开销干扰。
use super::*;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use std::{cell::Cell, time::Instant};

#[derive(Clone, Copy, Debug, Default)]
struct Reads {
    statements: usize,
    result_rows: usize,
    history_rows: usize,
}

thread_local! {
    static READS: Cell<Reads> = Cell::new(Reads::default());
}

fn trace(event: TraceEvent<'_>) {
    let mut n = READS.get();
    match event {
        TraceEvent::Stmt(_, _) => n.statements += 1,
        TraceEvent::Row(stmt) => {
            n.result_rows += 1;
            let query = stmt.sql();
            if query.contains("FROM turns") && query.contains("content") {
                n.history_rows += 1;
            }
        }
        _ => {}
    }
    READS.set(n);
}

#[test]
fn quiet_channels_skip_history_and_resume_at_the_next_eligible_round() -> Test {
    let (db, cards, mem, cfg) = (
        Store::in_memory()?,
        CardStore::in_memory()?,
        MemoryStore::in_memory()?,
        AppConfig::default(),
    );
    let mut engine = open(&db, &cards, &mem, &cfg)?;
    let info = info();
    let sample = "这是一段用来测量复查开销的聊天。".repeat(16);
    // 每个频道 20 轮，已复查前 18 轮。剩余两轮低于默认的三轮门槛。
    for cid in 100..200 {
        if cid != 100 {
            assert!(engine.register(cid, 1, None, None, None)?);
        }
        let mut c = db.load_conversation(cid as i64, 1)?;
        for _ in 0..20 {
            append(&db, &mut c, 11, &sample, None)?;
        }
        let upto = c.turns[35].id;
        db.set_reviewed(&mut c, upto)?;
    }
    let mut tick = |i| -> Test {
        for cid in 100..200 {
            assert!(
                engine
                    .maintain(cid, &info, Mode::Due, T + 1000. + i as f64 * 5.)?
                    .is_none()
            );
        }
        Ok(())
    };
    tick(0)?;
    READS.set(Reads::default());
    db.connection().trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT | TraceEventCodes::SQLITE_TRACE_ROW,
        Some(trace),
    );
    tick(1)?;
    db.connection().trace_v2(TraceEventCodes::empty(), None);
    let reads = READS.get();
    let mut samples = Vec::new();
    for i in 2..11 {
        let start = Instant::now();
        tick(i)?;
        samples.push(start.elapsed());
    }
    samples.sort();
    println!(
        "100 个安静频道复查，{reads:?}，9 次中位耗时 {:?}",
        samples[4]
    );
    assert_eq!(reads.history_rows, 0);
    assert!(
        reads.statements < 600 && reads.result_rows < 1000,
        "{reads:?}"
    );

    // 旧记录中新增一轮，不必再等额外的轮询退避周期。
    let mut c = db.load_conversation(100, 1)?;
    append(&db, &mut c, 11, "现在足够复查", None)?;
    let task = engine.maintain(100, &info, Mode::Due, T + 1055.)?.unwrap();
    assert_eq!(task.kind(), "review");
    assert!(serde_json::to_string(&task.payload())?.contains("现在足够复查"));
    Ok(())
}

#[test]
fn cold_start_waits_for_the_latest_reply_without_decoding_the_transcript() -> Test {
    let db = Store::in_memory()?;
    let cards = CardStore::in_memory()?;
    let mem = MemoryStore::in_memory()?;
    let mut cfg = AppConfig::default();
    cfg.engine.review_min_rounds = 0; // 与旧行为相同，至少有一轮用户发言才复查。
    seed(&db, 1)?;
    db.connection().execute(
        "UPDATE turns SET created_at=? WHERE role='assistant'",
        [T + 200.],
    )?;
    let mut engine = open(&db, &cards, &mem, &cfg)?;
    READS.set(Reads::default());
    db.connection()
        .trace_v2(TraceEventCodes::SQLITE_TRACE_ROW, Some(trace));
    assert!(
        engine
            .maintain(100, &info(), Mode::Due, T + 799.)?
            .is_none()
    );
    db.connection().trace_v2(TraceEventCodes::empty(), None);
    assert_eq!(READS.get().history_rows, 0);
    let next = engine.maintain(100, &info(), Mode::Due, T + 800.)?.unwrap();
    assert_eq!(next.kind(), "review");
    Ok(())
}
