//! Library/cache export and removal-review artefacts.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::{backup_raw, local_rfc3339, utc_stamp, Engine, RawCollection};
use crate::model::{norm_ids, App, Game, Manifest};
use crate::policy::validate_manifest;
use crate::shared::write_json_atomic;

pub fn load_configured_manifest(path: &str) -> Result<(Manifest, String), String> {
    if path.is_empty() {
        return Ok((
            Manifest {
                schema: 2,
                games: Vec::new(),
                ..Default::default()
            },
            "Steam 当前收藏".to_string(),
        ));
    }
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    validate_manifest(&manifest)?;
    Ok((manifest, path.to_string()))
}

fn export_dir(home: &str, kind: &str) -> String {
    Path::new(home)
        .join("exports")
        .join(format!("{kind}-{}", utc_stamp()))
        .display()
        .to_string()
}

pub fn export_library(engine: &mut Engine, manifest: &Manifest) -> Result<String, String> {
    let saved = std::mem::take(&mut engine.overlays);
    let result = export_library_body(engine, manifest);
    engine.overlays = saved;
    result
}

fn export_library_body(engine: &mut Engine, manifest: &Manifest) -> Result<String, String> {
    let snapshot = engine.snapshot()?;
    let dir = export_dir(&engine.home, "library");

    let exported_at = local_rfc3339();
    let files: [(&str, Value); 3] = [
        (
            "library-export.json",
            serde_json::json!({
                "schema": 2,
                "kind": "steam-library-export",
                "exported_at": &exported_at,
                "snapshot": &snapshot,
                "membership_complete": true,
                "availability_verified": false,
            }),
        ),
        (
            "games.json",
            serde_json::json!({
                "schema": 1,
                "account": &snapshot.account,
                "games": &snapshot.apps,
            }),
        ),
        (
            "collections.json",
            serde_json::json!({
                "schema": 1,
                "account": &snapshot.account,
                "collections": &snapshot.collections,
            }),
        ),
    ];
    for (name, data) in &files {
        write_json_atomic(&Path::new(&dir).join(*name), data)?;
    }

    let mut known: HashMap<i64, Game> = HashMap::with_capacity(manifest.games.len());
    for game in &manifest.games {
        known.insert(game.appid, game.clone());
    }
    let mut edited = manifest.clone();
    edited.games = Vec::with_capacity(snapshot.apps.len());
    for app in &snapshot.apps {
        let mut game = known.get(&app.appid).cloned().unwrap_or_else(|| Game {
            appid: app.appid,
            name: app.name.clone(),
            target: "待整理｜新增游戏".to_string(),
            priority: 0,
            protect: true,
            reason: "新增游戏缺少商店及许可证证据；默认保护，等待手动分类".to_string(),
            ..Default::default()
        });
        game.name = app.name.clone();
        edited.games.push(game);
    }
    edited.game_count = edited.games.len();
    write_json_atomic(
        &Path::new(&dir).join("editable-classification.json"),
        &edited,
    )?;
    backup_raw(engine, Path::new(&dir))?;
    Ok(dir)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RemovalItem {
    pub appid: i64,
    pub name: String,
    pub status: String,
    pub reasons: Vec<String>,
    pub last_played: i64,
}

pub fn export_removal_review(engine: &mut Engine, manifest: &Manifest) -> Result<String, String> {
    let saved = std::mem::take(&mut engine.overlays);
    let result = export_removal_review_body(engine, manifest);
    engine.overlays = saved;
    result
}

fn export_removal_review_body(engine: &mut Engine, manifest: &Manifest) -> Result<String, String> {
    let snapshot = engine.snapshot()?;
    let apps: HashMap<i64, &App> = snapshot.apps.iter().map(|app| (app.appid, app)).collect();

    let mut items: Vec<RemovalItem> = Vec::new();
    for game in &manifest.games {
        let Some(app) = apps.get(&game.appid) else {
            continue;
        };
        if !game.free_candidate && !game.protect {
            continue;
        }
        let mut status = "review_required_no_removal_permission";
        let mut reasons = vec![
            "当前免费、未玩且可重新获取只描述现状；未来短期是否转付费或下架不可由此清单保证".to_string(),
            "移除前必须确认许可证来源、是否为限时免费领取、以及许可证中是否包含其他应用".to_string(),
            "尚未验证许可证来源和包内其他游戏；不得按 AppID 直接移除许可证".to_string(),
        ];
        if game.protect {
            status = "protected_do_not_remove";
            let mut protected = game.protection_reasons.clone();
            protected.extend(reasons);
            reasons = protected;
        }
        if app.last_played > 0 {
            status = "protected_do_not_remove";
            reasons.insert(0, "有最新游玩记录".to_string());
        }
        items.push(RemovalItem {
            appid: game.appid,
            name: app.name.clone(),
            status: status.to_string(),
            reasons,
            last_played: app.last_played,
        });
    }

    let dir = export_dir(&engine.home, "removal-review");
    write_json_atomic(
        &Path::new(&dir).join("removal-review.json"),
        &serde_json::json!({
            "schema": 1,
            "account": &snapshot.account,
            "research_date": &manifest.research_date,
            "exported_at": &local_rfc3339(),
            "execution_supported": false,
            "future_short_term_status_guaranteed": false,
            "items": &items,
        }),
    )?;
    Ok(dir)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CacheValue {
    value: String,
    #[serde(rename = "is_deleted")]
    is_deleted: bool,
}

pub fn export_cache(
    root: &str,
    account: &str,
    home: &str,
    manifest: &Manifest,
) -> Result<String, String> {
    if account.parse::<u32>().is_err() || account == "0" {
        return Err("请输入有效的 Steam userdata 数字账号目录 ID".to_string());
    }

    let source = Path::new(root)
        .join("userdata")
        .join(account)
        .join("config")
        .join("cloudstorage")
        .join("cloud-storage-namespace-1.json");
    let bytes = fs::read(&source).map_err(|e| e.to_string())?;
    let pairs: Vec<Vec<Value>> = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;

    let mut collections: Vec<RawCollection> = Vec::new();
    let mut ids: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    let mut malformed: i64 = 0;
    for pair in &pairs {
        if pair.len() != 2 {
            malformed += 1;
            continue;
        }
        let Ok(key) = serde_json::from_value::<String>(pair[0].clone()) else {
            continue;
        };
        if !key.starts_with("user-collections.") {
            continue;
        }
        let value: CacheValue = match serde_json::from_value(pair[1].clone()) {
            Ok(value) => value,
            Err(_) => {
                malformed += 1;
                continue;
            }
        };
        if value.is_deleted {
            continue;
        }
        let mut collection: RawCollection = match serde_json::from_str(&value.value) {
            Ok(collection) => collection,
            Err(_) => {
                malformed += 1;
                continue;
            }
        };
        if collection.id.is_empty() {
            collection.id = key
                .strip_prefix("user-collections.")
                .unwrap_or("")
                .to_string();
        }
        for id in collection.added.iter().chain(collection.removed.iter()) {
            if *id > 0 {
                ids.insert(*id);
            }
        }
        collections.push(collection);
    }

    let mut names: HashMap<i64, String> = HashMap::with_capacity(manifest.games.len());
    for game in &manifest.games {
        names.insert(game.appid, game.name.clone());
    }
    let ordered: Vec<i64> = ids.iter().copied().collect();
    let mut apps: Vec<App> = Vec::new();
    for id in norm_ids(&ordered) {
        let name = names
            .get(&id)
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("App {id}"));
        apps.push(App {
            appid: id,
            name,
            ..Default::default()
        });
    }

    let dir = export_dir(home, "cache");
    write_json_atomic(
        &Path::new(&dir).join("cache-export.json"),
        &serde_json::json!({
            "schema": 1,
            "kind": "steam-cache-export",
            "account": account,
            "source": source.display().to_string(),
            "exported_at": &local_rfc3339(),
            "membership_complete": false,
            "ownership_proven": false,
            "collections": &collections,
            "appids_seen_in_cache": &apps,
            "malformed_entries": malformed,
            "notes": [
                "动态收藏仅能读取规则和明确加入/排除项，不能在离线缓存中重算全体成员",
                "AppID 出现在排除列表不等于当前拥有该游戏",
                "完整已拥有游戏列表请使用在线导出功能",
            ],
        }),
    )?;
    let engine = Engine {
        root: root.to_string(),
        home: home.to_string(),
        account: account.to_string(),
        ..Default::default()
    };
    backup_raw(&engine, Path::new(&dir))?;
    Ok(dir)
}

impl Engine {
    pub fn export_library(&mut self, manifest: &Manifest) -> Result<String, String> {
        export_library(self, manifest)
    }

    pub fn export_removal_review(&mut self, manifest: &Manifest) -> Result<String, String> {
        export_removal_review(self, manifest)
    }
}
