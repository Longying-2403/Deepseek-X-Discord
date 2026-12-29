//! 运行时设置。先保存到后端，再发布到内存；数据库出错时仍沿用上一次的值。

use crate::config::{parse_value, spec};
use serde_json::{Map, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};

/// 影响一个频道能读什么、能做什么的设置。
pub(crate) const RIGHTS: [&str; 14] = [
    "enabled",
    "dm",
    "dm_memory",
    "cross_server",
    "share_memory",
    "long_memory",
    "cards",
    "files",
    "vision",
    "images",
    "links",
    "web_search",
    "proactive_links",
    "proactive_search",
];
pub(crate) type Rights = [Option<bool>; RIGHTS.len()];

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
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
    pub(crate) controls: Rc<()>,
    pub(crate) privacy_revision: Rc<()>,
    watched: RefCell<HashMap<Context, (Rights, Rc<()>)>>,
    defaults: Map<String, Value>,
    overrides: HashMap<Scope, Map<String, Value>>,
    store: S,
}

impl Settings {
    pub fn new(defaults: &Map<String, Value>) -> Self {
        Self {
            controls: Default::default(),
            privacy_revision: Default::default(),
            watched: Default::default(),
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
            controls: Default::default(),
            privacy_revision: Default::default(),
            watched: Default::default(),
            defaults: defaults.clone(),
            overrides,
            store,
        })
    }

    pub fn set(&mut self, scope: Scope, key: &str, raw: &Value) -> Result<Value, String> {
        let definition = spec(key).ok_or_else(|| format!("未知参数：{key}"))?;
        let value = parse_value(definition, raw)?;
        self.store.set_override(scope, key, &value)?;
        self.overrides
            .entry(scope)
            .or_default()
            .insert(key.to_owned(), value.clone());
        self.note_change(key);
        Ok(value)
    }

    pub fn unset(&mut self, scope: Scope, key: &str) -> Result<(), String> {
        self.store.delete_override(scope, key)?;
        if let Some(map) = self.overrides.get_mut(&scope) {
            map.remove(key);
            if map.is_empty() {
                self.overrides.remove(&scope);
            }
        }
        self.note_change(key);
        Ok(())
    }
}

impl<S> Settings<S> {
    fn note_change(&mut self, key: &str) {
        if matches!(key, "desktop" | "dm" | "enabled") {
            self.controls = Default::default();
        }
        if RIGHTS.contains(&key) {
            self.privacy_revision = Default::default();
            let mut watched = std::mem::take(self.watched.get_mut());
            watched.retain(|&at, (rights, token)| {
                Rc::weak_count(token) != 0 && *rights == self.rights(at)
            });
            *self.watched.get_mut() = watched;
        }
    }

    pub(crate) fn rights(&self, at: Context) -> Rights {
        RIGHTS.map(|key| self.get(key, at).and_then(Value::as_bool))
    }

    /// 这里实际生效的开关变过一次就失效，改回来也不恢复。别的频道、别的服务器怎么改都无关。
    pub(crate) fn watch(&self, at: Context) -> Weak<()> {
        let mut watched = self.watched.borrow_mut();
        let entry = watched
            .entry(at)
            .or_insert_with(|| (self.rights(at), Default::default()));
        Rc::downgrade(&entry.1)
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

    /// 一级都没设过时的值。
    pub fn default_of(&self, key: &str) -> Option<&Value> {
        self.defaults.get(key)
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_change_that_applies_here_ends_the_watch() {
        let mut s = Settings::new(&Map::new());
        let here = Context {
            guild_id: Some(1),
            channel_id: Some(100),
            ..Default::default()
        };
        let mut set = |scope, key, on: bool, live: bool| {
            let token = s.watch(here);
            s.set(scope, key, &json!(on)).unwrap();
            assert_eq!(token.strong_count() != 0, live, "{scope:?} {key} {on}");
        };
        set(Scope::Guild(2), "vision", false, true);
        set(Scope::Channel(200), "vision", false, true);
        set(Scope::Guild(1), "vision", false, false);
        // 同样的值再存一次，或者有更近的一级盖住了，都不算变。
        set(Scope::Guild(1), "vision", false, true);
        set(Scope::Global, "vision", true, true);
        set(Scope::Channel(100), "vision", true, false);
        let token = s.watch(here);
        s.unset(Scope::Channel(100), "vision").unwrap();
        assert_eq!(token.strong_count(), 0);
    }
}
