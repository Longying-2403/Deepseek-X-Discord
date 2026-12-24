//! 与 Python 逐项核对，避免把压缩计划和模型动作的边界条件写死在 Rust 里。
use dsbot::{
    engine::compact::{parse_review, plan_compaction, same_name},
    memory::MemoryOp,
    store::chat::Turn,
};
use serde_json::{Value, json};

fn ops(items: &[MemoryOp]) -> Vec<Value> {
    items
        .iter()
        .map(|item| match item {
            MemoryOp::Add { text, sensitive } => json!(["add", null, text, sensitive]),
            MemoryOp::Edit {
                no,
                text,
                sensitive,
            } => json!(["edit", no, text, sensitive]),
            MemoryOp::Delete(no) => json!(["delete", no, null, null]),
        })
        .collect()
}

#[test]
fn compact_reference() -> Result<(), Box<dyn std::error::Error>> {
    let Some(path) = std::env::var_os("DSBOT_COMPACT_CASES") else {
        return Ok(());
    };
    let cases: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let mut count = 0;
    for row in cases["plans"].as_array().unwrap() {
        let turns = row[0]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| Turn {
                id: 0,
                role: String::new(),
                content: v.clone(),
                created_at: 0.,
                origin: None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            json!(plan_compaction(&turns, row[1].as_bool().unwrap())),
            row[2]
        );
        count += 1;
    }
    for row in cases["names"].as_array().unwrap() {
        assert_eq!(
            json!(same_name(
                row[0].as_str().unwrap(),
                row[1].as_str().unwrap(),
                row[2].as_u64().map(|n| n as usize)
            )),
            row[3]
        );
        count += 1;
    }
    for row in cases["updates"].as_array().unwrap() {
        let result = parse_review(row[0].as_str().unwrap())
            .map(|review| json!([review.cards, ops(&review.memory), ops(&review.dm_memory)]));
        assert_eq!(json!(result), row[1], "{}", row[0]);
        count += 1;
    }
    assert_eq!(count, 46);
    println!("{count} 组摘要计划、同名判断与整理动作一致");
    Ok(())
}
