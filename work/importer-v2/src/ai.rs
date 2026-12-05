//! AI suggestion parsing and resumable checkpoints for the local GUI.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::shared::write_json_atomic;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSuggestion {
    pub appid: i64,
    pub target: String,
    pub reason: String,
}

/// `sanitized_count` counts accepted suggestions that needed repair (a
/// tolerant line parse, stripped `appid=`/`target=`/`reason=` prefix, merged
/// extra commas, or a coerced JSON value). `skipped_count` counts entries
/// dropped by the filters or de-duplication.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParsedSuggestions {
    pub suggestions: Vec<AiSuggestion>,
    pub sanitized_count: usize,
    pub skipped_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiCheckpoint {
    pub id: String,
    pub mode: String,
    pub prompt: String,
    pub model: String,
    pub total: usize,
    pub completed_appids: Vec<i64>,
    pub suggestions: Vec<AiSuggestion>,
    pub updated_at: String,
}

/// Mirrors Go's `normalizeAIBase`: trim whitespace and trailing slashes, then
/// append `/v1` unless the URL already has a non-empty path.
pub fn normalize_ai_base(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches('/');
    if !go_url_path(raw).trim_matches('/').is_empty() {
        return raw.to_string();
    }
    format!("{raw}/v1")
}

/// Approximates `url.Parse(raw).Path` in Go, including opaque URLs whose
/// path is empty. Query strings and fragments are not part of the path.
fn go_url_path(raw: &str) -> &str {
    let s = raw.split('#').next().unwrap_or(raw);
    let s = s.split('?').next().unwrap_or(s);
    if let Some(colon) = s.find(':') {
        let scheme = &s[..colon];
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if valid_scheme {
            let rest = &s[colon + 1..];
            if let Some(rest) = rest.strip_prefix("//") {
                return match rest.find('/') {
                    Some(i) => &rest[i..],
                    None => "",
                };
            }
            return "";
        }
    }
    s
}

/// The Go safety rules are kept verbatim; the extra warning prevents broad
/// store tags from being reused as catch-all collection names.
pub fn build_system_prompt(has_metadata: bool) -> String {
    let mut prompt = String::from(
        "你是 Steam 收藏规划助手。严格遵守用户提示词。只返回 JSON 对象 {\"suggestions\":[{\"appid\":123,\"target\":\"已有收藏名\",\"reason\":\"原因\"}]}。targets 是现有静态收藏参考；可以按用户要求创建新的静态收藏名称，不要使用动态收藏名称。游戏中的保护、价格、精品等标记是参考资料，只有 target 和 reason 可改变；不得删除许可证或移除保护标记。",
    );
    prompt.push_str(" 注意避免标签污染：不要把 Action / Simulation / Indie 这类过于宽泛的标签当作收藏名，也不要仅凭这些标签归类；优先使用用户指定或现有收藏中更具体的名称，只有确实贴切时才使用宽泛分类。");
    if has_metadata {
        prompt.push_str(" 本次每款游戏附带 SteamCMD 元数据（developers/publishers/genres/store_tags），请结合这些线索判断具体归属。");
    }
    prompt
}

#[derive(Debug, Clone)]
struct RawSuggestion {
    appid: String,
    target: String,
    reason: String,
    sanitized: bool,
}

fn scalar_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn field<'a>(obj: &'a Map<String, Value>, names: &[&str]) -> Option<&'a Value> {
    for name in names {
        if let Some(value) = obj.get(*name) {
            return Some(value);
        }
    }
    obj.iter()
        .find(|(key, _)| names.iter().any(|n| key.eq_ignore_ascii_case(n)))
        .map(|(_, value)| value)
}

fn raw_from_object(obj: &Map<String, Value>) -> Option<RawSuggestion> {
    let appid_value = field(obj, &["appid", "id"]);
    let target_value = field(obj, &["target", "collection"]);
    let reason_value = field(obj, &["reason", "note"]);
    let appid = appid_value.map(scalar_string).unwrap_or_default();
    let target = target_value.map(scalar_string).unwrap_or_default();
    let reason = reason_value.map(scalar_string).unwrap_or_default();
    if appid.trim().is_empty() && target.trim().is_empty() {
        return None;
    }
    let sanitized = !matches!(appid_value, Some(Value::Number(_)))
        || !matches!(target_value, Some(Value::String(_)))
        || !matches!(reason_value, Some(Value::String(_)) | None)
        || target.trim() != target
        || reason.trim() != reason;
    Some(RawSuggestion {
        appid,
        target,
        reason,
        sanitized,
    })
}

