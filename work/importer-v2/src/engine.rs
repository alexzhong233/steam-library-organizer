//! Read/verify/apply engine, matching `engine.go`.
//!
//! Safety model:
//! * snapshot is bound to the current Steam account and dynamic filters;
//! * apply refuses blocked previews, stale previews and account changes;
//! * raw Steam cache files and a journal are written before the first mutation;
//! * every action is journalled and the result is audited against a fresh read;
//! * restore only touches collections recorded in the backup journal.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::collections_plan::audit_preview;
use crate::model::{
    build_preview, fingerprint, same_filter, usable_filter, Action, Collection, Manifest, Preview,
    Snapshot,
};
use crate::policy::Overlay;
use crate::preview::write_preview;
use crate::shared::write_json_atomic;
use crate::transport::Evaluator;

#[derive(Default)]
pub struct Engine {
    pub eval: Option<Arc<dyn Evaluator>>,
    pub root: String,
    pub home: String,
    pub account: String,
    pub overlays: Vec<Overlay>,
    pub account_reader: Option<Arc<dyn Fn() -> Result<String, String> + Send + Sync>>,
}

impl Engine {
    fn evaluator(&self) -> Result<&dyn Evaluator, String> {
        self.eval
            .as_deref()
            .ok_or_else(|| "请先连接 Steam".to_string())
    }

    fn read_account(&self) -> Result<String, String> {
        if let Some(reader) = &self.account_reader {
            (reader.as_ref())()
        } else {
            crate::platform::current_account()
        }
    }

    pub fn snapshot(&mut self) -> Result<Snapshot, String> {
        let arg = json!({"op": "snapshot", "overlays": &self.overlays});
        let value = self.evaluator()?.eval(arg)?;
        let mut snapshot: Snapshot = serde_json::from_value(value).map_err(|e| e.to_string())?;

        let current = self.read_account()?;
        if !self.account.is_empty() && self.account != current {
            return Err("Steam 当前账号发生变化，已停止".to_string());
        }
        self.account = current.clone();
        snapshot.account = current.clone();

        if snapshot.schema != 1 || snapshot.apps.is_empty() {
            return Err("不支持的库数据格式".to_string());
        }
        let mut seen: HashSet<String> = HashSet::with_capacity(snapshot.collections.len());
        for collection in &snapshot.collections {
            if collection.id.is_empty() || !seen.insert(collection.id.clone()) {
                return Err("收藏 ID 无效或重复，停止写入".to_string());
            }
        }

        // Capture the exact dynamic filter and explicit overrides from Steam's
        // own last-flushed cache. A mismatch with the live filter is a hard
        // preflight stop: the collection then stays uncaptured and uneditable.
        let raw_path = Path::new(&self.root)
            .join("userdata")
            .join(&current)
            .join("config")
            .join("cloudstorage")
            .join("cloud-storage-namespace-1.json");
        if let Ok(bytes) = fs::read(&raw_path) {
            if let Ok(pairs) = serde_json::from_slice::<Vec<Vec<Value>>>(&bytes) {
                let mut raw_collections: HashMap<String, RawCollection> = HashMap::new();
                for pair in &pairs {
                    if pair.len() != 2 {
                        continue;
                    }
                    let Ok(key) = serde_json::from_value::<String>(pair[0].clone()) else {
                        continue;
                    };
                    if !key.starts_with("user-collections.") {
                        continue;
                    }
                    let Ok(entry) = serde_json::from_value::<RawEntry>(pair[1].clone()) else {
                        continue;
                    };
                    if entry.is_deleted {
                        continue;
                    }
                    if let Ok(raw) = serde_json::from_str::<RawCollection>(&entry.value) {
                        raw_collections.insert(raw.id.clone(), raw);
                    }
                }

                for i in 0..snapshot.collections.len() {
                    if !snapshot.collections[i].dynamic {
                        continue;
                    }
                    let id = snapshot.collections[i].id.clone();
                    let name = snapshot.collections[i].name.clone();
                    let live_filter = snapshot.collections[i].filter.clone();
                    let Some(raw) = raw_collections.get(&id) else {
                        continue;
                    };
                    if raw.name != name || !usable_filter(&raw.filter) {
                        continue;
                    }
                    if !usable_filter(&live_filter) || !same_filter(&live_filter, &raw.filter) {
                        continue;
                    }
                    let collection = &mut snapshot.collections[i];
                    collection.filter = raw.filter.clone();
                    collection.explicit_added = raw.added.clone();
                    collection.explicit_removed = raw.removed.clone();
                    collection.filter_captured = true;
                }
            }
        }
        Ok(snapshot)
    }

