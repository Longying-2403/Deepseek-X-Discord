//! 仅在需要裁剪、分段或重写记录时生成规范 JSON。正常回复直接保留模型原文。

use super::{Action, MusicOp, ReminderOp, Removal, Target};
use crate::memory::MemoryOp;
use serde::Serialize;
use serde_json::{Value, json, ser::Formatter};
use std::io::{self, Write};

fn set_to(d: &mut Value, to: Option<i32>) {
    if let Some(to) = to {
        d["to"] = json!(to);
    }
}

fn set_target(d: &mut Value, target: Target) {
    set_to(d, target.to);
    if target.to.is_some() && target.quote {
        d["quote"] = json!(true);
    }
}

fn memory_fields(d: &mut Value, op: &MemoryOp, private: bool) {
    let sensitive = match op {
        MemoryOp::Add { text, sensitive } => {
            d["add"] = json!(text);
            sensitive
        }
        MemoryOp::Edit {
            no,
            text,
            sensitive,
        } => {
            d["edit"] = json!(no);
            if !private || text.is_some() {
                d["text"] = json!(text);
            }
            sensitive
        }
        MemoryOp::Delete(no) => {
            d["delete"] = json!(no);
            return;
        }
    };
    if private && sensitive.is_some() {
        d["sensitive"] = json!(sensitive);
    }
}

impl Action {
    /// 与 Python 的 Action.to_json 保持相同的字段顺序与缺省值。
    pub fn to_json(&self) -> Value {
        let mut d = json!({"type": self.kind()});
        match self {
            Self::Reply { target, messages } => {
                set_target(&mut d, *target);
                d["messages"] = json!(messages);
            }
            Self::Sticker { target, name } | Self::Meme { target, name } => {
                set_target(&mut d, *target);
                d["name"] = json!(name);
            }
            Self::Pick { target, image } => {
                set_target(&mut d, *target);
                d["image"] = json!(image);
            }
            Self::Read { to } => d["to"] = json!(to),
            Self::Card { to, text } => {
                d["to"] = json!(to);
                d["text"] = json!(text);
            }
            Self::React { to, emoji } => {
                set_to(&mut d, *to);
                d["emoji"] = json!(emoji);
            }
            Self::Who { name } => d["name"] = json!(name),
            Self::Search { query } | Self::Image { query } => d["query"] = json!(query),
            Self::Recall { channel, about } => {
                d["channel"] = json!(channel);
                if let Some(about) = about {
                    d["about"] = json!(about);
                }
            }
            Self::Memory(op) => memory_fields(&mut d, op, false),
            Self::DmMemory(op) => memory_fields(&mut d, op, true),
            Self::Persona {
                to,
                text,
                scope,
                undo,
            } => {
                set_to(&mut d, *to);
                if let Some(scope) = scope {
                    d["scope"] = json!(scope);
                }
                if *undo {
                    d["undo"] = json!(true);
                }
                if let Some(text) = text {
                    d["text"] = json!(text);
                }
            }
            Self::Desktop { to, .. } => {
                // 原版重写历史时用空回复代替桌面操作，不能把它重新解析成可执行指令。
                d["type"] = json!("reply");
                set_to(&mut d, *to);
                d["messages"] = json!([]);
            }
            Self::Music { to, op } => {
                d["op"] = json!(match op {
                    MusicOp::Play(_) => "play",
                    MusicOp::Skip => "skip",
                    MusicOp::Pause => "pause",
                    MusicOp::Resume => "resume",
                    MusicOp::Stop => "stop",
                    MusicOp::Queue => "queue",
                    MusicOp::Remove(_) => "remove",
                    MusicOp::Clear => "clear",
                });
                set_to(&mut d, *to);
                match op {
                    MusicOp::Play(q) | MusicOp::Remove(Removal::Query(q)) => d["query"] = json!(q),
                    MusicOp::Remove(Removal::Index(i)) => d["index"] = json!(i),
                    _ => {}
                }
            }
            Self::Remind { to, op } => {
                d["op"] = json!(match op {
                    ReminderOp::Add { .. } => "add",
                    ReminderOp::Cancel(_) => "cancel",
                    ReminderOp::List(_) => "list",
                });
                set_to(&mut d, *to);
                match op {
                    ReminderOp::Add {
                        text,
                        at,
                        minutes,
                        who,
                        dm,
                        say,
                    } => {
                        if let Some(m) = minutes {
                            d["in_minutes"] = json!(m);
                        } else if let Some(at) = at {
                            d["at"] = json!(at);
                        }
                        d["text"] = json!(text);
                        if !who.is_empty() {
                            d["who"] = json!(who);
                        }
                        if *dm {
                            d["dm"] = json!(true);
                        }
                        if let Some(say) = say {
                            d["say"] = json!(say);
                        }
                    }
                    ReminderOp::Cancel(Some(text)) if !text.is_empty() => d["text"] = json!(text),
                    _ => {}
                }
            }
        }
        d
    }
}

// 沿用 json.dumps(..., ensure_ascii=False) 的空格和指数写法，避免改变历史前缀。
struct HistoryFormat;

impl Formatter for HistoryFormat {
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.begin_array_value(w, first)
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
    fn write_f64<W: ?Sized + Write>(&mut self, w: &mut W, n: f64) -> io::Result<()> {
        w.write_all(float_text(n).as_bytes())
    }
}

pub(super) fn float_text(n: f64) -> String {
    let text = format!("{n:?}");
    if let Some((mantissa, exponent)) = text.split_once('e')
        && let Ok(exp) = exponent.parse::<i32>()
    {
        return format!("{mantissa}e{exp:+03}");
    }
    text
}

pub fn dump_actions(actions: &[Action]) -> String {
    let values: Vec<_> = actions.iter().map(Action::to_json).collect();
    let mut output = Vec::new();
    json!({"actions": values})
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut output,
            HistoryFormat,
        ))
        .expect("JSON 写入内存");
    String::from_utf8(output).expect("JSON 为 UTF-8")
}
