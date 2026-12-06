# Steam 收藏整理工具

这是一个适用于 Windows、macOS（以及 Linux CLI）的 Steam 收藏整理工具。它可以读取 Steam 游戏库和收藏，导入手动或 AI 生成的分类方案，在独立审核窗口中检查修改，并在保存前自动备份当前收藏。

工具支持 OpenAI 兼容接口、自定义模型、**AI 增量整理模式（仅处理未分类 / 待整理条目）**、**`api.steamcmd.net` 元数据与标签补盲**、**批处理断点续跑与容错清洗**、JSON 导入导出、历史记录、中国区商店价格缓存，以及带实时资格检查的免费游戏批量移除。动态收藏只读取，不会被程序静默创建、改名或改写。

当前源码已由 Go 完整改写为 **Rust（`3.0.0`）**：使用 `axum` + `tokio` + `tungstenite` 提供核心服务与 Steam CEF 桥接，使用 `tao` + `wry` 提供零端口进程内桌面单文件壳，免费许可证移除沿用每 50 款一次 `IStoreBrowseService/GetItems` 批量国区校验。

## 源码

完整 Rust 源码位于 [`work/importer-v2`](work/importer-v2)，当前版本 `3.0.0`，包含 Steam CEF 桥接、内嵌中文网页界面、审核窗口、分类引擎、免费游戏移除、商店价格缓存、SteamCMD 元数据与 AI 整理引擎，依赖由 `Cargo.toml` / `Cargo.lock` 声明。同一份代码两种产物：默认构建是命令行/浏览器版，开启 `--features desktop` 是桌面单文件。

**想弄清楚代码怎么跑起来的，看 [`ARCHITECTURE.md`](ARCHITECTURE.md)**：三层结构、读写两条数据流、为什么写入前要重读快照做指纹比对、为什么动态收藏只读。

| 文件 | 作用 |
|---|---|
| `src/main.rs` / `src/gui.rs` / `src/desktop.rs` | 入口、本机 `axum` HTTP 服务、CLI 交互菜单与 `tao`/`wry` 桌面单文件独立窗口 |
| `build.rs` | 编译期生成并链接 Windows 可执行文件图标资源（基于 `web/logo.ico`，免外部 `rc.exe` 依赖） |
| `src/shared.rs` | 内嵌前端资源拼装（`web/` 静态页面、`/logo.png` 与 `/favicon.ico`）、`bridge.js`、原子写盘 |
| `web/index.html` / `web/app.css` / `web/app.js` / `web/review.html` | 界面源码：桌面应用顶栏（自定义 Logo 与 Favicon）、双栏工作台、深浅主题样式、单页交互与独立审核窗口 |
| `web/logo.png` / `web/logo.ico` | 应用图标资源（256×256 透明 PNG 与 16/32/48/64/256 多分辨率 ICO） |
| `bridge.js` | 在 Steam CEF 里执行的桥接脚本，负责读取库与收藏、写入收藏 |
| `src/engine.rs` / `src/model.rs` / `src/preview.rs` | 计划求值、清单模型、只读预演、备份与 journal |
| `src/collections_plan.rs` | 清单导入：接受规则文件、完整库导出和快照，支持多归属 |
| `src/policy.rs` / `src/store_batch.rs` / `src/removal.rs` | 价值与保护策略、商店批量查询、免费许可证移除 |
| `src/steamcmd.rs` / `src/ai.rs` | `api.steamcmd.net` 元数据与标签补盲、抗标签泛滥提示词、多策略容错解析与断点续跑 |
| `src/prices.rs` / `src/history.rs` / `src/export.rs` / `src/accounts.rs` | 价格缓存、历史备份、导入导出、账号识别 |

个人 Steam 库快照、个人分类方案、价格缓存和编译产物不会提交到 Git，需要在本机单独提供。没有本机个人清单时，`cargo test` 会使用 `classification.example.json` 夹具，依赖真实 AppID 的断言会自动跳过。

## 测试和手动编译

要求 Rust 1.85+（推荐最新 stable 工具链）。在 `work/importer-v2` 目录运行：

```sh
# 核心与集成测试；桌面壳测试单独开启 --features desktop
cargo test
cargo test --features desktop

# 静态检查
cargo clippy --all-targets -- -D warnings
cargo clippy --features desktop --all-targets -- -D warnings

# 前端桥接与 DOM 交互回归测试
node --test bridge_test.mjs
npm ci --no-audit --no-fund
node ui_dom_test.mjs

# 命令行版构建
cargo build --release
```

