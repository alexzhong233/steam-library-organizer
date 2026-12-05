//! Core safety tests ported from the Go suite (model/engine/policy/history/removal).
//! Every Steam interaction goes through the in-memory evaluator below: no live
//! collection, license, account or cache file is ever written.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use steam_collection_importer::collections_plan::{
    audit_preview, normalize_import, snapshot_manifest,
};
use steam_collection_importer::engine::{Backup, Engine, RawCollection};
use steam_collection_importer::export::{export_cache, load_configured_manifest};
use steam_collection_importer::history::{
    delete_history, history_root, list_history, save_history,
};
use steam_collection_importer::model::{
    audit, build_preview, fingerprint, manifest_digest, same_ids, App, Collection, Game, Manifest,
    Snapshot,
};
use steam_collection_importer::policy::{validate_manifest, Overlay, Projection};
use steam_collection_importer::transport::Evaluator;

// ---------------------------------------------------------------------------
// Mock evaluator (mirrors engine_test.go's memoryEvaluator)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct MockState {
    state: Snapshot,
    writes: i64,
    fail_at: i64,
    next: i64,
}

#[derive(Clone, Default)]
struct MemoryEvaluator {
    inner: Arc<Mutex<MockState>>,
}

impl MemoryEvaluator {
    fn new(state: Snapshot) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Mutex::new(MockState {
                state,
                ..Default::default()
            })),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn state(&self) -> Snapshot {
        self.lock().state.clone()
    }

    fn set_state(&self, state: Snapshot) {
        self.lock().state = state;
    }

    fn writes(&self) -> i64 {
        self.lock().writes
    }

    fn set_fail_at(&self, n: i64) {
        self.lock().fail_at = n;
    }
}

