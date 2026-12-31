# 模块设计

[← 返回文档索引](../index.md) > 架构与技术栈 > 模块设计

> 基于真实代码审计

| 项目   | 内容                        |
| ---- | ------------------------- |
| 项目名称 | MirrorStar Wallpaper（镜星壁纸） |
| 文档版本 | v3.0                      |
| 更新日期 | 2026-11-24                |
| 文档状态 | 已实现（已按真实代码核对，2026-11-24）        |

本文档描述 MirrorStar Wallpaper（镜星壁纸）的模块划分与各模块详细状态。所有数据均基于真实代码核对。

> **代码规模说明**：文中文件数为 2026-11-24 从工作区核对的值，随代码演进可能变化，**以实测为准**；行数不再逐模块记录。
>
> **注（主窗口原生 UI 重构后，2026-10-02）**：原"前端 UI"模块（`src/scripts/` + `index.html`，Vite/TypeScript）已**整体删除**，其能力由新增的**原生 UI 子进程** `crates/mirrorstar-ui/`（Slint 1.18）承载；壳（`src-tauri/`）不再创建 WebView2 主窗口。本文中涉及前端/Tauri IPC（`emit`）与"主窗口懒创建/关闭即隐藏"的描述为历史记录，以本注为准。

---

## 1. 模块总览

MirrorStar 由 **12 个 `mirrorstar-core` 模块**（真实代码中的 `pub mod`：audio/config/desktop/ipc/layout/log_retention/perf/process/pure_mode/scheduler/ui_proto/wallpaper）与 3 个应用/子进程 crate（`src-tauri`、`crates/mirrorstar-ui`、`crates/mirrorstar-wp-proc`）构成。

> **仓库目录与文件清单**：各 crate / 模块的目录布局与文件清单统一见《[项目目录结构](../03-实施与验证/03-项目目录结构-Project-Structure.md)》，本文只描述模块职责、依赖与进程架构，不再逐一罗列文件。

### 1.1 mirrorstar-core 模块（12 个 `pub mod`）

| # | 模块 | 路径 | 状态 |
|---|------|------|------|
| 1 | audio (音频控制) | `crates/mirrorstar-core/src/audio/` | ✅ 已实现 |
| 2 | config (配置管理) | `crates/mirrorstar-core/src/config/` | ✅ 已实现 |
| 3 | desktop (桌面集成) | `crates/mirrorstar-core/src/desktop/` | ✅ 已实现 |
| 4 | ipc (进程间通信) | `crates/mirrorstar-core/src/ipc/` | ✅ 已实现 |
| 5 | layout (布局策略) | `crates/mirrorstar-core/src/layout/` | ✅ 已实现 |
| 6 | log_retention (日志留存) | `crates/mirrorstar-core/src/log_retention.rs` | ✅ 已实现 |
| 7 | perf (内存归因埋点) | `crates/mirrorstar-core/src/perf.rs` | ✅ 已实现 |
| 8 | process (进程管理) | `crates/mirrorstar-core/src/process/` | ✅ 已实现 |
| 9 | pure_mode (纯净壁纸模式) | `crates/mirrorstar-core/src/pure_mode/` | ✅ 已实现 |
| 10 | scheduler (轮换调度) | `crates/mirrorstar-core/src/scheduler/` | ✅ 已实现 |
| 11 | ui_proto (壳↔UI 协议) | `crates/mirrorstar-core/src/ui_proto/` | ✅ 已实现 |
| 12 | wallpaper (壁纸引擎) | `crates/mirrorstar-core/src/wallpaper/` | ✅ 已实现 |

> **日志留存（`log_retention`）**：应用日志按日轮转、保留 `APP_LOG_KEEP = 7` 个历史文件（`tracing-appender` 的 `max_log_files` 直接控制，启动期 `prune_logs` 兜底再剪一次）；mpv 实例日志保留最新 `MPV_LOG_KEEP = 20` 个（每次构建实例日志路径时增量剪枝 + 启动期全量兜底）；`crash.log` 超过 `CRASH_LOG_MAX_BYTES = 1MiB` 时轮转为 `crash.log.1`（仅保留一份备份，panic hook 追加写前亦会调用）。全部为 best-effort，失败仅 `warn`。

### 1.2 应用 / 子进程 crate

| # | 名称 | 路径 | 类型 | 状态 |
|---|------|------|------|------|
| 13 | src-tauri（Tauri 应用壳） | `src-tauri/src/` | 应用主程序（壳 exe） | ✅ 已实现 |
| 14 | mirrorstar-ui（原生 UI 子进程） | `crates/mirrorstar-ui/` | 二进制 crate（`mirrorstar-ui.exe`） | ✅ 已实现 |
| 15 | mirrorstar-wp-proc（Web 壁纸子进程） | `crates/mirrorstar-wp-proc/` | **库 crate**（经壳 exe `--wp-proc` 模式运行，**非独立 exe**） | ✅ 已实现 |