fn entries_from_json(value: &Value) -> Vec<RawSuggestion> {
    let mut out = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                if let Some(obj) = item.as_object() {
                    if let Some(nested) = field(obj, &["suggestions"]) {
                        out.extend(entries_from_json(nested));
                    } else if let Some(raw) = raw_from_object(obj) {
                        out.push(raw);
                    }
                } else if let Some(parts) = item.as_array() {
                    if parts.len() >= 2 {
                        out.push(RawSuggestion {
                            appid: scalar_string(&parts[0]),
                            target: scalar_string(&parts[1]),
                            reason: parts.get(2).map(scalar_string).unwrap_or_default(),
                            sanitized: true,
                        });
                    }
                }
            }
        }
        Value::Object(obj) => {
            if let Some(nested) = field(obj, &["suggestions"]) {
                out.extend(entries_from_json(nested));
            } else if let Some(raw) = raw_from_object(obj) {
                out.push(raw);
            }
        }
        _ => {}
    }
    out
}

fn json_candidate(raw: &str) -> Option<Vec<RawSuggestion>> {
    let value = serde_json::from_str::<Value>(raw.trim()).ok()?;
    if !value.is_object() && !value.is_array() {
        return None;
    }
    let entries = entries_from_json(&value);
    if entries.is_empty() {
        None
    } else {
        Some(entries)
    }
}

fn fenced_blocks(raw: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body = after.find('\n').map(|i| &after[i + 1..]).unwrap_or(after);
        let Some(end) = body.find("```") else {
            break;
        };
        blocks.push(&body[..end]);
        rest = &body[end + 3..];
    }
    blocks
}

/// Returns every balanced `{...}` / `[...]` slice, ignoring brackets inside
/// JSON strings. This lets us recover JSON embedded in prose.
fn balanced_slices(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut slices = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let open = bytes[i];
        if open != b'{' && open != b'[' {
            i += 1;
            continue;
        }
        let close = if open == b'{' { b'}' } else { b']' };
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        let mut j = i;
        while j < bytes.len() {
            let c = bytes[j];
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    in_string = false;
                }
            } else if c == b'"' {
                in_string = true;
            } else if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    slices.push(&raw[i..=j]);
                    i = j + 1;
                    break;
                }
            }
            j += 1;
        }
        if depth != 0 {
            i += 1;
        }
    }
    slices
}

fn split_prefixed(field: &str) -> Option<(&str, &str)> {
    let (key, value) = field.split_once('=')?;
    let key = key.trim();
    let canon = if key.eq_ignore_ascii_case("appid") {
        Some("appid")
    } else if key.eq_ignore_ascii_case("target") {
        Some("target")
    } else if key.eq_ignore_ascii_case("reason") {
        Some("reason")
    } else {
        None
    };
    canon.map(|c| (c, value.trim()))
}

