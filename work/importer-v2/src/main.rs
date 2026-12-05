#![cfg_attr(
    all(feature = "desktop", not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use steam_collection_importer as sci;

#[cfg(feature = "desktop")]
fn main() {
    if let Err(error) = sci::desktop::run() {
        eprintln!("窗口启动失败：{error}");
        std::process::exit(1);
    }
}

#[cfg(not(feature = "desktop"))]
fn main() {
    cli::main();
}

#[cfg(not(feature = "desktop"))]
mod cli {
    use super::sci;
    use std::collections::HashSet;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use sci::engine::{Backup, Engine};
    use sci::model::{build_preview, manifest_digest, Preview};
    use sci::transport::Evaluator;

    struct Options {
        steam_root: String,
        port: u16,
        data_dir: String,
        manifest_info: bool,
        gui: bool,
        browser: bool,
        self_test: bool,
        plan: String,
    }

    fn bool_value(inline: Option<String>, name: &str) -> Result<bool, String> {
        match inline {
            None => Ok(true),
            Some(value) => match value.to_ascii_lowercase().as_str() {
                "1" | "true" | "t" | "yes" => Ok(true),
                "0" | "false" | "f" | "no" => Ok(false),
                _ => Err(format!("{name} 需要 true 或 false")),
            },
        }
    }

    fn value_for(
        args: &[String],
        index: &mut usize,
        inline: Option<String>,
        name: &str,
    ) -> Result<String, String> {
        if let Some(value) = inline {
            return Ok(value);
        }
        *index += 1;
        args.get(*index)
            .cloned()
            .ok_or_else(|| format!("{name} 需要参数"))
    }

    fn parse_options() -> Result<Options, String> {
        let args: Vec<String> = std::env::args_os()
            .skip(1)
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        let mut options = Options {
            steam_root: String::new(),
            port: sci::shared::DEFAULT_CDP_PORT,
            data_dir: String::new(),
            manifest_info: false,
            gui: true,
            browser: true,
            self_test: false,
            plan: String::new(),
        };
        let mut index = 0;
        while index < args.len() {
            let raw = &args[index];
            if !raw.starts_with('-') {
                return Err(format!("未知参数：{raw}"));
            }
            let trimmed = raw.trim_start_matches('-');
            let (name, inline) = match trimmed.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (trimmed, None),
            };
            match name {
                "steam-root" => {
                    options.steam_root = value_for(&args, &mut index, inline, "-steam-root")?
                }
                "port" => {
                    let value = value_for(&args, &mut index, inline, "-port")?;
                    options.port = value
                        .parse::<u16>()
                        .map_err(|_| format!("端口无效：{value}"))?;
                }
                "data-dir" => {
                    options.data_dir = value_for(&args, &mut index, inline, "-data-dir")?
                }
                "manifest-info" => options.manifest_info = bool_value(inline, "-manifest-info")?,
                "gui" => options.gui = bool_value(inline, "-gui")?,
                "browser" => options.browser = bool_value(inline, "-browser")?,
                "self-test" => options.self_test = bool_value(inline, "-self-test")?,
                "plan" => options.plan = value_for(&args, &mut index, inline, "-plan")?,
                other => return Err(format!("未知参数：-{other}")),
            }
            index += 1;
        }
        Ok(options)
    }

    fn read_line(prompt: &str) -> String {
        print!("{prompt}");
        let _ = io::stdout().flush();
        let mut text = String::new();
        match io::stdin().read_line(&mut text) {
            Ok(0) | Err(_) => "0".to_string(),
            Ok(_) => text.trim().to_string(),
        }
    }

    fn absolute(path: &str) -> Result<PathBuf, String> {
        std::path::absolute(Path::new(path)).map_err(|error| error.to_string())
    }

    pub fn main() {
        sci::platform::init_console();
        let options = match parse_options() {
            Ok(options) => options,
            Err(error) => {
                println!("{error}");
                return;
            }
        };

        let (manifest, source) = match sci::export::load_configured_manifest(&options.plan) {
            Ok(value) => value,
            Err(error) => {
                println!("{error}");
                return;
            }
        };

        if options.manifest_info {
            let names: HashSet<&str> = manifest
                .games
                .iter()
                .map(|game| game.target.as_str())
                .collect();
            println!(
                "v{}: {} games, {} collections, researched {}, SHA256 {}",
                sci::shared::version(),
                manifest.game_count,
                names.len(),
                manifest.research_date,
                manifest_digest(&manifest)
            );
            return;
        }

        if options.self_test {
            if let Err(error) = sci::gui::run_self_test() {
                println!("自测失败：{error}");
                std::process::exit(1);
            }
            println!("自测通过");
            return;
        }

        if options.gui {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("GUI 启动失败：{error}");
                    std::process::exit(1);
                }
            };
            if let Err(error) = runtime.block_on(sci::gui::run_gui(
                manifest,
                source,
                options.plan.clone(),
                options.port,
                options.data_dir.clone(),
                options.browser,
            )) {
                eprintln!("GUI 启动失败：{error}");
                std::process::exit(1);
            }
            return;
        }

        console_menu(manifest, source, &options);
    }

    fn console_menu(manifest: sci::model::Manifest, source: String, options: &Options) {
        println!("当前分类配置：{source}");
        println!(
            "Steam 收藏整理工具 v{}\n方案：{} 款；资料日期：{}。",
            sci::shared::version(),
            manifest.game_count,
            manifest.research_date
        );
        if let Err(error) = sci::platform::platform_check() {
            println!("{error}");
            return;
        }
        let _unlock = match sci::platform::acquire_lock() {
            Ok(unlock) => unlock,
            Err(error) => {
                println!("{error}");
                read_line("按回车退出：");
                return;
            }
        };

        let mut root = options.steam_root.clone();
        if root.is_empty() {
            match sci::platform::steam_root() {
                Ok(path) => root = path.to_string_lossy().into_owned(),
                Err(error) => {
                    println!("无法检测 Steam：{error}");
                    read_line("按回车退出：");
                    return;
                }
            }
        }
        let root_path = match absolute(&root) {
            Ok(path) => path,
            Err(error) => {
                println!("{error}");
                return;
            }
        };
        root = root_path.to_string_lossy().into_owned();
        if !root_path.join("steam.exe").exists() {
            println!("找不到 steam.exe：{root}");
            read_line("按回车退出：");
            return;
        }

        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                println!("{error}");
                return;
            }
        };
        let home_path = if options.data_dir.is_empty() {
            sci::platform::tool_directory(&executable)
        } else {
            match absolute(&options.data_dir) {
                Ok(path) => path,
                Err(error) => {
                    println!("{error}");
                    return;
                }
            }
        };
        let home_path = match std::path::absolute(&home_path) {
            Ok(path) => path,
            Err(error) => {
                println!("{error}");
                return;
            }
        };
        let home = home_path.to_string_lossy().into_owned();

        if options.port < 1024 {
            println!("端口必须在 1024–65535");
            return;
        }
        println!("报告/备份：{home}");

        loop {
            println!("\n1 准备连接（正常重启 Steam；先退出正在运行的游戏）\n2 预览 5 款使命召唤\n3 执行 5 款试运行\n4 预览全库分类\n5 执行全库分类\n6 验证上次执行结果（重启后也用它）\n7 恢复备份（可选历史备份）\n8 打开报告与备份目录\n9 正常重启 Steam，关闭调试入口\n10 导出游戏列表、收藏与可编辑分类配置\n11 离线读取本机 Steam 收藏缓存\n12 导出免费移除候选与保护清单（只读）\n0 退出");
            let choice = read_line("选择：");
            if choice == "0" {
                return;
            }
            if choice == "1" || choice == "9" {
                if read_line("此操作会正常重启 Steam。请先退出游戏，输入 RESTART 继续：")
                    != "RESTART"
                {
                    continue;
                }
                if let Err(error) =
                    sci::diagnostics::restart_steam(&root, choice == "1", options.port)
                {
                    println!("失败：{error}");
                }
                continue;
            }
            if choice == "8" {
                match sci::shared::ensure_private_dir(&home_path) {
                    Ok(()) => {
                        if let Err(error) = sci::platform::open_folder(&home_path) {
                            println!("{error}");
                        }
                    }
                    Err(error) => println!("{error}"),
                }
                continue;
            }
            if choice == "11" {
                let mut account = sci::platform::current_account().unwrap_or_default();
                let entered = read_line(&format!(
                    "Steam userdata 数字账号目录 ID（回车使用 {account}）："
                ));
                if !entered.is_empty() {
                    account = entered;
                }
                match sci::export::export_cache(&root, &account, &home, &manifest) {
                    Ok(dir) => println!(
                        "离线缓存已导出：{dir}（动态成员和完整拥有列表请用在线导出）"
                    ),
                    Err(error) => println!("读取失败：{error}"),
                }
                continue;
            }
            if !matches!(choice.as_str(), "2" | "3" | "4" | "5" | "6" | "7" | "10" | "12") {
                println!("请输入菜单数字");
                continue;
            }

            let client = match sci::transport::connect(options.port) {
                Ok(client) => client,
                Err(error) => {
                    println!("{error}");
                    continue;
                }
            };
            let evaluator: Arc<dyn Evaluator> = Arc::new(client);
            let mut engine = Engine {
                eval: Some(evaluator.clone()),
                root: root.clone(),
                home: home.clone(),
                overlays: manifest.overlays.clone(),
                ..Default::default()
            };

            let mut error: Option<String> = None;
            match choice.as_str() {
                "2" | "4" => match engine.snapshot() {
                    Ok(snapshot) => {
                        let preview = build_preview(&manifest, &snapshot, choice == "2");
                        summary(&preview);
                        match sci::preview::write_preview(Path::new(&home), &preview, &snapshot) {
                            Ok(()) => println!(
                                "完整预览已写入 last-preview.html 和 last-preview.json；此步骤没有修改收藏。"
                            ),
                            Err(message) => error = Some(message),
                        }
                    }
                    Err(message) => error = Some(message),
                },
                "3" | "5" => {
                    let result = engine.apply(&manifest, choice == "3", |preview| {
                        summary(preview);
                        println!("动态收藏由用户在 Steam 维护，工具只读取并保留。低价值游戏命中动态收藏仍保留静态目标；本次只修改清单内游戏的静态收藏归属。");
                        read_line("先保存自动备份再执行。输入 APPLY 继续：") == "APPLY"
                    });
                    match result {
                        Ok(dir) => {
                            if !dir.is_empty() {
                                println!("本次备份：{dir}");
                            }
                        }
                        Err(message) => error = Some(message),
                    }
                }
                "10" => match engine.export_library(&manifest) {
                    Ok(dir) => println!("游戏列表与收藏已导出：{dir}"),
                    Err(message) => error = Some(message),
                },
                "12" => match engine.export_removal_review(&manifest) {
                    Ok(dir) => println!("移除候选/保护报告：{dir}（没有移除任何许可证）"),
                    Err(message) => error = Some(message),
                },
                "6" => {
                    if let Err(message) = verify_last(&mut engine) {
                        error = Some(message);
                    }
                }
                "7" => {
                    if let Err(message) = restore_backup(&mut engine) {
                        error = Some(message);
                    }
                }
                _ => {}
            }

            evaluator.close();
            if let Some(message) = error {
                println!("已停止：{message}");
            }
        }
    }

    fn summary(preview: &Preview) {
        let account = if preview.account.is_empty() {
            "未知"
        } else {
            preview.account.as_str()
        };
        println!(
            "账号：{}；清单：{} 款；匹配：{}；本次处理：{} 款；未找到：{}；待执行动作：{}",
            account,
            preview.manifest_count,
            preview.found_total,
            preview.scope_count,
            preview.missing.len(),
            preview.actions.len()
        );
        for blocked in &preview.blocked {
            println!("阻止执行：{blocked}");
        }
    }

    fn verify_last(engine: &mut Engine) -> Result<(), String> {
        let path = engine.last_backup()?;
        let raw = std::fs::read(&path).map_err(|error| error.to_string())?;
        let backup: Backup = serde_json::from_slice(&raw).map_err(|error| error.to_string())?;
        let snapshot = engine.snapshot()?;
        if snapshot.account != backup.account {
            return Err("账号与上次执行不符".to_string());
        }
        let audit = sci::collections_plan::audit_preview(
            &snapshot,
            &backup.preview,
            Some(&backup.snapshot),
        );
        let payload = serde_json::json!({
            "checked_at": chrono::Local::now().to_rfc3339(),
            "backup": path,
            "audit": &audit,
        });
        sci::shared::write_json_atomic(
            &Path::new(&engine.home).join("last-verification.json"),
            &payload,
        )?;
        println!(
            "重新读取当前 Steam：{}/{} 款主收藏/动态例外正确；清单外普通收藏成员关系未变={}",
            audit.verified.len(),
            audit.scope,
            audit.outside_unchanged
        );
        if !audit.problems.is_empty()
            || !audit.overlay_problems.is_empty()
            || !audit.outside_unchanged
        {
            return Err("验证未通过，查看 last-verification.json".to_string());
        }
        println!("本次检查通过。如果此前已正常重启，此结果同时确认了重启后的归属。完成后可用菜单 9 关闭调试入口。");
        Ok(())
    }

    fn restore_backup(engine: &mut Engine) -> Result<(), String> {
        let mut path = match engine.last_backup() {
            Ok(path) => path,
            Err(error) => {
                let entered = read_line(
                    "没有最近备份；输入要恢复的 backup.json 完整路径（回车取消）：",
                );
                let entered = entered.trim_matches('"').trim().to_string();
                if entered.is_empty() {
                    return Err(error);
                }
                entered
            }
        };
        println!("最近备份：{path}");
        let other = read_line("回车使用最近备份；或输入其他 backup.json 的完整路径：");
        if !other.is_empty() {
            path = other.trim_matches('"').trim().to_string();
        }
        engine.restore(&path, |backup| {
            println!(
                "备份时间：{}；账号：{}；状态：{}",
                backup.created, backup.account, backup.status
            );
            println!("将恢复此次修改涉及的收藏，覆盖这些收藏之后的手动变更。动态收藏恢复可能改变收藏 ID，首页展架需要重新选择。");
            read_line("输入 RESTORE 恢复：") == "RESTORE"
        })
    }
}
