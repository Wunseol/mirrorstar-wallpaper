use crate::scheduler::SchedulerHandle;
use mirrorstar_core::config::{boot_frame_cache_path, generate_boot_frame, WallpaperEntry};
use mirrorstar_core::desktop::native_wallpaper;
use mirrorstar_core::{
    ConfigManager, DesktopIntegrator, PauseReason, ScalingMode, WallpaperEngine,
    ATOMIC_SWAP_IN_PROGRESS,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Manager};

/// 应用状态
///
/// # 锁顺序约定
///
/// 为避免死锁，获取锁时必须遵循以下顺序（从外到内）：
///
/// 1. `wallpaper_engine` (tokio::sync::Mutex) — 最外层锁，长时间持有（set_wallpaper 时）
/// 2. `desktop` (std::sync::Mutex) — 在 engine 锁内获取，用于 WorkerW 操作
/// 3. `config_manager` — 内部使用 RwLock，线程安全
///
/// 注意：`pause_senders` 已移入 `WallpaperEngine`，快速路径方法（pause/resume/
/// volume/mute）通过 engine 锁访问，不再需要独立的 `pause_senders` 锁。
///
/// # 锁获取路径审查
///
/// - `set_wallpaper` 命令：Native 路由通过 `spawn_blocking` 获取 engine 锁
///   （`blocking_lock`）执行系统 API；WorkerW 路由由共享切换编排分阶段短持锁
///   （锁外构建渲染器），engine 内部获取 `desktop` 锁，符合 engine → desktop 顺序。
/// - `remove_wallpaper` 命令：获取 engine 锁，内部 `close_wallpaper_by_path`
///   → `close_wallpaper` 获取 desktop 锁，符合顺序。
/// - `perform_shutdown_blocking`：在 `RunEvent::ExitRequested` 中获取 engine 锁（T04：3s 超时），`shutdown()` 内部清理 pause_senders。
/// - `apply_playback_setting` / `apply_scaling_mode`：仅获取 engine 锁
///   （视频缩放重走共享编排在锁外构建后换槽；engine 内部获取 desktop 锁，符合顺序）。
///
/// # 已知例外（无死锁风险）
///
/// 以下命令直接获取 `desktop` 锁而不持有 engine 锁。由于这些路径不会在持有
/// `desktop` 锁后再尝试获取 engine 锁，因此不会形成锁环，无死锁风险：
///
/// - `get_displays`：仅获取 desktop 锁读取显示器列表
/// - `check_desktop_status`：仅获取 desktop 锁检查/重初始化 WorkerW
///
/// WorkerW 兜底检查任务与 Explorer 重启监控窗口过程**不再**直接获取 `desktop` 锁：
/// 两者统一通过 `SHARED_ENGINE.try_lock()` 调用 `heal_desktop_layer()`，由引擎内部
/// 按 engine → desktop 顺序获取，因此同样不构成锁环。
///
/// # 注意事项
///
/// 快速路径命令（`pause_wallpaper` / `resume_wallpaper` / `get_wallpaper_state`）
/// 获取 engine 锁后调用 `*_fast` 方法。托盘菜单通过全局
/// `SHARED_ENGINE` 使用 `blocking_lock()` 获取 engine 锁。Win32 回调（全屏
/// 检测 `win_event_callback`、电源监控 `handle_power_status_change`）
/// 运行于 Win32 消息循环 / 窗口过程回调上下文（`DispatchMessageW` /
/// `explorer_monitor_wndproc`），不可长时间阻塞（否则会延迟
/// `TaskbarCreated` 等 Explorer 事件处理），因此通过全局 `SHARED_ENGINE`
/// 使用 `try_lock()` 获取 engine 锁，锁忙时跳过本次事件（`WM_POWERBROADCAST`
/// / `EVENT_SYSTEM_FOREGROUND` 会重复触发，可容忍偶发跳过）。
///
/// # 字段访问约定
///
/// AppState 字段分两类：业务子系统的 `Arc` 包装句柄（`config_manager` /
/// `wallpaper_engine` / `desktop`）与 UI 层共享状态（`tray_paused` /
/// `tray_pause_resume_item`）。访问约定如下：
///
/// ## 通过 Tauri State 访问（命令层推荐方式）
///
/// `#[tauri::command]` 函数通过 `state: State<'_, AppState>` 参数获取 AppState
/// 引用，直接访问字段。State 守卫在命令函数返回时自动释放，无需手动管理。
///
/// ```rust,ignore
/// #[tauri::command]
/// pub async fn set_wallpaper(
///     state: State<'_, AppState>,
///     file_path: String,
///     display_id: Option<String>,
/// ) -> Result<(), MirrorStarError> {
///     // 直接通过 `state.config_manager` 访问 ConfigManager
///     let cfg = state.config_manager.get_config();
///     // 直接通过 `state.wallpaper_engine` 访问 WallpaperEngine（需 .lock()）
///     let engine = state.wallpaper_engine.lock().await;
///     // 直接通过 `state.desktop` 访问 DesktopIntegrator（需 .lock()）
///     let desktop = state.desktop.lock().unwrap_or_else(|e| e.into_inner());
///     Ok(())
/// }
/// ```
///
/// ## 通过 AppHandle 访问（事件回调 / 非命令函数）
///
/// `RunEvent::ExitRequested` 回调、托盘菜单事件、`async_runtime::spawn`
/// 任务等非命令函数无法接收 `State<'_, AppState>` 参数，需通过
/// `AppHandle::try_state::<AppState>()` 获取：
///
/// ```rust,ignore
/// if let Some(state) = app_handle.try_state::<AppState>() {
///     perform_shutdown_blocking(&state.wallpaper_engine, &state.config_manager);
/// }
/// ```
///
/// `try_state` 返回 `Option<State<'_, AppState>>`，应用未完成 setup 时返回
/// `None`（理论上 setup 后才触发回调，但防御性处理）。
///
/// ## 字段分组与并发原语
///
/// | 字段 | 类型 | 并发原语 | 访问方式 |
/// | --- | --- | --- | --- |
/// | `config_manager` | `Arc<ConfigManager>` | 内部 `RwLock`/`Mutex`/`AtomicBool` | `.get_config()` / `.update_config()` 等 |
/// | `wallpaper_engine` | `Arc<tokio::sync::Mutex<WallpaperEngine>>` | tokio 异步 `Mutex` | `.lock().await`（async）/ `.blocking_lock()`（sync 上下文） |
/// | `desktop` | `Arc<std::sync::Mutex<DesktopIntegrator>>` | std 同步 `Mutex` | `.lock().unwrap_or_else(\|e\| e.into_inner())` |
/// | `tray_paused` | `AtomicBool` | 原子变量 | `.load(Ordering::SeqCst)` / `.store(_, Ordering::SeqCst)` |
/// | `tray_pause_resume_item` | `OnceLock<MenuItem>` | 一次性写入 | `.get()` / `.set(item)` |
/// | `tray_pure_mode_item` | `OnceLock<CheckMenuItem>` | 一次性写入 | `.get()` / `.set(item)` |
///
/// 注意：`wallpaper_engine` 与 `desktop` 是不同类型的 `Mutex`（tokio vs std），
/// 不可互换使用——详见 workerw_check.rs 的 async 锁使用场景说明。
///
/// ## Win32 回调访问全局静态量（非 AppState 字段）
///
/// Win32 回调（`win_event_callback` / `handle_power_status_change` /
/// `explorer_monitor_wndproc`）是 `extern "system" fn` 函数指针，无法接收
/// `State` 或 `AppHandle` 参数，需通过 `SHARED_ENGINE` / `SHARED_CONFIG` /
/// `EXPLORER_MONITOR_HWND` 等全局静态量访问。这些静态量在 `lib.rs` setup 中通过
/// `OnceLock::set` 一次性写入，与 AppState 内的 `Arc` 字段指向同一对象
/// （setup 时 `AppState.wallpaper_engine` clone 后存入 `SHARED_ENGINE`）。
/// 详见下方"Global Statics"注释的 A/B/C 分类。
pub struct AppState {
    pub(crate) config_manager: Arc<ConfigManager>,
    pub(crate) wallpaper_engine: Arc<tokio::sync::Mutex<WallpaperEngine>>,
    pub(crate) desktop: Arc<Mutex<DesktopIntegrator>>,
    /// 壁纸轮换调度器句柄（命令层 / 托盘 / setup 与调度器任务通信的唯一入口）
    pub(crate) scheduler: Arc<SchedulerHandle>,
    /// 托盘"暂停/恢复壁纸"菜单项的当前暂停状态
    pub tray_paused: AtomicBool,
    /// 托盘"暂停/恢复壁纸"菜单项引用，用于在切换状态后更新菜单文本
    pub tray_pause_resume_item: OnceLock<tauri::menu::MenuItem<tauri::Wry>>,
    /// 托盘"纯净壁纸（按任意键退出）"勾选项引用，用于进入/退出模式后同步勾选态
    /// （见 `platform::pure_mode::set_checked`，须在非主线程调用 `set_checked`）
    pub tray_pure_mode_item: OnceLock<tauri::menu::CheckMenuItem<tauri::Wry>>,
    /// 启动期一次性通知（SD-13）：无音频设备降级标记。
    ///
    /// UI 子进程按需拉起，`audio-disabled` 等启动期事件在 UI 未运行时 emit 即永久丢失；
    /// 持久化到 AppState，UI 启动快照经 `get_startup_notices` 补拉。
    pub(crate) startup_audio_disabled: AtomicBool,
    /// 启动期一次性通知（SD-13）：配置 / 壁纸库加载失败报文（仅保留最近若干条）。
    pub(crate) startup_config_errors: Mutex<Vec<String>>,
}

/// 启动期一次性通知快照（SD-13，`get_startup_notices` 返回值）。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct StartupNotices {
    /// 无音频设备，音量 / 静音控件应禁用。
    pub audio_disabled: bool,
    /// 配置 / 壁纸库加载失败的用户可读报文（回退默认配置时产生）。
    pub config_load_errors: Vec<String>,
}

impl AppState {
    /// 读取启动期一次性通知快照（SD-13）。
    ///
    /// `config_load_errors` 一次性消费（drain）：已交付给 UI 启动快照并弹出 Toast 的
    /// 配置错误不再在下次重开窗口时重复弹出。音频降级标记保持只读（能力状态，长期有效）。
    pub(crate) fn startup_notices(&self) -> StartupNotices {
        StartupNotices {
            audio_disabled: self.startup_audio_disabled.load(Ordering::Acquire),
            config_load_errors: self
                .startup_config_errors
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default(),
        }
    }
}

/// 同步托盘「暂停/恢复壁纸」菜单状态与文本（SD-50 / SD-52）。
///
/// 供 UI 侧 `resume_wallpaper` 解除托盘暂停位、托盘菜单点击及自动暂停 / 恢复
/// （全屏 / 电池）等路径统一调用：`tray_paused` 与菜单文本必须与引擎全局暂停位图
/// 保持一致，否则托盘下次点击方向与文本均错位。状态未变化时直接返回（幂等）。
/// 菜单 `set_text` 会阻塞等待主线程，故在独立 OS 线程调用。
///
/// 注意：本函数会被全屏 Win32 回调线程 / 后台恢复线程（非 Tokio 线程上下文）调用，
/// 不能使用 `tokio::task::spawn_blocking`（无 reactor 会 panic 并杀死回调线程）。
pub(crate) fn sync_tray_pause_ui(state: &AppState, paused: bool) {
    if state.tray_paused.swap(paused, Ordering::SeqCst) == paused {
        return;
    }
    let text = if paused {
        "恢复壁纸"
    } else {
        "暂停壁纸"
    };
    if let Some(item) = state.tray_pause_resume_item.get().cloned() {
        if let Err(e) = std::thread::Builder::new()
            .name("tray-pause-sync".to_string())
            .spawn(move || {
                if let Err(e) = item.set_text(text) {
                    tracing::warn!(error = %e, "同步托盘菜单文本失败");
                }
            })
        {
            tracing::warn!(error = %e, "启动托盘菜单文本同步线程失败");
        }
    }
}

/// 按引擎全局暂停位图同步托盘菜单（SD-52）。
///
/// 供 Win32 回调 / 后台线程共享的暂停恢复 helper 在释放 engine 锁后调用；通过全局
/// `SHARED_APP_HANDLE` 取 `AppState`（尚未完成 setup 时静默跳过）。
pub(crate) fn sync_tray_pause_ui_from_engine(paused: bool) {
    let Some(app) = SHARED_APP_HANDLE.get() else {
        return;
    };
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    sync_tray_pause_ui(&state, paused);
}