> **架构决策**：采用混合进程架构——Web 壁纸运行在壳 exe 的 `--wp-proc` 模式独立子进程；视频壁纸运行在 `mpv.exe` 独立子进程；Image/GIF 在主进程内渲染（GDI 双缓冲线程）；主窗口为独立 `mirrorstar-ui.exe` 子进程。独立看门狗**进程**已移除（空壳 crate 已删除）；存在进程内 `liveness_watchdog` 任务（5s 采样 / 1.3s 确认 / 退避冷却 60s→5min→15min）做视频停滞自愈。
>
> **已删除/不存在的模块**：
> - **input（输入控制）**：已在代码评审 cycle4a 作为死代码删除（生产代码无调用方，交互模式切换由 `wallpaper/manager.rs` 直接调用 renderer 的 `set_interaction_mode`）。
> - **前端 UI**：已整体删除（由原生 UI 子进程取代）。
> - **tray（系统托盘 core 模块）**：不存在。托盘功能在 Tauri 应用层内联实现（Tauri `TrayIconBuilder`），并非独立 core 模块。
> - **watchdog（独立看门狗进程）**：已移除；进程内 `liveness_watchdog` 任务仍存在。

### 1.3 混合进程架构示意

```
┌──────────────────────────────────────────────────────────┐
│        mirrorstar-wallpaper.exe（壳进程，Tauri）           │
│  ┌──────────┐ ┌──────────┐ ┌──────────┐ ┌────────────┐  │
│  │ Tauri    │ │ 图片线程  │ │ GIF 线程  │ │ 视频线程   │  │
│  │ 主线程   │ │ (GetMsg) │ │ (Timer)  │ │ (mpv IPC) │  │
│  └──────────┘ └──────────┘ └──────────┘ └────────────┘  │
│  ┌──────────┐ ┌──────────┐ ┌──────────────────────────┐  │
│  │ 全屏检测 │ │ 配置监视 │ │ WebRenderer (代理层)     │  │
│  │ (Hook)   │ │ (notify) │ │  ├ ProcessManager       │  │
│  └──────────┘ └──────────┘ │  └ WpProcIpcClient       │  │
│  ┌────────────────────────────────────────────────────┐  │
│  │ UI 子进程管理（spawn / 握手 / 空闲退出 / 单实例）  │  │
│  └────────────────────────────────────────────────────┘  │
└──────────────────────────────────────────────────────────┘
       │                              │                    │
       │ CreateProcessW               │ CreateProcessW     │ CreateProcessW
       ▼                              ▼   + 命名管道 IPC    ▼  + stdio(NDJSON)
┌─────────────────┐         ┌──────────────────────────┐  ┌──────────────────┐
│   mpv.exe       │         │mirrorstar-wallpaper.exe  │  │ mirrorstar-ui.exe│
│   (视频壁纸)    │         │ --wp-proc Web 壁纸子进程 │  │ (原生主窗口 UI)  │
│   按需启动      │         │  ┌────────────────────┐  │  │ Slint 软件渲染   │
└─────────────────┘         │  │ WebView2 环境      │  │  │ 按需启动/空闲退出│
                            │  │  └ 窗口 + 消息循环  │  │  └──────────────────┘
                            │  └────────────────────┘  │
                            └──────────────────────────┘
                               ↑ 仅 Web 壁纸时启动      ↑ 托盘打开/左键或二次启动时
                               ↑ 关闭 Web 壁纸时终止     ↑ 关闭即退出/隐藏超时后退出
```

**设计原则：**
- 壳进程（`mirrorstar-wallpaper.exe`）内通过 WallpaperEngine 管理所有壁纸渲染；不再创建任何 WebView2 主窗口
- Image/Gif 渲染器在壳进程专用线程中运行（GDI + 双缓冲）
- Video 渲染器通过 ProcessManager 直接 spawn `mpv.exe` 子进程（按需），通过 mpv 原生命名管道 IPC（`MpvIpcClient`，定义于 `ipc/mpv_protocol.rs`）控制，**不使用 libmpv2 FFI 库嵌入**
- **Web 渲染器已重构为代理层**：通过 ProcessManager 以 `--wp-proc` 模式 spawn 壳进程自身（`mirrorstar-wallpaper.exe --wp-proc`，按需），通过 `WpProcIpcClient`（定义于 `ipc/wp_proc.rs`）命名管道通信
- **UI 主窗口为独立进程** `mirrorstar-ui.exe`（crate `crates/mirrorstar-ui/`，Slint 1.18 软件渲染），经 `mirrorstar-core::ui_proto` NDJSON over stdio 通信
- HWND 通过 FindWindowW 获取后，壳进程执行桌面壁纸层嵌入（与视频宿主窗口嵌入逻辑一致）

