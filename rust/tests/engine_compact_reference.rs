//! 压缩到哪一轮、名字算不算同一个、整理结果怎么读，逐项和参考结果核对。
use dsbot::{
    engine::compact::{parse_review, plan_compaction, same_name},
    memory::MemoryOp,
    store::chat::Turn,
};
use serde_json::{Value, json};

mod reference;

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
fn compaction_matches_the_reference() {
    let data = reference::load("compact");
    let plans = reference::recompute(&data["plans"], |row| {
        let turns: Vec<_> = row[0]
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
            .collect();
        let plan = plan_compaction(&turns, row[1].as_bool().unwrap());
        json!([row[0], row[1], plan])
    });
    let names = reference::recompute(&data["names"], |row| {
        let limit = row[2].as_u64().map(|n| n as usize);
        let same = same_name(row[0].as_str().unwrap(), row[1].as_str().unwrap(), limit);
        json!([row[0], row[1], row[2], same])
    });
    let updates = reference::recompute(&data["updates"], |row| {
        let review = parse_review(row[0].as_str().unwrap())
            .map(|review| json!([review.cards, ops(&review.memory), ops(&review.dm_memory)]));
        json!([row[0], review])
    });
    reference::settle(
        "compact",
        json!({"plans": plans, "names": names, "updates": updates}),
    );
}
