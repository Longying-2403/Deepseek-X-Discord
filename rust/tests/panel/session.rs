//! 一个人开着的面板：照着面板上的字去点、去选、去填，也能把每个按钮都点一遍。
use super::support::{button, buttons, fill, option, options, pick, press, text};
use serde_json::Value;
use std::collections::HashSet;

/// 现在看到的面板，和刚弹出来的框。
#[derive(Default)]
pub struct Screen {
    pub shown: Value,
    pub form: Value,
}

/// 一个人开着的面板，照着面板上的字去点。
pub trait Panel {
    fn screen(&self) -> &Screen;
    fn screen_mut(&mut self) -> &mut Screen;
    /// 拼成 Discord 的事件交给分派器，核对过它的回答再返回。不改现在看到的面板。
    fn send(&mut self, kind: u64, data: Value) -> Value;

    fn act(&mut self, kind: u64, data: Value) -> &mut Self {
        let out = self.send(kind, data);
        assert!(out["data"]["content"].is_null(), "没有回到面板：{out}");
        let screen = self.screen_mut();
        if out["type"] == 9 {
            screen.form = out;
        } else {
            screen.shown = out;
        }
        self
    }

    fn click(&mut self, name: &str) -> &mut Self {
        let button = button(&self.screen().shown, name);
        assert_ne!(button["disabled"], true, "「{name}」点不了");
        let data = press(button["custom_id"].as_str().unwrap());
        self.act(3, data)
    }

    fn choose(&mut self, label: &str) -> &mut Self {
        let (id, value) = option(&self.screen().shown, label);
        let data = pick(id, value);
        self.act(3, data)
    }

    fn submit(&mut self, text: &str) -> &mut Self {
        let data = fill(&self.screen().form, &[text]);
        self.act(5, data)
    }

    fn text(&self) -> String {
        text(&self.screen().shown)
    }

    /// 标题下面那几句“刚改了什么”。
    fn notice(&self) -> String {
        let parts =
            self.screen().shown["data"]["components"][0]["components"][0]["content"].clone();
        let (_, notice) = parts.as_str().unwrap().split_once('\n').unwrap();
        notice.to_owned()
    }

    fn sees(&self, part: &str) {
        let text = self.text();
        assert!(text.contains(part), "缺少「{part}」：\n{text}");
    }

    /// 从现在的画面开始，把每个按钮、每个选项都点一遍，弹窗也都交一次。返回点过的编号。
    /// 删掉、清空这些留到最后，免得还没看完就没东西可点了。
    fn crawl(&mut self, skip: fn(&str) -> bool) -> HashSet<String> {
        let (mut seen, mut pressed) = (HashSet::new(), HashSet::new());
        let ends = |v: &Value| {
            let id = v["custom_id"].as_str().unwrap();
            ["del", "clear", "sure", "wipe"]
                .iter()
                .any(|w| id.contains(w))
        };
        let (mut last, mut todo) = (Vec::new(), everything(&self.screen().shown));
        while let Some(data) = todo.pop().or_else(|| last.pop()) {
            if !todo.is_empty() && ends(&data) {
                last.push(data);
                continue;
            }
            let id = data["custom_id"].as_str().unwrap().to_owned();
            if skip(&id) || !seen.insert(data.to_string()) {
                continue;
            }
            let out = self.send(3, data);
            assert!(out["data"]["content"].is_null(), "{id} → {out}");
            if out["type"] != 9 {
                todo.extend(everything(&out));
            } else if !out.to_string().contains(r#""type":19"#) {
                for text in ["7", ""] {
                    let after = self.send(5, fill(&out, &[text; 5]));
                    assert!(after["data"]["content"].is_null(), "{id} → {after}");
                }
            }
            pressed.insert(id);
        }
        pressed
    }
}

/// 一个画面上能点的全部：每个按钮、每个选单的每一项。
fn everything(answer: &Value) -> Vec<Value> {
    let buttons = (buttons(answer).into_iter()).filter(|(.., b)| b["disabled"] != true);
    let presses = buttons.map(|(.., b)| press(b["custom_id"].as_str().unwrap()));
    let picks = options(answer).into_iter();
    let picks = picks.map(|(id, o)| pick(id, o["value"].as_str().unwrap()));
    presses.chain(picks).collect()
}