**内存优化：**
- 无 Web 壁纸、无主窗口时：无额外常驻渲染子进程；仅壳进程常驻（视频壁纸时另有按需的 `mpv.exe`，网页壁纸时另有按需的 `--wp-proc` 子进程）
- 壳进程不创建 WebView2 主窗口/环境；WebView2 仅在网页壁纸 `--wp-proc` 子进程（以及 UI 进程的临时网页预览）中按需加载
- 子进程在 Web 壁纸关闭时立即终止，释放全部内存
- UI 子进程在**关闭主窗口**（关闭按钮 / Alt+F4）时立即退出；**托盘隐藏**时保留进程，隐藏超时（默认 300s）后退出回收内存
- 无独立看门狗进程（mirrorstar-watchdog 已在阶段2移除）

### 1.4 混合进程架构（早期版本示意，作历史参考）

```
┌──────────────────────────────────────────────────────────┐
│              mirrorstar-wallpaper.exe（主进程）             │
│  ┌──────────┐ ┌──────────┐ ┌──────────┐ ┌────────────┐  │
│  │ Tauri    │ │ 图片线程  │ │ GIF 线程  │ │ 视频线程   │  │
│  │ 主线程   │ │ (GetMsg) │ │ (Timer)  │ │ (mpv IPC) │  │
│  └──────────┘ └──────────┘ └──────────┘ └────────────┘  │
│  ┌──────────┐ ┌──────────┐ ┌──────────────────────────┐  │
│  │ 全屏检测 │ │ 配置监视 │ │ WebRenderer (代理层)     │  │
│  │ (Hook)   │ │ (notify) │ │  ├ ProcessManager       │  │
│  └──────────┘ └──────────┘ │  └ WpProcIpcClient       │  │
│                              └──────────────────────────┘  │
└──────────────────────────────────────────────────────────┘
       │                              │
       │ CreateProcessW               │ CreateProcessW + 命名管道 IPC
       ▼                              ▼
┌─────────────────┐         ┌──────────────────────────┐
│   mpv.exe       │         │mirrorstar-wallpaper.exe  │
│   (视频壁纸)    │         │ --wp-proc Web 壁纸子进程 │
│   按需启动      │         │  ┌────────────────────┐  │
└─────────────────┘         │  │ WebView2 环境      │  │
                            │  │  └ 窗口 + 消息循环  │  │
                            │  └────────────────────┘  │
                            └──────────────────────────┘
                               ↑ 仅 Web 壁纸时启动
                               ↑ 关闭 Web 壁纸时终止
```

---

## 2. 各模块详细状态

### 2.1 config (配置管理) — ✅ 已实现

**代码规模（2026-11-24 核对）：** 8 个文件

**已实现：**
- AppConfig 完整结构（General/Audio/Pause/Display/Video/Gif 等子配置）
- ConfigManager 全功能 CRUD：加载、保存、更新配置
- 原子文件写入 + fs2 文件锁
- 热重载文件监视（notify crate，500ms 防抖）— 已启用 `start_watching()`
- WallpaperLibrary 壁纸库管理（添加/删除/列表/更新缩略图）
- 文件类型自动检测（Video/Gif/Web/Image）
- 缩略图生成（image crate，320x180，JPEG 质量 85）
- 配置防抖保存（300ms）

> 配置结构、数据根目录、校验策略与热重载详见[依赖与数据流](./08-依赖与数据流-Dependency-and-Data-Flow.md)。

---

### 2.2 desktop (桌面集成) — ✅ 已实现

**代码规模（2026-11-24 核对）：** 4 个文件

