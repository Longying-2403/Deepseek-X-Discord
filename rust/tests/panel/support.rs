//! 测面板用的工具：核对 Discord 的上限，按名字找按钮和选单，拼出点击、交弹窗的事件。
use serde_json::{Value, json};
use std::collections::HashSet;

fn all(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn length(v: &Value, low: usize, high: usize) -> bool {
    v.as_str()
        .is_some_and(|s| (low..=high).contains(&s.chars().count()))
}

/// 面板里的每个组件，外层在前。
fn parts(answer: &Value) -> Vec<&Value> {
    fn walk<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
        out.push(v);
        for child in all(&v["components"]).chain([&v["accessory"], &v["component"]]) {
            if !child.is_null() {
                walk(child, out);
            }
        }
    }
    let mut out = Vec::new();
    for v in all(&answer["data"]["components"]) {
        walk(v, &mut out);
    }
    out
}

/// 超过这些上限 Discord 会整条拒收，按钮点了就没反应。只有本人看得到的面板。
pub fn check(answer: &Value) {
    check_seen_by(answer, false);
}

/// everyone：这个面板是不是大家都看得到。
pub fn check_seen_by(answer: &Value, everyone: bool) {
    let parts = parts(answer);
    let data = &answer["data"];
    let mut ids = HashSet::new();
    for p in &parts {
        if let Some(id) = p["custom_id"].as_str() {
            assert!((1..=100).contains(&id.chars().count()), "编号太长 {p}");
            assert!(ids.insert(id), "编号重复 {id}：{answer}");
        }
        let children = all(&p["components"]).count();
        let ok = match p["type"].as_u64().unwrap() {
            1 => {
                let kinds: Vec<_> = all(&p["components"]).map(|c| &c["type"]).collect();
                let buttons = kinds.iter().all(|k| **k == 2) && (1..=5).contains(&children);
                buttons || matches!(kinds[..], [k] if *k == 3 || *k == 8)
            }
            2 => (1..=4).contains(&p["style"].as_u64().unwrap()) && length(&p["label"], 1, 80),
            3 => {
                let options: Vec<_> = all(&p["options"]).collect();
                let values: HashSet<_> = options.iter().map(|o| o["value"].as_str()).collect();
                (1..=25).contains(&options.len())
                    && values.len() == options.len()
                    && options.iter().filter(|o| o["default"] == true).count() <= 1
                    && options.iter().all(|o| {
                        length(&o["value"], 1, 100)
                            && length(&o["label"], 1, 100)
                            && (o["description"].is_null() || length(&o["description"], 1, 100))
                    })
                    && length(&p["placeholder"], 1, 150)
            }
            4 => {
                let limit = p["max_length"].as_u64().unwrap() as usize;
                (1..=4000).contains(&limit)
                    && matches!(p["style"].as_u64(), Some(1 | 2))
                    && (p["value"].is_null() || length(&p["value"], 1, limit))
            }
            8 => p["channel_types"] == json!([0, 5]) && all(&p["default_values"]).count() <= 1,
            9 => (1..=3).contains(&children) && p["accessory"]["type"] == 2,
            10 => length(&p["content"], 1, 4000),
            14 => true,
            17 => {
                (1..=40).contains(&children)
                    && all(&p["components"])
                        .all(|c| matches!(c["type"].as_u64(), Some(1 | 9 | 10 | 14)))
            }
            18 => {
                length(&p["label"], 1, 45)
                    && (p["description"].is_null() || length(&p["description"], 1, 100))
                    && matches!(p["component"]["type"].as_u64(), Some(3 | 4 | 19))
            }
            19 => {
                all(&p["file_types"]).count() <= 10
                    && all(&p["file_types"]).all(|t| length(t, 2, 16))
            }
            _ => false,
        };
        assert!(ok, "这个组件 Discord 不收 {p}");
    }
    if answer["type"] == 9 {
        assert!(length(&data["title"], 1, 45), "{answer}");
        assert!((1..=5).contains(&all(&data["components"]).count()));
        assert!(all(&data["components"]).all(|c| c["type"] == 18));
        assert!((1..=100).contains(&data["custom_id"].as_str().unwrap().len()));
        return;
    }
    assert!(answer["type"] == 4 || answer["type"] == 7, "{answer}");
    // 新发的那条要写明只给本人看，换掉原来那条的时候不用写。
    let private = answer["type"] == 4 && !everyone;
    let flags = if private { 32832 } else { 32768 };
    assert_eq!(data["flags"], flags, "{answer}");
    assert_eq!(data["allowed_mentions"]["parse"], json!([]));
    assert!(data["content"].is_null());
    assert!(parts.len() <= 40, "组件太多：{}", parts.len());
    assert!(text(answer).chars().count() <= 4000 + parts.len());
    assert!(matches!(&data["components"].as_array().unwrap()[..], [c] if c["type"] == 17));
}