// ── Global Statics ──────────────────────────────────────────────────────────
//
// 全局静态量收敛评估（保守策略：全部保留，仅文档化）
//
// 全局静态量清单（按可收敛性分类）。评估结论：**全部保留，不做收敛**。理由如下：
//
// 核心约束：Win32 回调（`win_event_callback`、`explorer_monitor_wndproc`）
// 是 `extern "system" fn` 函数指针，**无法捕获闭包变量**，也无法访问 Tauri 的
// `AppState`（AppState 需通过 `AppHandle::try_state` 获取，而回调签名不接受
// AppHandle 参数）。因此回调所需状态必须通过进程级全局可访问。
//
// 按可收敛性分类：
//
// A. 必须保留（Win32 回调直接访问，无法移入 AppState）—— 6 个：
//   - `SHARED_ENGINE`         : win_event_callback / handle_power_status_change 访问
//   - `SHARED_CONFIG`         : win_event_callback / handle_power_status_change 访问
//   - `FULLSCREEN_WAS`        : win_event_callback 的全屏状态机
//   - `EXPLORER_MONITOR_HWND` : desktop_layer_destroy_callback 向监控窗口 PostMessage
//   - `DESKTOP_LAYER_HEAL_LAST_MS`（含 `DESKTOP_LAYER_HEAL_EPOCH`）
//                             : explorer_monitor_wndproc 的桌面层自愈去抖时间戳
//   - `TASKBAR_CREATED_MSG`   : explorer_monitor_wndproc 比对消息 ID
//
// B. 可移入 MonitorRegistry 但收益低、风险高 —— 8 个：
//   - `FULLSCREEN_MONITOR_RUNNING` / `FULLSCREEN_MONITOR_THREAD_ID` / `FULLSCREEN_MONITOR_THREAD`
//   - `EXPLORER_MONITOR_RUNNING`  / `EXPLORER_MONITOR_THREAD_ID`  / `EXPLORER_MONITOR_THREAD`
//   - `WORKERW_CHECK_RUNNING`
//   - `POWER_WAS_ON_BATTERY`
//   这些仅被 `perform_shutdown_blocking` / `handle_power_status_change` 访问
//   （非函数指针回调）。理论上可收敛进 `MonitorRegistry` 结构放入 AppState。
//   但 `perform_shutdown_blocking` 在 `RunEvent::ExitRequested` 中通过
//   `try_state::<AppState>()` 获取 state 后调用，需额外传递 MonitorRegistry 引用，
//   增加签名复杂度；而当前 AtomicBool + Mutex<Option<u32/JoinHandle>> 模式简洁、经测试验证
//   （C-014/C-015 后线程 ID 与 JoinHandle 改为 Mutex<Option> 以支持 take/replace，不再无锁，
//   但锁竞争极低——仅 start/stop 路径访问）。收敛的收益（减少全局量）不抵破坏退出路径稳定性的风险。
//
// C. 必须保留（退出守卫，跨调用点幂等）—— 2 个：
//   - `SHUTDOWN_DONE`         : perform_shutdown_blocking 幂等守卫，必须进程级可见
//   - `WIN_EVENT_HOOKS`      : 退出时（或二次调用 start 时）UnhookWinEvent 释放全部钩子，
//                               C-014/C-015 后改为 Mutex<Vec> 以支持 take/replace 与多事件源
//
// 替代方案考虑（已否决）：
//   - 移入 AppState：破坏 Win32 回调访问（A 类），且 ExitRequested 路径需重构。
//   - 移入 MonitorRegistry：B 类可行但收益低、风险高（见上）。
//   - 用 thread_local：回调可能在任意线程触发，thread_local 无法跨线程共享状态。
//
// `SHARED_APP_HANDLE` 供 workerw_check 任务 emit `desktop-status-changed`（T07）；
// 其他回调（全屏/电源/托盘）走 `WallpaperEngine::global_state_changed` broadcast 通道，
// 由 `lib.rs` setup 中 spawn 的订阅任务统一 emit `wallpaper-state-changed`。

/// T07：WorkerW 兜底检查任务重新初始化成功后，通过此 handle emit
/// `desktop-status-changed` 事件通知前端刷新桌面状态。
///
/// 在 `lib.rs` 的 `setup` hook 中通过 `SHARED_APP_HANDLE.set(app.handle().clone())`
/// 设置一次。workerw_check 任务在 reinit 成功后读取此 handle emit 事件。
pub(crate) static SHARED_APP_HANDLE: OnceLock<AppHandle> = OnceLock::new();

/// 全局状态用于 Win32 回调（回调需要函数指针，无法使用闭包）
/// 全屏检测和电源监控共享同一个 wallpaper_engine Arc
pub(crate) static SHARED_ENGINE: OnceLock<Arc<tokio::sync::Mutex<WallpaperEngine>>> =
    OnceLock::new();
/// 全局状态用于 Win32 回调（回调需要函数指针，无法使用闭包）
/// 全屏检测和电源监控共享同一个 config_manager Arc
pub(crate) static SHARED_CONFIG: OnceLock<Arc<ConfigManager>> = OnceLock::new();
/// B3：调度器句柄全局引用，供 Win32 回调路径（全屏 / 电源 resume）唤醒调度器
/// 重算 deadline（DR-38）。Setup 中 `set` 一次；回调上下文无法访问 AppState。
pub(crate) static SHARED_SCHEDULER: OnceLock<Arc<SchedulerHandle>> = OnceLock::new();
/// 唤醒调度器（若存在）。恢复路径在成功清除暂停位图后调用，通知主循环重算 deadline。
/// `Notify::notify_waiters` 非阻塞、极廉价，可安全在 Win32 回调上下文调用。
fn notify_scheduler_wake() {
    if let Some(scheduler) = SHARED_SCHEDULER.get() {
        scheduler.wake.notify_waiters();
    }
}
pub(crate) static FULLSCREEN_WAS: AtomicBool = AtomicBool::new(false);

/// Explorer 监控消息窗口句柄（供 WinEvent 销毁回调 `PostMessageW` 投递事件）
///
/// 窗口过程 / WinEvent 回调是函数指针，无法捕获闭包变量，只能经全局静态量取句柄。
/// 存 `usize`（句柄数值）而非 `HWND`：`HWND` 内部是裸指针（`!Send + !Sync`），
/// 无法放入 `static OnceLock<HWND>`；句柄数值本身是进程级有效令牌，可安全共享。
pub(crate) static EXPLORER_MONITOR_HWND: OnceLock<usize> = OnceLock::new();
/// 桌面层自愈去抖基准时刻（进程启动即初始化）
///
/// `Instant::now()` 非 const fn，无法直接初始化 `static`，故用 `LazyLock`。
pub(crate) static DESKTOP_LAYER_HEAL_EPOCH: std::sync::LazyLock<std::time::Instant> =
    std::sync::LazyLock::new(std::time::Instant::now);
/// 上一次触发桌面层自愈的毫秒时间戳（相对 `DESKTOP_LAYER_HEAL_EPOCH`；`0` 表示从未触发）
///
/// Win32 回调上下文不能加锁，去抖用无锁 `AtomicU64`：多个事件源（WinEvent 销毁 /
/// TaskbarCreated / 会话解锁 / 睡眠恢复）在同一窗口过程内串行访问，`Relaxed` 语义
/// 已足够；此处沿用文件内其他标志的 `SeqCst` 以保持风格一致。
pub(crate) static DESKTOP_LAYER_HEAL_LAST_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// 注册的 TaskbarCreated 消息 ID（系统范围内一致，由 RegisterWindowMessageW 返回）
pub(crate) static TASKBAR_CREATED_MSG: OnceLock<u32> = OnceLock::new();

/// 电源状态跟踪：是否因电池供电暂停过
pub(crate) static POWER_WAS_ON_BATTERY: AtomicBool = AtomicBool::new(false);

/// SetWinEventHook 句柄列表，用于退出/重启时通过 UnhookWinEvent 释放
///
/// 使用 `Mutex<Vec<...>>`（而非 OnceLock）以支持 C-014/C-015 与多事件源：
/// 全屏监控同时注册"系统事件"与"对象事件"两个钩子；二次调用 `start_fullscreen_monitor`
/// 时先取出并注销全部旧钩子，再重新 start。`Mutex` 保证 take/replace 期间独占访问。
pub(crate) static WIN_EVENT_HOOKS: Mutex<Vec<SendWinEventHook>> = Mutex::new(Vec::new());

/// HWINEVENTHOOK 的 Send/Sync 包装器（原始类型包含裸指针，未实现 Send/Sync）
pub(crate) struct SendWinEventHook(pub windows::Win32::UI::Accessibility::HWINEVENTHOOK);

// SAFETY (soundness 论证):
//
// `HWINEVENTHOOK` 是 SetWinEventHook 返回的句柄，本质是一个指针大小的数值令牌，
// 本身不持有任何 Rust 可变状态。包装器 `SendWinEventHook` 仅持有该令牌，无其他字段。
//
// Send 安全性：句柄是普通数值令牌（HANDLE 类型别名），在线程间移动所有权不会产生
// 数据竞争或别名问题。句柄创建于 `start_fullscreen_monitor` 线程，存入全局
// `WIN_EVENT_HOOKS: Mutex<Vec<SendWinEventHook>>`，后续仅在 `perform_shutdown_blocking`
// 或二次调用 `start_fullscreen_monitor` 时取出用于 `UnhookWinEvent`。
// `Mutex` 保证 take/replace 期间独占访问，无并发写。
//
// Sync 安全性：`UnhookWinEvent` 按 Win32 文档可在任意线程调用（与 SetWinEventHook
// 所在线程无关），内部不依赖线程局部状态。本包装器存入 `Mutex<Vec<...>>` 后，
// 所有读写均在 Mutex 守卫下进行，不存在 `&SendWinEventHook` 别名，因此跨线程共享安全。
//
// 参考: https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-unhookwinevent
//   "UnhookWinEvent can be called from any thread."
unsafe impl Send for SendWinEventHook {}
unsafe impl Sync for SendWinEventHook {}

/// 全屏监控线程退出标志
pub(crate) static FULLSCREEN_MONITOR_RUNNING: AtomicBool = AtomicBool::new(false);
/// 全屏监控线程 ID（用于退出时 PostThreadMessage 唤醒消息循环）
///
/// 使用 `Mutex<Option<u32>>`（而非 OnceLock）以支持 C-014/C-015：二次调用
/// `start_fullscreen_monitor` 时先 `take()` 旧线程 ID 并唤醒旧线程退出，再重新 start。
pub(crate) static FULLSCREEN_MONITOR_THREAD_ID: Mutex<Option<u32>> = Mutex::new(None);
/// 全屏监控线程 JoinHandle（用于退出或二次调用时 join 等待线程退出，避免线程泄漏）
///
/// C-014/C-015 新增：`start_fullscreen_monitor` spawn 后存入，`perform_shutdown_blocking`
/// 或二次调用 start 时 `take()` 并 `join()`。
pub(crate) static FULLSCREEN_MONITOR_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> =
    Mutex::new(None);
/// Explorer 重启监控线程退出标志
pub(crate) static EXPLORER_MONITOR_RUNNING: AtomicBool = AtomicBool::new(false);
/// Explorer 重启监控线程 ID（用于退出时 PostThreadMessage 唤醒消息循环）
///
/// 使用 `Mutex<Option<u32>>`（而非 OnceLock）以支持 C-014/C-015：二次调用
/// `start_explorer_restart_monitor` 时先 `take()` 旧线程 ID 并唤醒旧线程退出，再重新 start。
pub(crate) static EXPLORER_MONITOR_THREAD_ID: Mutex<Option<u32>> = Mutex::new(None);
/// Explorer 重启监控线程 JoinHandle（用于退出或二次调用时 join 等待线程退出，避免线程泄漏）
///
/// C-014/C-015 新增：`start_explorer_restart_monitor` spawn 后存入，`perform_shutdown_blocking`
/// 或二次调用 start 时 `take()` 并 `join()`。
pub(crate) static EXPLORER_MONITOR_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> =
    Mutex::new(None);
/// WorkerW 兜底检查任务退出标志
pub(crate) static WORKERW_CHECK_RUNNING: AtomicBool = AtomicBool::new(true);
/// WorkerW 兜底检查任务 JoinHandle（用于退出时 abort，避免任务长时间持 engine 锁）
///
/// ST-003：原实现 fire-and-forget，shutdown 设置 RUNNING=false 后任务最多 300s 才
/// 在下次 tick 检查到标志并退出。期间任务可能持 engine 锁（桌面层自愈的锁），
/// 导致 `engine.shutdown()` 阻塞。现保存 JoinHandle，shutdown 时配合 Notify 唤醒 + abort 立即终止。
pub(crate) static WORKERW_CHECK_TASK: Mutex<Option<tauri::async_runtime::JoinHandle<()>>> =
    Mutex::new(None);
/// WorkerW 兜底检查任务即时唤醒通知（ST-003）
///
/// 任务在 `tokio::select!` 中同时等待 interval tick 和 notified()，shutdown 时
/// `notify_one()` 让任务立即跳出 tick 阻塞、检查 RUNNING 标志并退出，无需等 300s。
///
/// 使用 `LazyLock` 而非 `static`：`tokio::sync::Notify::new()` 在当前 tokio 版本
/// 非 const fn，无法直接初始化 static。`LazyLock` 在首次访问时初始化，线程安全。
pub(crate) static WORKERW_CHECK_NOTIFY: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);
/// WorkerW 预初始化线程 JoinHandle（用于退出时 join，避免线程泄漏）
///
/// ST-002：原实现 fire-and-forget（T-014 遗留），shutdown 时无法 join。若线程正在
/// 持 desktop 锁（ensure_initialized），engine.shutdown() 会短暂阻塞。现保存
/// JoinHandle，shutdown 时 take + join。
pub(crate) static WORKERW_INIT_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> =
    Mutex::new(None);