    pub fn apply<F>(&mut self, manifest: &Manifest, pilot: bool, confirm: F) -> Result<String, String>
    where
        F: FnOnce(&Preview) -> bool,
    {
        let before = self.snapshot()?;
        let preview = build_preview(manifest, &before, pilot);
        write_preview(Path::new(&self.home), &preview, &before)?;

        if !preview.blocked.is_empty() {
            return Err(format!("预检未通过：{}", preview.blocked.join("；")));
        }

        if preview.actions.is_empty() {
            let audit = audit_preview(&before, &preview, None);
            let _ = write_json_atomic(&Path::new(&self.home).join("last-audit.json"), &audit);
            if !audit.problems.is_empty() || !audit.overlay_problems.is_empty() {
                return Err("没有可执行操作，但唯一归属审计未通过".to_string());
            }
            println!("所有已找到的清单游戏已符合目标，无需写入。");
            return Ok(String::new());
        }

        if !confirm(&preview) {
            return Err("已取消，未修改任何 Steam 收藏".to_string());
        }

        // Re-read after confirmation; the user must not edit the library in parallel.
        let check = self.snapshot()?;
        if fingerprint(&check) != preview.snapshot_fingerprint {
            return Err("预览后收藏/账号/库发生变化，请重新预览".to_string());
        }
        let refreshed = build_preview(manifest, &check, pilot);
        if preview.effective_targets != refreshed.effective_targets {
            return Err("预览后最后游玩信息发生变化，请重新预览".to_string());
        }

        let run_id = utc_stamp();
        let dir = Path::new(&self.home).join("backups").join(&run_id);
        crate::shared::ensure_private_dir(&dir)?;
        let dir_text = dir.display().to_string();
        if let Err(e) = backup_raw(self, &dir) {
            return Err(format!("备份失败，未写入 Steam：{e}（备份目录 {dir_text}）"));
        }

        let mut backup = Backup {
            schema: 1,
            run_id: run_id.clone(),
            created: local_rfc3339(),
            account: self.account.clone(),
            snapshot: before.clone(),
            preview: preview.clone(),
            journal: Vec::new(),
            status: "prepared".to_string(),
        };
        let backup_path = dir.join("backup.json");
        write_json_atomic(&backup_path, &backup)?;
        write_json_atomic(
            &Path::new(&self.home).join("last-run.json"),
            &json!({"backup": backup_path.display().to_string(), "account": &self.account}),
        )?;

        let title = format!("修改前的 Steam 收藏 · {}", self.account);
        if let Err(e) = crate::history::save_history(
            Path::new(&self.home),
            &title,
            "collections",
            "collections.json",
            &before,
        ) {
            return Err(format!("历史备份失败，未修改 Steam：{e}（备份目录 {dir_text}）"));
        }

        for (i, action) in preview.actions.iter().enumerate() {
            println!(
                "[{}/{}] {} {}（{} → {} 款）",
                i + 1,
                preview.actions.len(),
                action.phase,
                action.name,
                action.before.len(),
                action.after.len()
            );

            match self.read_account() {
                Ok(current) if current == backup.account => {}
                _ => {
                    return Err(format!(
                        "账号发生变化；执行已中止，备份保留（备份目录 {dir_text}）"
                    ))
                }
            }

            backup.journal.push(Journal {
                sequence: (i + 1) as i64,
                action: action.clone(),
                status: "started".to_string(),
                result: None,
                error: String::new(),
            });
            backup.status = "applying".to_string();
            write_json_atomic(&backup_path, &backup)?;

            match self.put(action, &run_id, (i + 1) as i64) {
                Ok(result) => {
                    if let Some(journal) = backup.journal.last_mut() {
                        journal.status = "done".to_string();
                        journal.result = Some(result);
                    }
                    write_json_atomic(&backup_path, &backup)?;
                }
                Err(e) => {
                    if let Some(journal) = backup.journal.last_mut() {
                        journal.status = "failed".to_string();
                        journal.error = e.clone();
                    }
                    backup.status = "partial".to_string();
                    let _ = write_json_atomic(&backup_path, &backup);
                    return Err(format!(
                        "在 {} 停止；已完成部分保留，可重新预览或恢复：{e}（备份目录 {dir_text}）",
                        action.name
                    ));
                }
            }
        }

        let after = match self.snapshot() {
            Ok(snapshot) => snapshot,
            Err(e) => {
                backup.status = "applied_audit_pending".to_string();
                let _ = write_json_atomic(&backup_path, &backup);
                return Err(format!("{e}（备份目录 {dir_text}）"));
            }
        };
        let audit = audit_preview(&after, &preview, Some(&before));
        if let Err(e) = write_json_atomic(&dir.join("audit.json"), &audit) {
            return Err(format!("{e}（备份目录 {dir_text}）"));
        }
        let _ = write_json_atomic(&Path::new(&self.home).join("last-audit.json"), &audit);
        if !audit.problems.is_empty()
            || !audit.overlay_problems.is_empty()
            || !audit.outside_unchanged
        {
            backup.status = "audit_failed".to_string();
            let _ = write_json_atomic(&backup_path, &backup);
            return Err(format!(
                "保存后审计未通过（{} 款归属问题，清单外未变={}）。不要宣称完成；查看 audit.json 或恢复（备份目录 {dir_text}）",
                audit.problems.len(),
                audit.outside_unchanged
            ));
        }

        backup.status = "verified_live".to_string();
        write_json_atomic(&backup_path, &backup)?;

        println!(
            "当前 Steam 内存状态验证：{}/{} 款主收藏/动态例外正确；清单外普通收藏成员关系未变。",
            audit.verified.len(),
            audit.scope
        );
        println!("仍需正常重启 Steam、等待同步，然后用菜单 6 检查持久化。获取状态待核实的游戏仍放在临时收藏。");
        Ok(dir_text)
    }

