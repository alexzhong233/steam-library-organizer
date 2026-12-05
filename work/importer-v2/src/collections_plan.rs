use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{
    audit, fingerprint, manifest_digest, norm_ids, same_ids, union_ids, Action, App, Audit,
    Collection, Game, Manifest, Preview, Snapshot,
};
use crate::policy::validate_manifest;
use crate::prices::PriceInfo;

pub fn snapshot_manifest(s: Snapshot) -> Manifest {
    let mut collection_order: Vec<String> = Vec::new();
    let mut members: HashMap<i64, Vec<String>> = HashMap::new();
    for c in &s.collections {
        if !c.dynamic && (!c.system || c.id == "favorite") {
            collection_order.push(c.name.clone());
            for &id in &c.appids {
                members.entry(id).or_default().push(c.name.clone());
            }
        }
    }
    let games: Vec<Game> = s
        .apps
        .iter()
        .map(|app| {
            let target = members
                .get(&app.appid)
                .and_then(|v| v.first())
                .cloned()
                .unwrap_or_else(|| "未分类".to_string());
            Game {
                appid: app.appid,
                name: app.name.clone(),
                target,
                priority: 6,
                ..Default::default()
            }
        })
        .collect();
    let game_count = games.len();
    Manifest {
        schema: 2,
        collection_state: Some(s),
        game_count,
        games,
        collection_order,
        ..Default::default()
    }
}