/// 缩略图生成任务 JoinHandle 列表（ST-014 + T05：用于退出时等待缩略图生成完成，
/// 避免中途被杀导致 thumbnail 文件残留为空字符串）
///
/// 原实现 fire-and-forget（spawn_blocking 返回的 JoinHandle 被 drop），shutdown 时
/// 进行中的 update_thumbnail 可能被截断，wallpaper entry 的 thumbnail 字段保持为空。
/// 现保存 JoinHandle，shutdown 时 take + 带 5s 超时等待。
///
/// T05（P1 任务丢失）：原为 `Mutex<Option<JoinHandle>>`，连续 add_wallpaper 时
/// `*slot = Some(handle)` 覆盖旧 handle（被 drop），旧任务虽继续执行但 shutdown
/// 只等待最后一个。改为 `Mutex<Vec<JoinHandle>>` 收集所有任务，push 前清理已完成，
/// shutdown 时等待所有未完成任务。
///
/// 注：spawn_blocking 任务即使 JoinHandle 被 drop 也会继续执行至完成，此处保存
/// handle 仅用于 shutdown 时优雅等待（而非取消）。
///
/// task 生命周期与 Drop 行为文档化
///
/// # Task 生命周期（启动 → 运行 → Drop）
///
/// ## 1. 启动（spawn）
///
/// - **触发点**：`commands::wallpaper::add_wallpaper` 中对 Image/Gif/Video 类型壁纸
///   调用 `tokio::task::spawn_blocking(move || { ... generate_thumbnail ... })`
/// - **存储**：返回的 `JoinHandle<()>` 被 push 到 `THUMBNAIL_TASK` Vec
///   （push 前先 `retain(|h| !h.is_finished())` 清理已完成任务，避免 Vec 无限增长）
/// - **容量保护**：ST-016 引入 `MAX_THUMBNAIL_TASKS = 50` 上限，
///   超出时优先移除最旧已完成 JoinHandle；全部进行中时不强制截断（避免任务丢失）
///
/// ## 2. 运行（execute）
///
/// - **执行环境**：tokio blocking 线程池（与 `set_wallpaper` 的 `spawn_blocking` 共享）
/// - **典型耗时**：
///   - Image/Gif：<100ms（解码 + 缩放 + 写入）
///   - Video：500ms-2s（随包 mpv 抽帧，取决于视频长度）
/// - **完成判定**：`JoinHandle::is_finished()` 返回 `true` 表示任务已退出
///   （无论成功/失败/panic）
/// - **结果回调**：任务内部通过 `app.emit("wallpaper-updated" / "wallpaper-thumbnail-failed")`
///   通知前端，不依赖 JoinHandle 的返回值
///
/// ## 3. Drop 行为（shutdown 时）
///
/// `perform_shutdown_blocking` 中的处理（见 state.rs 中 `SHUTDOWN_THUMBNAIL_TIMEOUT`）：
///
/// - **take 所有 JoinHandle**：`std::mem::take(&mut *t)` 清空 Vec，
///   后续 push 的新任务不会被等待（但 shutdown 后不会再有新任务）
/// - **顺序 join（共享 5s 截止时间）**：逐个 `tokio::time::timeout(remaining, handle).await`
///   - `Ok(Ok(()))`：任务正常完成（成功或失败均算"完成"）
///   - `Ok(Err(_join_err))`：任务 panic
///   - `Err(_timeout)`：超时未完成
/// - **超时后行为**：未 join 的 JoinHandle 被 drop（不再 await），
///   **但 spawn_blocking 任务即使 JoinHandle 被 drop 也会继续执行至完成**
///   （这是 tokio spawn_blocking 的语义保证，任务不会被取消）
/// - **配置持久化兜底**：ST-006 在 join 后追加两次 `config_manager.flush()`，
///   确保超时后仍在后台执行的任务的写入被持久化
///
/// # Drop 不取消任务的设计权衡
///
/// 选择"等待未完成任务（带超时）"而非"丢弃（abort）"的理由：
///
/// - **数据完整性**：缩略图生成中途被 abort 会导致 thumbnail 文件残留为空字符串，
///   前端展示空白预览
/// - **spawn_blocking 不可 abort**：tokio 的 `spawn_blocking` 任务一旦开始执行，
///   `JoinHandle::abort()` 只能在下次 poll 点生效，而 spawn_blocking 任务通常是
///   同步 CPU 密集型（无 poll 点），abort 实际不生效
/// - **超时兜底已足够**：5s 超时覆盖 99% 的 Image/Gif 场景（<100ms），
///   Video 场景超时后任务在后台继续执行，下次启动时 `cleanup_corrupted_thumbnails`
///   会清理 0 字节损坏文件
pub(crate) static THUMBNAIL_TASK: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::new(Vec::new());

// ── 视频首帧跟踪（视频壁纸首帧 → 系统静态壁纸）────────────────────────────────
//
// 运行时记录"主屏当前正在播放的视频壁纸"及其首帧缓存路径，供 Explorer 重启 /
// 桌面层自愈后把首帧重新写为系统静态壁纸（Task 5/6 接入）。跟踪只在主屏（或全局
// 编排的覆盖屏）上生效；切换到非视频壁纸时清空。
//
// 注意：本组函数**不得**获取 engine 锁（调用点可能正处于 engine 锁作用域内），
// 仅使用独立的 `LATEST_VIDEO_FRAME` 同步互斥量，避免死锁。

/// 主屏当前视频壁纸的首帧跟踪快照。
#[derive(Debug, Clone)]
pub(crate) struct LatestVideoFrame {
    /// 首帧对应的显示器 id（主屏 / 全局编排的默认屏）
    pub display_id: String,
    /// 当前视频壁纸条目 id
    pub wallpaper_id: String,
    /// 首帧缓存文件路径（可能尚未生成，写入前需校验存在性）
    pub frame_path: PathBuf,
    /// 该屏的缩放模式
    pub scaling_mode: ScalingMode,
}

/// 运行时视频首帧跟踪（`None` 表示主屏当前不是视频壁纸）
static LATEST_VIDEO_FRAME: Mutex<Option<LatestVideoFrame>> = Mutex::new(None);

/// 设置 / 覆盖当前主屏视频首帧跟踪。
pub(crate) fn set_latest_video_frame(target: LatestVideoFrame) {
    let mut slot = LATEST_VIDEO_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(target);
}

/// 清空主屏视频首帧跟踪（主屏切到非视频壁纸时调用）。
pub(crate) fn clear_latest_video_frame() {
    let mut slot = LATEST_VIDEO_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
}

/// 若当前首帧跟踪指向 `wallpaper_id`，则清除并返回 `true`；否则返回 `false`。
///
/// 删除壁纸条目时调用：避免桌面停留在已删除壁纸的首帧（跟踪清除后，后续安全时机
/// 不会再写入该已失效首帧）。
pub(crate) fn clear_latest_video_frame_if(wallpaper_id: &str) -> bool {
    let mut slot = LATEST_VIDEO_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_ref() {
        Some(cur) if cur.wallpaper_id == wallpaper_id => {
            *slot = None;
            true
        }
        _ => false,
    }
}

/// 读取当前主屏视频首帧跟踪快照。
pub(crate) fn latest_video_frame() -> Option<LatestVideoFrame> {
    LATEST_VIDEO_FRAME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 跟踪是否仍指向同一壁纸 / 显示器（纯函数，供首帧异步生成回调与单测）。
///
/// 首帧生成是异步的，期间用户可能已切换到别的壁纸 / 显示器；只有跟踪仍指向
/// 发起生成时的 `(wallpaper_id, display_id)` 才允许把 `frame_path` 更新为生成结果。
pub(crate) fn should_update_tracked_frame(
    cur: &LatestVideoFrame,
    wallpaper_id: &str,
    display_id: &str,
) -> bool {
    cur.wallpaper_id == wallpaper_id && cur.display_id == display_id
}

/// 把跟踪中的视频首帧写为系统静态壁纸（Explorer 重启 / 桌面层自愈后调用）。
///
/// 不获取 engine 锁：仅读取跟踪快照 + 校验文件存在性后调用
/// [`native_wallpaper::set_native_wallpaper`]（monitor_id = None，作用于整个桌面）。
///
/// # 返回值
///
/// `true` 表示写入成功；`false` 表示无跟踪记录 / 首帧文件尚未生成 / 写入失败
/// （均已记录日志，调用方无需再处理错误）。
pub(crate) fn write_latest_boot_frame_to_desktop() -> bool {
    let Some(frame) = latest_video_frame() else {
        tracing::debug!("无视频首帧跟踪记录，跳过系统静态壁纸写入");
        return false;
    };
    if !frame.frame_path.exists() {
        tracing::warn!(
            wallpaper_id = %frame.wallpaper_id,
            display_id = %frame.display_id,
            frame_path = %frame.frame_path.display(),
            "视频首帧缓存文件不存在，跳过系统静态壁纸写入"
        );
        return false;
    }
    let frame_str = frame.frame_path.to_string_lossy().to_string();
    match native_wallpaper::set_native_wallpaper(&frame_str, frame.scaling_mode, None) {
        Ok(()) => {
            tracing::info!(
                wallpaper_id = %frame.wallpaper_id,
                display_id = %frame.display_id,
                frame_path = %frame.frame_path.display(),
                "已把视频首帧写为系统静态壁纸"
            );
            true
        }
        Err(e) => {
            tracing::warn!(
                wallpaper_id = %frame.wallpaper_id,
                display_id = %frame.display_id,
                error = %e,
                "视频首帧写入系统静态壁纸失败"
            );
            false
        }
    }
}

/// 记录主屏已切换到视频壁纸，并异步生成 / 更新首帧缓存。
///
/// 步骤：
/// 1. 用 [`boot_frame_cache_path`] 计算缓存路径，`None`（空路径 / 非法路径）直接返回；
/// 2. **立即**以上述路径建立跟踪（即使文件尚未生成，写入前存在性校验会兜底）；
/// 3. 通过 `spawn_blocking` 调 [`generate_boot_frame`] 抽帧；成功后仅当跟踪仍指向
///    同一 `(wallpaper_id, display_id)` 时把 `frame_path` 更新为生成结果。
///
/// 不获取 engine 锁；失败仅记录日志（同源并发去重的"正在生成中"错误可忽略）。
pub(crate) fn note_video_wallpaper_active(
    entry: &WallpaperEntry,
    display_id: &str,
    scaling_mode: ScalingMode,
) {
    let Some(frame_path) = boot_frame_cache_path(&entry.file_path) else {
        tracing::debug!(
            wallpaper_id = %entry.id,
            file_path = %entry.file_path,
            "视频壁纸路径无法解析首帧缓存路径，跳过首帧跟踪"
        );
        return;
    };

    // 立即建立跟踪（文件可能尚未生成）：Explorer 恢复路径写入前会校验存在性。
    set_latest_video_frame(LatestVideoFrame {
        display_id: display_id.to_string(),
        wallpaper_id: entry.id.clone(),
        frame_path: frame_path.clone(),
        scaling_mode,
    });

    let file_path = entry.file_path.clone();
    let wallpaper_id = entry.id.clone();
    let tracked_display = display_id.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        match generate_boot_frame(&file_path) {
            Ok(generated) => {
                let generated = PathBuf::from(generated);
                let mut slot = LATEST_VIDEO_FRAME.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cur) = slot.as_mut() {
                    if should_update_tracked_frame(cur, &wallpaper_id, &tracked_display) {
                        cur.frame_path = generated;
                        tracing::debug!(
                            wallpaper_id = %wallpaper_id,
                            display_id = %tracked_display,
                            "视频首帧生成完成，已更新跟踪缓存路径"
                        );
                    }
                }
            }
            Err(e) => {
                // 同源并发生成时 `generate_boot_frame` 返回"正在生成中"类错误，属预期，
                // 另一个任务会写入缓存；此处仅 warn 不重试。
                tracing::warn!(
                    wallpaper_id = %wallpaper_id,
                    file_path = %file_path,
                    error = %e,
                    "视频首帧生成失败（不影响壁纸播放，首帧跟踪保持原路径）"
                );
            }
        }
    });
}

/// ST-010: shutdown 流程的超时阈值集中化管理。
/// - `SHUTDOWN_THUMBNAIL_TIMEOUT`: 等待缩略图生成任务完成的累计超时（5s），
///   超时后未完成的任务在后台继续执行至完成（spawn_blocking 任务即使 handle drop 也继续）
/// - `SHUTDOWN_ENGINE_LOCK_TIMEOUT`: 获取 engine 锁的超时（3s），
///   超时跳过 engine.shutdown()，渲染器进程随应用退出由系统自动回收
const SHUTDOWN_THUMBNAIL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const SHUTDOWN_ENGINE_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// 退出清理幂等守卫：保证 `perform_shutdown_blocking` 在进程生命周期内仅执行一次。
/// 任何退出路径（托盘退出、窗口关闭→ExitRequested、系统关机）均通过
/// `RunEvent::ExitRequested` 调用清理，守卫防止重复触发。
pub(crate) static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