    pub fn put(&self, action: &Action, run: &str, seq: i64) -> Result<Collection, String> {
        if action.phase == "delete_collection" {
            let arg = json!({
                "op": "delete",
                "id": &action.id,
                "expected_name": &action.name,
                "expected_before": &action.before,
            });
            let _ = self.evaluator()?.eval(arg)?;
            return Ok(Collection {
                id: action.id.clone(),
                name: action.name.clone(),
                appids: Vec::new(),
                ..Default::default()
            });
        }

        let id = if action.id.starts_with("@new:") {
            String::new()
        } else {
            action.id.clone()
        };
        let arg = json!({
            "op": "put",
            "id": &id,
            "name": &action.name,
            "expected_before": &action.before,
            "appids": &action.after,
            "run_id": run,
            "sequence": seq,
            "restore_dynamic": action.restore_dynamic,
            "filter": &action.filter,
            "explicit_added": &action.explicit_added,
            "explicit_removed": &action.explicit_removed,
            "freeze_dynamic": action.freeze_dynamic,
            "overlay": action.overlay,
            "expected_name": &action.before_name,
            "recovery": action.recovery,
        });
        let value = self.evaluator()?.eval(arg)?;
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    pub fn last_backup(&self) -> Result<String, String> {
        let bytes = fs::read(Path::new(&self.home).join("last-run.json")).map_err(|e| e.to_string())?;
        let record: HashMap<String, String> =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        match record.get("backup") {
            Some(path) if !path.is_empty() => Ok(path.clone()),
            _ => Err("没有可用备份".to_string()),
        }
    }

    pub fn restore<F>(&mut self, path: &str, confirm: F) -> Result<(), String>
    where
        F: FnOnce(&Backup) -> bool,
    {
        let saved = std::mem::take(&mut self.overlays);
        let result = self.restore_inner(path, confirm);
        self.overlays = saved;
        result
    }

    fn restore_inner<F>(&mut self, path: &str, confirm: F) -> Result<(), String>
    where
        F: FnOnce(&Backup) -> bool,
    {
        let raw = fs::read(path).map_err(|e| e.to_string())?;
        let backup: Backup = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if backup.schema != 1
            || backup.account.is_empty()
            || (backup.snapshot.collections.is_empty() && backup.preview.actions.is_empty())
        {
            return Err("无效恢复文件".to_string());
        }

        let live = self.snapshot()?;
        if live.account != backup.account {
            return Err("备份账号与当前 Steam 账号不符，拒绝恢复".to_string());
        }
        if !confirm(&backup) {
            return Err("已取消恢复".to_string());
        }

        let recovery = Path::new(&self.home)
            .join("restore-snapshots")
            .join(utc_stamp());
        write_json_atomic(&recovery.join("snapshot-before-restore.json"), &live)?;
        backup_raw(self, &recovery)?;

        let mut touched: HashSet<String> = HashSet::new();
        let mut touched_ids: HashSet<String> = HashSet::new();
        for journal in &backup.journal {
            touched.insert(journal.action.name.clone());
            if !journal.action.before_name.is_empty() {
                touched.insert(journal.action.before_name.clone());
            }
            if !journal.action.id.is_empty() {
                touched_ids.insert(journal.action.id.clone());
            }
            if let Some(result) = &journal.result {
                touched_ids.insert(result.id.clone());
            }
        }

        let mut originals: HashMap<String, Collection> = HashMap::new();
        for collection in &backup.snapshot.collections {
            originals.insert(collection.id.clone(), collection.clone());
        }

        let mut sequence = 0i64;
        for old in &backup.snapshot.collections {
            if !touched.contains(&old.name) && !touched_ids.contains(&old.id) {
                continue;
            }
            if old.system && old.id != "favorite" {
                continue;
            }
            if old.dynamic && !old.filter_captured {
                return Err("原动态收藏规则未完整保存，停止自动恢复；请查看备份".to_string());
            }
            sequence += 1;

            let current = self.snapshot()?;
            let mut found = current
                .collections
                .iter()
                .find(|collection| collection.id == old.id)
                .cloned();
            if found.is_none() {
                let matches: Vec<&Collection> = current
                    .collections
                    .iter()
                    .filter(|collection| collection.name == old.name && !collection.system)
                    .collect();
                if matches.len() > 1 {
                    return Err(format!("恢复遇到同名歧义：{}", old.name));
                }
                if let Some(collection) = matches.first() {
                    found = Some((**collection).clone());
                }
            }

            let mut before = Vec::new();
            let mut id = String::new();
            if old.id == "favorite" {
                id = "favorite".to_string();
            }
            if let Some(collection) = &found {
                before = collection.appids.clone();
                id = collection.id.clone();
            }
            if let Some(collection) = &found {
                if collection.name == old.name
                    && !old.dynamic
                    && !collection.dynamic
                    && crate::model::same_ids(&before, &old.appids)
                {
                    continue;
                }
            }

            let mut before_name = String::new();
            let mut freeze = false;
            if let Some(collection) = &found {
                before_name = collection.name.clone();
                freeze = collection.dynamic;
            }
            let action = Action {
                phase: String::new(),
                overlay: false,
                before_name,
                recovery: true,
                id,
                name: old.name.clone(),
                before,
                after: old.appids.clone(),
                freeze_dynamic: freeze,
                restore_dynamic: old.dynamic,
                filter: old.filter.clone(),
                explicit_added: old.explicit_added.clone(),
                explicit_removed: old.explicit_removed.clone(),
            };
            println!("恢复收藏：{}", old.name);
            if let Err(e) = self.put(&action, &format!("restore_{}", backup.run_id), sequence) {
                return Err(format!(
                    "恢复中断，恢复前快照在 {}：{e}",
                    recovery.display()
                ));
            }
        }

        let current = self.snapshot()?;
        let mut original_names: HashSet<String> = HashSet::new();
        for collection in &backup.snapshot.collections {
            original_names.insert(collection.name.clone());
        }
        for collection in &current.collections {
            let existed = originals.contains_key(&collection.id);
            let stage = collection
                .name
                .starts_with(&format!("__SCI_{}_", backup.run_id))
                || collection
                    .name
                    .starts_with(&format!("__SCI_restore_{}_", backup.run_id));
            let newly_created_target = !existed
                && !original_names.contains(&collection.name)
                && touched.contains(&collection.name);
            if !collection.system && (stage || newly_created_target) {
                println!("移除本次新增收藏：{}", collection.name);
                let arg = json!({
                    "op": "delete",
                    "id": &collection.id,
                    "expected_name": &collection.name,
                });
                let _ = self.evaluator()?.eval(arg)?;
            }
        }

        let final_snapshot = self.snapshot()?;
        let mut issues: Vec<String> = Vec::new();
        for old in &backup.snapshot.collections {
            if !touched.contains(&old.name) && !touched_ids.contains(&old.id) {
                continue;
            }
            if old.system && old.id != "favorite" {
                continue;
            }
            let ok = final_snapshot.collections.iter().any(|collection| {
                collection.name == old.name
                    && collection.dynamic == old.dynamic
                    && crate::model::same_ids(&collection.appids, &old.appids)
                    && (!old.dynamic || same_filter(&collection.filter, &old.filter))
            });
            if !ok {
                issues.push(old.name.clone());
            }
        }
        write_json_atomic(
            &recovery.join("restore-result.json"),
            &json!({"issues": &issues, "snapshot": &final_snapshot, "source_backup": path}),
        )?;
        if !issues.is_empty() {
            return Err(format!(
                "恢复后仍有 {} 个收藏不匹配，见 restore-result.json",
                issues.len()
            ));
        }

        println!("本次修改涉及的原收藏已恢复。新增收藏已清理；动态规则恢复会受当前库内容变化影响。请重启 Steam 后再核对。");
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Backup {
    pub schema: i64,
    pub run_id: String,
    pub created: String,
    pub account: String,
    pub snapshot: Snapshot,
    pub preview: Preview,
    pub journal: Vec<Journal>,
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Journal {
    pub sequence: i64,
    pub action: Action,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Collection>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RawCollection {
    pub id: String,
    pub name: String,
    pub added: Vec<i64>,
    pub removed: Vec<i64>,
    #[serde(rename = "filterSpec")]
    pub filter: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawEntry {
    value: String,
    #[serde(rename = "is_deleted")]
    is_deleted: bool,
}

pub(crate) fn backup_raw(engine: &Engine, dir: &Path) -> Result<(), String> {
    let source = Path::new(&engine.root)
        .join("userdata")
        .join(&engine.account)
        .join("config")
        .join("cloudstorage");
    for name in [
        "cloud-storage-namespace-1.json",
        "cloud-storage-namespace-1.modified.json",
        "cloud-storage-namespaces.json",
    ] {
        let path = source.join(name);
        match fs::read(&path) {
            Ok(bytes) => crate::shared::write_bytes_atomic(&dir.join(name), &bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

pub fn utc_stamp() -> String {
    Utc::now().format("%Y%m%dT%H%M%S%.9fZ").to_string()
}

pub fn local_rfc3339() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}