pub fn enrich_manifest(m: &mut Manifest, prices: &HashMap<i64, PriceInfo>) {
    for g in &mut m.games {
        if let Some(p) = prices.get(&g.appid) {
            if !p.publishers.is_empty() {
                g.publishers = p.publishers.clone();
            }
            if !p.developers.is_empty() {
                g.developers = p.developers.clone();
            }
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GroupedDeliverable {
    collections: Vec<GroupedCollection>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GroupedCollection {
    name: String,
    games: Vec<Game>,
}

pub fn normalize_import(raw: &[u8], current: &Snapshot) -> Result<Manifest, String> {
    let probe: HashMap<String, Value> =
        serde_json::from_slice(raw).map_err(|e| e.to_string())?;

    if matches!(probe.get("membership_complete"), Some(Value::Bool(false))) {
        return Err("离线缓存缺少完整成员信息，请先读取 Steam 并导出收藏快照后导入".to_string());
    }
    if probe.contains_key("games") {
        let mut m: Manifest = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
        if m.game_count > 0 {
            validate_manifest(&m)?;
            return Ok(m);
        }
        if !m.games.is_empty() {
            m.schema = 2;
            m.game_count = m.games.len();
            for g in &mut m.games {
                if g.target.is_empty() {
                    g.target = "待整理｜导入游戏".to_string();
                    g.priority = 6;
                    g.protect = true;
                }
            }
            validate_manifest(&m)?;
            return Ok(m);
        }
    }

    let mut s: Snapshot = if let Some(snap_val) = probe.get("snapshot") {
        serde_json::from_value(snap_val.clone()).map_err(|e| e.to_string())?
    } else if probe.contains_key("collections") {
        serde_json::from_slice(raw).map_err(|e| e.to_string())?
    } else {
        return Err("支持分类规则、Steam 库导出和收藏快照 JSON".to_string());
    };

    if let Ok(grouped) = serde_json::from_slice::<GroupedDeliverable>(raw) {
        let mut m = Manifest {
            schema: 2,
            ..Default::default()
        };
        for c in grouped.collections {
            for mut g in c.games {
                if g.target.is_empty() {
                    g.target = c.name.clone();
                }
                m.games.push(g);
            }
        }
        if !m.games.is_empty() {
            m.game_count = m.games.len();
            validate_manifest(&m)?;
            return Ok(m);
        }
    }

    if s.collections.is_empty() {
        return Err("收藏快照为空".to_string());
    }
    for c in &mut s.collections {
        if let Some(f) = &c.filter {
            let is_empty_obj = matches!(f, Value::Object(m) if m.is_empty());
            if !f.is_null() && !is_empty_obj {
                c.dynamic = true;
            }
        }
    }
    if s.apps.is_empty() {
        s.apps = current.apps.clone();
    }
    if s.apps.is_empty() {
        let mut seen: HashSet<i64> = HashSet::new();
        for c in &s.collections {
            for &id in &c.appids {
                if seen.insert(id) {
                    s.apps.push(App {
                        appid: id,
                        name: format!("App {id}"),
                        ..Default::default()
                    });
                }
            }
        }
    }
    let m = snapshot_manifest(s);
    validate_manifest(&m)?;
    Ok(m)
}

pub fn build_collection_preview(m: &Manifest, s: &Snapshot) -> Preview {
    let mut p = Preview {
        schema: 2,
        collection_state: m.collection_state.clone(),
        account: s.account.clone(),
        manifest_sha256: manifest_digest(m),
        manifest_count: m.game_count,
        library_count: s.apps.len(),
        snapshot_fingerprint: fingerprint(s),
        ..Default::default()
    };

    if s.account.is_empty() || s.account == "0" {
        p.blocked.push("未确认 Steam 当前账号".to_string());
    }
    let Some(state) = &m.collection_state else {
        return p;
    };
    if !state.account.is_empty() && state.account != s.account {
        p.blocked
            .push("收藏快照属于其他账号，不能保存到当前账号".to_string());
    }

    let owned: HashSet<i64> = s.apps.iter().map(|a| a.appid).collect();
    for g in &m.games {
        if owned.contains(&g.appid) {
            p.effective_targets.insert(g.appid, g.target.clone());
            p.found_total += 1;
        } else {
            p.missing.push(g.clone());
        }
    }
    p.scope_count = p.effective_targets.len();
    if p.found_total * 100 < m.game_count * 80 {
        p.blocked
            .push("快照游戏与当前库匹配不足 80%，请核对账号和库范围".to_string());
    }

    let mut desired: HashMap<String, Collection> = HashMap::new();
    for c in &state.collections {
        if c.dynamic || (c.system && c.id != "favorite") {
            continue;
        }
        let mut c2 = c.clone();
        let ids: Vec<i64> = c2
            .appids
            .iter()
            .copied()
            .filter(|id| owned.contains(id))
            .collect();
        c2.appids = norm_ids(&ids);
        desired.insert(c2.name.clone(), c2);
    }

    let mut live = s.collections.clone();
    let mut names: Vec<String> = desired.keys().cloned().collect();
    names.sort();

    for n in &names {
        let want = &desired[n];
        let mut idx: Option<usize> = None;
        for (i, c) in live.iter().enumerate() {
            if (c.name == *n && (!c.system || c.id == "favorite"))
                || (want.id == "favorite" && c.id == "favorite")
            {
                if idx.is_some() {
                    p.blocked.push(format!("收藏名称重复：{n}"));
                }
                idx = Some(i);
            } else if !c.system && c.name.eq_ignore_ascii_case(n) {
                p.blocked.push(format!("收藏名称大小写冲突：{n}"));
            }
        }
        let Some(i) = idx else {
            if want.appids.is_empty() {
                continue;
            }
            let id = if want.id == "favorite" {
                "favorite".to_string()
            } else {
                String::new()
            };
            p.actions.push(Action {
                phase: "ensure_target".to_string(),
                id,
                name: n.clone(),
                before: Vec::new(),
                after: want.appids.clone(),
                ..Default::default()
            });
            live.push(Collection {
                id: format!("@new:{n}"),
                name: n.clone(),
                editable: true,
                appids: want.appids.clone(),
                ..Default::default()
            });
            continue;
        };
        if live[i].dynamic {
            p.blocked
                .push(format!("静态快照目标与当前动态收藏重名：{n}"));
            continue;
        }
        let after = union_ids(&live[i].appids, &want.appids);
        if !same_ids(&live[i].appids, &after) {
            if !live[i].editable {
                p.blocked.push(format!("收藏不可编辑：{n}"));
            }
            p.actions.push(Action {
                phase: "ensure_target".to_string(),
                id: live[i].id.clone(),
                name: live[i].name.clone(),
                before: live[i].appids.clone(),
                after: after.clone(),
                ..Default::default()
            });
            live[i].appids = after;
        }
    }

    for c in &live {
        if c.dynamic || (c.system && c.id != "favorite") {
            continue;
        }
        let mut want_opt = desired.get(&c.name);
        if c.id == "favorite" {
            for d in desired.values() {
                if d.id == "favorite" {
                    want_opt = Some(d);
                }
            }
        }
        let exists = want_opt.is_some();
        let wanted: HashSet<i64> = want_opt
            .map(|w| w.appids.iter().copied().collect())
            .unwrap_or_default();
        let after: Vec<i64> = c
            .appids
            .iter()
            .copied()
            .filter(|id| !p.effective_targets.contains_key(id) || wanted.contains(id))
            .collect();
        if !exists && after.is_empty() && !c.system {
            if !c.deletable {
                p.blocked.push(format!("收藏不可删除：{}", c.name));
                continue;
            }
            p.actions.push(Action {
                phase: "delete_collection".to_string(),
                id: c.id.clone(),
                name: c.name.clone(),
                before: c.appids.clone(),
                after: Vec::new(),
                ..Default::default()
            });
            continue;
        }
        let after_norm = norm_ids(&after);
        if !same_ids(&c.appids, &after_norm) {
            if !c.editable {
                p.blocked.push(format!("收藏不可编辑：{}", c.name));
            }
            p.actions.push(Action {
                phase: "reconcile".to_string(),
                id: c.id.clone(),
                name: c.name.clone(),
                before: c.appids.clone(),
                after: after_norm,
                ..Default::default()
            });
        }
    }
    p
}

pub fn audit_preview(s: &Snapshot, p: &Preview, before: Option<&Snapshot>) -> Audit {
    let Some(state) = &p.collection_state else {
        return audit(s, &p.effective_targets, before, &p.overlay_specs);
    };
    let empty_targets: BTreeMap<i64, String> = BTreeMap::new();
    let mut a = audit(s, &empty_targets, before, &[]);
    a.scope = p.effective_targets.len();
    a.problems.clear();
    a.verified.clear();

    let mut desired: HashMap<i64, Vec<String>> = HashMap::new();
    let mut actual: HashMap<i64, Vec<String>> = HashMap::new();
    for c in &state.collections {
        if c.dynamic || (c.system && c.id != "favorite") {
            continue;
        }
        for &id in &c.appids {
            desired.entry(id).or_default().push(c.name.clone());
        }
    }
    for c in &s.collections {
        if c.dynamic || (c.system && c.id != "favorite") {
            continue;
        }
        for &id in &c.appids {
            actual.entry(id).or_default().push(c.name.clone());
        }
    }
    for &id in p.effective_targets.keys() {
        let mut d = desired.remove(&id).unwrap_or_default();
        let mut ac = actual.remove(&id).unwrap_or_default();
        d.sort();
        ac.sort();
        if d == ac {
            a.verified.push(id);
        } else {
            let mut probs = vec![format!("expected: {}", d.join(", "))];
            probs.extend(ac);
            a.problems.insert(id, probs);
        }
    }
    let base = audit(s, &p.effective_targets, before, &[]);
    a.outside_unchanged = base.outside_unchanged;
    a.overlay_problems = base.overlay_problems;
    a
}