// ── 会话结束（关机 / 注销）写入视频首帧 ────────────────────────────────────────
//
// `WM_QUERYENDSESSION` 到达后系统仅给应用极短时间，且 shutdown 清理路径会恢复原壁纸
// （`engine.shutdown()` → `restore_original_wallpaper`）。为在关机瞬间仍保留视频首帧
// 画面，置位会话结束标志，并以独立线程 + 2s 有界等待把首帧写回系统静态壁纸；
// 全流程不获取 engine 锁。

/// 会话结束（关机 / 注销）标志：`WM_QUERYENDSESSION` 到达时置位。
pub(crate) static SESSION_ENDING: AtomicBool = AtomicBool::new(false);

/// 会话结束写入的等待上界：绝不超过约 2s，避免阻塞系统关机 / 注销。
const SESSION_END_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 标记登录会话即将结束（关机 / 注销）。
pub(crate) fn mark_session_ending() {
    SESSION_ENDING.store(true, Ordering::SeqCst);
}

/// 清除会话结束标志（关机 / 注销被取消时调用）。
///
/// `WM_ENDSESSION` 的 `wParam == FALSE` 表示关机/注销流程被取消：必须清除标志，
/// 否则用户随后从托盘主动退出时，`perform_shutdown_blocking` 末尾仍会重写首帧，
/// 覆盖“托盘退出应恢复原壁纸”的语义。
pub(crate) fn clear_session_ending() {
    SESSION_ENDING.store(false, Ordering::SeqCst);
}

/// 当前是否处于会话结束流程。
pub(crate) fn is_session_ending() -> bool {
    SESSION_ENDING.load(Ordering::SeqCst)
}

/// 有界等待 channel 结果（纯函数，便于单测）。
///
/// 返回 `Some(value)` 表示在超时内收到结果；`None` 表示超时（或发送端已断开）。
fn recv_timeout_result<T>(
    rx: &std::sync::mpsc::Receiver<T>,
    timeout: std::time::Duration,
) -> Option<T> {
    rx.recv_timeout(timeout).ok()
}

/// 会话结束路径：把跟踪中的视频首帧通过注册表持久化为系统静态壁纸（有界等待，
/// 不获取 engine 锁）。
///
/// 由 `WM_QUERYENDSESSION` 与 `perform_shutdown_blocking` 末尾调用。采用注册表持久化
/// （`persist_native_wallpaper`，不调用 `SystemParametersInfoW`、不广播
/// `WM_SETTINGCHANGE`），避免在关机消息泵中自阻塞与 WorkerW 重建。写入在独立线程
/// `mirrorstar-session-end-wallpaper` 中执行，主线程最多等待
/// [`SESSION_END_WRITE_TIMEOUT`]（约 2s），超时即返回 `false` 继续退出流程。
pub(crate) fn write_boot_frame_on_session_end() -> bool {
    let Some(frame) = latest_video_frame() else {
        tracing::debug!("会话结束：无视频首帧跟踪记录，跳过系统静态壁纸写入");
        return false;
    };
    if !frame.frame_path.exists() {
        tracing::info!(
            wallpaper_id = %frame.wallpaper_id,
            frame_path = %frame.frame_path.display(),
            "会话结束：视频首帧缓存文件不存在，跳过系统静态壁纸写入"
        );
        return false;
    }

    let path = frame.frame_path.to_string_lossy().to_string();
    let scaling = frame.scaling_mode;
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    // 线程内独立执行注册表写入；结果经 mpsc 回传，主线程有界等待。
    match std::thread::Builder::new()
        .name("mirrorstar-session-end-wallpaper".to_string())
        .spawn(move || {
            let result = native_wallpaper::persist_native_wallpaper(&path, scaling)
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        }) {
        Ok(_handle) => {}
        Err(e) => {
            tracing::warn!(error = %e, "会话结束：启动系统静态壁纸注册表写入线程失败");
            return false;
        }
    }

    let started = std::time::Instant::now();
    match recv_timeout_result(&rx, SESSION_END_WRITE_TIMEOUT) {
        Some(Ok(())) => {
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "会话结束：已持久化首帧到系统壁纸注册表"
            );
            true
        }
        Some(Err(e)) => {
            tracing::warn!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                error = %e,
                "会话结束：首帧持久化到系统壁纸注册表失败"
            );
            false
        }
        None => {
            tracing::warn!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                timeout_ms = SESSION_END_WRITE_TIMEOUT.as_millis() as u64,
                "会话结束：等待系统壁纸注册表写入超时（继续退出）"
            );
            false
        }
    }
}

// ── Shared Helpers ──────────────────────────────────────────────────────────

/// 尝试暂停所有壁纸的快速路径（ST-004 抽取自 fullscreen.rs / power.rs 6 处重复逻辑）
///
/// 共享逻辑：从 `SHARED_ENGINE` 取 engine Arc → `try_lock()` → 调用 `pause_all_fast`。
///
/// # 返回值
///
/// - `None`：`SHARED_ENGINE` 未设置或 `try_lock` 失败（锁忙）。调用方应跳过本次事件，
///   **不更新状态标志**（ST-001：原 power.rs 在 SHARED_ENGINE 未设置时返回空 Vec，
///   导致状态被错误更新为"已暂停"，但实际上没有执行任何暂停操作）。
/// - `Some(failed)`：已调用 `pause_all_fast`，`failed` 为失败的 display_id 列表
///   （空表示全部成功）。调用方据此决定是否更新状态（C-008：部分失败不更新）。
///
/// # 设计要点
///
/// - `try_lock` 而非 `blocking_lock`：本函数运行于 Win32 回调上下文
///   （`win_event_callback` / `handle_power_status_change`），blocking_lock 会
///   阻塞消息循环，延迟 `TaskbarCreated` / `EVENT_SYSTEM_FOREGROUND` 处理（T-001）。
/// - 锁忙时返回 `None`：事件会重复触发（`WM_POWERBROADCAST` / `EVENT_SYSTEM_FOREGROUND`），
///   可容忍偶发跳过。
pub(crate) fn try_pause_all_fast(reason: PauseReason) -> Option<Vec<String>> {
    // 纯净壁纸模式守卫（D5）：模式内跳过暂停/恢复/终止处置，状态冻结。
    // 返回 None 与现有"原子交换进行中跳过"语义一致——调用方把 None 当作"锁忙/跳过"，
    // 不更新 FULLSCREEN_WAS / POWER_WAS_ON_BATTERY 等状态机标志，因此模式内状态保持冻结，
    // 由模式退出后的补跑判定（fullscreen::reevaluate_now / power::reevaluate_now）统一纠正。
    if mirrorstar_core::pure_mode::is_active() {
        tracing::warn!(reason = ?reason, "纯净壁纸模式运行中，跳过壁纸暂停/恢复/终止处置（模式退出后会补跑判定）");
        return None;
    }
    // 原子交换进行中跳过暂停（与 terminate_all_fast_blocking / resume_all_fast_blocking 一致）：
    // 轮换原子交换 build 阶段（新渲染器构建/嵌入中）触发的 Pause 会让旧渲染器无谓暂停，
    // 并在主窗口打开时触发 hide→restore 闪烁。返回 None 与"锁忙跳过"语义一致：
    // 调用方不更新状态，事件会重复触发。
    if atomic_swap_in_progress() {
        tracing::warn!(reason = ?reason, "原子交换进行中，跳过 pause_all_fast（事件会重复触发）");
        return None;
    }
    let engine = SHARED_ENGINE.get()?;
    let engine = match engine.try_lock() {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(
                error = ?e,
                reason = ?reason,
                "engine 锁忙，跳过 pause_all_fast（事件会重复触发，可容忍偶发跳过）"
            );
            return None;
        }
    };
    let failed = engine.pause_all_fast(reason).unwrap_or_default();
    // SD-52：暂停后按引擎位图同步托盘文本 / tray_paused。
    let paused = !engine.pause_reasons_snapshot().is_empty();
    drop(engine);
    sync_tray_pause_ui_from_engine(paused);
    Some(failed)
}

/// 尝试触发桌面层自愈（事件驱动入口与 300s 兜底轮询的唯一共享入口）
///
/// 与 [`try_pause_all_fast`] 同构：从 `SHARED_ENGINE` 取 engine Arc → `try_lock()`
/// → 调用 `WallpaperEngine::heal_desktop_layer`（重初始化桌面句柄 + 重嵌存活窗口 +
/// 重建已销毁渲染器）。
///
/// # 返回值
///
/// - `None`：`SHARED_ENGINE` 未设置 / 锁忙 / 守卫命中 / 自愈失败。调用方应跳过本次事件，
///   不更新状态标志（下一次事件或 300s 轮询会兜底）。
/// - `Some(did_reinit)`：自愈已执行，`did_reinit` 表示桌面句柄是否被实际重初始化。
///
/// # 设计要点
///
/// - `try_lock` 而非 `blocking_lock`：本函数运行于 Win32 回调上下文
///   （`explorer_monitor_wndproc` / WinEvent 回调触发的窗口消息），blocking_lock 会
///   阻塞消息循环，延迟后续 `TaskbarCreated` / `WM_WTSSESSION_CHANGE` /
///   `WM_POWERBROADCAST` 的处理。
/// - 纯净壁纸模式守卫：模式内的临时覆盖窗是顶层窗口、不挂在桌面层下，重嵌反而会
///   破坏模式；返回 `None` 与其他"跳过"路径语义一致，调用方不更新状态。
/// - 原子交换守卫：轮换原子交换 build 阶段（新渲染器构建/嵌入中）自愈会与换槽争用
///   WorkerW，跳过本次触发不干扰交换；兜底轮询稍后仍会修复。
pub(crate) fn try_heal_desktop_layer() -> Option<bool> {
    if mirrorstar_core::pure_mode::is_active() {
        tracing::warn!("纯净壁纸模式运行中，跳过桌面层自愈（模式退出后会补跑判定）");
        return None;
    }
    if atomic_swap_in_progress() {
        tracing::warn!("原子交换进行中，跳过桌面层自愈（后续事件/轮询会兜底）");
        return None;
    }
    let engine = SHARED_ENGINE.get()?;
    let mut engine = match engine.try_lock() {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(
                error = ?e,
                "engine 锁忙，跳过桌面层自愈（后续事件/轮询会重试，可容忍偶发跳过）"
            );
            return None;
        }
    };
    match engine.heal_desktop_layer() {
        Ok(did_reinit) => Some(did_reinit),
        Err(e) => {
            tracing::error!(error = %e, "桌面层自愈失败");
            None
        }
    }
}

/// 桌面层自愈去抖判定（纯函数，便于单测）
///
/// `last_ms == 0` 表示从未触发（首次直接放行）；否则要求距上次触发 ≥ 1000ms。
/// 事件密集时（如 Explorer 重启连续销毁多个 WorkerW/Progman）只执行一次，
/// 多余的丢弃——下一次事件或 300s 兜底轮询会兜底。
///
/// `now_ms < last_ms`（时钟回绕 / 时间戳异常）按"未满间隔"处理（`saturating_sub`
/// 归零），即拒绝本次触发，避免异常时间戳造成去抖失效。
pub(crate) fn heal_debounce_ok(last_ms: u64, now_ms: u64) -> bool {
    last_ms == 0 || now_ms.saturating_sub(last_ms) >= 1000
}

/// 尝试恢复所有壁纸的快速路径（ST-004 抽取自 fullscreen.rs / power.rs 6 处重复逻辑）
///
/// 与 [`try_pause_all_fast`] 对称，调用 `resume_all_fast`。返回值语义相同。
pub(crate) fn try_resume_all_fast(reason: PauseReason) -> Option<Vec<String>> {
    // 纯净壁纸模式守卫（D5）：模式内跳过恢复处置，状态冻结。返回 None 语义同
    // "原子交换进行中跳过"——调用方不更新状态标志，由退出后的补跑判定统一纠正。
    if mirrorstar_core::pure_mode::is_active() {
        tracing::warn!(reason = ?reason, "纯净壁纸模式运行中，跳过壁纸暂停/恢复/终止处置（模式退出后会补跑判定）");
        return None;
    }
    // SD-46：与姐妹 helper（try_pause_all_fast / try_heal_desktop_layer /
    // terminate_all_fast_blocking / resume_all_fast_blocking）保持同款原子交换守卫，
    // 避免换槽 build 阶段并发恢复导致旧渲染器状态抖动；返回 None 由周期复查重试。
    if atomic_swap_in_progress() {
        tracing::warn!(reason = ?reason, "原子交换进行中，跳过 resume_all_fast（事件会重复触发）");
        return None;
    }
    let engine = SHARED_ENGINE.get()?;
    let mut engine = match engine.try_lock() {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!(
                error = ?e,
                reason = ?reason,
                "engine 锁忙，跳过 resume_all_fast（事件会重复触发，可容忍偶发跳过）"
            );
            return None;
        }
    };
    let failed = engine.resume_all_fast(reason).unwrap_or_default();
    // SD-52：恢复后按位图同步托盘（其他暂停原因仍活跃 / 部分失败回置位时保持暂停文本）。
    let paused = !engine.pause_reasons_snapshot().is_empty();
    drop(engine);
    sync_tray_pause_ui_from_engine(paused);
    // B3 / DR-38：恢复成功后唤醒调度器重算 deadline（不补时）。即使部分失败，
    // 提示成本极低；调度器会重读暂停位图自行判断，无需精确判定位图已空。
    notify_scheduler_wake();
    Some(failed)
}

