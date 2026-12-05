//! Connection diagnostics and the guarded Steam restart sequence.

use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::engine::Engine;
use crate::model::Snapshot;
use crate::platform::{
    current_account, launch_steam, request_shutdown, steam_root, steam_running,
};
use crate::transport::{connect, Evaluator};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticStep {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn push_step(
    steps: &mut Vec<DiagnosticStep>,
    name: &str,
    detail: String,
    error: Option<String>,
) {
    match error {
        Some(error) => steps.push(DiagnosticStep {
            name: name.to_string(),
            ok: false,
            detail: error,
        }),
        None => steps.push(DiagnosticStep {
            name: name.to_string(),
            ok: true,
            detail,
        }),
    }
}

pub fn diagnose_connection(port: u16, home: &Path) -> Vec<DiagnosticStep> {
    let mut steps: Vec<DiagnosticStep> = Vec::new();

    let mut root = String::new();
    match steam_root() {
        Ok(value) => {
            let s = value.to_string_lossy().into_owned();
            root = s.clone();
            push_step(&mut steps, "Steam 安装目录", s, None);
        }
        Err(error) => push_step(&mut steps, "Steam 安装目录", String::new(), Some(error)),
    }

    match steam_running() {
        Ok(true) => push_step(&mut steps, "Steam 进程", "正在运行".to_string(), None),
        Ok(false) => push_step(
            &mut steps,
            "Steam 进程",
            "正在运行".to_string(),
            Some("Steam 未运行；请点击准备连接 Steam".to_string()),
        ),
        Err(error) => push_step(&mut steps, "Steam 进程", "正在运行".to_string(), Some(error)),
    }

    match current_account() {
        Ok(account) => push_step(&mut steps, "当前账号", account, None),
        Err(error) => push_step(&mut steps, "当前账号", String::new(), Some(error)),
    }

    match connect(port) {
        Ok(client) => {
            push_step(
                &mut steps,
                "本机调试连接",
                format!("127.0.0.1:{port}"),
                None,
            );
            let evaluator: Arc<dyn Evaluator> = Arc::new(client);
            let mut engine = Engine {
                eval: Some(evaluator.clone()),
                root: root.clone(),
                home: home.to_string_lossy().into_owned(),
                ..Default::default()
            };
            match engine.snapshot() {
                Ok(snapshot) => push_step(
                    &mut steps,
                    "游戏库与收藏",
                    format!(
                        "{} 个应用，{} 个收藏",
                        snapshot.apps.len(),
                        snapshot.collections.len()
                    ),
                    None,
                ),
                Err(error) => {
                    push_step(&mut steps, "游戏库与收藏", String::new(), Some(error))
                }
            }
            evaluator.as_ref().close();
        }
        Err(error) => push_step(
            &mut steps,
            "本机调试连接",
            format!("127.0.0.1:{port}"),
            Some(error),
        ),
    }

    let history_dir = home.join("history");
    let mut history_error: Option<String> = None;
    match crate::shared::ensure_private_dir(&history_dir) {
        Ok(()) => {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let temporary = history_dir.join(format!(
                ".connection-check-{}-{nonce}",
                std::process::id()
            ));
            match fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)
            {
                Ok(mut file) => {
                    let write_result = file.write_all(b"connection-check");
                    drop(file);
                    if let Err(error) = write_result {
                        history_error = Some(error.to_string());
                    }
                    if let Err(error) = fs::remove_file(&temporary) {
                        if history_error.is_none() {
                            history_error = Some(error.to_string());
                        }
                    }
                }
                Err(error) => history_error = Some(error.to_string()),
            }
        }
        Err(error) => history_error = Some(error.to_string()),
    }
    push_step(
        &mut steps,
        "历史目录可写",
        history_dir.display().to_string(),
        history_error,
    );

    steps
}

pub fn restart_steam(root: &str, debug: bool, port: u16) -> Result<(), String> {
    let port = crate::shared::normalize_cdp_port(port);

    let mut running = steam_running()?;
    if running {
        println!("请求 Steam 正常退出，等待最多 90 秒；不会强制结束进程。");
        request_shutdown(Path::new(root))?;
        let deadline = Instant::now() + Duration::from_secs(90);
        while running && Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(1));
            running = steam_running()?;
        }
        if running {
            return Err("Steam 仍在运行。请手动退出游戏及 Steam 后重试，未强制结束".to_string());
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    if debug {
        if let Err(error) = TcpListener::bind(("127.0.0.1", port)) {
            return Err(format!("端口 {port} 已占用；用 --port 指定可用端口：{error}"));
        }
    }

    launch_steam(Path::new(root), debug, port)?;
    if !debug {
        println!("已请求普通模式启动。等待同步完成；再次验证时用菜单 1 重启到连接模式，再用菜单 6。");
        return Ok(());
    }

    println!("Steam 正在启动。请登录并打开“库”，连接检测最长等待 60 秒。");
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(2));
        if let Ok(client) = connect(port) {
            let snapshot = client
                .eval(json!({"op": "snapshot"}))
                .and_then(|value| serde_json::from_value::<Snapshot>(value).map_err(|e| e.to_string()));
            client.close();
            if let Ok(snapshot) = snapshot {
                println!(
                    "连接已就绪，库内 {} 个应用。先用菜单 2 预览。",
                    snapshot.apps.len()
                );
                return Ok(());
            }
        }
    }
    Err("尚未就绪。登录 Steam、打开库并等待载入后可直接用菜单 2；如果端口未开放，请查看使用说明"
        .to_string())
}
