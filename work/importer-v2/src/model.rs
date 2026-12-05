use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::collections_plan::build_collection_preview;
use crate::policy::{prepare_overlays, Overlay, Projection};

pub(crate) fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Game {
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub publishers: Vec<String>,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub developers: Vec<String>,
    #[serde(deserialize_with = "null_as_default")]
    pub appid: i64,
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub target: String,
    #[serde(deserialize_with = "null_as_default")]
    pub priority: i64,
    #[serde(deserialize_with = "null_as_default")]
    pub keep_primary: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub protect: bool,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub protection_reasons: Vec<String>,
    #[serde(deserialize_with = "null_as_default")]
    pub quality_indie: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub low_value: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub free_candidate: bool,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "String::is_empty")]
    pub future_availability_risk: String,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "String::is_empty")]
    pub played_target: String,
    #[serde(deserialize_with = "null_as_default")]
    pub dynamic_only_if_matched: bool,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "String::is_empty")]
    pub series: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Manifest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection_state: Option<Snapshot>,
    #[serde(deserialize_with = "null_as_default")]
    pub schema: i64,
    #[serde(deserialize_with = "null_as_default")]
    pub research_date: String,
    #[serde(deserialize_with = "null_as_default")]
    pub game_count: usize,
    #[serde(deserialize_with = "null_as_default")]
    pub games: Vec<Game>,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<Overlay>,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub collection_order: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct App {
    #[serde(deserialize_with = "null_as_default")]
    pub appid: i64,
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub last_played: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playtime_minutes: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Collection {
    #[serde(deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub dynamic: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub system: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub editable: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub deletable: bool,
    pub filter: Option<Value>,
    #[serde(deserialize_with = "null_as_default")]
    pub appids: Vec<i64>,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub explicit_added: Vec<i64>,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub explicit_removed: Vec<i64>,
    #[serde(deserialize_with = "null_as_default")]
    pub filter_captured: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Snapshot {
    #[serde(deserialize_with = "null_as_default")]
    pub schema: i64,
    #[serde(deserialize_with = "null_as_default")]
    pub account: String,
    #[serde(deserialize_with = "null_as_default")]
    pub apps: Vec<App>,
    #[serde(deserialize_with = "null_as_default")]
    pub collections: Vec<Collection>,
    #[serde(deserialize_with = "null_as_default", skip_serializing_if = "Vec::is_empty")]
    pub overlay_projections: Vec<Projection>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Action {
    pub phase: String,
    #[serde(skip_serializing_if = "is_false")]
    pub overlay: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub before_name: String,
    #[serde(skip_serializing_if = "is_false")]
    pub recovery: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub name: String,
    pub before: Vec<i64>,
    pub after: Vec<i64>,
    pub freeze_dynamic: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub restore_dynamic: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub explicit_added: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub explicit_removed: Vec<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Preview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection_state: Option<Snapshot>,
    pub schema: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overlay_specs: Vec<Overlay>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dynamic_only_appids: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub free_candidate_appids: Vec<i64>,
    pub account: String,
    pub manifest_sha256: String,
    pub pilot: bool,
    pub manifest_count: usize,
    pub library_count: usize,
    pub found_total: usize,
    pub scope_count: usize,
    pub missing: Vec<Game>,
    pub played_promoted_appids: Vec<i64>,
    pub unresolved_availability: usize,
    pub effective_targets: BTreeMap<i64, String>,
    pub actions: Vec<Action>,
    pub blocked: Vec<String>,
    pub snapshot_fingerprint: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Audit {
    pub scope: usize,
    pub verified: Vec<i64>,
    pub problems: BTreeMap<i64, Vec<String>>,
    pub outside_unchanged: bool,
    pub overlay_problems: Vec<String>,
}

pub fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn norm_ids(xs: &[i64]) -> Vec<i64> {
    let set: BTreeSet<i64> = xs.iter().copied().collect();
    set.into_iter().collect()
}

pub fn same_ids(a: &[i64], b: &[i64]) -> bool {
    norm_ids(a) == norm_ids(b)
}

pub fn union_ids(a: &[i64], b: &[i64]) -> Vec<i64> {
    let mut set: BTreeSet<i64> = a.iter().copied().collect();
    set.extend(b.iter().copied());
    set.into_iter().collect()
}

fn canonical_json(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for k in keys {
                out.insert(k.clone(), canonical_json(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

pub fn same_filter(a: &Option<Value>, b: &Option<Value>) -> bool {
    let ca = canonical_json(a.as_ref().unwrap_or(&Value::Null));
    let cb = canonical_json(b.as_ref().unwrap_or(&Value::Null));
    ca == cb
}

pub fn usable_filter(f: &Option<Value>) -> bool {
    match f {
        Some(Value::Object(map)) => matches!(map.get("filterGroups"), Some(v) if !v.is_null()),
        _ => false,
    }
}

#[derive(Serialize)]
struct FingerprintInput<'a> {
    account: &'a str,
    apps: Vec<i64>,
    collections: Vec<Collection>,
}

pub fn fingerprint(s: &Snapshot) -> String {
    let ids: Vec<i64> = s.apps.iter().map(|a| a.appid).collect();
    let mut cs = s.collections.clone();
    cs.sort_by(|a, b| a.id.cmp(&b.id));
    for c in &mut cs {
        c.appids = norm_ids(&c.appids);
        c.filter = c.filter.as_ref().map(canonical_json);
    }
    let payload = FingerprintInput {
        account: &s.account,
        apps: norm_ids(&ids),
        collections: cs,
    };
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    digest(&bytes)
}

pub fn manifest_digest(m: &Manifest) -> String {
    let bytes = serde_json::to_vec(m).unwrap_or_default();
    digest(&bytes)
}

pub fn build_preview(m: &Manifest, s: &Snapshot, pilot: bool) -> Preview {
    if m.collection_state.is_some() {
        return build_collection_preview(m, s);
    }
    let mut p = Preview {
        schema: 2,
        overlay_specs: m.overlays.clone(),
        account: s.account.clone(),
        manifest_sha256: manifest_digest(m),
        pilot,
        manifest_count: m.game_count,
        snapshot_fingerprint: fingerprint(s),
        ..Default::default()
    };

    let mut library: HashMap<i64, &App> = HashMap::with_capacity(s.apps.len());
    for a in &s.apps {
        library.insert(a.appid, a);
    }
    p.library_count = library.len();
    for g in &m.games {
        if library.contains_key(&g.appid) {
            p.found_total += 1;
        }
    }
    if p.found_total * 100 < m.game_count * 80 {
        p.blocked.push(
            "库中匹配不足清单的 80%；可能是错误账号、库未载入或导出范围不同。未启用写入。"
                .to_string(),
        );
    }
    if s.account.is_empty() || s.account == "0" {
        p.blocked
            .push("未能确认 Windows Steam 当前账号，未启用写入。".to_string());
    }

    let (mut simulated, overlay_membership) = prepare_overlays(m, s);
    let games: Vec<Game> = if pilot {
        let mut filtered: Vec<Game> = m
            .games
            .iter()
            .filter(|g| g.target.contains("Call of Duty"))
            .cloned()
            .collect();
        filtered.sort_by_key(|g| g.appid);
        filtered.truncate(5);
        filtered
    } else {
        m.games.clone()
    };

    for g in &games {
        let Some(a) = library.get(&g.appid) else {
            p.missing.push(g.clone());
            continue;
        };
        let mut t = g.target.clone();
        if t == "未分类" {
            t.clear();
        }
        if g.protect && g.free_candidate {
            t = "免费保护｜禁止移除".to_string();
        }
        if g.priority == 4 && a.last_played > 0 {
            t = if !g.played_target.is_empty() {
                g.played_target.clone()
            } else {
                "待核实｜玩法类型".to_string()
            };
            p.played_promoted_appids.push(g.appid);
        }
        let candidate = g.free_candidate && !g.protect && a.last_played <= 0;
        if candidate {
            p.free_candidate_appids.push(g.appid);
        }
        if !candidate
            && !g.low_value
            && !g.keep_primary
            && !g.protect
            && !g.quality_indie
            && g.dynamic_only_if_matched
            && overlay_membership
                .get(&g.appid)
                .map(|v| !v.is_empty())
                .unwrap_or(false)
        {
            t.clear();
            p.dynamic_only_appids.push(g.appid);
        }
        p.effective_targets.insert(g.appid, t);
        if g.priority == 0 {
            p.unresolved_availability += 1;
        }
    }

    p.scope_count = p.effective_targets.len();
    let mut want: HashMap<String, Vec<i64>> = HashMap::new();
    for (&id, t) in &p.effective_targets {
        if !t.is_empty() {
            want.entry(t.clone()).or_default().push(id);
        }
    }

    let mut names: Vec<String> = want.keys().cloned().collect();
    let mut order: HashMap<&str, usize> = HashMap::new();
    for (i, n) in m.collection_order.iter().enumerate() {
        order.insert(n.as_str(), i);
    }
    names.sort_by(|a, b| {
        match (order.get(a.as_str()), order.get(b.as_str())) {
            (Some(ai), Some(aj)) => ai.cmp(aj),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });

    for name in &names {
        for c in &simulated {
            if !c.system && c.name != *name && c.name.eq_ignore_ascii_case(name) {
                p.blocked
                    .push(format!("目标名称与已有收藏仅大小写不同：{name}"));
            }
        }
        let mut idx: Option<usize> = None;
        for (i, c) in simulated.iter().enumerate() {
            if !c.system && c.name == *name {
                if idx.is_some() {
                    p.blocked.push(format!("目标收藏重名：{name}"));
                }
                idx = Some(i);
            }
        }
        let wanted_ids = &want[name];
        let Some(i) = idx else {
            let after = norm_ids(wanted_ids);
            p.actions.push(Action {
                phase: "ensure_target".to_string(),
                name: name.clone(),
                before: Vec::new(),
                after: after.clone(),
                ..Default::default()
            });
            simulated.push(Collection {
                id: format!("@new:{name}"),
                name: name.clone(),
                editable: true,
                deletable: true,
                appids: after,
                ..Default::default()
            });
            continue;
        };
        if simulated[i].dynamic {
            p.blocked.push(format!(
                "目标收藏“{name}”是用户动态收藏；请在 Steam 创建同名静态收藏或修改导入目标"
            ));
            continue;
        }
        let after = union_ids(&simulated[i].appids, wanted_ids);
        if !same_ids(&simulated[i].appids, &after) {
            let c = &simulated[i];
            p.actions.push(Action {
                phase: "ensure_target".to_string(),
                id: c.id.clone(),
                name: name.clone(),
                before: norm_ids(&c.appids),
                after: after.clone(),
                freeze_dynamic: c.dynamic,
                filter: c.filter.clone(),
                explicit_added: c.explicit_added.clone(),
                explicit_removed: c.explicit_removed.clone(),
                ..Default::default()
            });
            if !simulated[i].editable {
                p.blocked.push(format!("目标收藏不可编辑：{name}"));
            }
            simulated[i].appids = after;
        }
    }

    for c in &simulated {
        if c.dynamic || (c.system && c.id != "favorite") {
            continue;
        }
        let mut after: Vec<i64> = Vec::new();
        for &id in &c.appids {
            match p.effective_targets.get(&id) {
                None => after.push(id),
                Some(target) if !c.system && target == &c.name => after.push(id),
                _ => {}
            }
        }
        after = norm_ids(&after);
        if same_ids(&after, &c.appids) {
            continue;
        }
        if c.dynamic {
            if !c.deletable || !c.filter_captured {
                p.blocked
                    .push(format!("动态收藏不能安全备份/转换：{}", c.name));
            }
        } else if !c.editable {
            p.blocked.push(format!("旧收藏不可移出成员：{}", c.name));
        }
        p.actions.push(Action {
            phase: "reconcile".to_string(),
            id: c.id.clone(),
            name: c.name.clone(),
            before: norm_ids(&c.appids),
            after,
            freeze_dynamic: c.dynamic,
            filter: c.filter.clone(),
            explicit_added: c.explicit_added.clone(),
            explicit_removed: c.explicit_removed.clone(),
            ..Default::default()
        });
    }

    let mut touched: HashSet<&str> = HashSet::new();
    for act in &p.actions {
        touched.insert(act.name.as_str());
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for c in &s.collections {
        if !c.system {
            *counts.entry(c.name.as_str()).or_insert(0) += 1;
        }
    }
    let mut sorted_counts: Vec<(&str, usize)> = counts.into_iter().collect();
    sorted_counts.sort_by_key(|(name, _)| *name);
    for (name, n) in sorted_counts {
        if n > 1 && touched.contains(name) {
            p.blocked
                .push(format!("受影响的收藏存在重名，无法无歧义恢复：{name}"));
        }
    }
    p
}

pub fn audit(
    s: &Snapshot,
    targets: &BTreeMap<i64, String>,
    before: Option<&Snapshot>,
    _policies: &[Overlay],
) -> Audit {
    let mut a = Audit {
        scope: targets.len(),
        outside_unchanged: true,
        ..Default::default()
    };
    let mut allowed: HashSet<&str> = HashSet::new();
    for c in &s.collections {
        if c.dynamic && !c.system {
            allowed.insert(c.id.as_str());
        }
    }
    let mut ordinary: HashMap<i64, Vec<String>> = HashMap::new();
    let mut _over: HashMap<i64, Vec<String>> = HashMap::new();
    for c in &s.collections {
        if c.system && c.id != "favorite" {
            continue;
        }
        for &id in &c.appids {
            if !targets.contains_key(&id) {
                continue;
            }
            if allowed.contains(c.id.as_str()) {
                _over.entry(id).or_default().push(c.name.clone());
            } else {
                ordinary.entry(id).or_default().push(c.name.clone());
            }
        }
    }
    for (&id, w) in targets {
        let cs = ordinary.get(&id).cloned().unwrap_or_default();
        let ok = if w.is_empty() {
            cs.is_empty()
        } else {
            cs.len() == 1 && cs[0] == *w
        };
        if ok {
            a.verified.push(id);
        } else {
            let mut probs = vec![format!("expected primary: {w}")];
            probs.extend(cs);
            a.problems.insert(id, probs);
        }
    }
    if let Some(bef) = before {
        let live: HashMap<&str, &Collection> =
            s.collections.iter().map(|c| (c.id.as_str(), c)).collect();
        for c in &bef.collections {
            if !c.dynamic {
                continue;
            }
            let ok = match live.get(c.id.as_str()) {
                Some(after) => {
                    after.dynamic
                        && after.name == c.name
                        && same_filter(&after.filter, &c.filter)
                        && same_ids(&after.appids, &c.appids)
                }
                None => false,
            };
            if !ok {
                a.overlay_problems
                    .push(format!("用户动态收藏发生变化：{}", c.name));
            }
        }
        let signature = |snap: &Snapshot| -> String {
            let mut rows: Vec<String> = Vec::new();
            for c in &snap.collections {
                if c.dynamic {
                    continue;
                }
                for &id in &c.appids {
                    if !targets.contains_key(&id) || (c.system && c.id != "favorite") {
                        rows.push(format!("{}\x00{}\x00{}", c.name, c.system, id));
                    }
                }
            }
            rows.sort();
            rows.join("\n")
        };
        a.outside_unchanged = signature(bef) == signature(s);
    }
    a.verified.sort();
    a
}

#[allow(dead_code)]
fn _keep_unused_zero(_n: &i64) -> bool {
    is_zero_i64(_n)
}