/// Tolerant fallback for CSV (`appid,target,reason`) and pipe-delimited
/// (`appid | target | reason`) lines, with optional key=value fields.
fn parse_line(line: &str) -> Option<RawSuggestion> {
    let line = line.trim();
    if line.is_empty()
        || line.starts_with('#')
        || line.starts_with("//")
        || line.starts_with("```")
    {
        return None;
    }
    let fields: Vec<&str> = if line.contains('|') {
        line.split('|').collect()
    } else {
        line.split(',').collect()
    };
    let mut appid = String::new();
    let mut target = String::new();
    let mut reason = String::new();
    let mut plain: Vec<String> = Vec::new();
    let mut sanitized = line.contains('|') || fields.len() > 3;

    for field in fields {
        let field = field.trim();
        if field.is_empty() {
            continue;
        }
        if let Some((key, value)) = split_prefixed(field) {
            if value.is_empty() {
                continue;
            }
            sanitized = true;
            match key {
                "appid" => appid = value.to_string(),
                "target" => target = value.to_string(),
                "reason" => reason = value.to_string(),
                _ => plain.push(value.to_string()),
            }
        } else {
            plain.push(field.to_string());
        }
    }

    if appid.is_empty() {
        if let Some(i) = plain.iter().position(|s| s.parse::<i64>().is_ok()) {
            appid = plain.remove(i);
        }
    }
    if target.is_empty() && !plain.is_empty() {
        target = plain.remove(0);
    }
    if !plain.is_empty() {
        let extra = plain.join(", ");
        if reason.is_empty() {
            reason = extra;
        } else {
            reason = format!("{reason}, {extra}");
        }
    }
    if appid.trim().is_empty() && target.trim().is_empty() {
        return None;
    }
    Some(RawSuggestion {
        appid,
        target,
        reason,
        sanitized,
    })
}

/// Parses suggestions from JSON, a fenced code block, JSON embedded in prose,
/// or tolerant CSV/pipe-delimited lines. Invalid appids, empty targets,
/// dynamic collection names and duplicate appids are dropped.
pub fn parse_ai_suggestions(
    raw: &str,
    allowed_appids: &HashSet<i64>,
    dynamic_names: &HashSet<String>,
) -> Result<ParsedSuggestions, String> {
    let mut entries = json_candidate(raw);
    if entries.is_none() {
        for block in fenced_blocks(raw) {
            if let Some(found) = json_candidate(block) {
                entries = Some(found);
                break;
            }
        }
    }
    if entries.is_none() {
        for slice in balanced_slices(raw) {
            if let Some(found) = json_candidate(slice) {
                entries = Some(found);
                break;
            }
        }
    }
    let entries = entries.unwrap_or_else(|| raw.lines().filter_map(parse_line).collect());

    let mut parsed = ParsedSuggestions::default();
    let mut seen = HashSet::new();
    for entry in entries {
        let appid = match entry.appid.trim().parse::<i64>() {
            Ok(appid) => appid,
            Err(_) => {
                parsed.skipped_count += 1;
                continue;
            }
        };
        if !allowed_appids.is_empty() && !allowed_appids.contains(&appid) {
            parsed.skipped_count += 1;
            continue;
        }
        let target = entry.target.trim();
        if target.is_empty() || dynamic_names.iter().any(|n| n.eq_ignore_ascii_case(target)) {
            parsed.skipped_count += 1;
            continue;
        }
        if !seen.insert(appid) {
            parsed.skipped_count += 1;
            continue;
        }
        if entry.sanitized {
            parsed.sanitized_count += 1;
        }
        parsed.suggestions.push(AiSuggestion {
            appid,
            target: target.to_string(),
            reason: entry.reason.trim().to_string(),
        });
    }
    if parsed.suggestions.is_empty() {
        return Err("未能从 AI 输出中解析出有效建议".to_string());
    }
    Ok(parsed)
}

pub fn checkpoint_path(home: &Path) -> PathBuf {
    home.join("ai-checkpoint.json")
}

pub fn load_checkpoint(home: &Path) -> Option<AiCheckpoint> {
    let bytes = fs::read(checkpoint_path(home)).ok()?;
    let checkpoint: AiCheckpoint = serde_json::from_slice(&bytes).ok()?;
    if checkpoint.id.is_empty() && checkpoint.completed_appids.is_empty() {
        return None;
    }
    Some(checkpoint)
}

pub fn save_checkpoint(home: &Path, checkpoint: &AiCheckpoint) -> Result<(), String> {
    let mut checkpoint = checkpoint.clone();
    if checkpoint.id.is_empty() {
        checkpoint.id = format!("cp-{}", Utc::now().timestamp_millis());
    }
    if checkpoint.updated_at.is_empty() {
        checkpoint.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    }
    write_json_atomic(&checkpoint_path(home), &checkpoint)
}

/// Removing an absent checkpoint is a no-op.
pub fn clear_checkpoint(home: &Path) -> Result<(), String> {
    match fs::remove_file(checkpoint_path(home)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