**已实现：**
- WorkerW 查找（`find_workerw_no_retry`）：raised desktop（Progman 带 `WS_EX_NOREDIRECTIONBITMAP`）只探测 Progman 直接子 WorkerW；旧层级依次为 Progman 直查（`SHELLDLL_DefView` 父窗口 / 兄弟 WorkerW）→ `EnumWindows` → 发送 `0x052C` 触发创建 → 再次查找 → 备用回调。外层重试 6 次，第 i 次等待 `100 + i×50`ms（总计约 1.35s）
- 壁纸窗口嵌入：raised desktop 下以 `WS_CHILD` + `WS_EX_LAYERED`（alpha=255）挂到 Progman/DefView 层并按 z 序放置；旧层级为 `SetParent` + `SetWindowPos(HWND_BOTTOM)` + `ShowWindow`
- Explorer 重启检测与恢复（事件驱动：`TaskbarCreated` + WorkerW/Progman 销毁 WinEvent 等统一经 `try_heal_desktop_layer` 自愈；另由 `workerw_check` 任务 300s 周期兜底，调用 `WallpaperEngine::heal_desktop_layer`（内部 `check_and_reinitialize`）重建）
- 原始系统壁纸保存与恢复（SystemParametersInfoW）
- 窗口操作（无边框 `make_borderless`、移除任务栏 `remove_from_taskbar`、鼠标穿透 `set_mouse_passthrough`）
- 显示器枚举 `enumerate_displays()`（EnumDisplayMonitors + GetMonitorInfoW）
- **原生壁纸 API**（`native_wallpaper.rs`）：JPG/JPEG/PNG/BMP/TIF/TIFF/DIB 静态图片通过 SystemParametersInfoW + 注册表设置，零资源占用
- WallpaperMode 双路径：Native（原生 API）和 WorkerW（窗口嵌入）

> 详细的 WorkerW 嵌入流程、窗口样式、多显示器、DPI、Explorer 重启与纯净模式见[桌面集成与 Windows 系统 API](./04-桌面集成与Windows系统API-Desktop-Integration-and-Windows-API.md)。

---

### 2.3 wallpaper (壁纸引擎) — ✅ 已实现

**代码规模（2026-11-24 核对）：** 13 个文件

**已实现：**

**核心抽象：**
- WallpaperRenderer trait 完整生命周期定义（play/pause/resume/set_volume/set_position/terminate/hwnd/state/set_speed/set_scaling_mode/set_mouse_passthrough/set_interaction_mode/create_pause_sender）
- WallpaperEngine 管理器（manager.rs）：set/close/pause/resume/shutdown + 快速路径控制
- **PauseSender 快速通道**：命令层短暂持 engine 锁定位 sender，经 mpsc 直接投递暂停/恢复/音量命令，不等待渲染器处理
- 5 种缩放模式（Fill/Fit/Stretch/Center/Tile）
- WallpaperMode 双路径（Native/WorkerW）
- 多显示器位置更新：`set_arrangement` 记录排列，调度器按 `layout::LayoutPlane` 重建/重嵌渲染器；`WallpaperRenderer::set_position` 负责渲染器窗口几何
- **子进程退出监听**：仅存在 `spawn_proc_exit_monitor`（`wallpaper/mod.rs`）退出监听，监听子进程状态，异常退出时同步 `PauseSender` 共享状态与渲染器 `base.state()`/`hwnd()` 为死亡态（`Terminated` / 无窗口）并 `notify_state_changed` 通知引擎；退出监听线程本身不 respawn，由 `liveness_watchdog` 下一轮（≤5s，退避冷却 60s→5min→15min）经 `terminated_renderer_ids` / `heal_terminated_renderer` 受控重建（暂停位图 / 纯模式 / 换槽 / 退出中跳过）

**四种渲染器：**
- **ImageRenderer**：GDI + 双缓冲 + HALFTONE + 专用线程消息循环 + 超屏幕分辨率降采样 + 暂停时释放像素数据
- **GifRenderer**：image crate GIF 解码 + GDI 双缓冲 + WM_TIMER 帧驱动 + 40MB 内存预算限制（`[gif].max_memory_mb`，默认 40，可配置范围 10–500）+ 四种暂停内存策略（Aggressive / Balanced / Performance / Adaptive，默认 Balanced 保留 10 帧）+ 速度控制
- **VideoRenderer**：mpv 子进程 + 命名管道 IPC + WASAPI 音量控制
- **WebRenderer**（代理层）：通过 ProcessManager 以 `--wp-proc` 模式启动壳进程自身子进程 + WpProcIpcClient 命名管道 IPC 通信 + FindWindowW + PID 验证获取 HWND，实现崩溃隔离和内存优化

> 各渲染器实现细节见[壁纸渲染](./05-壁纸渲染-Wallpaper-Rendering.md)。

---

### 2.4 audio (音频控制) — ✅ 已实现

**代码规模（2026-11-24 核对）：** 2 个文件