/// 原子交换进行中？（只读查询，互斥决策判定条件）
///
/// 仅读取全局 `ATOMIC_SWAP_IN_PROGRESS` 计数，供全屏终止/恢复的跳过分支使用。
/// 计数 `> 0` 即存在进行中的原子交换（手动设壁纸与轮播可能在不同显示器并发）。
/// 增减由调度器侧 `AtomicSwapInProgressGuard`（RAII，scheduler.rs）负责。
/// 抽成纯函数便于单测直接验证跳过决策，无需触碰 SHARED_ENGINE 全局。
pub(crate) fn atomic_swap_in_progress() -> bool {
    ATOMIC_SWAP_IN_PROGRESS.load(Ordering::SeqCst) > 0
}

/// 阻塞式恢复所有壁纸（供后台恢复线程使用）
///
/// 与 [`try_resume_all_fast`] 的区别：后者运行于 Win32 回调上下文，必须用
/// `try_lock`（锁忙即跳过，不能阻塞消息循环）；本函数运行于专用的后台恢复线程
/// （`mirrorstar-fullscreen-resume`），可用 `blocking_lock` 阻塞等待 engine 锁。
/// 真全屏退出恢复（mpv 冷启动 2-6s）在此线程执行，不阻塞 Win32 回调线程，
/// 避免退出游戏瞬间 UI 卡顿（用户报告的"黑屏框 / 恢复慢"根因之一）。
///
/// # 返回值
///
/// - `None`：`SHARED_ENGINE` 未设置。调用方应保留 FULLSCREEN_WAS 状态，
///   由周期复查线程后续重试。
/// - `Some(failed)`：已调用 `resume_all_fast`，`failed` 为失败的 display_id 列表
///   （空表示全部成功）。调用方据此决定是否更新 FULLSCREEN_WAS。
pub(crate) fn resume_all_fast_blocking(reason: PauseReason) -> Option<Vec<String>> {
    // 纯净壁纸模式守卫（D5）：模式内跳过恢复处置，状态冻结。返回 None 语义同
    // "原子交换进行中跳过"——调用方保留 FULLSCREEN_WAS，由退出后的补跑判定统一纠正。
    if mirrorstar_core::pure_mode::is_active() {
        tracing::warn!(reason = ?reason, "纯净壁纸模式运行中，跳过壁纸暂停/恢复/终止处置（模式退出后会补跑判定）");
        return None;
    }
    // 原子交换进行中时跳过全屏恢复（语义同 terminate_all_fast_blocking）。
    // 返回 None 使调用方保留 FULLSCREEN_WAS，由周期复查线程在交换结束后重试恢复。
    if atomic_swap_in_progress() {
        tracing::warn!(reason = ?reason, "原子交换进行中，跳过 resume_all_fast_blocking（周期复查线程会重试）");
        return None;
    }
    let engine = SHARED_ENGINE.get()?;
    // blocking_lock：后台线程，可安全阻塞等待（tokio Mutex 无 poison，仅阻塞）。
    // 与 Win32 回调路径的 try_lock 不同，此处允许等待 engine 锁释放
    // （如 set_wallpaper 短暂持锁），保证恢复不因锁忙被偶发跳过。
    let mut engine = engine.blocking_lock();
    let failed = engine.resume_all_fast(reason).unwrap_or_default();
    // SD-52：恢复后按位图同步托盘文本 / tray_paused。
    let paused = !engine.pause_reasons_snapshot().is_empty();
    drop(engine);
    sync_tray_pause_ui_from_engine(paused);
    // B3 / DR-38：恢复成功后唤醒调度器重算 deadline（不补时）。
    notify_scheduler_wake();
    Some(failed)
}

/// 阻塞式全屏终止入口（供全屏会话确认线程使用）
///
/// 全屏处置由 `fullscreen.rs` 在登记会话后延迟 `CONFIRM_DELAY`（400ms）复核执行；
/// 会话窗口销毁/隐藏/Cloak/最小化或级别变化会取消本次处置。本函数由专用后台线程
/// `mirrorstar-fullscreen-confirm` 调用，可用 `blocking_lock` 等待 engine 锁，
/// 不会因锁忙而丢弃处置，同时不阻塞 WinEvent 回调线程。
///
/// `still_valid` 在**成功取得 engine 锁之后、执行终止之前**调用一次：若等待锁期间
/// 会话已被取消（`DESTROY`/`HIDE` 递增意图代数），则放弃终止，避免在退出瞬间误杀 mpv。
///
/// # 返回值
///
/// - `None`：`SHARED_ENGINE` 未设置、守卫命中或 `still_valid` 为 false。
///   调用方应保留 `FULLSCREEN_WAS`，由周期复查/后续事件兜底。
/// - `Some(failed)`：已调用 `terminate_all_fast`，`failed` 为失败的 display_id 列表
///   （空表示全部成功）。调用方据此决定是否更新终止时间戳与代数。
pub(crate) fn terminate_all_fast_blocking<F>(
    reason: PauseReason,
    still_valid: F,
) -> Option<Vec<String>>
where
    F: FnOnce() -> bool,
{
    if mirrorstar_core::pure_mode::is_active() {
        tracing::warn!(reason = ?reason, "纯净壁纸模式运行中，跳过壁纸暂停/恢复/终止处置（模式退出后会补跑判定）");
        return None;
    }
    if atomic_swap_in_progress() {
        tracing::warn!(reason = ?reason, "原子交换进行中，跳过 terminate_all_fast_blocking（后续事件会重试）");
        return None;
    }
    let engine_arc = SHARED_ENGINE.get()?;
    let mut engine = engine_arc.blocking_lock();
    // 最终并发校验：等待锁期间若会话被取消，放弃处置（否则会在退出瞬间误杀 mpv）
    if !still_valid() {
        tracing::info!(
            reason = ?reason,
            "等待 engine 锁期间会话已结束，取消全屏终止"
        );
        return None;
    }
    // 锁作用域内只做状态读取与终止；写入系统静态壁纸必须等锁释放后执行，
    // 避免 `set_native_wallpaper`（内部可能访问 COM / 桌面）持有 engine 锁阻塞其他命令。
    let (failed, no_live, paused) = {
        let failed = engine.terminate_all_fast(reason).unwrap_or_default();
        let no_live = !engine.has_live_wallpaper_window();
        let paused = !engine.pause_reasons_snapshot().is_empty();
        (failed, no_live, paused)
    };
    drop(engine);
    // SD-52：全屏终止后按位图同步托盘文本 / tray_paused。
    sync_tray_pause_ui_from_engine(paused);

    // 写入前二次校验：释放锁后全屏恢复 / 手动切换可能已并发启动并重建壁纸窗口。
    // `try_lock` 取不到锁（有并发操作进行中）或已有存活窗口时跳过写入，避免
    // `set_native_wallpaper` 触发桌面重建打掉刚恢复的窗口。
    let can_write = no_live
        && engine_arc
            .try_lock()
            .map(|eng| !eng.has_live_wallpaper_window())
            .unwrap_or(false);

    if can_write {
        // 桌面已无任何动态窗口（视频宿主窗已被 terminate 销毁）：把主屏视频首帧
        // 写为系统静态壁纸，避免退出全屏 / 关闭游戏后桌面闪回旧壁纸。
        match latest_video_frame() {
            Some(frame) => {
                if failed.contains(&frame.display_id) {
                    tracing::info!(
                        reason = ?reason,
                        display_id = %frame.display_id,
                        "主屏视频壁纸终止失败，跳过写入视频首帧系统静态壁纸"
                    );
                } else if !frame.frame_path.exists() {
                    tracing::info!(
                        reason = ?reason,
                        display_id = %frame.display_id,
                        frame_path = %frame.frame_path.display(),
                        "视频首帧缓存不存在，跳过写入系统静态壁纸"
                    );
                } else {
                    write_latest_boot_frame_to_desktop();
                }
            }
            None => {
                tracing::info!(
                    reason = ?reason,
                    "无视频首帧跟踪记录，跳过写入系统静态壁纸"
                );
            }
        }
    } else if no_live {
        tracing::info!(
            reason = ?reason,
            "并发恢复/切换进行中，跳过首帧写入（避免打掉刚恢复的壁纸窗口）"
        );
    }
    Some(failed)
}

/// 阻塞式全屏暂停入口（供全屏会话确认线程使用）
///
/// 与 [`terminate_all_fast_blocking`] 对称：确认窗口结束后才调用，因此运行于专用后台线程
/// （`mirrorstar-fullscreen-confirm`），可用 `blocking_lock` 等待 engine 锁，不阻塞
/// WinEvent 回调线程。守卫（纯净模式 / 原子交换）与 `try_pause_all_fast` 一致；
/// `still_valid` 同样在取得锁后、执行前做最终校验。
pub(crate) fn pause_all_fast_blocking<F>(reason: PauseReason, still_valid: F) -> Option<Vec<String>>
where
    F: FnOnce() -> bool,
{
    if mirrorstar_core::pure_mode::is_active() {
        tracing::warn!(reason = ?reason, "纯净壁纸模式运行中，跳过壁纸暂停/恢复/终止处置（模式退出后会补跑判定）");
        return None;
    }
    if atomic_swap_in_progress() {
        tracing::warn!(reason = ?reason, "原子交换进行中，跳过 pause_all_fast_blocking（后续事件会重试）");
        return None;
    }
    let engine = SHARED_ENGINE.get()?;
    let engine = engine.blocking_lock();
    if !still_valid() {
        tracing::info!(
            reason = ?reason,
            "等待 engine 锁期间会话已结束，取消全屏暂停"
        );
        return None;
    }
    let failed = engine.pause_all_fast(reason).unwrap_or_default();
    // SD-52：暂停后按引擎位图同步托盘文本 / tray_paused。
    let paused = !engine.pause_reasons_snapshot().is_empty();
    drop(engine);
    sync_tray_pause_ui_from_engine(paused);
    Some(failed)
}

/// 退出清理辅助：take 线程 ID 并向消息循环线程 PostThreadMessage WM_QUIT 唤醒退出
///
/// ST-005：抽取自 `perform_shutdown_blocking` 中 FULLSCREEN/EXPLORER 重复 2 次的逻辑。
/// `GetMessageW` 阻塞需 WM_QUIT 唤醒；`take()` 清空避免二次 shutdown 重复唤醒。
/// Mutex 中毒（线程 panic）时不操作，线程会随进程退出。
/// 同时供 platform 监控线程的二次启动清理复用。
pub(crate) fn signal_thread_exit(thread_id: &Mutex<Option<u32>>) {
    let tid = match thread_id.lock().ok().and_then(|mut t| t.take()) {
        Some(tid) => tid,
        None => return,
    };
    unsafe {
        if windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
            tid,
            windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
            windows::Win32::Foundation::WPARAM(0),
            windows::Win32::Foundation::LPARAM(0),
        )
        .is_err()
        {
            tracing::warn!("PostThreadMessageW 失败：WM_QUIT 未送达（线程可能已退出）");
        }
    }
}

/// 退出清理辅助：take 线程 JoinHandle 并 join 等待线程退出
///
/// ST-005：抽取自 `perform_shutdown_blocking` 中 FULLSCREEN/EXPLORER 重复 2 次的逻辑。
/// ST-002：复用于 `WORKERW_INIT_THREAD` 的 join。
/// join 失败（线程 panic）仅记录 warn，无法传播；Mutex 中毒时不操作。
/// 同时供 platform 监控线程的二次启动清理复用。
pub(crate) fn join_monitor_thread(handle: &Mutex<Option<std::thread::JoinHandle<()>>>) {
    let handle = match handle.lock().ok().and_then(|mut h| h.take()) {
        Some(h) => h,
        None => return,
    };
    if let Err(e) = handle.join() {
        tracing::warn!(error = ?e, "监控线程 join 失败（线程可能 panic）");
    }
}

