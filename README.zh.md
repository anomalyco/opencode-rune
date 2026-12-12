<p align="center">
  <a href="https://opencode.ai">
    <picture>
      <source srcset="https://opencode.ai/brand/files/opencode-wordmark-transparent-dark.svg" media="(prefers-color-scheme: dark)">
      <source srcset="https://opencode.ai/brand/files/opencode-wordmark-transparent-light.svg" media="(prefers-color-scheme: light)">
      <img src="https://opencode.ai/brand/files/opencode-wordmark-transparent-light.svg" alt="OpenCode" height="44">
    </picture>
  </a>
</p>

<h3 align="center">OpenCode (Rune)</h3>

<p align="center">
  OpenCode Desktop，基于 <a href="https://github.com/anomalyco/rune">Rune</a>，用 Rust 从零重写。<br>
  更快、更轻，幅度达 10–100 倍。原生运行于 macOS、Windows 和 Linux——同一个应用，还能借助 WebGPU 跑在浏览器里。
</p>

<p align="center">
  <a href="https://opencode.ai"><picture><source srcset="https://opencode.ai/brand/badges/opencode-built-with-a-dark-20.svg" media="(prefers-color-scheme: dark)"><source srcset="https://opencode.ai/brand/badges/opencode-built-with-a-light-20.svg" media="(prefers-color-scheme: light)"><img src="https://opencode.ai/brand/badges/opencode-built-with-a-light-20.svg" alt="使用 OpenCode 构建" height="20"></picture></a>
  <img src="https://img.shields.io/badge/engine-Rune-242424?style=flat-square&labelColor=161616" alt="引擎：Rune" height="20">
  <img src="https://img.shields.io/badge/backends-Metal%20%C2%B7%20DX12%20%C2%B7%20Vulkan%20%C2%B7%20WebGPU-242424?style=flat-square&labelColor=161616" alt="渲染后端：Metal、DX12、Vulkan、WebGPU" height="20">
</p>

<p align="center">
  <a href="README.md">English</a> |
  <a href="README.zh.md">简体中文</a>
</p>

<p align="center">
  <picture>
    <source srcset="docs/assets/app-hero-dark.png" media="(prefers-color-scheme: dark)">
    <source srcset="docs/assets/app-hero-light.png" media="(prefers-color-scheme: light)">
    <img src="docs/assets/app-hero-light.png" alt="OpenCode (Rune) 会话界面：原生 GPU 生成式 UI、矢量流程图与并排差异审查" width="100%">
  </picture>
</p>

## 试用 `dev` 版本

没有 Electron，没有 DOM，启动时也不加载 Chromium。下载最新的 `dev` 版本：