**已实现：**
- VolumeControl WASAPI 进程级音量控制，缓存 COM 接口（`IMMDeviceEnumerator` + `IAudioSessionManager2`）与 PID→会话缓存
- `set_process_volume` / `set_process_mute` / `get_process_volume` / `get_process_mute`；无音频设备时 `new_disabled()` 降级为 no-op
- **音频设备变更监听（A-001）**：注册 `IMMNotificationClient`，`OnDefaultDeviceChanged` 回调线程只置原子标志并经 channel 唤醒专用工作线程；工作线程重建会话管理器，并按 PID 重下发最近一次成功的音量/静音设定（缓存上限 `MAX_CACHED_AUDIO_SETTINGS = 32`，退出进程条目会被清理）
- `refresh_session_manager` 惰性自愈：作为监听注册失败/时序竞态下的兜底；`with_session` 首次 WASAPI 调用失败时刷新并重试一次，降级实例下还会尝试 `CoInitializeEx(COINIT_MULTITHREADED)` 恢复
- `Drop` 注销设备变更回调、置退出标志并 `join` 工作线程，避免监听线程残留

**验证现状：**
- 单元测试覆盖缓存/重下发/失效进程清理等纯逻辑（`volume.rs` 内 `#[test]`）；真实 WASAPI 设备切换路径需集成或手工验证

---

### 2.5 ipc (进程间通信) — ✅ 已实现

**代码规模（2026-11-24 核对）：** 4 个文件

> **重要说明**：项目中存在**多套独立 IPC 通道**，并非统一协议：
> - **mpv 原生 IPC**（管道名 `\\.\pipe\mirrorstar-mpv-{uuid}`）：由 `MpvIpcClient` 实现（定义于 `ipc/mpv_protocol.rs`），用于壳进程与 mpv.exe 子进程通信
> - **wp-proc WpProcCommand 协议**（管道名 `\\.\pipe\mirrorstar-wp-{uuid}`）：由 `WpProcIpcClient` 实现（定义于 `ipc/wp_proc.rs`），用于壳进程与壳 `--wp-proc` 模式子进程通信
> - **壳↔UI 子进程**：`ui_proto` NDJSON over stdio（`crates/mirrorstar-core/src/ui_proto/`），**不是命名管道**
>
> mpv 与 wp-proc 两者均采用命名管道 + JSON + 换行分隔的传输格式，并复用连接重试 + request_id 响应匹配模式，但命令集与协议语义各自独立。**注意：不存在 `ipc/protocol.rs` 文件**，协议定义位于 `mpv_protocol.rs` 与 `wp_proc.rs` 中。

**已实现：**
- MpvIpcClient mpv 命名管道 IPC 客户端（mpv_protocol.rs）
- WpProcIpcClient Web 壁纸子进程 IPC 客户端（wp_proc.rs，复用 MpvIpcClient 的连接重试 + request_id 模式）
- 连接重试机制：mpv `MPV_CONNECT_RETRIES` = 40 × 50ms = 2s；wp-proc `WP_PROC_CONNECT_RETRIES` = 160 × 50ms = 8s；窗口查找重试 = 20 × 100ms = 2s（均位于 `wallpaper/subprocess_base.rs`）
- `send_command` 命令发送 + request_id 响应匹配
- `get_property` / `set_property` 属性读写
- `pause` / `resume` / `set_volume` / `set_speed` / `quit` 控制命令（wp-proc 另有 play/terminate/set_position/pause/resume/set_volume/toggle_mute）

> IPC 协议完整定义见[进程架构与 IPC](./03-进程架构与IPC-Process-Architecture-and-IPC.md)。

---

### 2.6 process (进程管理) — ✅ 已实现

**代码规模（2026-11-24 核对）：** 2 个文件（阶段2清理后）

**已实现：**
- ProcessManager：CreateProcessW 启动子进程 + 3 秒等待 + TerminateProcess 强制终止
- 子进程关联 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object：进程管理器析构/显式停止时由内核兜底终止子进程，避免孤儿残留
- `is_running()` / `pid()` / `handle()` 进程状态查询

**阶段2清理：**
- 移除 `watchdog.rs`（死代码，Watchdog 结构体从未被 src-tauri 引用）
- 移除 `monitor.rs`（死代码，ProcessMonitor 从未被使用）
- 移除 `mirrorstar-watchdog` 独立 crate（空壳，不再需要独立看门狗进程）

> **注意**：实际架构中不存在 `ProcessMonitor` 结构体。全屏暂停状态通过 `AtomicBool`（`FULLSCREEN_WAS`）记录上一次状态实现去抖，电池暂停状态由独立的 bool 跟踪，二者并非位掩码组合。详见[暂停恢复机制](./06-暂停恢复机制-Pause-Resume.md)。

---

### 2.7 layout (布局策略) — ✅ 已实现

**代码规模（2026-11-24 核对）：** 1 个文件