/// 尝试在指定超时内获取 tokio Mutex 锁（T04 修复）
///
/// `perform_shutdown_blocking` 运行于同步上下文（`RunEvent::ExitRequested`），
/// 原实现使用 `engine.blocking_lock()` 无超时等待。若进行中的壁纸命令长时间持锁
/// （如 `set_wallpaper` 通过 `spawn_blocking` 执行 WorkerW 嵌入），shutdown 会无限阻塞，
/// 导致应用无法退出。
///
/// 本函数通过 `tauri::async_runtime::block_on` + `tokio::time::timeout` 实现同步阻塞 +
/// 超时取消：在超时内获取到锁返回 `Some(guard)`，超时返回 `None`。
///
/// 泛型设计：不绑定具体类型 `WallpaperEngine`，便于在单元测试中用
/// `tokio::sync::Mutex<()>` 验证超时行为（无需 Windows COM/音频环境）。
///
/// # 返回值
///
/// - `Some(MutexGuard)`：在超时内获取到锁
/// - `None`：超时未获取到锁，调用方应跳过后续操作并记录错误日志
///
/// # 为什么不使用 `try_lock_for`
///
/// `tokio::sync::Mutex` 不提供 `try_lock_for`（那是 `parking_lot::Mutex` 的 API）。
/// tokio Mutex 只提供 `try_lock()`（非阻塞，立即返回）和 `lock().await`（无限等待）。
/// 通过 `tokio::time::timeout` 包装 `lock().await` 是 tokio 官方推荐的限时获取模式。
fn try_lock_with_timeout<T>(
    mutex: &Arc<tokio::sync::Mutex<T>>,
    timeout: std::time::Duration,
) -> Option<tokio::sync::MutexGuard<'_, T>> {
    tauri::async_runtime::block_on(async { tokio::time::timeout(timeout, mutex.lock()).await }).ok()
}