| 平台 | 下载（`dev`） |
| --- | --- |
| **macOS** | [Apple Silicon（`.dmg`）](https://anoma.ly/release/opencode/desktop-rune/dev/macos-arm64-dmg) · [Intel（`.dmg`）](https://anoma.ly/release/opencode/desktop-rune/dev/macos-x64-dmg) |
| **Windows** | [x64 安装程序](https://anoma.ly/release/opencode/desktop-rune/dev/windows-x64-setup) · [arm64 安装程序](https://anoma.ly/release/opencode/desktop-rune/dev/windows-arm64-setup) |
| **Linux x64** | [AppImage](https://anoma.ly/release/opencode/desktop-rune/dev/linux-x64-appimage) · [DEB](https://anoma.ly/release/opencode/desktop-rune/dev/linux-x64-deb) · [RPM](https://anoma.ly/release/opencode/desktop-rune/dev/linux-x64-rpm) |
| **Linux arm64** | [AppImage](https://anoma.ly/release/opencode/desktop-rune/dev/linux-arm64-appimage) · [DEB](https://anoma.ly/release/opencode/desktop-rune/dev/linux-arm64-deb) · [RPM](https://anoma.ly/release/opencode/desktop-rune/dev/linux-arm64-rpm) |

<sub>Linux 上的 AppImage 文件需先执行 <code>chmod +x</code>。macOS 和 Windows 的 <code>dev</code> 版本会在后台自动更新。想让某个 Pull Request 的构建与 <code>dev</code> 版本并存试用？请参阅 <a href="docs/trying-opencode-rune.md">docs/trying-opencode-rune.md</a>。发布渠道与签名说明：<a href="docs/releasing.md">docs/releasing.md</a>。</sub>

## 内有乾坤

<p align="center">
  <img src="docs/assets/showcase-terminal.png" alt="侧边标签页、会话时间线与 Ghostty-VT 终端窗格" width="49%">
  <img src="docs/assets/showcase-diagram.png" alt="浅色模式下由原生 GPU 绘制的矢量时序图" width="49%">
</p>
<p align="center">
  <img src="docs/assets/showcase-appearance.png" alt="“设置 → 外观”页面，展示 Windfoil GPU 轮廓文字渲染" width="49%">
  <img src="docs/assets/showcase-egg.png" alt="新会话页字标彩蛋：800 针 3D GPU 针板与藏在字母里的小房客" width="49%">
</p>

- **Windfoil GPU 文字渲染。** 直接在 GPU 上依据矢量轮廓计算每个字形的精确覆盖率，缩放、移动之间，文字始终锐利。
- **启动时零 Chromium。** 内置浏览器窗格（`⌃⌘B` / `Ctrl+Alt+B`）只在需要时才惰性拉取独立隔离的 CEF sidecar（`apps/browser-engine`）。你若从不打开它，便无须为它付出任何代价。
- **货真价实的原生引擎。** **Ghostty-VT**（`libghostty-vt`）终端标签页、虚拟化渲染的语法高亮代码与并排差异视图（`opencode-code-view`）、原生 GPU 绘制的 ```` ```ui ```` 生成式 UI 与矢量图表（`rune-parts`）、经由 Vello 实现的 Word/Excel/PowerPoint 预览（`office-preview`）、本地运行的 **Hex** 语音听写（`hex-client`）、配备 mmap 草稿日志的崩溃安全型 SQLite（`opencode-storage`），以及支持 RTL（从右向左）排版的 63 种语言区域。
- **UI 迭代 0 毫秒。** 内置的 `--!strict` Luau 插件（`plugins/*`）借助 `--plugin-hot` 原地实时重载，全程无须惊动 `rustc`。
- **无头之眼，零测试。** 按照项目约定，本仓库不设任何自动化测试或 mock（*“应用代码即真相”*，见 [AGENTS.md](AGENTS.md)）。二进制程序能将任意场景或 playground 中 111 个 story 视图离屏渲染为 PNG（`--snap`），导出实时元素树（`--tree`），并回放脚本化输入（`--script`）。
- **奇趣玩意儿，原生内置。** 在新会话标签页上，拽一拽字标末尾的 `e`——里面住着个小东西。把它拽出来，字母便迸散成一块 800 针的 3D GPU 针板，还能玩上一局带合成音效的打砖块（`features/egg`）。按下 `⌘⇧⌥R`（`Dev › Rewind`），即可定格最近一分钟的布局帧，逐帧回溯画面故障。

## 从源码运行

```sh
cargo run -p opencode-desktop -- --live
```

若要在本地快速迭代（跳过调试信息、Office 字体和独立的 story 模块，并启用 Luau 的 `--plugin-hot` 实时重载）：

```sh
scripts/dev-fast.sh          # macOS / Linux
pwsh scripts/dev-fast.ps1    # Windows
```

要为新的 Luau 插件（`plugins/<id>/`）或解耦的 Rust 功能 crate（`features/<id>/`）搭建脚手架，请运行 `scripts/new-feature.sh`（或 `pwsh scripts/new-feature.ps1`）。构建 profile、`sccache` 与快速链接器参见 [docs/fast-builds.md](docs/fast-builds.md)，插件开发指南参见 [`crates/opencode-plugin-spec/docs/writing-a-plugin.md`](crates/opencode-plugin-spec/docs/writing-a-plugin.md)。

### 其他构建目标

| 目标 | 命令 |
| --- | --- |
| **独立的 `session-view` playground**（无需服务器） | `cargo run -p session-view --example read_only` |
| **本地 macOS `.app`**（`~/Applications/OpenCode (Rune).app`） | `apps/desktop/scripts/dev.sh`（或加 `--release`） |
| **浏览器 `wasm32`/WebGPU**（`apps/web`） | `pwsh scripts/web.ps1` |

> **发布构建：** 正式发布采用 `--profile release`——启用 fat LTO、单一 codegen unit，再叠加 `apps/desktop/pgo/` 中的 PGO profile，分别通过 `pwsh apps/desktop/scripts/release.ps1`（Windows x64）和 `apps/desktop/scripts/build-app.sh`（Apple Silicon macOS）完成。直接运行 `cargo build --release` 不会应用 PGO profile，而且单个 `rustc` 就要耗时 25–60 分钟、占用约 10 GB 内存。如需快速迭代优化构建，请使用 `--profile release-quick` 或 `--profile release-thin`（[docs/fast-builds.md](docs/fast-builds.md)）。

## 架构

整个项目依照**渐进式披露**原则分为四层：从第 1 层起步，唯有当某项功能需要更贴近底层的能力时，才逐层下探。完整的 crate 清单、依赖关系图与接线指南见 [ARCHITECTURE.md](ARCHITECTURE.md)。

<p align="center">
  <picture>
    <source srcset="docs/assets/architecture-dark.svg" media="(prefers-color-scheme: dark)">
    <source srcset="docs/assets/architecture-light.svg" media="(prefers-color-scheme: light)">
    <img src="docs/assets/architecture-light.svg" alt="OpenCode (Rune) 的四层渐进式披露架构" width="100%">
  </picture>
</p>

| 层级 | 路径 | 职责 |
| --- | --- | --- |
| **第 1 层** | `plugins/*` | 内置的 `--!strict` Luau 插件（面板、对话框、命令、服务器来源）；热重载，无须改动 Rust |
| **第 2 层** | `features/*` | 解耦的 Rust 功能 crate（`opencode-feature-*`），功能之间零依赖，以非泛型的 `&mut dyn *Host` 划定边界 |
| **第 3 层** | `crates/*` | 外壳内核（`opencode-kernel`）、UI 基础层（`opencode-ui`）、无头运行时（`opencode-runtime`），平台/存储/搜索/i18n/插件运行时各类库，以及可嵌入的 crate（`session-view`、`opencode-code-view`、`opencode-kit`、`rune-parts`、`terminal`、`browser-pane`、`office-preview`、`project-icon`、`hex-client`、`otlp-lite`） |
| **第 4 层** | `apps/*` | 宿主外壳与打包：`apps/desktop`（`opencode-desktop` 库 + 原生二进制）、`apps/web`（`opencode-web`，wasm32/WebGPU）、`apps/installer`（`opencode-rune-setup`），以及 `apps/browser-engine`（按需加载的 CEF sidecar，不纳入 workspace） |

<details>
<summary><strong>在其他 Rune 应用中嵌入 <code>session-view</code></strong></summary>

<br>

以 git 依赖的方式引入本仓库，并将其固定到某个提交 rev，该 rev 须与你所固定的 `anomalyco/rune` 版本相匹配：

```toml
opencode-kit = { git = "https://github.com/anomalyco/opencode-rune", rev = "<rev>" }
session-view = { git = "https://github.com/anomalyco/opencode-rune", rev = "<rev>" }
```

在应用状态中持有一个 `session_view::ViewState`（并在初始化阶段调用 `view.setup(waker, headless)`），实现 `session_view::TimelineHost`（状态访问器可借助 `session_view::delegate_view_state!` 生成），每帧驱动 `session_view::poll(s, now, tx)`，然后渲染 `session_view::read_only(s, p, id, transcript)` 或 `session_view::timeline_area(s, p, id, transcript, pills, header)`，并一同渲染 `session_view::overlays(s, p, cx)`。完整的最小宿主示例见 [`crates/session-view/examples/read_only.rs`](crates/session-view/examples/read_only.rs)。

</details>

## 检查

本仓库没有自动化测试（见 [AGENTS.md](AGENTS.md)）。验证改动的方式是：运行应用，并执行开销很低的推送前护栏检查（涵盖架构分层、文件大小、目录结构、对话框尺寸与生成表；规则见 [ARCHITECTURE.md](ARCHITECTURE.md)）：

```sh
scripts/guardrails.sh          # macOS / Linux / Git Bash
pwsh scripts/guardrails.ps1    # Windows PowerShell
```

如需跨各功能组合对整个 workspace 做 `-D warnings` 检查，请另行运行 `scripts/clippy.sh`。