**定位：** 多屏排列（Arrangement）的**唯一逻辑归属**（DR-2 布局域）。将"多屏排列 × 显示器拓扑"以纯函数计算为布局平面 `LayoutPlane`（单元划分 / 窗口矩形 / 主显示器），**不依赖 Win32**（`LayoutMonitor` 为由 `DisplayInfo` 转换的纯数据抽象）。调度器 / 命令层 / 前端均只是该域的消费方，不再各自实现"编排 → 单元"映射。

**已实现：**
- 纯函数 API：`plan()`（`Arrangement` × `LayoutMonitor[]` → `LayoutPlane`）、`unit_keys()`、`validate_unit_key()`
- 类型：`LayoutPlane`（单元划分 / 窗口矩形 / 主显示器）、`LayoutMonitor`、`LayoutRect`（含 `union()` 联合矩形，Span 虚拟桌面）
- 三种编排语义：`PerMonitor` → 每屏一个单元（key = 显示器 id）；`AllSame` → 全局 `all` 单元（窗口矩形 = 主屏矩形）；`Span` → 全局 `all` 单元（窗口矩形 = 虚拟桌面联合矩形）
- `validate_unit_key()` 收敛 DR-40 规则：`PerMonitor` 校验 / 回退主显示器 key；`AllSame`/`Span` 仅允许全局 `all` key，拒绝孤儿单元

**消费方：** 轮换调度器 `reconcile_and_align`（`src-tauri/src/scheduler.rs`）、命令层（`commands::rotation` / `commands::config`）。

---

### 2.8 scheduler (轮换调度) — ✅ 已实现

**路径：** `crates/mirrorstar-core/src/scheduler/`

**定位：** 壁纸轮换功能的纯逻辑归属——采样算法（顺序循环 / 洗牌袋 / 纯随机，`order.rs`）与开机解析（`boot.rs`）。调度器主循环与事件编排位于 `src-tauri/src/scheduler.rs`。

> 完整设计（数据模型、触发系统、原子交换、决策记录等）见[壁纸轮换调度器](./10-壁纸轮换调度器-Rotation-Scheduler.md)。

---

### 2.9 pure_mode (纯净壁纸模式) — ✅ 已实现

**路径：** `crates/mirrorstar-core/src/pure_mode/`

**定位：** 纯净壁纸模式的核心逻辑——通过"临时把壁纸窗口提升为顶层置顶窗口"实现全屏纯壁纸沉浸态，退出后再用 `embed_wallpaper` 嵌回。核心函数 `lift_wallpaper_window`（图片/GIF/网页路径）与视频路径的临时顶层覆盖渲染器。

> 层级对比、双路径呈现、进入/退出时序与关键约束见[桌面集成与 Windows 系统 API](./04-桌面集成与Windows系统API-Desktop-Integration-and-Windows-API.md) 的「纯净壁纸模式」章节。

---

### 2.10 perf (内存归因埋点) — ✅ 已实现

**路径：** `crates/mirrorstar-core/src/perf.rs`

**定位：** 内存归因埋点——`ProcessCategory` 进程分类、`attribute_processes` 进程树归因、`aggregate` → `MemoryUsageReport`、周期采样 `spawn_memory_attribution_sampler`，以及启动期时间线 `spawn_startup_memory_timeline` / `mark_lifecycle`。

> 详见[性能优化](./09-性能优化-Performance.md) 的内存归因章节。

---

### 2.11 ui_proto (壳↔UI 协议) — ✅ 已实现

**路径：** `crates/mirrorstar-core/src/ui_proto/`

**定位：** 壳进程与原生 UI 子进程共享的协议定义，采用 **NDJSON 行协议 over stdio**（**非**命名管道）。消息类型 `Hello` / `Request` / `Response` / `Event` / `Control`。

> 详见[进程架构与 IPC](./03-进程架构与IPC-Process-Architecture-and-IPC.md) 的 IPC 设计章节。

---

### 2.12 src-tauri（Tauri 应用层） — ✅ 已实现

**代码规模（2026-11-24 核对）：** 详见[项目目录结构](../03-实施与验证/03-项目目录结构-Project-Structure.md)