fn ids(value: Option<&Value>) -> Vec<i64> {
    value
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

impl Evaluator for MemoryEvaluator {
    fn eval(&self, arg: Value) -> Result<Value, String> {
        let op = arg
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if op == "snapshot" {
            return serde_json::to_value(self.state()).map_err(|e| e.to_string());
        }

        let mut guard = self.lock();
        guard.writes += 1;
        if guard.fail_at > 0 && guard.fail_at == guard.writes {
            return Err("injected client failure".to_string());
        }

        let id = arg
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = arg
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let before = ids(arg.get("expected_before"));
        let after = ids(arg.get("appids"));
        let restore_dynamic = arg
            .get("restore_dynamic")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let filter = match arg.get("filter") {
            Some(Value::Null) | None => None,
            Some(value) => Some(value.clone()),
        };

        let found = guard
            .state
            .collections
            .iter()
            .position(|c| c.id == id || (id.is_empty() && c.name == name));

        if op == "delete" {
            if let Some(i) = found {
                guard.state.collections.remove(i);
            }
            return Ok(json!({"deleted": true}));
        }

        if let Some(i) = found {
            if !same_ids(&guard.state.collections[i].appids, &before) {
                return Err("concurrent membership changed".to_string());
            }
        }

        let mut collection = Collection {
            id: id.clone(),
            name: name.clone(),
            appids: after,
            dynamic: restore_dynamic,
            filter,
            editable: true,
            deletable: true,
            ..Default::default()
        };
        if let Some(i) = found {
            collection.system = guard.state.collections[i].system;
            collection.deletable = guard.state.collections[i].deletable;
            collection.editable = guard.state.collections[i].editable;
        }
        if collection.id.is_empty()
            || (found.is_some() && guard.state.collections[found.unwrap()].dynamic != restore_dynamic)
        {
            guard.next += 1;
            collection.id = format!("new-{}", (b'a' + guard.next as u8) as char);
        }
        match found {
            Some(i) => guard.state.collections[i] = collection.clone(),
            None => guard.state.collections.push(collection.clone()),
        }
        for projection in &mut guard.state.overlay_projections {
            if projection.name == collection.name {
                projection.source_id = collection.id.clone();
                projection.appids = collection.appids.clone();
                projection.filter = collection.filter.clone();
            }
        }
        serde_json::to_value(&collection).map_err(|e| e.to_string())
    }

    fn close(&self) {}
}

// ---------------------------------------------------------------------------
// Fixtures and helpers
// ---------------------------------------------------------------------------

struct Harness {
    engine: Engine,
    eval: Arc<MemoryEvaluator>,
    _root: tempfile::TempDir,
    _home: tempfile::TempDir,
}

fn harness(state: Snapshot) -> Harness {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let eval = MemoryEvaluator::new(state);
    let engine = Engine {
        eval: Some(eval.clone()),
        root: root.path().to_string_lossy().into_owned(),
        home: home.path().to_string_lossy().into_owned(),
        account: String::new(),
        overlays: Vec::new(),
        account_reader: Some(Arc::new(|| Ok("123".to_string()))),
    };
    Harness {
        engine,
        eval,
        _root: root,
        _home: home,
    }
}

fn test_manifest() -> Manifest {
    Manifest {
        schema: 1,
        game_count: 4,
        games: vec![
            Game {
                appid: 1,
                name: "One".into(),
                target: "Series".into(),
                priority: 1,
                ..Default::default()
            },
            Game {
                appid: 2,
                name: "Two".into(),
                target: "Free".into(),
                priority: 4,
                played_target: "Free".into(),
                ..Default::default()
            },
            Game {
                appid: 3,
                name: "Three".into(),
                target: "Delisted".into(),
                priority: 2,
                ..Default::default()
            },
            Game {
                appid: 4,
                name: "Four".into(),
                target: "Genre".into(),
                priority: 6,
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn test_snapshot() -> Snapshot {
    Snapshot {
        schema: 1,
        account: "123".into(),
        apps: vec![
            App {
                appid: 1,
                name: "One".into(),
                ..Default::default()
            },
            App {
                appid: 2,
                name: "Two".into(),
                last_played: 12345,
                ..Default::default()
            },
            App {
                appid: 3,
                name: "Three".into(),
                ..Default::default()
            },
            App {
                appid: 4,
                name: "Four".into(),
                ..Default::default()
            },
            App {
                appid: 99,
                name: "Extra".into(),
                ..Default::default()
            },
        ],
        collections: vec![
            Collection {
                id: "old".into(),
                name: "Old".into(),
                editable: true,
                deletable: true,
                appids: vec![1, 2, 99],
                ..Default::default()
            },
            Collection {
                id: "favorite".into(),
                name: "Favorites".into(),
                system: true,
                editable: true,
                appids: vec![1, 99],
                ..Default::default()
            },
            Collection {
                id: "hidden".into(),
                name: "Hidden".into(),
                system: true,
                appids: vec![2, 99],
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn add_user_overlays(m: &Manifest, s: &mut Snapshot) {
    for (i, overlay) in m.overlays.iter().enumerate() {
        let id = format!("user-overlay-{}", (b'a' + i as u8) as char);
        s.collections.push(Collection {
            id: id.clone(),
            name: overlay.name.clone(),
            dynamic: true,
            editable: true,
            deletable: true,
            filter_captured: true,
            filter: overlay.filter.clone(),
            ..Default::default()
        });
        s.overlay_projections.push(Projection {
            name: overlay.name.clone(),
            source_id: id,
            filter: overlay.filter.clone(),
            appids: Vec::new(),
        });
    }
}

fn overlay_fixture() -> (Manifest, Snapshot) {
    let mut m = test_manifest();
    m.overlays = vec![
        Overlay {
            name: "00-01｜色情内容".into(),
            aliases: vec!["色情内容".into()],
            filter: Some(json!({"filterGroups":[{"rgOptions":[1]}]})),
            ..Default::default()
        },
        Overlay {
            name: "00-02｜动画色情".into(),
            aliases: vec!["动漫色情".into()],
            filter: Some(json!({"filterGroups":[{"rgOptions":[2]}]})),
            ..Default::default()
        },
        Overlay {
            name: "00-03｜VR 游戏".into(),
            aliases: vec!["VR".into()],
            filter: Some(json!({"filterGroups":[{"rgOptions":[3]}]})),
            ..Default::default()
        },
    ];
    let mut s = test_snapshot();
    s.apps[1].last_played = 0;
    for (i, overlay) in m.overlays.iter().enumerate() {
        let appids = if i < 2 { vec![1, 2, 3] } else { vec![] };
        let id = format!("overlay-{i}");
        s.collections.push(Collection {
            id: id.clone(),
            name: overlay.name.clone(),
            dynamic: true,
            filter: overlay.filter.clone(),
            appids: appids.clone(),
            editable: true,
            deletable: true,
            filter_captured: true,
            ..Default::default()
        });
        s.overlay_projections.push(Projection {
            name: overlay.name.clone(),
            source_id: id,
            filter: overlay.filter.clone(),
            appids,
        });
    }
    m.games[0].low_value = true;
    m.games[1].low_value = true;
    m.games[1].free_candidate = true;
    m.games[1].target = "Free candidates".into();
    m.games[2].low_value = true;
    m.games[2].quality_indie = true;
    m.games[2].target = "Quality".into();
    (m, s)
}

fn fixture_bytes() -> Vec<u8> {
    // classification.json is a personal, untracked fixture; the example file is
    // the public fallback.
    for name in ["classification.json", "classification.example.json"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
        if let Ok(bytes) = fs::read(&path) {
            return bytes;
        }
    }
    panic!("no classification fixture found");
}

fn fixture_manifest() -> Manifest {
    let m: Manifest = serde_json::from_slice(&fixture_bytes()).unwrap();
    validate_manifest(&m).unwrap();
    m
}

/// Assertions tied to concrete AppIDs need the local personal manifest; the
/// public example has only five synthetic games.
fn uses_personal_fixture(m: &Manifest) -> bool {
    m.research_date != "example" && m.game_count >= 100
}

// ---------------------------------------------------------------------------
// Model & policy
// ---------------------------------------------------------------------------

#[test]
fn manifest_and_pilot() {
    let m = fixture_manifest();
    let mut s = Snapshot {
        schema: 1,
        account: "123".into(),
        ..Default::default()
    };
    for game in &m.games {
        s.apps.push(App {
            appid: game.appid,
            ..Default::default()
        });
    }
    add_user_overlays(&m, &mut s);
    let p = build_preview(&m, &s, true);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    assert_eq!(p.effective_targets.len(), 5, "pilot size");
    assert!(
        p.effective_targets
            .values()
            .all(|target| target.contains("Call of Duty")),
        "pilot left the Call of Duty scope: {:?}",
        p.effective_targets
    );
}

#[test]
fn priority_and_played_promotion() {
    let mut m = test_manifest();
    m.games[1].played_target = "Played fallback".into();
    let s = test_snapshot();
    let p = build_preview(&m, &s, false);
    assert!(p.blocked.is_empty());
    assert_eq!(
        p.effective_targets.get(&2).map(String::as_str),
        Some("Played fallback")
    );
    assert!(p.played_promoted_appids.contains(&2));

    let mut unplayed = s.clone();
    unplayed.apps[1].last_played = 0;
    let p = build_preview(&m, &unplayed, false);
    assert_eq!(
        p.effective_targets.get(&2).map(String::as_str),
        Some("Free")
    );
    assert!(!p.played_promoted_appids.contains(&2));
    assert!(!p.free_candidate_appids.contains(&2));
}

#[test]
fn preflight_blocks() {
    let m = test_manifest();

    // Wrong library: fewer than 80% of the manifest games are present.
    let mut wrong = test_snapshot();
    wrong.apps.truncate(1);
    let p = build_preview(&m, &wrong, false);
    assert!(!p.blocked.is_empty(), "allowed low coverage");

    // Duplicate target name cannot be restored unambiguously.
    let mut duplicate = test_snapshot();
    duplicate
        .collections
        .push(Collection { id: "a".into(), name: "Series".into(), ..Default::default() });
    duplicate
        .collections
        .push(Collection { id: "b".into(), name: "Series".into(), ..Default::default() });
    let p = build_preview(&m, &duplicate, false);
    assert!(!p.blocked.is_empty(), "allowed duplicate target");

    // An unrelated user-created dynamic collection must not block or be written.
    let mut dynamic = test_snapshot();
    dynamic.collections[0].dynamic = true;
    let p = build_preview(&m, &dynamic, false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    assert!(
        p.actions.iter().all(|a| a.id != "old"),
        "user dynamic collection got a write action"
    );
}

#[test]
fn dynamic_freeze_never_written() {
    let mut s = test_snapshot();
    {
        let c = &mut s.collections[0];
        c.dynamic = true;
        c.filter_captured = true;
        c.filter = Some(json!({"filterGroups": []}));
        c.explicit_added = vec![99];
    }
    let p = build_preview(&test_manifest(), &s, false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    assert!(
        p.actions.iter().all(|a| a.id != "old"),
        "dynamic collection must never be frozen or edited"
    );
}

#[test]
fn audit_detects_hidden_and_outside_changes() {
    let before = test_snapshot();
    let targets: BTreeMap<i64, String> = BTreeMap::from([(1, "Series".into())]);

    let mut after = test_snapshot();
    after.collections.push(Collection {
        id: "target".into(),
        name: "Series".into(),
        appids: vec![1],
        ..Default::default()
    });
    after.collections[0].appids = vec![2, 99];
    after.collections[1].appids = vec![99];
    let a = audit(&after, &targets, Some(&before), &[]);
    assert!(a.problems.is_empty(), "{:?}", a.problems);
    assert!(a.outside_unchanged, "normal reconciling flagged as outside change");

    // Changing a system collection outside the target is still an outside change.
    after.collections[2].appids = vec![99];
    let a = audit(&after, &targets, Some(&before), &[]);
    assert!(!a.outside_unchanged, "hidden scope change ignored");

    // Losing a member from a non-target static collection is an outside change.
    let mut after = test_snapshot();
    after.collections[0].appids = vec![1, 2];
    let a = audit(&after, &targets, Some(&before), &[]);
    assert!(!a.outside_unchanged, "extra lost ignored");
}

#[test]
fn dynamic_audit_detects_changed_filter() {
    let mut before = test_snapshot();
    before.collections.push(Collection {
        id: "d".into(),
        name: "User dynamic".into(),
        dynamic: true,
        appids: vec![1],
        filter: Some(json!({"arbitrary": 1})),
        ..Default::default()
    });
    let mut after = before.clone();
    after.collections.last_mut().unwrap().filter = Some(json!({"arbitrary": 2}));
    let a = audit(&after, &BTreeMap::new(), Some(&before), &[]);
    assert!(!a.overlay_problems.is_empty(), "changed filter ignored");
}

#[test]
fn validate_manifest_rejects_duplicates_and_invalid() {
    assert!(validate_manifest(&test_manifest()).is_ok());

    let mut m = test_manifest();
    m.games[1].appid = 1;
    assert!(validate_manifest(&m).is_err(), "duplicate AppID allowed");

    let mut m = test_manifest();
    m.game_count = 3;
    assert!(validate_manifest(&m).is_err(), "bad count allowed");

    let mut m = test_manifest();
    m.games[0].priority = 7;
    assert!(validate_manifest(&m).is_err(), "bad priority allowed");

    let mut m = test_manifest();
    m.games[0].target.clear();
    assert!(validate_manifest(&m).is_err(), "empty target allowed");

    let mut m = test_manifest();
    m.schema = 3;
    assert!(validate_manifest(&m).is_err(), "bad schema allowed");

    let mut m = test_manifest();
    m.games[0].quality_indie = true;
    m.games[0].low_value = true;
    assert!(validate_manifest(&m).is_err(), "indie/low-value conflict allowed");

    let mut m = test_manifest();
    m.overlays = vec![
        Overlay { name: "O".into(), aliases: vec!["A".into()], ..Default::default() },
        Overlay { name: "P".into(), aliases: vec!["a".into()], ..Default::default() },
    ];
    assert!(validate_manifest(&m).is_err(), "cross-rule alias allowed");

    let mut m = test_manifest();
    m.overlays = vec![Overlay { name: "O".into(), ..Default::default() }];
    m.games[0].target = "O".into();
    assert!(validate_manifest(&m).is_err(), "dynamic target as primary allowed");
}

#[test]
fn overlay_overlap_low_value_indie_and_protected_free() {
    let (m, s) = overlay_fixture();
    let p = build_preview(&m, &s, false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    assert_eq!(p.effective_targets.get(&1).map(String::as_str), Some("Series"));
    assert_eq!(
        p.effective_targets.get(&2).map(String::as_str),
        Some("Free candidates")
    );
    assert_eq!(p.effective_targets.get(&3).map(String::as_str), Some("Quality"));
    assert!(p.actions.iter().all(|a| !a.overlay), "dynamic collections must never be written");

    let eval = MemoryEvaluator::new(s.clone());
    let engine = Engine { eval: Some(eval.clone()), ..Default::default() };
    for (i, action) in p.actions.iter().enumerate() {
        engine.put(action, "test", (i + 1) as i64).unwrap();
    }
    let a = audit(&eval.state(), &p.effective_targets, Some(&s), &m.overlays);
    assert!(a.problems.is_empty(), "{:?}", a.problems);
    assert!(a.overlay_problems.is_empty(), "{:?}", a.overlay_problems);
    assert!(a.outside_unchanged);

    let again = build_preview(&m, &eval.state(), false);
    assert!(again.actions.is_empty(), "second run changed: {:?}", again.actions);
}

#[test]
fn dynamic_match_keeps_low_value_static_and_valuable_primary() {
    let (mut m, mut s) = overlay_fixture();
    m.games = vec![
        Game {
            appid: 1,
            name: "Low-value game".into(),
            target: "低价值游戏".into(),
            priority: 5,
            low_value: true,
            dynamic_only_if_matched: true,
            ..Default::default()
        },
        Game {
            appid: 2,
            name: "Quality indie".into(),
            target: "精品小游戏".into(),
            priority: 6,
            quality_indie: true,
            dynamic_only_if_matched: true,
            ..Default::default()
        },
        Game {
            appid: 3,
            name: "Valuable FPS".into(),
            target: "系列｜Example FPS".into(),
            priority: 1,
            keep_primary: true,
            dynamic_only_if_matched: true,
            ..Default::default()
        },
    ];
    m.game_count = 3;
    s.apps = vec![
        App { appid: 1, name: "Low-value game".into(), ..Default::default() },
        App { appid: 2, name: "Quality indie".into(), ..Default::default() },
        App { appid: 3, name: "Valuable FPS".into(), ..Default::default() },
    ];
    for (i, projection) in s.overlay_projections.iter_mut().enumerate() {
        projection.appids = vec![(i + 1) as i64];
    }
    let p = build_preview(&m, &s, false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    assert_eq!(p.effective_targets.get(&1).map(String::as_str), Some("低价值游戏"));
    assert_eq!(p.effective_targets.get(&2).map(String::as_str), Some("精品小游戏"));
    assert_eq!(
        p.effective_targets.get(&3).map(String::as_str),
        Some("系列｜Example FPS")
    );
}

#[test]
fn protected_free_never_becomes_removal_candidate() {
    let (mut m, s) = overlay_fixture();
    m.games[0].protect = true;
    m.games[0].target = "免费绝版/游玩游戏".into();
    m.games[0].free_candidate = true;
    let p = build_preview(&m, &s, false);
    assert!(
        !p.effective_targets.get(&1).map(String::is_empty).unwrap_or(true),
        "protected game lost its primary collection"
    );
    assert!(!p.free_candidate_appids.contains(&1), "protected game exported as candidate");
}

#[test]
fn personal_manifest_policy_invariants() {
    let m = fixture_manifest();
    if !uses_personal_fixture(&m) {
        return;
    }
    for game in &m.games {
        assert!(
            !(game.quality_indie && game.low_value),
            "quality indie marked low: {}",
            game.name
        );
        assert!(
            !(game.protect && game.free_candidate),
            "protected game is a removal candidate: {}",
            game.name
        );
        assert!(
            !game.target.contains("免费绝版") && !game.target.contains("免费游玩"),
            "dedicated free-played collection remains: {}",
            game.name
        );
        if game.free_candidate {
            assert!(!game.played_target.is_empty(), "candidate without fallback: {}", game.name);
        }
    }
}

#[test]
fn live_exports_and_offline_cache_are_read_only() {
    let mut h = harness(test_snapshot());
    let dir = h.engine.export_library(&test_manifest()).unwrap();
    for name in [
        "games.json",
        "collections.json",
        "library-export.json",
        "editable-classification.json",
    ] {
        assert!(Path::new(&dir).join(name).exists(), "missing export {name}");
    }

    let mut m = test_manifest();
    m.games[0].free_candidate = true;
    m.games[1].protect = true;
    m.games[1].protection_reasons = vec!["known transition".into()];
    let dir = h.engine.export_removal_review(&m).unwrap();
    let raw_rr = fs::read(Path::new(&dir).join("removal-review.json")).unwrap();
    let text = String::from_utf8_lossy(&raw_rr);
    assert!(text.contains("protected_do_not_remove"), "{text}");
    assert!(text.contains("\"execution_supported\": false"), "{text}");
    assert_eq!(h.eval.writes(), 0, "export mutated Steam");

    let cache = Path::new(&h.engine.root)
        .join("userdata")
        .join("123")
        .join("config")
        .join("cloudstorage")
        .join("cloud-storage-namespace-1.json");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let inner = r#"{"id":"x","name":"VR","added":[1],"removed":[99],"filterSpec":{"filterGroups":[]}}"#;
    let raw = serde_json::to_vec(&json!([["user-collections.x", {"value": inner}]])).unwrap();
    fs::write(&cache, &raw).unwrap();

    let dir = export_cache(&h.engine.root, "123", &h.engine.home, &m).unwrap();
    let raw_ce = fs::read(Path::new(&dir).join("cache-export.json")).unwrap();
    let text = String::from_utf8_lossy(&raw_ce);
    assert!(text.contains("\"membership_complete\": false"), "{text}");
    assert!(text.contains("\"ownership_proven\": false"), "{text}");
    assert_eq!(fs::read(&cache).unwrap(), raw, "cache overwritten");
    assert_eq!(h.eval.writes(), 0, "export mutated Steam");
}

#[test]
fn editable_config_loads_and_rejects_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("classification.json");
    let path = path.to_string_lossy().into_owned();
    fs::write(&path, serde_json::to_vec(&test_manifest()).unwrap()).unwrap();
    let (loaded, _) = load_configured_manifest(&path).unwrap();
    assert_eq!(loaded.game_count, 4);

    let mut duplicate = test_manifest();
    duplicate.games[1].appid = 1;
    fs::write(&path, serde_json::to_vec(&duplicate).unwrap()).unwrap();
    assert!(load_configured_manifest(&path).is_err(), "duplicate allowed");
}

// ---------------------------------------------------------------------------
// Engine & history & snapshot
// ---------------------------------------------------------------------------

#[test]
fn apply_idempotence_and_restore() {
    let mut h = harness(test_snapshot());
    let before = fingerprint(&h.engine.snapshot().unwrap());

    let dir = h.engine.apply(&test_manifest(), false, |_| true).unwrap();
    let targets = build_preview(&test_manifest(), &test_snapshot(), false).effective_targets;
    let a = audit(&h.eval.state(), &targets, None, &[]);
    assert!(a.problems.is_empty(), "{:?}", a.problems);

    let writes = h.eval.writes();
    h.engine
        .apply(&test_manifest(), false, |_| panic!("idempotence asked for confirmation"))
        .unwrap();
    assert_eq!(h.eval.writes(), writes, "idempotent apply wrote");

    h.engine.restore(&Path::new(&dir).join("backup.json").to_string_lossy(), |_| true).unwrap();
    assert_eq!(
        fingerprint(&h.engine.snapshot().unwrap()),
        before,
        "original static state not restored"
    );
}

#[test]
fn interrupted_run_journal_and_recovery() {
    let mut h = harness(test_snapshot());
    let before = fingerprint(&h.engine.snapshot().unwrap());
    h.eval.set_fail_at(2);
    assert!(h.engine.apply(&test_manifest(), false, |_| true).is_err());

    let backup_path = h.engine.last_backup().unwrap();
    let backup: Backup = serde_json::from_slice(&fs::read(&backup_path).unwrap()).unwrap();
    assert_eq!(backup.status, "partial");
    assert_eq!(backup.journal.len(), 2);
    assert_eq!(backup.journal[1].status, "failed");

    h.eval.set_fail_at(0);
    h.engine.restore(&backup_path, |_| true).unwrap();
    assert_eq!(
        fingerprint(&h.engine.snapshot().unwrap()),
        before,
        "failed run restore mismatch"
    );
}

#[test]
fn backup_failure_and_cancel_never_write() {
    for kind in ["cancel", "backup error"] {
        let mut h = harness(test_snapshot());
        if kind == "backup error" {
            let target = Path::new(&h.engine.root)
                .join("userdata")
                .join("123")
                .join("config")
                .join("cloudstorage")
                .join("cloud-storage-namespace-1.json");
            fs::create_dir_all(&target).unwrap();
        }
        assert!(
            h.engine.apply(&test_manifest(), false, |_| kind != "cancel").is_err(),
            "{kind} succeeded"
        );
        assert_eq!(h.eval.writes(), 0, "{kind} mutated Steam");
    }
}

#[test]
fn account_change_stops_before_mutation() {
    let mut h = harness(test_snapshot());
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    h.engine.account_reader = Some(Arc::new(move || {
        let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(if n == 1 { "123".into() } else { "456".into() })
    }));
    assert!(h.engine.apply(&test_manifest(), false, |_| true).is_err());
    assert_eq!(h.eval.writes(), 0, "account change wrote to Steam");
}

#[test]
fn user_overlays_untouched_during_apply_and_restore() {
    let (m, s) = overlay_fixture();
    let mut h = harness(s);
    h.engine.overlays = m.overlays.clone();
    let initial = h.engine.snapshot().unwrap();
    let dir = h.engine.apply(&m, false, |_| true).unwrap();
    h.engine.restore(&Path::new(&dir).join("backup.json").to_string_lossy(), |_| true).unwrap();
    let after = h.engine.snapshot().unwrap();
    assert_eq!(
        fingerprint(&initial),
        fingerprint(&after),
        "Steam-created dynamic collections changed during apply/restore"
    );
}

#[test]
fn dynamic_cache_must_match_live_filter() {
    let mut h = harness(test_snapshot());
    h.eval.set_state({
        let mut s = h.eval.state();
        s.collections[0].dynamic = true;
        s.collections[0].filter = Some(json!({"filterGroups": []}));
        s
    });

    let dir = Path::new(&h.engine.root)
        .join("userdata")
        .join("123")
        .join("config")
        .join("cloudstorage");
    fs::create_dir_all(&dir).unwrap();
    let raw_collection = RawCollection {
        id: "old".into(),
        name: "Old".into(),
        added: vec![99],
        removed: Vec::new(),
        filter: Some(json!({"filterGroups": []})),
    };
    let inner = serde_json::to_string(&raw_collection).unwrap();
    let raw = serde_json::to_vec(&json!([["user-collections.old", {"value": inner}]])).unwrap();
    fs::write(dir.join("cloud-storage-namespace-1.json"), &raw).unwrap();

    let snap = h.engine.snapshot().unwrap();
    assert!(snap.collections[0].filter_captured, "matching cache was not captured");
    assert_eq!(snap.collections[0].explicit_added, vec![99]);

    h.eval.set_state({
        let mut s = h.eval.state();
        s.collections[0].filter = Some(json!({"filterGroups":[{"rgOptions":[9]}]}));
        s
    });
    let snap = h.engine.snapshot().unwrap();
    assert!(!snap.collections[0].filter_captured, "stale cache allowed");
}

#[test]
fn external_history_export_import_move_and_delete() {
    let home = tempfile::tempdir().unwrap();
    let m = test_manifest();
    save_history(home.path(), "外置清单", "classification", "classification.json", &m).unwrap();
    let items = list_history(home.path()).unwrap();
    assert_eq!(items.len(), 1);

    let parsed = normalize_import(&fs::read(&items[0].path).unwrap(), &Snapshot::default()).unwrap();
    assert_eq!(manifest_digest(&parsed), manifest_digest(&m));

    // Moving the whole tool folder must rebase the stored payload path.
    let moved_root = tempfile::tempdir().unwrap();
    let moved_home: PathBuf = moved_root.path().join("moved");
    fs::rename(home.path(), &moved_home).unwrap();
    let items = list_history(&moved_home).unwrap();
    assert_eq!(items.len(), 1, "history did not move with the tool");
    assert_eq!(
        Path::new(&items[0].path).parent().unwrap().parent().unwrap(),
        history_root(&moved_home)
    );

    delete_history(&moved_home, &items[0].id).unwrap();
    assert!(list_history(&moved_home).unwrap().is_empty(), "deleted record returned");
    assert!(delete_history(&moved_home, "../backups").is_err(), "path traversal allowed");
    assert!(
        save_history(&moved_home, "bad", "../bad", "file.json", &m).is_err(),
        "bad history type allowed"
    );
    assert!(
        save_history(&moved_home, "bad", "classification", "../file.json", &m).is_err(),
        "bad history filename allowed"
    );
}

#[test]
fn snapshot_import_preserves_static_overlap_and_dynamic() {
    let mut original = test_snapshot();
    original.collections.push(Collection {
        id: "second".into(),
        name: "Second".into(),
        editable: true,
        appids: vec![1, 3],
        ..Default::default()
    });
    original.collections.push(Collection {
        id: "custom".into(),
        name: "我的动态 - 任意名字".into(),
        dynamic: true,
        appids: vec![1, 2, 99],
        filter: Some(json!({"custom_filter": true})),
        ..Default::default()
    });
    let m = normalize_import(&serde_json::to_vec(&original).unwrap(), &original).unwrap();
    assert!(m.collection_state.is_some());
    assert_eq!(m.game_count, 5);

    let mut h = harness(original.clone());
    h.eval.set_state({
        let mut s = original.clone();
        s.collections[0].appids = vec![99];
        s.collections[1].appids = vec![99];
        s.collections[3].appids = vec![2];
        s.collections.push(Collection {
            id: "new".into(),
            name: "Newly created".into(),
            editable: true,
            appids: vec![1, 2, 4, 500],
            ..Default::default()
        });
        s.apps.push(App { appid: 500, name: "New game outside snapshot".into(), ..Default::default() });
        s
    });

    let p = build_preview(&m, &h.eval.state(), false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    for action in &p.actions {
        assert!(
            action.id != "custom" && !action.freeze_dynamic && !action.overlay,
            "dynamic write: {action:?}"
        );
    }
    h.engine.apply(&m, false, |_| true).unwrap();
    let a = audit_preview(&h.eval.state(), &p, None);
    assert!(a.problems.is_empty(), "{:?}", a.problems);
    assert!(a.overlay_problems.is_empty(), "{:?}", a.overlay_problems);
    let again = build_preview(&m, &h.eval.state(), false);
    assert!(again.actions.is_empty(), "snapshot reimport was not idempotent");
}

#[test]
fn snapshot_import_blocks_other_account_and_dynamic_name_collision() {
    let s = test_snapshot();
    let m = snapshot_manifest(s.clone());

    let mut other = test_snapshot();
    other.account = "456".into();
    assert!(!build_preview(&m, &other, false).blocked.is_empty(), "other account allowed");

    let mut live = test_snapshot();
    live.collections[0].dynamic = true;
    assert!(
        !build_preview(&m, &live, false).blocked.is_empty(),
        "would overwrite a dynamic collection"
    );
}

#[test]
fn snapshot_deletes_obsolete_empty_collection_and_preserves_desired_empty() {
    let mut s = test_snapshot();
    s.collections.push(Collection {
        id: "obsolete".into(),
        name: "Old empty".into(),
        editable: true,
        deletable: true,
        appids: Vec::new(),
        ..Default::default()
    });
    s.collections.push(Collection {
        id: "desired".into(),
        name: "Keep empty".into(),
        editable: true,
        deletable: true,
        appids: Vec::new(),
        ..Default::default()
    });
    let mut want = s.clone();
    want.collections.truncate(want.collections.len() - 2);
    want.collections.push(s.collections.last().unwrap().clone());
    let m = snapshot_manifest(want);

    let p = build_preview(&m, &s, false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    assert_eq!(p.actions.len(), 1, "{:?}", p.actions);
    assert_eq!(p.actions[0].phase, "delete_collection");
    assert_eq!(p.actions[0].id, "obsolete");

    let h = harness(s);
    h.engine.put(&p.actions[0], "test", 1).unwrap();
    assert!(
        h.eval.state().collections.iter().all(|c| c.id != "obsolete"),
        "obsolete empty collection retained"
    );
    let next = build_preview(&m, &h.eval.state(), false);
    assert!(next.actions.is_empty() && next.blocked.is_empty(), "{:?}", next);
}

#[test]
fn history_only_when_collection_changes_are_applied() {
    let mut h = harness(test_snapshot());
    h.engine.snapshot().unwrap();
    let m = snapshot_manifest(h.eval.state());
    build_preview(&m, &h.eval.state(), false);
    assert!(list_history(Path::new(&h.engine.home)).unwrap().is_empty());

    h.engine.apply(&m, false, |_| true).unwrap();
    assert!(list_history(Path::new(&h.engine.home)).unwrap().is_empty(), "no-op created backup");

    assert!(h.engine.apply(&test_manifest(), false, |_| false).is_err());
    assert!(list_history(Path::new(&h.engine.home)).unwrap().is_empty(), "cancel created history");

    h.engine.apply(&test_manifest(), false, |_| true).unwrap();
    let items = list_history(Path::new(&h.engine.home)).unwrap();
    assert_eq!(items.len(), 1);
    let saved: Snapshot = serde_json::from_slice(&fs::read(&items[0].path).unwrap()).unwrap();
    assert_eq!(fingerprint(&saved), fingerprint(&test_snapshot()), "wrong before-state backup");
}

#[test]
fn unclassified_removes_static_but_keeps_dynamic() {
    let mut m = test_manifest();
    m.games[0].target = "未分类".into();
    let mut s = test_snapshot();
    s.collections.push(Collection {
        id: "d".into(),
        name: "Any Dynamic".into(),
        dynamic: true,
        appids: vec![1],
        ..Default::default()
    });
    let mut h = harness(s);
    h.engine.apply(&m, false, |_| true).unwrap();
    let state = h.eval.state();
    for collection in &state.collections {
        assert_ne!(collection.name, "未分类", "created a fake uncategorized collection");
        if !collection.dynamic && (!collection.system || collection.id == "favorite") {
            assert!(!collection.appids.contains(&1), "static membership retained");
        }
    }
    assert!(
        state.collections.iter().any(|c| c.id == "d" && same_ids(&c.appids, &[1])),
        "dynamic collection changed"
    );
}

#[test]
fn whole_embedded_library_simulation() {
    let m = fixture_manifest();
    if !uses_personal_fixture(&m) {
        return;
    }
    let mut s = Snapshot {
        schema: 1,
        account: "123".into(),
        ..Default::default()
    };
    let mut ids = vec![999_999_999i64];
    for (i, game) in m.games.iter().enumerate() {
        s.apps.push(App { appid: game.appid, name: game.name.clone(), ..Default::default() });
        if i < 500 {
            ids.push(game.appid);
        }
    }
    s.apps.push(App { appid: 999_999_999, name: "Outside manifest".into(), ..Default::default() });
    s.collections = vec![
        Collection {
            id: "old".into(),
            name: "Existing".into(),
            editable: true,
            deletable: true,
            appids: ids,
            ..Default::default()
        },
        Collection {
            id: "favorite".into(),
            name: "Favorites".into(),
            system: true,
            editable: true,
            appids: vec![m.games[0].appid, 999_999_999],
            ..Default::default()
        },
        Collection {
            id: "hidden".into(),
            name: "Hidden".into(),
            system: true,
            appids: vec![m.games[1].appid],
            ..Default::default()
        },
    ];
    add_user_overlays(&m, &mut s);

    let h = harness(s.clone());
    let p = build_preview(&m, &s, false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));
    assert_eq!(p.scope_count, m.game_count);

    for (i, action) in p.actions.iter().enumerate() {
        h.engine.put(action, "full", (i + 1) as i64).unwrap();
    }
    let a = audit(&h.eval.state(), &p.effective_targets, Some(&s), &m.overlays);
    assert!(a.problems.is_empty(), "{:?}", a.problems);
    assert!(a.outside_unchanged);
    assert_eq!(a.verified.len(), p.scope_count);

    let again = build_preview(&m, &h.eval.state(), false);
    assert!(again.actions.is_empty(), "full second run not idempotent");
}

// ---------------------------------------------------------------------------
// Optional full-library verification against a personal external plan.
// ---------------------------------------------------------------------------

#[test]
fn external_plan_preview_and_simulation() {
    let Ok(path) = std::env::var("STEAM_EXTERNAL_PLAN") else {
        return;
    };
    let Ok(before_path) = std::env::var("STEAM_EXTERNAL_BEFORE") else {
        return;
    };
    if path.is_empty() || before_path.is_empty() {
        return;
    }

    let m = normalize_import(&fs::read(&path).unwrap(), &Snapshot::default()).unwrap();
    let source: Manifest = serde_json::from_slice(&fs::read(&before_path).unwrap()).unwrap();
    let before = source.collection_state.expect("before snapshot has no collection_state");

    let p = build_preview(&m, &before, false);
    assert!(p.blocked.is_empty(), "{}", p.blocked.join("；"));

    let eval = MemoryEvaluator::new(before.clone());
    let engine = Engine { eval: Some(eval.clone()), ..Default::default() };
    for (i, action) in p.actions.iter().enumerate() {
        assert!(
            !action.overlay && !action.freeze_dynamic && !action.restore_dynamic,
            "dynamic mutation: {action:?}"
        );
        engine.put(action, "simulation", (i + 1) as i64).unwrap();
    }

    let a = audit_preview(&eval.state(), &p, Some(&before));
    assert!(a.problems.is_empty(), "audit problems: {:?}", a.problems);
    assert!(a.overlay_problems.is_empty(), "dynamic changed: {:?}", a.overlay_problems);
    assert!(a.outside_unchanged, "collections outside the scope changed");

    let remaining = build_preview(&m, &eval.state(), false);
    assert!(remaining.actions.is_empty(), "not idempotent: {} actions", remaining.actions.len());
    assert!(remaining.blocked.is_empty(), "{}", remaining.blocked.join("；"));
}
