//! Free-license removal gate, mirroring `removal.go`.
//!
//! No Steam collection is touched here: the only mutating bridge op is
//! `remove-free-app`, reachable only after a fresh, account-bound re-check.
//! A journal is written before and after every confirmed step so an interrupted
//! run can be reconciled against Steam by hand.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::engine::{utc_stamp, Engine};
use crate::model::{norm_ids, App, Game, Manifest, Snapshot};
use crate::prices::{now_rfc3339, PriceInfo};
use crate::shared::write_json_atomic;
use crate::transport::Evaluator;

const MAX_SELECTION: usize = 50;
const ELIGIBLE_REASON: &str = "当前国区免费、无最后游玩记录，Steam 确认可移除免费许可证";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NativeLicense {
    pub appid: i64,
    #[serde(rename = "free_removable")]
    pub free_removable: bool,
    #[serde(rename = "master_appid")]
    pub master_appid: i64,
    pub subscribed: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemovalChoice {
    pub appid: i64,
    pub name: String,
    pub eligible: bool,
    pub reason: String,
    pub price: PriceInfo,
    pub native: NativeLicense,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemovalPlan {
    pub token: String,
    pub account: String,
    pub created_at: String,
    pub items: Vec<RemovalChoice>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemovalResult {
    pub appid: i64,
    pub name: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemovalJournal {
    pub account: String,
    pub created_at: String,
    pub plan: Option<RemovalPlan>,
    pub results: Vec<RemovalResult>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NativeLicenseResponse {
    items: Vec<NativeLicense>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RemoveReply {
    appid: i64,
    removed: bool,
    result: i64,
}

fn removal_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(demo|benchmark|playtest|test server|public test)\b|试玩|体验版|性能测试")
            .expect("valid removal regex")
    })
}

// Engine::snapshot needs &mut self and read_account is module-private, while
// this gate takes &Engine. Both are reachable through the public fields without
// mutating the engine: the evaluator accepts the same snapshot payload, and
// account_reader mirrors read_account's fallback to platform detection.
fn evaluator(engine: &Engine) -> Result<&dyn Evaluator, String> {
    engine
        .eval
        .as_deref()
        .ok_or_else(|| "请先连接 Steam".to_string())
}

fn read_account(engine: &Engine) -> Result<String, String> {
    match &engine.account_reader {
        Some(reader) => reader(),
        None => crate::platform::current_account(),
    }
}

fn snapshot(engine: &Engine) -> Result<Snapshot, String> {
    let value = evaluator(engine)?.eval(json!({
        "op": "snapshot",
        "overlays": &engine.overlays,
    }))?;
    let mut snap: Snapshot = serde_json::from_value(value).map_err(|e| e.to_string())?;
    let current = read_account(engine)?;
    if !engine.account.is_empty() && engine.account != current {
        return Err("Steam 当前账号发生变化，已停止".to_string());
    }
    snap.account = current;
    if snap.schema != 1 || snap.apps.is_empty() {
        return Err("不支持的库数据格式".to_string());
    }
    Ok(snap)
}

/// Empty reason means the app passed every gate. Cheap manifest/app checks run
/// before the native-license and store checks, matching the Go gate order.
pub fn removal_reason(
    g: &Game,
    app: &App,
    price: &PriceInfo,
    native: &NativeLicense,
) -> String {
    if removal_name_re().is_match(&app.name) {
        return "试玩或测试程序，保留在对应系列/厂商".to_string();
    }
    if g.protect {
        return "清单标记为保护游戏".to_string();
    }
    if app.last_played > 0 {
        return "已有最后游玩记录".to_string();
    }
    if g.keep_primary {
        return "主要系列/保留游戏，不能批量移除".to_string();
    }
    if !native.error.is_empty() {
        return format!("原生许可证读取失败：{}", native.error);
    }
    if !native.free_removable || !native.subscribed || native.master_appid != 0 {
        return "Steam 未确认独立的可移除免费许可证，或该内容从属于其他应用".to_string();
    }
    if !price.error.is_empty() || !price.available {
        return "中国区商店无法确认当前可获取".to_string();
    }
    if !price.free || price.original_cny > 0.0 || price.final_cny > 0.0 {
        return "当前不是免费游戏，或免费标记与付费报价冲突".to_string();
    }
    if price.app_type != "game" {
        return "不是已确认的主体游戏；试玩、工具和附属内容跳过".to_string();
    }
    String::new()
}

/// Build an account-bound preview for 1–50 apps. Selection order is preserved
/// even though store lookups are sequential, and the expiry clock starts only
/// after every check has finished.
pub fn check_removal(
    engine: &Engine,
    ids: &[i64],
    m: &Manifest,
    fetch: &dyn Fn(i64) -> PriceInfo,
) -> Result<RemovalPlan, String> {
    let ids = norm_ids(ids);
    if ids.is_empty() || ids.len() > MAX_SELECTION {
        return Err("请每批选择 1–50 款游戏".to_string());
    }
    let snapshot = snapshot(engine)?;
    let account = snapshot.account.clone();

    let raw = evaluator(engine)?.eval(json!({
        "op": "removal-check",
        "appids": &ids,
    }))?;
    let licenses: NativeLicenseResponse =
        serde_json::from_value(raw).map_err(|e| e.to_string())?;

    let known: HashMap<i64, Game> = m.games.iter().map(|g| (g.appid, g.clone())).collect();
    let owned: HashMap<i64, &App> = snapshot.apps.iter().map(|a| (a.appid, a)).collect();
    let native: HashMap<i64, NativeLicense> = licenses
        .items
        .into_iter()
        .map(|n| (n.appid, n))
        .collect();

    let mut token_bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut token_bytes);
    let mut plan = RemovalPlan {
        token: hex::encode(token_bytes),
        account,
        created_at: String::new(),
        items: Vec::with_capacity(ids.len()),
    };

    for id in ids {
        let Some(app) = owned.get(&id) else {
            plan.items.push(RemovalChoice {
                appid: id,
                reason: "当前库未找到".to_string(),
                ..Default::default()
            });
            continue;
        };
        let price = fetch(id);
        let g = known.get(&id).cloned().unwrap_or_default();
        let n = native.get(&id).cloned().unwrap_or_default();
        let mut reason = removal_reason(&g, app, &price, &n);
        let eligible = reason.is_empty();
        if eligible {
            reason = ELIGIBLE_REASON.to_string();
        }
        plan.items.push(RemovalChoice {
            appid: id,
            name: app.name.clone(),
            eligible,
            reason,
            price,
            native: n,
        });
    }
    // The confirmation window starts when checks finish, not before slow reads.
    plan.created_at = now_rfc3339();
    Ok(plan)
}

/// Execute a confirmed preview. Expiry is five minutes, the account must still
/// match, and every eligible item is re-checked live before removal. Each step
/// is journalled before and after the bridge call; an uncertain reply stops the
/// whole batch.
pub fn remove_selected(
    engine: &Engine,
    p: &RemovalPlan,
    m: &Manifest,
    fetch: &dyn Fn(i64) -> PriceInfo,
) -> Result<Vec<RemovalResult>, String> {
    let created = DateTime::parse_from_rfc3339(&p.created_at)
        .map_err(|_| "移除预览已过期，请重新检查".to_string())?
        .with_timezone(&Utc);
    if Utc::now().signed_duration_since(created) > ChronoDuration::minutes(5) {
        return Err("移除预览已过期，请重新检查".to_string());
    }
    if read_account(engine)? != p.account {
        return Err("账号已变化，请重新检查".to_string());
    }

    let ids: Vec<i64> = p
        .items
        .iter()
        .filter(|item| item.eligible)
        .map(|item| item.appid)
        .collect();
    if ids.is_empty() {
        return Err("没有通过检查的免费游戏".to_string());
    }

    // Recheck both the live store and the native license after confirmation.
    let fresh = check_removal(engine, &ids, m, fetch)?;
    if fresh.account != p.account {
        return Err("账号已变化，请重新检查".to_string());
    }
    for item in &fresh.items {
        if !item.eligible {
            return Err(format!(
                "{} 状态已变化：{}；本批未执行",
                item.name, item.reason
            ));
        }
    }

    let mut journal = RemovalJournal {
        account: p.account.clone(),
        created_at: now_rfc3339(),
        plan: Some(fresh.clone()),
        results: Vec::new(),
    };
    let path = Path::new(&engine.home)
        .join("removals")
        .join(format!("{}.json", utc_stamp()));
    write_json_atomic(&path, &journal).map_err(|e| format!("无法写入操作日志，未执行：{e}"))?;

    for item in &fresh.items {
        match read_account(engine) {
            Ok(ref current) if current == &p.account => {}
            _ => return Err("账号发生变化，停止后续移除".to_string()),
        }

        let mut row = RemovalResult {
            appid: item.appid,
            name: item.name.clone(),
            status: "started".to_string(),
            detail: "已记录请求；若工具异常退出，请先重新读取 Steam 核实".to_string(),
        };
        journal.results.push(row.clone());
        write_json_atomic(&path, &journal)?;

        let reply = evaluator(engine)?
            .eval(json!({
                "op": "remove-free-app",
                "appid": item.appid,
                "confirm": "REMOVE_FREE_APP",
            }))
            .and_then(|value| {
                serde_json::from_value::<RemoveReply>(value).map_err(|e| e.to_string())
            });
        match reply {
            Ok(r) if r.removed && r.appid == item.appid && r.result == 1 => {
                row.status = "removed".to_string();
                row.detail = "Steam 已确认移除免费许可证".to_string();
            }
            Ok(_) => {
                row.status = "failed_or_unknown".to_string();
                row.detail = "结果未确认，已停止后续移除，请重新读取核实".to_string();
            }
            Err(e) => {
                row.status = "failed_or_unknown".to_string();
                row.detail = format!("结果未确认，已停止后续移除，请重新读取核实：{e}");
            }
        }
        *journal.results.last_mut().expect("row was just pushed") = row.clone();
        write_json_atomic(&path, &journal)?;
        if row.status != "removed" {
            return Err(row.detail);
        }
    }
    Ok(journal.results)
}