**已实现：**
- **39 个 Tauri 命令全部完整实现**（无空操作），均为 `#[tauri::command]` 注解命令，并全部注册于 `lib.rs` 的 `generate_handler!`；托盘菜单的"暂停/恢复壁纸"复用 `pause_wallpaper`/`resume_wallpaper` 命令：
  `get_wallpapers`, `reorder_wallpapers`, `add_wallpaper`, `remove_wallpaper`, `set_wallpaper`, `pause_wallpaper`, `resume_wallpaper`, `get_config`, `update_config`, `get_arrangement`, `update_arrangement`, `set_volume`, `toggle_mute`, `set_mute`, `apply_playback_setting`, `apply_scaling_mode`, `set_interaction_mode`, `get_displays`, `get_memory_report`, `report_lifecycle_mark`, `get_wallpaper_state`, `open_file_dialog`, `toggle_auto_start`, `get_auto_start_status`, `set_scaling_mode`, `set_speed`, `check_desktop_status`, `get_rotation_config`, `update_rotation_config`, `list_pools`, `create_pool`, `update_pool`, `delete_pool`, `reorder_pools`, `get_unit_states`, `set_active_pool`, `set_rotation_enabled`, `next_wallpaper`, `prev_wallpaper`
- 系统托盘（**在 lib.rs setup 中构建（state.rs 管理状态），菜单共 5 项：打开主窗口（`open`）/ 下一张壁纸（`next_wallpaper`）/ 暂停-恢复壁纸（`pause_resume`）/ 纯净壁纸（`pure_mode`，`CheckMenuItem` 勾选项）/ 退出（`quit`）；无音量子菜单、无显示器子菜单**）+ 左键单击图标按主窗口**可见性**切换：可见且未最小化则隐藏、最小化则还原、已隐藏则显示（300ms 防抖；用户主动唤起时置前聚焦，使任务栏按钮恢复一次点击最小化；不判断系统前台）；壳 → UI 控制动作新增 `Toggle`；`Show` 语义为"确保窗口可见并置前聚焦"（隐藏→显示、最小化→还原、已可见→置前聚焦）
- 单实例保护（Win32 `CreateMutexW`）+ 二次启动唤起（命名事件 `MirrorStarWallpaper_ShowMainWindow`，主实例等待线程收到信号后走 `open_main_window` 并置前聚焦；事件不可用时回退提示对话框）
- Explorer 重启/桌面层自愈：**事件驱动**（`TaskbarCreated` + WorkerW/Progman 销毁 WinEvent + 电源/会话事件，经 `try_heal_desktop_layer` 自愈；销毁事件 1s 去抖）+ **`workerw_check` 300s 周期兜底**（无 30 秒轮询）
- 全屏应用检测（**SetWinEventHook(EVENT_SYSTEM_FOREGROUND) 事件驱动** + 状态去抖 + 自身窗口排除；另由 `spawn_fullscreen_review_thread` 以 **500ms 轻量探针 + 2s 全量调和**兜底"无前台切换事件"的进入/退出场景）— **全局暂停/恢复**（`pause_all_fast`），**非按显示器粒度**
- 退出时壁纸恢复（`perform_shutdown`）
- 配置热重载已启用
- 主窗口按需启动原生 UI 子进程（`mirrorstar-ui.exe`），事件循环用 `run_event_loop_until_quit()` 保证托盘隐藏后进程存活（`run_event_loop()` 会在隐藏最后一个窗口时返回并结束进程）；关闭按钮/Alt+F4 走 `close_requested`：关闭预览、上报 `WindowHidden` 后主动退出事件循环，进程立即结束并由壳侧协议泵回收；托盘隐藏保留进程，空闲超时（默认 300s）后由壳侧回收
- PerMonitorV2 DPI 感知
- **COM 初始化**：主线程显式调用 `CoInitializeEx(None, COINIT_APARTMENTTHREADED)`（STA，由 `ComGuard::new_sta_or_exit()` 配对 `CoUninitialize`）；WASAPI 音量在 `spawn_blocking` 线程改用 `COINIT_MULTITHREADED`（MTA）；wp-proc 子进程使用 STA
- PauseSender 快速路径（短暂持 engine 锁定位 sender，mpsc 直投渲染线程）
- 2 个插件（tauri-plugin-dialog, tauri-plugin-autostart）

---

### 2.13 mirrorstar-ui（原生 UI 子进程） — ✅ 已实现

**路径：** `crates/mirrorstar-ui/`

**定位：** 主窗口 UI（Slint 1.18，**绑定软件渲染**），经 `ui_proto` NDJSON over stdio 与壳通信。按需启动、握手（`Hello`）、关闭主窗口立即退出 / 托盘隐藏空闲超时（默认 300s）退出、单实例；不复制业务逻辑、不直接读写配置；实现原生虚拟化壁纸网格、四类预览（图片自绘 / 视频 UI 进程内 mpv 子窗口 / GIF 逐帧 / 网页临时 WebView2 子窗口）、拖拽、搜索、键盘导航。

---

