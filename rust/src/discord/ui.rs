//! 面板用的 Discord 组件（Components V2）。一条消息最多 40 个组件，文字加起来最多 4000 个字。
use super::delivery::allowed_mentions;
use crate::textutil::one_line;
use serde_json::{Value, json};

/// 消息标记 IS_COMPONENTS_V2。带着它的消息只有组件，不能再写 content，发出去以后也去不掉。
pub const PANEL: u64 = 1 << 15;
const EPHEMERAL: u64 = 1 << 6;
const TEXT_LIMIT: usize = 4000;
/// 一个下拉选单最多列几项。
pub const OPTIONS: usize = 25;

#[derive(Clone, Copy, PartialEq)]
pub enum Style {
    Main = 1,
    Plain = 2,
    Good = 3,
    Danger = 4,
}

/// 面板左边那条的颜色。
#[derive(Clone, Copy)]
pub enum Tone {
    Normal = 0x4D6BFE,
    Danger = 0xED4245,
}

pub fn text(content: impl Into<String>) -> Value {
    json!({"type":10,"content":content.into()})
}

pub fn rule() -> Value {
    json!({"type":14})
}

pub fn row(children: Vec<Value>) -> Value {
    json!({"type":1,"components":children})
}

pub fn button(id: impl Into<String>, label: &str, style: Style) -> Value {
    json!({"type":2,"style":style as u8,"custom_id":id.into(),"label":one_line(label,80)})
}

/// 左边是字，右边一个按钮。
pub fn line(content: impl Into<String>, button: Value) -> Value {
    json!({"type":9,"components":[text(content)],"accessory":button})
}

pub fn option(value: impl Into<String>, label: &str, about: &str) -> Value {
    let mut item = json!({"value":value.into(),"label":one_line(label,100)});
    if !about.is_empty() {
        item["description"] = one_line(about, 100).into();
    }
    item
}

/// 下拉选单。选中的那一项在交互里是 options["value"]。
pub fn select(id: impl Into<String>, placeholder: &str, options: Vec<Value>) -> Value {
    row(vec![
        json!({"type":3,"custom_id":id.into(),"placeholder":placeholder,"options":options}),
    ])
}

/// 弹窗里的下拉选单，外面套一层 [`field`]。
pub fn pick(id: &str, placeholder: &str, options: Vec<Value>) -> Value {
    json!({"type":3,"custom_id":id,"placeholder":placeholder,"options":options,"required":true})
}

/// 面板这条消息的内容，大家都看得到。补写、改写已经发出去的那条时直接用它。
pub fn body(tone: Tone, mut blocks: Vec<Value>) -> Value {
    fit(&mut blocks);
    json!({"flags":PANEL,"allowed_mentions":allowed_mentions(false,&[]),
        "components":[{"type":17,"accent_color":tone as u32,"components":blocks}]})
}

/// 整个面板。replace 时改按钮所在的那一条，否则新发一条只有本人看得到的。
pub fn panel(replace: bool, tone: Tone, blocks: Vec<Value>) -> Value {
    let mut data = body(tone, blocks);
    if !replace {
        data["flags"] = (PANEL | EPHEMERAL).into();
    }
    json!({"type":if replace { 7 } else { 4 },"data":data})
}

/// 字数超了 Discord 会整条拒收，所以截短最长的那一段。
fn fit(blocks: &mut [Value]) {
    let chars = |v: &Value| v.as_str().map_or(0, |s| s.chars().count());
    let mut texts: Vec<_> = blocks
        .iter_mut()
        .filter_map(|b| match b["type"].as_u64() {
            Some(9) => Some(&mut b["components"][0]["content"]),
            Some(10) => Some(&mut b["content"]),
            _ => None,
        })
        .collect();
    let over = texts.iter().map(|t| chars(t)).sum::<usize>();
    let Some(longest) = texts.iter_mut().max_by_key(|t| chars(t)) else {
        return;
    };
    if over > TEXT_LIMIT {
        let keep = chars(longest).saturating_sub(over - TEXT_LIMIT + 1);
        let cut: String = longest.as_str().unwrap().chars().take(keep).collect();
        **longest = format!("{cut}…").into();
    }
}

/// 弹窗。fields 用 [`field`] 拼。
pub fn form(id: impl Into<String>, title: &str, fields: Vec<Value>) -> Value {
    json!({"type":9,"data":{"custom_id":id.into(),"title":one_line(title,45),"components":fields}})
}

pub fn field(label: &str, about: &str, component: Value) -> Value {
    let mut item = json!({"type":18,"label":one_line(label,45),"component":component});
    if !about.is_empty() {
        item["description"] = one_line(about, 100).into();
    }
    item
}

/// 单行输入框。
pub fn input(id: &str, value: &str, limit: usize, required: bool) -> Value {
    let limit = limit.clamp(1, 4000);
    let mut item =
        json!({"type":4,"custom_id":id,"style":1,"required":required,"max_length":limit});
    if !value.is_empty() {
        item["value"] = value.chars().take(limit).collect::<String>().into();
    }
    item
}

/// 多行输入框。
pub fn paragraph(id: &str, value: &str, limit: usize, required: bool) -> Value {
    let mut item = input(id, value, limit, required);
    item["style"] = 2.into();
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn too_much_text_shortens_only_the_longest_part() {
        let long = "字".repeat(5000);
        let answer = panel(
            true,
            Tone::Normal,
            vec![
                text("标题"),
                text(long),
                line("结尾", button("a", "好", Style::Main)),
            ],
        );
        let blocks = &answer["data"]["components"][0]["components"];
        assert_eq!(blocks[0]["content"], "标题");
        assert_eq!(blocks[2]["components"][0]["content"], "结尾");
        let body = blocks[1]["content"].as_str().unwrap();
        assert_eq!(body.chars().count(), 3996);
        assert!(body.ends_with('…'));
        assert_eq!(
            (&answer["type"], &answer["data"]["flags"]),
            (&json!(7), &json!(32768))
        );
        let fresh = panel(false, Tone::Danger, vec![text("短")]);
        assert_eq!(
            (&fresh["type"], &fresh["data"]["flags"]),
            (&json!(4), &json!(32832))
        );
    }
}