仓库中的 `classification.example.json` 只是用于离线测试的五条示例数据。不要把真实 Steam 库导出文件或 API Key 提交到 Git。

## 从源码构建桌面单文件

桌面版和命令行版是**同一份代码**，靠 Cargo feature `--features desktop` 区分：

```sh
cd work/importer-v2

# 直接以独立桌面窗口启动（带原生标题栏/任务栏图标，零端口运行）
cargo run --features desktop

# 桌面版（Windows 得到单个 exe，macOS 得到单个可执行文件）
cargo build --release --features desktop

# 命令行版
cargo build --release
```

打包（Windows 自动嵌入 `.exe` 图标；macOS 自动补 `Info.plist`、`AppIcon.icns` 并做 ad-hoc 签名）：

```sh
python scripts/build_desktop.py --platform windows/amd64 --version 3.0.0
python scripts/build_desktop.py --platform darwin/arm64  --version 3.0.0 --dmg
```

版本号通过构建环境变量 `SCI_VERSION` 注入；未设置时使用 `Cargo.toml` 里的 `CARGO_PKG_VERSION`。

### 桌面版如何实现单进程无端口

桌面版直接用 `tao` + `wry` 创建原生独立窗口（含标题栏/任务栏自定义 Logo），并通过 `with_asynchronous_custom_protocol("app", ...)` 把所有页面（含 `/logo.png` 与 `/favicon.ico`）和 `/api/*` 请求经由 `tower::ServiceExt::oneshot` 直接交到内存里的 `axum::Router`，没有任何子进程、也不监听本地端口；命令行版则监听 `127.0.0.1` 的随机端口并自动打开默认浏览器。

首次运行会在 `~/.steam-collection-organizer/` 建数据目录（备份、历史、设置、缓存都在这里），不写程序所在目录——单文件分发时程序可能位于 `/Applications` 或只读路径。

## GitHub Actions 自动发布

`.github/workflows/release.yml` 会在推送 `v*` 标签时构建两个包（手动触发只试编译、不发布）：

| 平台 | 产物 |
|---|---|
| Windows x64 | `SteamCollectionImporter-windows-x64.zip` |
| macOS Apple Silicon | `SteamCollectionImporter-macOS-arm64.dmg` / `.zip` |

**不需要配置任何 Secret 或变量。** 另外 `.github/workflows/ci.yml` 在每次 push 到 `main` 和每个 PR 上跑：`cargo clippy`、`cargo test`、桌面测试与单文件断言、桥接脚本测试、DOM 交互测试，以及隐私检查。

macOS 包是 ad-hoc 签名（未公证），首次打开若提示「无法验证开发者」，在「系统设置 → 隐私与安全性」点「仍要打开」，或执行：

```sh
xattr -dr com.apple.quarantine /Applications/SteamCollectionImporter.app
```

## AI 整理与配置

启动工具后，在右侧“AI 整理”面板中填写 OpenAI 兼容 API 根地址、API Key 和模型，点击“获取模型”。支持以下能力：

- **四种范围选择**：默认「增量模式（仅未分类 / 待整理）」会保留既有静态分类与快照多归属，只对未归类条目生成建议；也支持「仅已勾选游戏」「当前列表筛选结果」和「全库重新分类」。
- **SteamCMD 元数据补盲**：默认开启 `api.steamcmd.net` 与 Steam `populartags` 标签映射补全，并将游戏开发商、发行商、应用类型、流派与热门标签喂给模型，同时内置抗标签泛滥提示词约束。
- **批处理断点续跑与容错清洗**：按 25/30/40/80 款分批执行，每批结果落盘保存断点，遇到网络或限流中断可直接点击「继续上次进度」；后端自动清洗 Markdown 代码块、混杂文本、竖线/CSV 畸形输出及动态收藏重名。

设置、历史与缓存默认保存在：

```text
~/.steam-collection-organizer/
```

其中：
- `settings.json` / `ui-settings.json`：主题、AI 地址、模型与 API Key
- `history/`：修改前自动备份与历史方案
- `steamcmd-metadata.json`、`steam-tags-map.json`：SteamCMD 元数据与英文标签映射缓存
- `ai-checkpoint.json`：AI 分批整理断点（完成后自动清除）

## 安全行为

- 动态收藏只读，不会被自动创建、改名或重写。
- 保存收藏前会先创建历史备份、重读快照比对指纹，并要求用户明确确认。
- 免费游戏移除会在执行前重新检查中国区免费状态、可再次获取状态和游玩记录。
- 单元测试与 `python scripts/verify_project.py` 仅使用离线仿真，不会连接 Steam、修改收藏或移除许可证。

本项目采用 MIT License。