### 2.14 mirrorstar-wp-proc（Web 壁纸子进程） — ✅ 已实现

**状态：** 完整实现（`crates/mirrorstar-wp-proc/`，5 个文件），CLI 参数 + 命名管道服务端 + IPC 线程 + WebView2 渲染 + 消息循环 + 命令处理。

> **crate 形态**：`mirrorstar-wp-proc` 为**库 crate**（无独立 exe 产物），经**壳 exe `--wp-proc` 模式**运行，随壳分发。

**实现要点：**
- clap CLI 参数：`--source`（初始网页源）、`--pipe-name`（管道名称）、`--title`（窗口标题）、`--rect`（初始位置，`x,y,width,height`）、`--cdp-port`（可选 DevTools 端口，仅测试用）
- 命名管道服务端：`CreateNamedPipeW` + `ConnectNamedPipe` + `BufReader`/`BufWriter`
- IPC 线程：读取 JSON 命令行 → 反序列化 `WpProcCommand` → mpsc 发送到主线程 → `PostMessageW` 唤醒 → 等待响应 → 序列化写回管道
- WebView2 环境：`CreateCoreWebView2Environment` + `CreateCoreWebView2Controller` + URL 导航（支持 http/https 和 file://）
- 窗口类注册：固定类名 `MirrorStarWebWallpaperCls`，窗口标题使用 `--title` 参数（用于 `FindWindowW` 查找）
- 主消息循环：`GetMessageW` + `WM_WEB_COMMAND`（`WM_USER + 20`）处理
- 命令处理：Play（导航到源并等待 NavigationCompleted）、Terminate（销毁窗口+退出）、SetPosition（`SetWindowPos` + `SetBounds`）、Pause/Resume/SetVolume/ToggleMute（页面侧 JS 注入；导航进行中先入队，完成后按 FIFO 执行）
- **COM 初始化**：`CoInitializeEx(None, COINIT_APARTMENTTHREADED)`（STA，与主进程一致）
- **崩溃隔离**：子进程异常退出时，壳进程 `wallpaper/mod.rs` 的 `spawn_proc_exit_monitor` 会检测到退出并把 `PauseSender` 共享状态与渲染器 `state()`/`hwnd()` 同步为死亡态（`Terminated` / 无窗口）并 `notify_state_changed` 通知引擎；退出监听线程不直接重启，由 `liveness_watchdog` 下一轮经 `heal_terminated_renderer` 受控重建（退避冷却 60s→5min→15min）

**IPC 协议（JSON + 换行分隔，与 mpv IPC 传输格式一致）：**

命令（壳进程 → 子进程）：
```json
{"command":"play","request_id":1,"source":"https://..."}
{"command":"terminate","request_id":2}
{"command":"set_position","request_id":3,"x":0,"y":0,"width":1920,"height":1080}
{"command":"pause","request_id":4}
{"command":"resume","request_id":5}
{"command":"set_volume","request_id":6,"volume":0.5}
{"command":"toggle_mute","request_id":7}
```

响应（子进程 → 壳进程）：
```json
{"request_id":1,"status":"ok"}
{"request_id":1,"status":"error","error":"WebView2 未初始化"}
```

---

## 3. 已删除模块（历史记录）

| 模块 | 原路径 | 状态 | 说明 |
|------|--------|------|------|
| input（输入控制） | `crates/mirrorstar-core/src/input/` | ❌ 已删除 | 代码评审 cycle4a 作为死代码删除；交互模式切换由 `wallpaper/manager.rs` 直接调用 renderer 的 `set_interaction_mode` 处理 |
| 前端 UI | `src/scripts/` + `index.html` | ❌ 已删除 | Vite/TypeScript 前端整体删除，由原生 UI 子进程取代；`wpfile://` 自定义协议、`percent-encoding` 依赖一并移除 |
| watchdog（看门狗） | `crates/mirrorstar-watchdog/` | ❌ 已删除 | 阶段2移除（空壳 crate），依赖 OS 自动回收子进程 |

---

**相关文档：**

- [架构与技术栈总览](./01-架构与技术栈总览-Architecture-and-Tech-Stack-Overview.md)
- [进程架构与 IPC](./03-进程架构与IPC-Process-Architecture-and-IPC.md)
- [桌面集成与 Windows 系统 API](./04-桌面集成与Windows系统API-Desktop-Integration-and-Windows-API.md)
- [壁纸渲染](./05-壁纸渲染-Wallpaper-Rendering.md)
- [依赖与数据流](./08-依赖与数据流-Dependency-and-Data-Flow.md)
- [壁纸轮换调度器](./10-壁纸轮换调度器-Rotation-Scheduler.md)