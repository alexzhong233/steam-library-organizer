use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

use crate::model::{null_as_default, Collection, Manifest, Snapshot};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Overlay {
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub aliases: Vec<String>,
    pub filter: Option<Value>,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "is_false")]
    pub manual_create: bool,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "String::is_empty")]
    pub instruction: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Projection {
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub source_id: String,
    #[serde(deserialize_with = "null_as_default")]
    pub appids: Vec<i64>,
    pub filter: Option<Value>,
}

pub fn is_overlay_name(name: &str, defs: &[Overlay]) -> bool {
    for o in defs {
        if name.eq_ignore_ascii_case(&o.name) {
            return true;
        }
        for a in &o.aliases {
            if name.eq_ignore_ascii_case(a) {
                return true;
            }
        }
    }
    false
}

pub fn prepare_overlays(_m: &Manifest, s: &Snapshot) -> (Vec<Collection>, HashMap<i64, Vec<String>>) {
    let simulated = s.collections.clone();
    let mut membership: HashMap<i64, Vec<String>> = HashMap::new();
    for c in &s.collections {
        if c.system || !c.dynamic {
            continue;
        }
        for &id in &c.appids {
            membership.entry(id).or_default().push(c.name.clone());
        }
    }
    (simulated, membership)
}

pub fn validate_manifest(m: &Manifest) -> Result<(), String> {
    if (m.schema != 1 && m.schema != 2)
        || m.game_count < 1
        || m.game_count > 100_000
        || m.game_count != m.games.len()
    {
        return Err("分类配置数量/格式不符".to_string());
    }
    if let Some(state) = &m.collection_state {
        let mut names: HashSet<&str> = HashSet::new();
        for c in &state.collections {
            if c.dynamic || (c.system && c.id != "favorite") {
                continue;
            }
            if c.name.trim().is_empty() || !names.insert(c.name.as_str()) {
                return Err("快照静态收藏名称为空或重复".to_string());
            }
            for &id in &c.appids {
                if id <= 0 {
                    return Err("快照 AppID 无效".to_string());
                }
            }
        }
    }
    let mut seen: HashSet<i64> = HashSet::new();
    for g in &m.games {
        if g.appid <= 0
            || !seen.insert(g.appid)
            || g.target.trim().is_empty()
            || g.priority < 0
            || g.priority > 6
        {
            return Err("分类配置 AppID 重复或字段无效".to_string());
        }
    }
    let mut ns: HashSet<&str> = HashSet::new();
    for o in &m.overlays {
        if o.name.is_empty() || !ns.insert(o.name.as_str()) {
            return Err("动态收藏定义无效".to_string());
        }
    }
    let mut aliases: HashMap<String, &str> = HashMap::new();
    for o in &m.overlays {
        let all_names = std::iter::once(o.name.as_str()).chain(o.aliases.iter().map(|s| s.as_str()));
        for name in all_names {
            let key = name.trim().to_lowercase();
            if key.is_empty() {
                continue;
            }
            if let Some(&prior) = aliases.get(&key) {
                if prior != o.name {
                    return Err(format!("动态收藏别名跨规则重复：{name}"));
                }
            }
            aliases.insert(key, o.name.as_str());
        }
    }
    for g in &m.games {
        if is_overlay_name(&g.target, &m.overlays) {
            return Err("游戏主收藏不可直接指定为保留动态收藏，请使用普通后备收藏".to_string());
        }
        if g.quality_indie && (g.low_value || g.target == "低价值游戏") {
            return Err(format!("精品小游戏不能同时标为低价值：{}", g.name));
        }
    }
    Ok(())
}
