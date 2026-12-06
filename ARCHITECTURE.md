# 架构

这份文档说明这个工具**怎么在不修改 Steam 安装、不读本地配置文件的前提下**读写你的收藏，以及 Rust 架构下各模块的分工。

## 一句话

工具通过 Steam 自带的 CEF 调试端口，在 Steam 自己的页面上下文里执行 JavaScript，调 Steam 前端内部的收藏接口。它不注入 DLL、不改 Steam 文件、不碰 `loginusers.vdf` 之外的任何东西。

## 三层结构

```
┌──────────────────────────────────────────────┐
│  WebView（tao + wry 桌面壳 / 浏览器）         │
│  内嵌中文界面，通过 fetch 调本地路由或自定义协议 │
└──────────────────┬───────────────────────────┘
                   │ 进程内 oneshot / HTTP（仅 127.0.0.1）
┌──────────────────▼───────────────────────────┐
│  Rust 核心  work/importer-v2 (axum + tokio)   │
│  ┌──────────┐ ┌──────────┐ ┌──────────────┐  │
│  │ gui.rs   │ │engine.rs │ │collections_  │  │
│  │ 路由/API │→│ 快照/写入 │←│plan.rs 校验  │  │
│  └────┬─────┘ └────┬─────┘ └──────────────┘  │
│       │            │                          │
│  ┌────▼─────┐      │ CDP（tungstenite WS）    │
│  │steamcmd  │      │                          │
│  │+ ai.rs   │      │                          │
│  └──────────┘      │                          │
└────────────────────┼─────────────────────────┘
                     │
┌────────────────────▼─────────────────────────┐
│  Steam 客户端 CEF 调试端口 127.0.0.1:8080      │
│  bridge.js 注入后，在 Steam 页面里执行         │
└──────────────────────────────────────────────┘
```

桌面版与核心是同一个二进制：开启 `--features desktop` 编译时，由 `desktop.rs` 启动 `tao` + `wry` 窗口，通过自定义协议 `app://` 直接用 `tower::ServiceExt::oneshot` 调用内存里的 `axum::Router`，请求不出进程、不监听任何本地端口。默认编译则是命令行与浏览器模式，监听 `127.0.0.1` 随机端口并自动打开浏览器。

## 模块分工

### 核心入口
| 文件 | 职责 |
|---|---|
| `src/main.rs` | 命令行参数解析、`-self-test` / `-manifest-info`、控制台菜单与本地 GUI 启动 |
| `src/desktop.rs` | `--features desktop` 独立原生窗口（设置窗口/任务栏 Logo）、`tao` + `wry` 自定义协议分发、`/ui` 路由映射 |
| `src/gui.rs` | `axum` 路由（`/api/*`、`/logo.png`、`/favicon.ico`）、Host/Origin/方法白名单 `gui_guard` |
| `src/shared.rs` | `include_str!`/`include_bytes!` 嵌入 `web/`（含 `web/review.html`、`logo.png`、`logo.ico`）与 `bridge.js`、页面组装、原子写盘 |
| `build.rs` | Windows MSVC 编译期生成 `RT_ICON` / `RT_GROUP_ICON` `.res` 并链接至二进制产物 |

### 数据与引擎
| 文件 | 职责 |
|---|---|
| `src/model.rs` | 全部数据结构（兼容 `null` 零值反序列化）+ `build_preview()` 纯函数 + `audit()` |
| `src/engine.rs` | `snapshot()` 读库、`apply()` 写库、`restore()` 回滚、备份与 journal |
| `src/collections_plan.rs` | 清单导入归一化、`validate_manifest()` 校验、快照模式与单目标模式 |
| `src/policy.rs` | 保护策略与动态收藏只读重叠处理 |

### 传输与桥接
| 文件 | 职责 |
|---|---|
| `src/transport.rs` | `Evaluator` trait 与 `CdpClient`，连调试端口并发起 `Runtime.evaluate` |
| `bridge.js` | 注入 Steam 页面的 `steamImporter(a)`，按 `a.op` 分发快照/写入/移除 |

### AI 整理、元数据与外围能力
| 文件 | 职责 |
|---|---|
| `src/steamcmd.rs` | `api.steamcmd.net` 并发（≤6）元数据抓取与 `populartags` 英文标签映射缓存 |
| `src/ai.rs` | 抗标签泛滥系统提示词、多策略容错清洗（JSON/代码块/CSV/竖线）、断点持久化 |
| `src/removal.rs` | 免费许可证批量移除，写入前重新校验四道闸门 |
| `src/store_batch.rs` | `IStoreBrowseService/GetItems` 批量取数，每 50 款一次 |
| `src/prices.rs` | 商店价格缓存 |
| `src/history.rs` | 历史备份的列出/读取/删除 |
| `src/export.rs` | 导出游戏列表、收藏与可编辑配置 |
| `src/diagnostics.rs` | 环境诊断与安全重启 Steam 到调试模式 |
| `src/accounts.rs` | 解析 `loginusers.vdf` 识别当前账号 |
| `src/platform.rs` | Windows（注册表 `ActiveUser` / ToolHelp）/ macOS / Linux 平台适配 |
| `src/ui_settings.rs` | 界面偏好（主题、AI 地址、模型、API Key）持久化 |

## 数据流与安全边界

- **读库与预览**：`build_preview` 为纯函数，不碰网络与磁盘，输出可重放对比的 `Preview{ actions, effective_targets, blocked }`。
- **写库四道闸**：`build_preview` → `blocked` 为空 → 用户确认 → 重读 `snapshot()` 比对 `snapshot_fingerprint` 与目标一致性 → `backup_raw()` 落备份后再逐条 `put()` 并写 journal。
- **动态收藏只读**：只记录名称、规则和成员作为重叠信号，从不创建、改名或改写。
- **AI 增量模式**：非全库模式下仅对未分类/指定条目请求 AI，保留原有 `collection_state` 中其他游戏的全部多归属成员，每批落盘 `ai-checkpoint.json` 防止中断丢失进度。
- **本机保护**：HTTP 服务仅绑 `127.0.0.1`，`gui_guard` 校验 Host/Origin 与只读 GET 白名单；桌面模式下请求完全不出进程。

## 测试

```sh
cd work/importer-v2
cargo test                         # 核心、策略、商店、SteamCMD 与 AI 解析/断点单测
cargo test --features desktop      # 桌面路由与壳标记单测
node --test bridge_test.mjs        # bridge.js 桥接单测
node ui_dom_test.mjs               # jsdom 前端交互与方案 1 控件测试
```
