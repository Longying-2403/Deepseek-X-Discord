//! 参考结果：给定一批输入，它该发出什么请求、说什么、记下什么，都存在这个文件夹的 JSON 里。
//! 最初由 Python 版逐项算出来（代码在 `python` 分支），以后以这里为准。
//!
//! 有意改了提示词、格式或规则时，测试会指出第一处不同。确认是想要的，就设上环境变量
//! `DSBOT_UPDATE_REFERENCE=1` 再跑一遍测试重写这些文件，然后用 `git diff` 看改动对不对。

use dsbot::prompts::SYSTEM_RULES;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// 系统规则一万多字，每个请求里都有一份。存的时候换成记号，改规则就不用重写参考结果。
const RULES: &str = "{SYSTEM_RULES}";

fn file(name: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference");
    folder.join(format!("{name}.json"))
}

pub fn load(name: &str) -> Value {
    let path = file(name);
    let raw = fs::read(&path).unwrap_or_else(|e| panic!("读不到 {}：{e}", path.display()));
    serde_json::from_slice(&raw).expect("参考结果不是有效的 JSON")
}

/// 逐行重算。`f` 拿到一行，用里面的输入重新算出结果，交回形状相同的一行。
pub fn recompute(rows: &Value, f: impl FnMut(&Value) -> Value) -> Value {
    let rows = rows.as_array().expect("参考结果应是列表");
    assert!(!rows.is_empty(), "参考结果是空的");
    rows.iter().map(f).collect()
}

/// 和存着的逐项核对，不同就指出第一处。更新时改为重写文件。
pub fn settle(name: &str, actual: Value) {
    let actual = folded(actual);
    if std::env::var_os("DSBOT_UPDATE_REFERENCE").is_some() {
        fs::write(file(name), pretty(&actual)).unwrap();
        return;
    }
    if let Some(why) = difference(&load(name), &actual, name.to_owned()) {
        panic!("{why}\n是有意改的，就设上 DSBOT_UPDATE_REFERENCE=1 再跑一遍来更新");
    }
}

fn folded(value: Value) -> Value {
    match value {
        Value::String(s) if s.contains(SYSTEM_RULES) => s.replace(SYSTEM_RULES, RULES).into(),
        Value::Array(list) => list.into_iter().map(folded).collect(),
        Value::Object(map) => map.into_iter().map(|(k, v)| (k, folded(v))).collect(),
        other => other,
    }
}

/// 一个样例一行，改动在 git diff 里看得清楚。
fn pretty(value: &Value) -> String {
    let rows = |list: &[Value]| {
        let rows: Vec<_> = list.iter().map(Value::to_string).collect();
        format!("[\n{}\n]", rows.join(",\n"))
    };
    match value {
        Value::Array(list) => rows(list) + "\n",
        Value::Object(map) => {
            let fields: Vec<_> = map
                .iter()
                .map(|(k, v)| match v {
                    Value::Array(list) if !list.is_empty() => format!("{:?}: {}", k, rows(list)),
                    _ => format!("{k:?}: {v}"),
                })
                .collect();
            format!("{{\n{}\n}}\n", fields.join(",\n"))
        }
        other => format!("{other}\n"),
    }
}

fn difference(want: &Value, got: &Value, at: String) -> Option<String> {
    match (want, got) {
        (Value::Array(a), Value::Array(b)) => a
            .iter()
            .zip(b)
            .enumerate()
            .find_map(|(i, (a, b))| difference(a, b, format!("{at}[{i}]")))
            .or_else(|| {
                (a.len() != b.len())
                    .then(|| format!("{at} 应有 {} 项，实际 {} 项", a.len(), b.len()))
            }),
        (Value::Object(a), Value::Object(b)) => a
            .iter()
            .find_map(|(k, v)| match b.get(k) {
                Some(w) => difference(v, w, format!("{at}.{k}")),
                None => Some(format!("{at} 少了 {k}")),
            })
            .or_else(|| {
                let extra = b.keys().find(|k| !a.contains_key(*k))?;
                Some(format!("{at} 多了 {extra}"))
            }),
        (Value::String(a), Value::String(b)) if a != b => {
            let same = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
            let near = |s: &str| -> String {
                let from = same.saturating_sub(15);
                s.chars().skip(from).take(60).collect()
            };
            Some(format!(
                "{at} 从第 {} 个字开始不同\n应为 …{:?}\n实际 …{:?}",
                same + 1,
                near(a),
                near(b)
            ))
        }
        _ => (want != got).then(|| format!("{at} 应为 {want}，实际 {got}")),
    }
}
