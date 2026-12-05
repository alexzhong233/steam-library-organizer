//! Read-only preview artefacts (`last-preview.json` / `last-preview.html`).

use std::collections::HashMap;
use std::path::Path;

use crate::model::{Preview, Snapshot};
use crate::shared::{write_bytes_atomic, write_json_atomic};

struct PreviewRow {
    app_id: i64,
    name: String,
    target: String,
    current: String,
}

fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn write_preview(home: &Path, p: &Preview, s: &Snapshot) -> Result<(), String> {
    write_json_atomic(&home.join("last-preview.json"), p)?;

    let mut names: HashMap<i64, String> = HashMap::with_capacity(s.apps.len());
    for app in &s.apps {
        names.insert(app.appid, app.name.clone());
    }

    let mut current: HashMap<i64, String> = HashMap::new();
    for collection in &s.collections {
        if collection.system && collection.id != "favorite" {
            continue;
        }
        for &id in &collection.appids {
            let entry = current.entry(id).or_default();
            if !entry.is_empty() {
                entry.push('；');
            }
            entry.push_str(&collection.name);
        }
    }

    let mut rows: Vec<PreviewRow> = Vec::with_capacity(p.effective_targets.len());
    for (&id, target) in &p.effective_targets {
        let target = if target.is_empty() {
            "未分类（保留已有动态收藏）".to_string()
        } else {
            target.clone()
        };
        rows.push(PreviewRow {
            app_id: id,
            name: names.get(&id).cloned().unwrap_or_default(),
            target,
            current: current.get(&id).cloned().unwrap_or_default(),
        });
    }
    rows.sort_by(|a, b| {
        a.target
            .cmp(&b.target)
            .then_with(|| a.app_id.cmp(&b.app_id))
    });

    let mut html = String::with_capacity(8192);
    html.push_str("<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\"><title>Steam 分类预览</title><style>body{font:16px system-ui;max-width:1200px;margin:40px auto;padding:0 20px;background:#f5f7fa;color:#152030}table{border-collapse:collapse;width:100%;background:white}td,th{border:1px solid #d7dfe8;padding:10px;text-align:left}th{background:#e4ecf6;position:sticky;top:0}code{word-break:break-all}.warn{color:#a33018}</style><h1>Steam 分类预览</h1><p>这是本地只读报告。账号 ");
    html.push_str(&escape_html(&p.account));
    html.push_str("；本次 ");
    html.push_str(&p.scope_count.to_string());
    html.push_str(" 款；写入操作 ");
    html.push_str(&p.actions.len().to_string());
    html.push_str(" 次；未找到 ");
    html.push_str(&p.missing.len().to_string());
    html.push_str(" 款。</p><p>先整理三个动态收藏，它们允许与主收藏重叠；低价值小游戏命中动态收藏时，仅保留动态。精品游戏单独保护，免费移除候选只是待复核清单。其他普通动态收藏受影响时会转成静态。隐藏状态保留。</p>");
    for blocked in &p.blocked {
        html.push_str("<p class=\"warn\">阻止执行：");
        html.push_str(&escape_html(blocked));
        html.push_str("</p>");
    }
    html.push_str("<h2>主收藏与动态例外</h2><table><tr><th>AppID</th><th>游戏</th><th>目标收藏</th><th>当前收藏</th></tr>");
    for row in &rows {
        html.push_str("<tr><td>");
        html.push_str(&row.app_id.to_string());
        html.push_str("</td><td>");
        html.push_str(&escape_html(&row.name));
        html.push_str("</td><td>");
        html.push_str(&escape_html(&row.target));
        html.push_str("</td><td>");
        html.push_str(&escape_html(&row.current));
        html.push_str("</td></tr>");
    }
    html.push_str("</table><h2>动态收藏准备与其他操作</h2><table><tr><th>阶段</th><th>收藏</th><th>原数量 → 新数量</th><th>动态转静态</th></tr>");
    for action in &p.actions {
        html.push_str("<tr><td>");
        html.push_str(&escape_html(&action.phase));
        html.push_str("</td><td>");
        html.push_str(&escape_html(&action.name));
        html.push_str("</td><td>");
        html.push_str(&action.before.len().to_string());
        html.push_str(" → ");
        html.push_str(&action.after.len().to_string());
        html.push_str("</td><td>");
        html.push_str(if action.freeze_dynamic { "true" } else { "false" });
        html.push_str("</td></tr>");
    }
    html.push_str("</table><h2>本次未找到</h2>");
    for missing in &p.missing {
        html.push_str("<p>");
        html.push_str(&missing.appid.to_string());
        html.push(' ');
        html.push_str(&escape_html(&missing.name));
        html.push_str("</p>");
    }
    html.push_str("</html>");

    write_bytes_atomic(&home.join("last-preview.html"), html.as_bytes())
}
