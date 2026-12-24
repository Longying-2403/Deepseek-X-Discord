//! 运行时设置。先保存到后端，再发布到内存；数据库出错时仍沿用上一次的值。

use crate::config::{parse_value, spec};
use serde_json::{Map, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    Global,
    Guild(u64),
    Category(u64),
    Channel(u64),
}

impl Scope {
    pub fn from_parts(name: &str, id: u64) -> Result<Self, String> {
        match name {
            "global" if id == 0 => Ok(Self::Global),
            "guild" => Ok(Self::Guild(id)),
            "category" => Ok(Self::Category(id)),
            "channel" => Ok(Self::Channel(id)),
            _ => Err(format!("未知范围：{name}")),
        }
    }

    pub fn parts(self) -> (&'static str, u64) {
        match self {
            Self::Global => ("global", 0),
            Self::Guild(id) => ("guild", id),
            Self::Category(id) => ("category", id),
            Self::Channel(id) => ("channel", id),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Context {
    pub guild_id: Option<u64>,
    pub channel_id: Option<u64>,
    pub parent_id: Option<u64>,
    pub category_id: Option<u64>,
}

impl Context {
    fn chain(self) -> impl Iterator<Item = (&'static str, Scope)> {
        [
            ("本频道", self.channel_id.map(Scope::Channel)),
            ("所在频道", self.parent_id.map(Scope::Channel)),
            ("所在类别", self.category_id.map(Scope::Category)),
            ("本服务器", self.guild_id.map(Scope::Guild)),
            ("全局", Some(Scope::Global)),
        ]
        .into_iter()
        .filter_map(|(label, scope)| Some((label, scope?)))
    }
}

/// P4 的数据库适配器只需提供这三项操作。
pub trait OverrideStore {
    fn load_overrides(&self) -> Result<Vec<(Scope, String, Value)>, String>;
    fn set_override(&mut self, scope: Scope, key: &str, value: &Value) -> Result<(), String>;
    fn delete_override(&mut self, scope: Scope, key: &str) -> Result<(), String>;
}

impl OverrideStore for () {
    fn load_overrides(&self) -> Result<Vec<(Scope, String, Value)>, String> {
        Ok(vec![])
    }
    fn set_override(&mut self, _: Scope, _: &str, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn delete_override(&mut self, _: Scope, _: &str) -> Result<(), String> {
        Ok(())
    }
}

pub struct Settings<S = ()> {
    pub(crate) controls: std::rc::Rc<()>,
    pub(crate) privacy_revision: std::rc::Rc<()>,
    defaults: Map<String, Value>,
    overrides: HashMap<Scope, Map<String, Value>>,
    store: S,
}

impl Settings {
    pub fn new(defaults: &Map<String, Value>) -> Self {
        Self {
            controls: std::rc::Rc::new(()),
            privacy_revision: Default::default(),
            defaults: defaults.clone(),
            overrides: HashMap::new(),
            store: (),
        }
    }
}

impl<S: OverrideStore> Settings<S> {
    pub fn with_store(defaults: &Map<String, Value>, store: S) -> Result<Self, String> {
        let mut overrides = HashMap::<Scope, Map<String, Value>>::new();
        for (scope, key, value) in store.load_overrides()? {
            if spec(&key).is_some() {
                overrides.entry(scope).or_default().insert(key, value);
            }
        }
        Ok(Self {
            controls: std::rc::Rc::new(()),
            privacy_revision: Default::default(),
            defaults: defaults.clone(),
            overrides,
            store,
        })
    }

    pub fn set(&mut self, scope: Scope, key: &str, raw: &Value) -> Result<Value, String> {
        let definition = spec(key).ok_or_else(|| format!("未知参数：{key}"))?;
        let value = parse_value(definition, raw)?;
        self.store.set_override(scope, key, &value)?;
        self.note_change(key);
        self.overrides
            .entry(scope)
            .or_default()
            .insert(key.to_owned(), value.clone());
        Ok(value)
    }

    pub fn unset(&mut self, scope: Scope, key: &str) -> Result<(), String> {
        self.store.delete_override(scope, key)?;
        self.note_change(key);
        if let Some(map) = self.overrides.get_mut(&scope) {
            map.remove(key);
            if map.is_empty() {
                self.overrides.remove(&scope);
            }
        }
        Ok(())
    }
}

impl<S> Settings<S> {
    fn note_change(&mut self, key: &str) {
        if matches!(key, "desktop" | "dm" | "enabled") {
            self.controls = std::rc::Rc::new(());
        }
        if matches!(
            key,
            "dm_memory"
                | "cross_server"
                | "share_memory"
                | "long_memory"
                | "cards"
                | "dm"
                | "enabled"
                | "files"
                | "vision"
                | "images"
                | "links"
                | "web_search"
                | "proactive_links"
                | "proactive_search"
        ) {
            self.privacy_revision = Default::default();
        }
    }

    pub fn view(&self, context: Context) -> View<'_, S> {
        View {
            settings: self,
            context,
        }
    }

    fn resolve(&self, key: &str, context: Context) -> Option<(&'static str, Scope, &Value)> {
        context.chain().find_map(|(label, scope)| {
            let value = self.overrides.get(&scope)?.get(key)?;
            Some((label, scope, value))
        })
    }

    pub fn get(&self, key: &str, context: Context) -> Option<&Value> {
        self.resolve(key, context)
            .map(|(_, _, value)| value)
            .or_else(|| self.defaults.get(key))
    }

    pub fn origin(&self, key: &str, context: Context) -> Option<Scope> {
        self.resolve(key, context).map(|(_, scope, _)| scope)
    }

    pub fn source(&self, key: &str, context: Context) -> &'static str {
        self.resolve(key, context)
            .map_or("默认", |(label, _, _)| label)
    }

    pub fn overrides(&self, scope: Scope) -> Map<String, Value> {
        self.overrides.get(&scope).cloned().unwrap_or_default()
    }

    pub fn scoped(&self, name: &str, key: &str) -> HashMap<u64, &Value> {
        self.overrides
            .iter()
            .filter_map(|(scope, values)| {
                let (kind, id) = scope.parts();
                if name == kind {
                    Some((id, values.get(key)?))
                } else {
                    None
                }
            })
            .collect()
    }
}

pub struct View<'a, S = ()> {
    settings: &'a Settings<S>,
    context: Context,
}

impl<'a, S> View<'a, S> {
    pub fn get(&self, key: &str) -> Option<&'a Value> {
        self.settings.get(key, self.context)
    }

    pub fn source(&self, key: &str) -> &'static str {
        self.settings.source(key, self.context)
    }

    pub fn origin(&self, key: &str) -> Option<Scope> {
        self.settings.origin(key, self.context)
    }
}