/// 面板上看得到的字，不算按钮和选单。
pub fn text(answer: &Value) -> String {
    let texts: Vec<_> = (parts(answer).iter())
        .filter_map(|p| p["content"].as_str())
        .collect();
    texts.join("\n")
}

/// 所有按钮：所在那一行的字、按钮名、编号。
pub fn buttons(answer: &Value) -> Vec<(&str, &str, &Value)> {
    let mut out = Vec::new();
    for p in parts(answer) {
        let line = p["components"][0]["content"].as_str().unwrap_or("");
        for b in all(&p["components"]).chain([&p["accessory"]]) {
            if b["type"] == 2 {
                out.push((line, b["label"].as_str().unwrap(), b));
            }
        }
    }
    out
}

/// 按名字找按钮。首页好几行都有“调整”，写成“冒泡/调整”。
pub fn button<'a>(answer: &'a Value, name: &str) -> &'a Value {
    let (row, label) = name.split_once('/').unwrap_or(("", name));
    let all = buttons(answer);
    let found: Vec<_> = (all.iter())
        .filter(|(line, name, _)| *name == label && line.contains(row))
        .collect();
    let names: Vec<_> = all.iter().map(|b| b.1).collect();
    assert_eq!(found.len(), 1, "找「{name}」，这里有 {names:?}");
    found[0].2
}

/// 所有选单里的选项：选单编号、选项。
pub fn options(answer: &Value) -> Vec<(&str, &Value)> {
    let selects = parts(answer).into_iter().filter(|p| p["type"] == 3);
    selects
        .flat_map(|s| all(&s["options"]).map(|o| (s["custom_id"].as_str().unwrap(), o)))
        .collect()
}

/// 名字以 label 开头的选项：选单编号和它的值。
pub fn option<'a>(answer: &'a Value, label: &str) -> (&'a str, &'a str) {
    let all = options(answer);
    let found: Vec<_> = (all.iter())
        .filter(|(_, o)| o["label"].as_str().unwrap().starts_with(label))
        .collect();
    let names: Vec<_> = all.iter().map(|(_, o)| &o["label"]).collect();
    assert_eq!(found.len(), 1, "找「{label}」，这里有 {names:?}");
    (found[0].0, found[0].1["value"].as_str().unwrap())
}

pub fn press(id: &str) -> Value {
    json!({"component_type":2,"custom_id":id})
}

pub fn pick(id: &str, value: &str) -> Value {
    json!({"component_type":3,"custom_id":id,"values":[value]})
}

/// 交弹窗，每个输入框填什么按顺序给。
pub fn fill(form: &Value, values: &[&str]) -> Value {
    let fields = all(&form["data"]["components"]);
    let filled: Vec<_> = fields
        .zip(values)
        .map(|(field, value)| {
            let input = &field["component"];
            let mut out = json!({"type":input["type"],"custom_id":input["custom_id"]});
            if input["type"] == 19 || input["type"] == 3 {
                out["values"] = json!([value]);
            } else {
                out["value"] = json!(value);
            }
            json!({"type":18,"component":out})
        })
        .collect();
    json!({"custom_id":form["data"]["custom_id"],"components":filled})
}

/// 使用手册里写这条命令的那张表，要和面板上从上到下能点的对得上：每一行、选单、下面的按钮。
pub fn check_guide(command: &str, answer: &Value) {
    let mut shown = Vec::new();
    for p in parts(answer) {
        match p["type"].as_u64().unwrap() {
            1 => shown.extend(all(&p["components"]).filter_map(|b| b["label"].as_str())),
            3 => shown.extend(p["placeholder"].as_str().unwrap().split('：').next()),
            9 => shown.extend(
                p["components"][0]["content"]
                    .as_str()
                    .unwrap()
                    .split("**")
                    .nth(1),
            ),
            _ => {}
        }
    }
    // 后面带着条数的，比如“提醒 3”。
    let count = |c: char| c == ' ' || c.is_ascii_digit();
    let mut shown: Vec<_> = (shown.iter()).map(|s| s.trim_end_matches(count)).collect();
    shown.dedup();

    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/guide.md");
    let guide = std::fs::read_to_string(path).unwrap();
    let title = format!("`{command}`");
    let section = guide
        .split("\n### ")
        .find(|s| s.starts_with(&title))
        .unwrap();
    let table = section
        .lines()
        .skip_while(|line| !line.starts_with("|--"))
        .skip(1);
    let written: Vec<_> = table
        .take_while(|line| line.starts_with('|'))
        .map(|line| line.split('|').nth(1).unwrap().trim())
        .collect();
    assert_eq!(written, shown, "{command} 的面板和使用手册对不上");
}