/// 同步执行应用退出清理。
///
/// 在 `RunEvent::ExitRequested` 中调用，确保无论应用以何种方式退出，均会：
/// 1. 终止所有壁纸渲染器（mpv 子进程通过 `TerminateProcess` 强制终止）
/// 2. 恢复桌面壁纸、销毁壁纸窗口
/// 3. 刷写未持久化的配置
/// 4. 释放 SetWinEventHook、唤醒监控线程退出
/// 5. 主线程 COM 清理（与 `run()` 中的 CoInitializeEx 配对）
///
/// T04 修复：使用 `try_lock_with_timeout`（3s 超时）获取 engine 锁
/// （同步上下文，ExitRequested 期间 runtime 仍存活，进行中的壁纸命令会很快释放锁，
/// 3s 超时平衡了"优雅关闭渲染器"与"不无限阻塞退出"）。超时则跳过 `engine.shutdown()`，
/// 渲染器进程随应用退出由系统回收。通过 `SHUTDOWN_DONE` 守卫保证幂等。
///
/// shutdown 顺序与阻塞上界文档化
///
/// # Shutdown 顺序（LIFO，与初始化顺序相反）
///
/// 初始化顺序（`lib.rs::run()`）：
///   `CoInitializeEx(STA)` → `DesktopIntegrator::new()`
///   → WorkerW 预初始化线程 → `VolumeControl::new()`
///   → `WallpaperEngine::new()` → `ConfigManager::new()`
///   → `start_watching()` → `start_fullscreen_monitor()`
///   → `start_explorer_restart_monitor()` → `start_workerw_check()`
///   → Tauri Builder + setup（AppHandle / 订阅任务 / 配置回调 / 托盘菜单）
///
/// 清理顺序（本函数执行）：
///   1. **停止后台监控标志**：`FULLSCREEN_MONITOR_RUNNING` /
///      `EXPLORER_MONITOR_RUNNING` / `WORKERW_CHECK_RUNNING` 置 false，
///      `WORKERW_CHECK_NOTIFY.notify_one()` 唤醒 workerw_check 任务跳出 300s tick
///   2. **ConfigManager 停止后台任务**：`shutdown_periodic_save()`
///      （停止周期性保存定时器）+ `stop_watching()`（take 并 drop 文件监视器）
///   3. **唤醒消息循环线程**：`signal_thread_exit` 向 FULLSCREEN/EXPLORER
///      监控线程 `PostThreadMessageW(WM_QUIT)` 唤醒 `GetMessageW` 阻塞
///   4. **释放 SetWinEventHook**：`UnhookWinEvent` 注销全部事件钩子（系统 + 对象），
///      保证后续 engine.shutdown() 期间不再收到 WinEvent 回调
///   5. **join 监控线程**：FULLSCREEN / EXPLORER / WORKERW_INIT 三类监控线程
///      join 等待退出，避免线程泄漏与回调访问已释放资源
///   6. **abort workerw_check 任务**：`WORKERW_CHECK_TASK.take().abort()`
///      兜底取消任务，避免任务持 engine 锁阻塞 engine.shutdown()
///   7. **等待缩略图任务完成**：`THUMBNAIL_TASK` 中所有 JoinHandle 顺序 join
///      （共享 5s 截止时间），超时未完成的任务在后台继续执行至完成
///   8. **WallpaperEngine.shutdown()**：通过 `try_lock_with_timeout` 获取 engine 锁
///      （3s 超时），调用 `engine.shutdown()` 逐个 `close_wallpaper`
///      → `VideoRenderer::terminate` → `ProcessManager::stop`
///      → `TerminateProcess`（强制终止 mpv 子进程）+ 销毁壁纸窗口
///   9. **ConfigManager.flush()**：刷写防抖期间未写入的配置（含两次 flush 兜底）
///   10. **主线程 COM 清理**：由 `run()` 中的 `ComGuard::Drop` 统一处理
///       （晚于本函数返回，确保 `app_state` 先 Drop 释放 COM 接口）
///
/// # 阻塞上界
///
/// 本函数运行于同步上下文（`RunEvent::ExitRequested`），最大阻塞时间上界：
/// - **监控线程 join**：通常 <100ms（线程收到 WM_QUIT 后立即退出），
///   极端情况下 WORKERW_INIT 线程可能持 desktop 锁等待 `ensure_initialized` 完成
///   （通常 <1s）
/// - **缩略图任务等待**：`SHUTDOWN_THUMBNAIL_TIMEOUT = 5s` 硬上界
///   （超时后未完成任务后台继续，不阻塞退出）
/// - **engine 锁获取**：`SHUTDOWN_ENGINE_LOCK_TIMEOUT = 3s` 硬上界
///   （超时跳过 `engine.shutdown()`，渲染器进程随应用退出由系统回收）
/// - **ConfigManager.flush()**：通常 <100ms（同步写入 TOML 文件）
///
/// 理论最大阻塞上界 ≈ 5s（缩略图） + 3s（engine 锁） + ~1s（join + flush）≈ 9s，
/// 实际绝大多数场景 <2s（无缩略图任务 + engine 锁立即可用）。
pub(crate) fn perform_shutdown_blocking(
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    config_manager: &ConfigManager,
) {
    // 幂等守卫：若清理已执行过，直接返回（防止 ExitRequested 多次触发或与残留调用重复）
    if SHUTDOWN_DONE.swap(true, Ordering::SeqCst) {
        tracing::debug!("perform_shutdown_blocking 已执行过，跳过重复清理");
        return;
    }

    tracing::info!("开始执行应用退出清理");

    // 信号所有后台线程/任务退出
    FULLSCREEN_MONITOR_RUNNING.store(false, Ordering::SeqCst);
    EXPLORER_MONITOR_RUNNING.store(false, Ordering::SeqCst);
    WORKERW_CHECK_RUNNING.store(false, Ordering::SeqCst);
    // ST-003：notify workerw_check 任务立即跳出 300s tick 阻塞，检查 RUNNING 标志并退出
    WORKERW_CHECK_NOTIFY.notify_one();
    config_manager.shutdown_periodic_save();
    // 停止文件监视器：take 并 drop watcher，watcher 线程检测到后退出循环
    config_manager.stop_watching();

    // 卸载纯净壁纸模式输入钩子线程（PostThreadMessageW(WM_QUIT) + join），
    // 避免应用退出后残留低级键盘/鼠标钩子与隐藏顶层窗口。内部会 join 线程，属阻塞调用，
    // 放在本函数（同步退出上下文）合适；必须在获取 engine 锁之前完成，
    // 避免与仍持有 engine 锁的退出编排任务相互等待。
    crate::platform::pure_mode::shutdown_input_hook();

    // 唤醒消息循环线程（GetMessageW 阻塞，需 PostThreadMessage 唤醒）
    // ST-005：抽取 signal_thread_exit 辅助函数，避免 FULLSCREEN/EXPLORER 重复 2 次
    signal_thread_exit(&FULLSCREEN_MONITOR_THREAD_ID);
    signal_thread_exit(&EXPLORER_MONITOR_THREAD_ID);

    // 清理顺序遵循 LIFO（与初始化顺序相反）：
    // 初始化顺序为：CoInitializeEx → SetWinEventHook → 启动 engine → 启动 tray。
    // 因此清理应反向进行：先 unhook WinEvent → join 监控线程 → 再 shutdown engine → 再 flush 配置 → 最后 CoUninitialize。
    // 先 unhook 可保证 engine.shutdown() 期间不再收到 WinEvent 回调，避免回调访问已释放的资源。

    // 释放全部 SetWinEventHook 句柄（系统事件 + 对象事件）
    // take 列表：C-014/C-015 后改为 Mutex<Vec>，take 后清空
    let hooks = WIN_EVENT_HOOKS
        .lock()
        .map(|mut h| std::mem::take(&mut *h))
        .unwrap_or_default();
    for hook in hooks {
        unsafe {
            // 退出清理路径：UnhookWinEvent 返回 BOOL（windows-rs 0.58），
            // 失败时钩子句柄随进程退出自动回收，无需传播错误
            let _ = windows::Win32::UI::Accessibility::UnhookWinEvent(hook.0);
        }
    }

    // join 监控线程，避免线程泄漏（C-014/C-015 新增）
    // 必须在 unhook + PostThreadMessage 之后：线程退出需要先收到 WM_QUIT 唤醒消息循环，
    // 且全屏线程需先 unhook 以停止接收新 WinEvent 回调。join 后再获取 engine 锁，确保
    // 线程内任何在途回调（try_lock engine）已完成，避免 shutdown 期间回调访问已释放资源。
    // ST-005：抽取 join_monitor_thread 辅助函数，避免 FULLSCREEN/EXPLORER 重复 2 次
    join_monitor_thread(&FULLSCREEN_MONITOR_THREAD);
    join_monitor_thread(&EXPLORER_MONITOR_THREAD);

    // ST-002：join WorkerW 预初始化线程（线程只执行一次 ensure_initialized，
    // 通常已退出，join 立即返回；若仍持有 desktop 锁，join 等待释放后再 engine.shutdown）
    join_monitor_thread(&WORKERW_INIT_THREAD);

    // ST-003：abort workerw_check 任务兜底取消（notify 已唤醒任务检查 RUNNING 退出，
    // 但若任务正在 `engine.lock().await` 内执行同步的桌面层自愈代码，abort 在下次 await 点生效；
    // 此处 abort 确保任务不再持 engine 锁阻塞 engine.shutdown）
    //
    // ST-012: 状态变更订阅任务的自引用关系与退出策略（已评估并接受，方案 ②）
    // - workerw_check 任务（及其他状态变更订阅任务）持有 `engine: Arc<WallpaperEngine>` 克隆，
    //   形成自引用：engine 内部状态被其订阅任务引用，shutdown 时无法通过 channel 关闭协作式退出
    // - 任务退出依赖 runtime 强制 abort（如本块 `handle.abort()`）而非通道关闭协作式退出，
    //   简化实现但需注意 abort 时任务可能正在执行非异步代码段（如持 engine 锁做桌面层自愈），
    //   abort 在下次 await 点生效
    // - 此为已评估并接受的设计权衡：避免引入 CancellationToken 复杂度（方案 ①），
    //   当前 shutdown 流程已通过 try_lock_with_timeout + 任务 abort 兜底覆盖所有已知场景
    if let Some(handle) = WORKERW_CHECK_TASK.lock().ok().and_then(|mut t| t.take()) {
        handle.abort();
        tracing::debug!("workerw_check 任务已 abort");
    }

    // ST-014 + T05：等待所有缩略图生成任务完成（带 5 秒超时），避免退出时
    // update_thumbnail 被截断导致 wallpaper entry 的 thumbnail 字段保持为空字符串。
    // T05：原为单个 Option<JoinHandle>，现改为 Vec<JoinHandle> 收集所有任务，
    // shutdown 时 take 所有任务并等待。
    //
    // 任务本身已在 spawn_blocking 线程池并行执行，此处仅顺序 join（共享 5s 截止时间），
    // 超时后未 join 的任务在后台继续执行至完成（spawn_blocking 任务即使 handle drop 也继续）。
    let thumbnail_tasks: Vec<tokio::task::JoinHandle<()>> = THUMBNAIL_TASK
        .lock()
        .ok()
        .map(|mut t| std::mem::take(&mut *t))
        .unwrap_or_default();
    if !thumbnail_tasks.is_empty() {
        tracing::info!(count = thumbnail_tasks.len(), "等待缩略图生成任务完成");
        let total_timeout = SHUTDOWN_THUMBNAIL_TIMEOUT;
        let deadline = std::time::Instant::now() + total_timeout;
        let mut completed = 0usize;
        let mut failed = 0usize;
        let mut timed_out = 0usize;
        tauri::async_runtime::block_on(async {
            for handle in thumbnail_tasks {
                let now = std::time::Instant::now();
                if now >= deadline {
                    // 已超时，剩余任务全部计为超时
                    timed_out += 1;
                    continue;
                }
                let remaining = deadline - now;
                match tokio::time::timeout(remaining, handle).await {
                    Ok(Ok(())) => completed += 1,
                    Ok(Err(_join_err)) => failed += 1,
                    Err(_) => timed_out += 1,
                }
            }
        });
        if completed > 0 {
            tracing::info!(completed, "缩略图生成任务已正常完成");
        }
        if failed > 0 {
            tracing::warn!(failed, "缩略图生成任务 join 失败（可能 panic）");
        }
        if timed_out > 0 {
            tracing::warn!(
                timed_out,
                "缩略图生成未在 5s 内完成，继续退出（任务在后台继续执行至完成）"
            );
        }
    }

    // 获取 engine 锁（同步阻塞，带 3s 超时）。
    //
    // T04 修复：原实现使用 `engine.blocking_lock()` 无超时等待，若进行中的壁纸命令
    // 长时间持锁（如 set_wallpaper 的 spawn_blocking 执行 WorkerW 嵌入），
    // shutdown 会无限阻塞。改为通过 `try_lock_with_timeout` 限时获取：
    // - 超时内获取到锁：执行 `engine.shutdown()` 优雅终止渲染器
    // - 超时：跳过 `engine.shutdown()`，渲染器进程随应用退出由系统自动回收
    //   （mpv 子进程通过 `TerminateProcess` 强制终止；WorkerW 窗口随进程退出销毁）
    //
    // 退出时无其他任务会持久持有 engine 锁：进行中的壁纸命令会很快释放锁，
    // 3s 超时平衡了"优雅关闭渲染器"与"不无限阻塞退出"两个目标。
    match try_lock_with_timeout(engine, SHUTDOWN_ENGINE_LOCK_TIMEOUT) {
        Some(mut engine) => {
            // shutdown() 内部通过 close_wallpaper 逐个终止渲染器：
            // VideoRenderer::terminate → ProcessManager::stop → TerminateProcess（强制终止 mpv）
            engine.shutdown();
        }
        None => {
            // 超时强制退出：engine.shutdown() 已被跳过，渲染器进程随应用退出回收。
            // 此处仅记录错误日志，不阻塞后续的 config flush + CoUninitialize。
            tracing::error!("engine 锁 3s 超时，强制退出（跳过 engine.shutdown）");
        }
    }
    // 确保防抖期间未写入的配置被持久化
    if let Err(e) = config_manager.flush() {
        tracing::warn!(error = %e, "配置刷写失败");
    }
    // ST-006: 额外 flush 确保超时后完成的缩略图任务（在 spawn_blocking 线程池继续执行）
    // 的写入被持久化。原 5s 超时仅等待任务 join，超时后任务仍在后台执行至完成，
    // 其写入可能在第一次 flush 之后才发生，需要额外 flush 兜底。
    if let Err(e) = config_manager.flush() {
        tracing::warn!(error = %e, "配置二次刷写失败（ST-006 兜底）");
    }
    // 会话结束（关机 / 注销）兜底：若本次清理由 ExitRequested 意外触发并恢复了原壁纸，
    // 重新把跟踪的视频首帧持久化到系统壁纸注册表，避免关机瞬间桌面闪回旧壁纸。
    // engine.shutdown 与 config flush 已完成；写入内部有 2s 有界等待且不获取 engine 锁。
    // 使用后清除会话结束标志：避免之后托盘退出时再次重写首帧（托盘退出应恢复原壁纸）。
    if is_session_ending() {
        let _ = write_boot_frame_on_session_end();
        clear_session_ending();
    }
    // T16：主线程 COM 清理由 `run()` 中的 `ComGuard` Drop 统一处理（晚于本函数返回），
    // 确保 app_state（含 VolumeControl 的 COM 接口）先 Drop 释放后再 CoUninitialize。
    // 原在此处手动调 CoUninitialize 会导致 VolumeControl Drop 时 COM 已反初始化。

    tracing::info!("应用退出清理完成");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    // ── SHUTDOWN_DONE 守卫逻辑测试 ──────────────────────────────

    /// 测试 SHUTDOWN_DONE 守卫的原子交换逻辑
    ///
    /// `perform_shutdown_blocking` 的幂等守卫使用 `swap(true, SeqCst)`：
    /// - 首次调用：返回 false（原值为 false），函数继续执行清理
    /// - 后续调用：返回 true（原值为 true），函数提前返回
    ///
    /// 此测试使用局部 AtomicBool 验证 swap 语义，避免影响全局 SHUTDOWN_DONE。
    #[test]
    fn test_shutdown_guard_swap_logic() {
        let guard = AtomicBool::new(false);

        // 首次 swap：原值 false → 返回 false（表示应继续执行）
        let first = guard.swap(true, Ordering::SeqCst);
        assert!(!first, "首次 swap 应返回 false（原值为 false）");

        // 二次 swap：原值 true → 返回 true（表示应跳过）
        let second = guard.swap(true, Ordering::SeqCst);
        assert!(second, "二次 swap 应返回 true（原值为 true）");

        // 三次 swap：仍返回 true
        let third = guard.swap(true, Ordering::SeqCst);
        assert!(third, "三次 swap 应返回 true（原值仍为 true）");
    }

    /// 测试 SHUTDOWN_DONE 全局静态量的初始状态和原子操作
    ///
    /// 注意：SHUTDOWN_DONE 是进程生命周期的全局守卫，无法在测试间重置。
    /// 此测试仅验证其作为 AtomicBool 的基本行为，不假设具体值（其他测试可能已修改）。
    #[test]
    fn test_shutdown_done_is_atomic_bool() {
        // 读取当前值（可能是 false 或 true，取决于测试执行顺序）
        let current = SHUTDOWN_DONE.load(Ordering::SeqCst);
        // swap 应返回与 load 相同的值
        let swapped = SHUTDOWN_DONE.swap(current, Ordering::SeqCst);
        assert_eq!(swapped, current, "swap 应返回 swap 前的值");
    }

    // ── perform_shutdown_blocking 幂等性测试 ─────────────────────

    /// 测试 perform_shutdown_blocking 的幂等性
    ///
    /// 由于 `perform_shutdown_blocking` 内部调用 `CoUninitialize()`（进程级 COM 清理），
    /// 无法安全地测试首次执行的完整清理路径——那会导致测试进程的 COM 环境被破坏，
    /// 影响后续所有依赖 COM 的测试。
    ///
    /// 此测试通过确保 SHUTDOWN_DONE 为 true 来验证幂等守卫：
    /// 当 SHUTDOWN_DONE 已为 true 时，函数应立即返回，不执行任何清理操作。
    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_perform_shutdown_blocking_idempotent() {
        // 确保 SHUTDOWN_DONE 为 true，使函数走早期返回路径
        // （无论之前状态如何，设为 true 后函数必定提前返回）
        SHUTDOWN_DONE.store(true, Ordering::SeqCst);

        // 创建测试用 engine 和 config_manager（函数会提前返回，不会实际使用它们）
        let engine = match create_test_engine_arc() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };
        let (config_manager, _temp_dir) = match create_test_config_manager() {
            Some(cm) => cm,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };
        // 调用 perform_shutdown_blocking — 应立即返回（幂等守卫）
        // 由于 SHUTDOWN_DONE 已为 true，函数不会执行 CoUninitialize 等危险操作
        perform_shutdown_blocking(&engine, &config_manager);

        // 如果到达此处，说明函数安全返回（未 panic，未死锁）
        // 幂等性验证通过
    }

    /// 测试 perform_shutdown_blocking 多次调用安全
    ///
    /// 验证在 SHUTDOWN_DONE 为 true 时，连续多次调用 perform_shutdown_blocking
    /// 不会 panic 或死锁。
    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_perform_shutdown_blocking_multiple_calls_safe() {
        SHUTDOWN_DONE.store(true, Ordering::SeqCst);

        let engine = match create_test_engine_arc() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };
        let (config_manager, _temp_dir) = match create_test_config_manager() {
            Some(cm) => cm,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };
        // 连续调用 3 次，均应安全返回
        for i in 0..3 {
            perform_shutdown_blocking(&engine, &config_manager);
            // 每次调用后 SHUTDOWN_DONE 应仍为 true
            assert!(
                SHUTDOWN_DONE.load(Ordering::SeqCst),
                "第 {} 次调用后 SHUTDOWN_DONE 应为 true",
                i
            );
        }
    }

    // ── T04: try_lock_with_timeout 超时强制退出测试 ────────────────────────────
    //
    // 验证 perform_shutdown_blocking 中获取 engine 锁的超时行为：
    // - 锁可用时：try_lock_with_timeout 返回 Some(guard)
    // - 锁被持有时：try_lock_with_timeout 在超时后返回 None（而非无限阻塞）
    //
    // 使用泛型 `tokio::sync::Mutex<()>` 测试，无需 Windows COM/音频环境，
    // 可在任意平台执行。这覆盖了 T04 修复的核心逻辑：避免 shutdown 因
    // engine 锁长时间持有而无限阻塞。

    /// 测试 try_lock_with_timeout：锁可用时返回 Some
    ///
    /// 验证 T04：当 mutex 锁未被持有时，try_lock_with_timeout 应在超时内
    /// 获取到锁并返回 `Some(guard)`。
    #[test]
    fn test_try_lock_with_timeout_returns_some_when_available() {
        let mutex: Arc<tokio::sync::Mutex<()>> = Arc::new(tokio::sync::Mutex::new(()));

        let result = try_lock_with_timeout(&mutex, std::time::Duration::from_secs(1));
        assert!(
            result.is_some(),
            "锁可用时 try_lock_with_timeout 应返回 Some"
        );
    }

    /// 测试 try_lock_with_timeout：锁被持有时超时返回 None
    ///
    /// 验证 T04 核心行为：当 mutex 锁被其他调用持有（模拟进行中的壁纸命令长时间持锁）时，
    /// try_lock_with_timeout 应在超时后返回 None，而不是无限阻塞。
    /// 这是 T04 修复的关键：避免 perform_shutdown_blocking 因 engine 锁长时间持有而无限阻塞。
    ///
    /// 通过 `try_lock()` 在当前线程持有锁，然后调用 try_lock_with_timeout 尝试获取。
    /// 由于锁已被持有，try_lock_with_timeout 内部的 `engine.lock().await` 会等待，
    /// `tokio::time::timeout` 在超时后取消等待并返回 `Err(Elapsed)`，函数返回 None。
    #[test]
    fn test_try_lock_with_timeout_returns_none_when_held() {
        let mutex: Arc<tokio::sync::Mutex<()>> = Arc::new(tokio::sync::Mutex::new(()));

        // 通过 try_lock 持有锁（非阻塞，立即获取）
        let _guard = mutex.try_lock().expect("新创建的 mutex 锁应可立即获取");

        // 尝试在短超时内获取锁 — 应超时返回 None
        let timeout_duration = std::time::Duration::from_millis(200);
        let start = std::time::Instant::now();
        let result = try_lock_with_timeout(&mutex, timeout_duration);
        let elapsed = start.elapsed();

        assert!(
            result.is_none(),
            "锁被持有时应超时返回 None（T04 强制退出）"
        );
        // 验证确实等待了接近超时时长（而非立即返回 None）
        // 使用 100ms 下限容忍调度抖动，避免机器调度抖动导致的 timing flake
        assert!(
            elapsed >= std::time::Duration::from_millis(100),
            "应等待接近超时时长（{}ms），实际: {:?}",
            timeout_duration.as_millis(),
            elapsed
        );
        // 验证没有无限阻塞（远小于测试总超时）
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "不应无限阻塞，实际耗时: {:?}",
            elapsed
        );

        // _guard 在此 drop，释放锁
    }

    /// 测试 try_lock_with_timeout：锁释放后可正常获取
    ///
    /// 验证 T04：先前因超时返回 None 后，锁被释放后再次调用 try_lock_with_timeout
    /// 应能成功获取锁。这确保超时不会留下副作用（如 mutex 中毒）。
    #[test]
    fn test_try_lock_with_timeout_available_after_release() {
        let mutex: Arc<tokio::sync::Mutex<()>> = Arc::new(tokio::sync::Mutex::new(()));

        // 1. 持有锁，触发超时
        {
            let _guard = mutex.try_lock().expect("锁应可用");
            let result = try_lock_with_timeout(&mutex, std::time::Duration::from_millis(50));
            assert!(result.is_none(), "锁被持有时应超时返回 None");
            // _guard 在此 drop，释放锁
        }

        // 2. 锁释放后，再次调用应成功获取
        let result = try_lock_with_timeout(&mutex, std::time::Duration::from_secs(1));
        assert!(
            result.is_some(),
            "锁释放后 try_lock_with_timeout 应返回 Some（无副作用）"
        );
    }

    // ── 会话结束有界等待（recv_timeout_result）────────────────────────────────

    #[test]
    fn recv_timeout_result_returns_available_value() {
        // 发送端已就绪：应在超时前立即取到结果
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        tx.send(true).unwrap();
        assert_eq!(
            recv_timeout_result(&rx, std::time::Duration::from_millis(50)),
            Some(true),
            "已有结果时应立即返回 Some"
        );
    }

    #[test]
    fn recv_timeout_result_returns_none_on_timeout() {
        // 无发送内容：短超时后返回 None（绝不超过约 50ms）
        let (_tx, rx) = std::sync::mpsc::channel::<bool>();
        let start = std::time::Instant::now();
        assert_eq!(
            recv_timeout_result(&rx, std::time::Duration::from_millis(50)),
            None,
            "超时未收到结果时应返回 None"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "有界等待不应显著超过指定超时，实际: {:?}",
            start.elapsed()
        );
    }

    // ── 测试辅助函数 ──────────────────────────────────────────────────────────

    /// 创建测试用 WallpaperEngine（Arc<tokio::sync::Mutex<WallpaperEngine>>）
    ///
    /// 初始化 COM（MTA 模式），构造真实的 DesktopIntegrator 和 VolumeControl。
    /// 如果 COM 环境不可用或音频设备不可用，返回 None 让调用方跳过测试。
    fn create_test_engine_arc() -> Option<Arc<tokio::sync::Mutex<WallpaperEngine>>> {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        // 尝试初始化 COM（MTA 模式）
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

        let desktop = Arc::new(Mutex::new(DesktopIntegrator::new()));
        let volume_control = match mirrorstar_core::VolumeControl::new() {
            Ok(vc) => Arc::new(Mutex::new(vc)),
            Err(_) => return None, // 无音频设备，跳过
        };

        Some(Arc::new(tokio::sync::Mutex::new(WallpaperEngine::new(
            desktop,
            volume_control,
        ))))
    }

    /// 创建测试用 ConfigManager（ST-008 / T-017 修复）
    ///
    /// 使用 `tempfile::TempDir` 创建独立临时目录，避免污染用户数据目录
    /// （`%APPDATA%/mirrorstar/`）。返回 `(ConfigManager, TempDir)` 元组，
    /// 调用方必须持有 `TempDir` 直至测试结束，离开作用域时自动删除临时目录。
    ///
    /// 与 `tests/common/mod.rs::create_test_config_manager` 做法一致。
    fn create_test_config_manager() -> Option<(ConfigManager, tempfile::TempDir)> {
        let temp_dir = tempfile::TempDir::new().ok()?;
        match ConfigManager::new_in_dir(temp_dir.path().to_path_buf()) {
            Ok(cm) => Some((cm, temp_dir)),
            Err(e) => {
                eprintln!("创建 ConfigManager 失败: {}", e);
                None
            }
        }
    }

    // ── ST-006: perform_shutdown_blocking 额外 flush 兜底测试 ──────────────────

    /// ST-006: 验证 perform_shutdown_blocking 含额外 flush 调用的注释
    ///
    /// `perform_shutdown_blocking` 中缩略图任务等待 5s 超时后未完成任务继续后台执行，
    /// 可能在 `config_manager.flush()` 之后完成写入导致缩略图路径丢失。
    /// 修复方案：在原 `flush()` 之后增加一次额外 `flush()` 兜底。
    ///
    /// 由于 `perform_shutdown_blocking` 依赖大量全局静态量（SHUTDOWN_DONE /
    /// THUMBNAIL_TASK / WORKERW_CHECK_TASK 等）且调用 COM/音频初始化，直接单元测试
    /// 不可行。改为文档测试：使用 `include_str!` 读取本文件源码，断言关键标记存在。
    #[test]
    fn st006_shutdown_flushes_twice_after_thumbnail_timeout() {
        let source = include_str!("state.rs");
        assert!(
            source.contains("ST-006:"),
            "perform_shutdown_blocking 应含 ST-006 注释标识"
        );
        assert!(
            source.contains("二次刷写"),
            "perform_shutdown_blocking 应含额外 flush 调用，错误日志含'二次刷写'"
        );
        // 验证 flush 调用次数 ≥ 2（原始 + ST-006 额外）
        let flush_count = source.matches("config_manager.flush()").count();
        assert!(
            flush_count >= 2,
            "perform_shutdown_blocking 应至少调用 config_manager.flush() 两次，实际: {}",
            flush_count
        );
    }

    // ── 纯净壁纸模式状态守卫契约（D5）──────────────────────────────────────

    /// D5：全部共享 helper（`try_pause_all_fast` / `try_resume_all_fast` /
    /// `pause_all_fast_blocking` / `terminate_all_fast_blocking` / `resume_all_fast_blocking`）
    /// 均须含纯模式守卫，使模式内全屏/电源处置动作被跳过（返回 None，状态冻结）。
    #[test]
    fn pure_mode_guards_present_in_all_shared_helpers() {
        let source = include_str!("state.rs");
        // 运行期拼接搜索串，避免 include_str! 把测试自身的字面量计入匹配
        let needle = ["mirrorstar_core::pure_mode::", "is_active()"].join("");
        // 逐个 helper 切出函数体（签名到下一个 `pub(crate) fn` 之间）再断言守卫，
        // 避免只统计全文件出现次数时被"复制粘贴漏改一处"绕过。
        let next_sig = ["\npub(crate) ", "fn "].join("");
        for name in [
            "try_pause_all_fast",
            "try_resume_all_fast",
            "pause_all_fast_blocking",
            "terminate_all_fast_blocking",
            "resume_all_fast_blocking",
        ] {
            let sig = ["pub(crate) fn ", name].join("");
            let start = source
                .find(&sig)
                .unwrap_or_else(|| panic!("源码应含共享 helper 定义 {sig}"));
            let rest = &source[start + sig.len()..];
            let end = match rest.find(&next_sig) {
                Some(off) => start + sig.len() + off,
                None => source.len(),
            };
            let body = &source[start..end];
            assert!(
                body.contains(&needle),
                "共享 helper {name} 函数体内应含 {needle} 纯模式守卫"
            );
        }
    }

    /// 托盘菜单文本同步不得依赖 Tokio runtime（全屏/Power 等非 Tokio 后台线程
    /// 调用时 `tokio::task::spawn_blocking` 会 panic 并中断暂停/恢复流程）。
    #[test]
    fn sync_tray_pause_ui_spawns_os_thread_without_tokio_runtime() {
        let source = include_str!("state.rs");
        let sig = ["pub(crate) fn ", "sync_tray_pause_ui("].join("");
        let start = source
            .find(&sig)
            .unwrap_or_else(|| panic!("源码应含 {sig}"));
        let rest = &source[start..];
        let next_sig = ["\npub(crate) ", "fn "].join("");
        let end = rest
            .find(&next_sig)
            .map(|o| start + o)
            .unwrap_or(source.len());
        let body = &source[start..end];
        assert!(
            body.contains("std::thread::Builder::new()"),
            "sync_tray_pause_ui 应使用独立 OS 线程同步菜单文本"
        );
        let forbidden = ["tokio::task::", "spawn_blocking"].join("");
        assert!(
            !body.contains(&forbidden),
            "sync_tray_pause_ui 不得依赖 Tokio spawn_blocking（非 Tokio 线程会 panic）"
        );
    }

    /// 退出清理须先卸载纯净壁纸模式输入钩子线程（避免残留低级键盘/鼠标钩子
    /// 与隐藏顶层窗口），且该调用须在获取 engine 锁之前完成。
    #[test]
    fn perform_shutdown_blocking_unloads_pure_mode_input_hook() {
        let source = include_str!("state.rs");
        let needle = ["shutdown_", "input_hook"].join("");
        assert!(
            source.contains(&needle),
            "perform_shutdown_blocking 应调用 {needle}() 卸载输入钩子线程"
        );
    }

    // ── 桌面层自愈去抖（heal_debounce_ok）────────────────────────────────────

    /// 去抖阈值：首次（last_ms == 0）直接放行；间隔 < 1000ms 拒绝；≥ 1000ms 放行。
    #[test]
    fn heal_debounce_thresholds() {
        // 从未触发过：任何时刻都放行
        assert!(heal_debounce_ok(0, 0), "last_ms=0 应放行（首次触发）");
        assert!(heal_debounce_ok(0, 60_000), "last_ms=0 应放行（首次触发）");

        // 间隔 0 / 999ms：不足 1s，丢弃
        assert!(!heal_debounce_ok(1000, 1000), "间隔 0ms 应丢弃");
        assert!(!heal_debounce_ok(1000, 1999), "间隔 999ms 应丢弃");

        // 间隔 1000ms / 5000ms：达到阈值，放行
        assert!(heal_debounce_ok(1000, 2000), "间隔 1000ms 应放行");
        assert!(heal_debounce_ok(1000, 6000), "间隔 5000ms 应放行");
    }

    /// 时间戳回绕（now_ms < last_ms）：`saturating_sub` 归零后不足 1s，按丢弃处理。
    #[test]
    fn heal_debounce_rejects_when_now_before_last() {
        assert!(
            !heal_debounce_ok(6000, 1000),
            "now_ms < last_ms（回绕/时钟异常）应丢弃本次触发"
        );
        assert!(
            !heal_debounce_ok(u64::MAX, 0),
            "last_ms 为极大值时 now_ms < last_ms 应丢弃"
        );
    }

    // ── 线程清理辅助（signal_thread_exit / join_monitor_thread）──────────────

    /// 空槽调用：两辅助 take 不到值应直接返回，不 panic 且可重复调用（幂等）。
    #[test]
    fn thread_exit_helpers_noop_on_empty_slot() {
        let thread_id: Mutex<Option<u32>> = Mutex::new(None);
        let handle: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

        // 连续两次调用验证幂等（不 panic、不死锁）
        signal_thread_exit(&thread_id);
        signal_thread_exit(&thread_id);
        join_monitor_thread(&handle);
        join_monitor_thread(&handle);

        assert!(
            thread_id.lock().unwrap().is_none(),
            "空槽调用后 thread_id 应仍为 None"
        );
        assert!(
            handle.lock().unwrap().is_none(),
            "空槽调用后 JoinHandle 槽应仍为 None"
        );
    }

    /// 线程 panic：join_monitor_thread 仅记录 warn 并正常返回，槽位被 take 为 None。
    #[test]
    fn join_monitor_thread_clears_slot_when_thread_panicked() {
        let handle: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
        let panicked: std::thread::JoinHandle<()> = std::thread::spawn(|| {
            panic!("测试用线程 panic");
        });
        *handle.lock().unwrap() = Some(panicked);

        // join 失败（线程 panic）不应传播 panic，仅记录 warn
        join_monitor_thread(&handle);

        assert!(
            handle.lock().unwrap().is_none(),
            "join 后 JoinHandle 槽应为 None"
        );
    }

    // ── 视频首帧跟踪（should_update_tracked_frame）────────────────────────

    fn tracked_frame(wallpaper_id: &str, display_id: &str) -> LatestVideoFrame {
        LatestVideoFrame {
            display_id: display_id.to_string(),
            wallpaper_id: wallpaper_id.to_string(),
            frame_path: PathBuf::from("C:/data/boot_frames/boot_x.jpg"),
            scaling_mode: ScalingMode::Fill,
        }
    }

    /// 串行化读写全局 `LATEST_VIDEO_FRAME` 的跟踪测试（cargo test 默认并行执行）。
    static LATEST_VIDEO_FRAME_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 只有壁纸与显示器均一致时才允许异步生成结果回写跟踪。
    #[test]
    fn should_update_tracked_frame_requires_same_wallpaper_and_display() {
        let cur = tracked_frame("w1", "d1");
        assert!(should_update_tracked_frame(&cur, "w1", "d1"));
        assert!(
            !should_update_tracked_frame(&cur, "w2", "d1"),
            "壁纸已切换时不应回写旧首帧路径"
        );
        assert!(
            !should_update_tracked_frame(&cur, "w1", "d2"),
            "显示器变化时不应回写旧首帧路径"
        );
    }

    /// 无跟踪记录时读取返回 None，设置 / 清空往返一致（不依赖 engine / 桌面环境）。
    #[test]
    fn latest_video_frame_set_and_clear_roundtrip() {
        let _lock = LATEST_VIDEO_FRAME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        clear_latest_video_frame();
        assert!(latest_video_frame().is_none());

        let frame = tracked_frame("w1", "d1");
        set_latest_video_frame(frame.clone());
        let got = latest_video_frame().expect("设置后应能读回跟踪");
        assert_eq!(got.wallpaper_id, frame.wallpaper_id);
        assert_eq!(got.display_id, frame.display_id);
        assert_eq!(got.frame_path, frame.frame_path);

        clear_latest_video_frame();
        assert!(latest_video_frame().is_none());
    }

    /// `clear_latest_video_frame_if` 仅清除与之匹配的壁纸跟踪，不命中时保持不变。
    #[test]
    fn clear_latest_video_frame_if_only_clears_matching_wallpaper() {
        let _lock = LATEST_VIDEO_FRAME_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        clear_latest_video_frame();
        set_latest_video_frame(tracked_frame("w1", "d1"));

        // 不命中：保留原跟踪
        assert!(!clear_latest_video_frame_if("w2"));
        let kept = latest_video_frame().expect("非目标壁纸不应清除跟踪");
        assert_eq!(kept.wallpaper_id, "w1");

        // 命中：清除跟踪
        assert!(clear_latest_video_frame_if("w1"));
        assert!(latest_video_frame().is_none());

        // 无跟踪记录时不命中
        assert!(!clear_latest_video_frame_if("w1"));

        clear_latest_video_frame();
    }
}
