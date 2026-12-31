//! UI 子进程管理器与协议桥（Task 2）。
//!
//! # 职责
//!
//! 主窗口 UI 迁到独立原生子进程（`mirrorstar-ui.exe`，由 Task 3 创建）后，本模块在 Tauri
//! 壳侧集中托管其生命周期与协议：
//!
//! - [`UiProcessManager`]：spawn / 握手 / stdio 接线 / 异常退出处理 / 空闲退出 / 单实例。
//! - [`bridge`]：命令桥（`ui_proto` 请求 → 现有 `commands::*`，业务逻辑零复制）与
//!   事件桥（壳侧 [`bridge::FORWARDED_EVENTS`] 中登记的事件 → 协议推送，惰性转发）。
//!
//! # 唯一主窗口（Task 10）
//!
//! 原生 UI 子进程即**唯一主窗口**：托盘"打开主窗口"始终拉起/唤显 `mirrorstar-ui.exe`，
//! **不再创建 WebView2 主窗口**（旧 WebView2 主窗口路径已随 Task 10 移除）。进程按需拉起、
//! 窗口隐藏超时后回收（见下"空闲退出"）。
//!
//! # 空闲退出（SubTask 2.5）
//!
//! 阈值由环境变量 `MIRRORSTAR_UI_IDLE_TIMEOUT_SECS` 配置，默认 300 秒。**选环境变量而非
//! 配置文件**：该项是运行期资源策略（非用户可见设置），不进入 `AppConfig`（避免为纯优化
//! 参数污染用户配置文件与前端设置模型）；环境变量便于测试与运维覆盖。
//!
//! 计时来源：UI 进程在窗口隐藏/显示时上报 [`ControlAction::WindowHidden`] /
//! [`ControlAction::WindowShown`]，壳侧据此启停计时；超时后向 UI 进程发 `Exit` 并回收进程，
//! 内存归零，下次打开可再次按需拉起。重复打开请求不会产生第二个实例（[`Self::ensure_running`]
//! 的单槽位判定）。
//!
//! 该计时仅覆盖"托盘左键隐藏 / 壳侧 `Hide`"等**保留进程**的隐藏路径。用户点击主窗口
//! 关闭按钮或按 Alt+F4 时，UI 侧自行退出事件循环结束进程（见 `mirrorstar-ui` 的
//! `on_close_requested`），壳侧协议泵在 stdio EOF 后经 [`UiProcessManager::on_pump_exit`]
//! 清理运行槽位，无需等待空闲超时。
//!
//! # 窗口显隐与前台策略（SubTask 2.6）
//!
//! 壳侧**只发送控制消息**，不直接操作窗口。UI 收到 `Show` / `Toggle` 后按可见性状态
//! 显示/还原/隐藏；**用户主动唤起（托盘 / 菜单 / 二次启动）会置前并聚焦**，使任务栏按钮
//! 恢复「一次点击最小化」的原生语义。跨进程聚焦由壳侧
//! `AllowSetForegroundWindow(ui_pid)`（仅 UI 已运行时，在托盘事件线程上调用）+ UI 侧 `SetForegroundWindow` 协作完成；受 Windows
//! 前台锁限制时仅记录日志、不阻断显示。壳侧不感知窗口最终可见性，只依据 UI 上报的
//! `WindowShown` / `WindowHidden` 维护空闲计时。
//!
//! ## 纯净模式 / 全屏检测是否依赖主窗口（结论）
//!
//! **不依赖**。`platform/pure_mode.rs` 与 `platform/fullscreen.rs` 均以"引擎状态 +
//! `GetForegroundWindow()`"工作，不查询主窗口是否存在：
//! - 纯净模式进入/退出只操作引擎与 WorkerW，与主窗口无关；
//! - 全屏检测对前台窗口做类名/标题判定，主窗口仅作为"自身窗口"被**标题**匹配排除
//!   （`is_self_window_title` 匹配 "镜星壁纸" / "MirrorStar Wallpaper"）。
//! - 原"全屏时最小化主窗口 / 退出全屏恢复主窗口"逻辑已随 Task 10 移除——不再有 Tauri
//!   主窗口需要最小化或恢复。
//!
//! 因此不破坏现有前台策略。原生 UI 窗口标题保持"镜星壁纸"，被全屏检测按标题精确排除，
//! 因此用户主动唤起时置前聚焦也不会被误判为全屏应用而暂停壁纸。
//!
//! # 应用清单（SubTask 2.7）
//!
//! `mirrorstar-ui.exe` **必须自带应用清单**（`comctl32 v6` 的 side-by-side 依赖 +
//! `PerMonitorV2` DPI 感知），否则 release 导入 `comctl32!TaskDialogIndirect` 会在加载期
//! 失败（`STATUS_ENTRYPOINT_NOT_FOUND` `0xC0000139`）。
//!
//! - 实现：`crates/mirrorstar-ui/build.rs`（`/MANIFEST:EMBED` +
//!   `/MANIFESTINPUT:<app.manifest>`，清单见同目录 `app.manifest`）。
//! - Tauri 侧（本 crate）自身清单由 `tauri-build` 自动注入（`build.rs` 调用
//!   `tauri_build::try_build()`），已满足要求，无需手工处理。

mod bridge;
mod paths;

use std::ffi::c_void;
use std::io::{BufReader, BufWriter};
use std::os::windows::io::AsRawHandle;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tauri::AppHandle;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use mirrorstar_core::ui_proto::framing::{write_message, MessageReceiver};
use mirrorstar_core::ui_proto::{
    capability, ControlAction, Hello, UiControl, UiMessage, PROTOCOL_VERSION,
};
use mirrorstar_core::MirrorStarError;

pub use bridge::install_event_forwarding;

use paths::resolve_ui_exe;

/// 空闲退出阈值的环境变量名（单位：秒）。
pub const IDLE_TIMEOUT_ENV: &str = "MIRRORSTAR_UI_IDLE_TIMEOUT_SECS";
/// 空闲退出默认阈值（秒）。
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
/// 空闲检查周期（秒）。设为阈值的 1/10 量级，兼顾及时性与空转开销。
pub const IDLE_TICK_SECS: u64 = 30;

/// 握手超时：`mirrorstar-ui.exe` 冷启动（加载 Slint + 软件渲染）可能较慢，给足余量；
/// 超时即判定异常并终止，避免壳侧无限等待。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 握手分片轮询间隔（SD-34）：握手在不持 `state` 锁的情况下分片等待，每片之间检查
/// 是否已被 `shutdown()` 取消，使退出路径最多等待一个分片即可中止（而非 10s 超时）。
const HANDSHAKE_POLL: Duration = Duration::from_millis(100);
/// 协议泵轮询间隔：用于在无消息时周期性检查退出/停止条件，避免无限阻塞。
const PUMP_POLL: Duration = Duration::from_millis(1000);
/// 托盘左键切换的最小间隔：吞掉双击/系统级重复点击，避免窗口来回闪动。
const TRAY_TOGGLE_DEBOUNCE: Duration = Duration::from_millis(300);

/// 解析空闲阈值；非法/缺失时回退默认值。
pub fn idle_timeout_from(value: Option<&str>, default: Duration) -> Duration {
    value
        .map(str::trim)
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or(default)
}

/// 空闲退出判定（纯函数，便于单测）。
///
/// 仅当**进程在运行**且**窗口已隐藏**且**隐藏时长 ≥ 阈值**时返回 true。
pub fn should_exit_idle(running: bool, hidden_for: Option<Duration>, timeout: Duration) -> bool {
    running && hidden_for.is_some_and(|d| d >= timeout)
}

/// 托盘左键切换的防抖判定（纯函数，便于单测）。
///
/// 首次点击（`last` 为 `None`）或距上次已满 `min_gap` 时放行。
fn should_accept_tray_toggle(last: Option<Instant>, now: Instant, min_gap: Duration) -> bool {
    match last {
        None => true,
        Some(last) => now.saturating_duration_since(last) >= min_gap,
    }
}

/// 上次托盘左键切换被受理的时刻。
static LAST_TRAY_TOGGLE: Mutex<Option<Instant>> = Mutex::new(None);

/// 全局单例：在 `run()` 中初始化一次，之后由托盘/事件桥/空闲任务共享。
static MANAGER: OnceLock<Arc<UiProcessManager>> = OnceLock::new();

/// 初始化并注册全局 UI 进程管理器（幂等：重复调用返回既有实例）。
pub fn init() -> Arc<UiProcessManager> {
    if let Some(existing) = MANAGER.get() {
        return existing.clone();
    }
    let exe = resolve_ui_exe();
    let timeout = idle_timeout_from(
        std::env::var(IDLE_TIMEOUT_ENV).ok().as_deref(),
        Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
    );
    let manager = Arc::new(UiProcessManager::new(exe, timeout));
    let _ = MANAGER.set(manager.clone());
    manager
}

/// 取全局管理器（`init` 之前为 `None`）。
pub fn manager() -> Option<Arc<UiProcessManager>> {
    MANAGER.get().cloned()
}

/// 启动空闲退出检查后台线程（setup 中调用一次）。
///
/// 周期为 [`IDLE_TICK_SECS`]。线程持有管理器的强引用且 detached，随进程退出而结束。
pub fn spawn_idle_tick(manager: Arc<UiProcessManager>) {
    let interval = Duration::from_secs(IDLE_TICK_SECS);
    let spawn = std::thread::Builder::new()
        .name("mirrorstar-ui-idle".to_string())
        .spawn(move || loop {
            std::thread::sleep(interval);
            manager.tick_idle();
        });
    if let Err(e) = spawn {
        tracing::warn!(error = %e, "启动 UI 空闲检查线程失败（空闲退出不可用）");
    }
}

/// 托盘"打开主窗口"的统一入口：拉起/唤显原生 UI 子进程。
///
/// 集中在此处，调用方（托盘菜单 / 托盘左键 / 测试 autoshow）无需各自判断。
/// 管理器未初始化时仅记录警告（不影响壁纸与托盘）。
pub fn open_main_window(app: &AppHandle) {
    match manager() {
        Some(manager) => {
            // 仅对已在运行的 UI 进程精确授权；冷启动时 pid 未知，由 UI 侧的
            // AttachThreadInput 兜底（见 `mirrorstar_ui::focus::activate`）。
            if let Some(pid) = manager.running_pid() {
                allow_foreground(pid);
            }
            manager.request_show(app);
        }
        None => tracing::warn!("请求打开主窗口，但 UI 进程管理器未初始化"),
    }
}

/// 托盘左键"切换主窗口"的统一入口（显示/还原/置前/隐藏由 UI 判定）。
///
/// 含 300ms 防抖：双击或系统级重复点击只受理首次。管理器未初始化时仅记录警告
/// （不影响壁纸与托盘）。
pub fn toggle_main_window(app: &AppHandle) {
    let now = Instant::now();
    let accepted = {
        let mut last = LAST_TRAY_TOGGLE.lock().unwrap_or_else(|e| e.into_inner());
        if should_accept_tray_toggle(*last, now, TRAY_TOGGLE_DEBOUNCE) {
            *last = Some(now);
            true
        } else {
            false
        }
    };
    if !accepted {
        tracing::debug!("托盘左键切换在防抖窗口内被忽略");
        return;
    }
    match manager() {
        Some(manager) => {
            if let Some(pid) = manager.running_pid() {
                allow_foreground(pid);
            }
            manager.request_toggle(app);
        }
        None => tracing::warn!("请求切换主窗口，但 UI 进程管理器未初始化"),
    }
}

/// 允许 UI 子进程把主窗口置为前台（按 pid 精确授权，best-effort）。
///
/// 必须在**处理用户点击的线程**上调用（托盘事件由 Tauri 主线程派发）：此时进程通常具备
/// 前台切换权限；若拖到子线程再授权，跨进程置前会被 Windows 前台锁拒绝。
/// 仅对**已在运行**的 UI 进程授权（冷启动 pid 未知，由 UI 侧 AttachThreadInput 兜底），
/// 避免使用 `ASFW_ANY` 扩大授权范围。授权失败仅记 DEBUG——窗口仍会正常显示/置前。
fn allow_foreground(pid: u32) {
    // SAFETY: 仅向目标进程授予置前权限，不修改任何窗口状态；下一次前台切换后权限自然失效。
    if let Err(error) = unsafe { AllowSetForegroundWindow(pid) } {
        tracing::debug!(pid, error = %error, "授权 UI 进程置前失败（窗口仍会显示）");
    }
}

/// 壳侧 Job Object 守卫：为 UI 子进程建立 `KILL_ON_JOB_CLOSE` 作业。
///
/// 作用域是**壳进程生命周期**：壳退出/崩溃时内核关闭本句柄并终止作业内全部进程，从而回收
/// UI 子进程及其后代——UI 再 spawn 的预览 `mpv` 与 `msedgewebview2` 会因 Job 继承同属本
/// 作业（Windows 8+ 支持嵌套 Job，UI 侧为 mpv 自建的 Job 与之叠加不冲突）。UI 进程自身崩溃
/// 时的兜底回收仍由各自的 Job 负责，二者互补。
struct UiJobGuard {
    /// 原始句柄以 `isize` 保存：`HANDLE` 内部是裸指针（`!Send`/`!Sync`），而本管理器需经
    /// `Arc`/`Weak` 跨线程共享，故不直接持有 `HANDLE`。
    handle: isize,
}

impl UiJobGuard {
    /// 创建并配置作业；失败仅告警返回 `None`（降级为无内核兜底，不阻断 UI 拉起）。
    fn new() -> Option<Self> {
        let handle = match unsafe { CreateJobObjectW(None, None) } {
            Ok(h) => h.0 as isize,
            Err(e) => {
                tracing::warn!(error = %e, "创建 UI Job Object 失败（壳退出时无内核级兜底回收）");
                return None;
            }
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Err(e) = unsafe {
            SetInformationJobObject(
                HANDLE(handle as *mut c_void),
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } {
            tracing::warn!(error = %e, "配置 UI Job Object 失败（壳退出时无内核级兜底回收）");
            unsafe {
                let _ = CloseHandle(HANDLE(handle as *mut c_void));
            }
            return None;
        }
        Some(Self { handle })
    }

    /// 尽力把已 spawn 的子进程关联到作业。
    fn assign(&self, child: &Child) -> Result<(), MirrorStarError> {
        let process = HANDLE(child.as_raw_handle());
        unsafe { AssignProcessToJobObject(HANDLE(self.handle as *mut c_void), process) }.map_err(
            |e| {
                MirrorStarError::ProcessSpawnFailed(format!("AssignProcessToJobObject 失败: {}", e))
            },
        )
    }
}

impl Drop for UiJobGuard {
    fn drop(&mut self) {
        // 关闭作业句柄：因 KILL_ON_JOB_CLOSE，作业内残留进程被内核终止。
        unsafe {
            let _ = CloseHandle(HANDLE(self.handle as *mut c_void));
        }
    }
}

/// 正在运行的 UI 进程句柄（单槽位，保证同一时刻至多一个实例）。
struct RunningUi {
    pid: u32,
    child: Child,
    /// 协议写入端（stdin）；泵线程与事件转发共享。
    writer: Arc<Mutex<BufWriter<std::process::ChildStdin>>>,
    /// 壳侧 Job Object（`KILL_ON_JOB_CLOSE`）；创建/关联失败时为 `None`。
    _job: Option<UiJobGuard>,
}

/// 已 spawn、待握手/登记的 UI 子进程（SD-34：与锁分离，握手阶段不持锁）。
struct SpawnedUi {
    pid: u32,
    child: Child,
    writer: Arc<Mutex<BufWriter<std::process::ChildStdin>>>,
    receiver: MessageReceiver,
    job: Option<UiJobGuard>,
}

/// UI 进程槽位状态机（SD-34）。
///
/// 冷启动握手可能长达 [`HANDSHAKE_TIMEOUT`]（UI 加载慢 / 卡死），因此握手期间只写入
/// `Starting` 占位并**释放锁**：`is_running` / `running_pid` / `send` 等只读查询只做
/// 短暂加锁，不会被握手阻塞（否则主线程托盘路径与事件转发线程会被卡住数秒）。
enum UiState {
    /// 未运行。
    Stopped,
    /// 冷启动握手进行中：子进程已 spawn（`pid` 可用），握手由认领启动权的线程在锁外执行。
    Starting { pid: u32, cancelled: bool },
    /// 握手完成，协议泵运行中。
    Running(RunningUi),
}

/// 给定的启动占位是否仍属于 `pid` 且未被取消。
fn starting_claim_active(state: &UiState, pid: u32) -> bool {
    matches!(state, UiState::Starting { pid: p, cancelled: false } if *p == pid)
}

/// UI 子进程管理器。
pub struct UiProcessManager {
    /// 至多一个运行实例的槽位状态机。
    state: Mutex<UiState>,
    /// `Starting` 结束（`Running` / `Stopped`）时唤醒并发 `ensure_running` 的等待者。
    state_cv: Condvar,
    /// 已解析的可执行文件路径。
    exe: std::path::PathBuf,
    /// 空闲退出阈值。
    idle_timeout: Duration,
    /// 主窗口最近一次隐藏时刻；`None` = 窗口可见（或未运行），不计时。
    last_hidden_at: Mutex<Option<Instant>>,
}

impl UiProcessManager {
    fn new(exe: std::path::PathBuf, idle_timeout: Duration) -> Self {
        Self {
            state: Mutex::new(UiState::Stopped),
            state_cv: Condvar::new(),
            exe,
            idle_timeout,
            last_hidden_at: Mutex::new(None),
        }
    }

    /// 加锁读取槽位状态（中毒恢复，与其余锁一致）。
    fn lock_state(&self) -> std::sync::MutexGuard<'_, UiState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 是否有 UI 进程在运行。
    ///
    /// 仅 `Running` 视为运行：`Starting` 握手尚未完成，事件惰性丢弃（不写入尚未
    /// 完成握手的管道）。锁只在读取时短暂持有，不会被冷启动握手阻塞（SD-34）。
    pub fn is_running(&self) -> bool {
        matches!(&*self.lock_state(), UiState::Running(_))
    }

    /// 当前运行实例的 pid；未运行时 `None`。
    ///
    /// 用于托盘路径的**精确前台授权**（`AllowSetForegroundWindow(pid)`）：
    /// `Starting` 阶段 pid 已确定（子进程已 spawn），同样返回以便冷启动期间再次
    /// 唤起也能授权。
    pub fn running_pid(&self) -> Option<u32> {
        match &*self.lock_state() {
            UiState::Running(running) => Some(running.pid),
            UiState::Starting { pid, .. } => Some(*pid),
            UiState::Stopped => None,
        }
    }

    /// 请求显示主窗口：确保进程已拉起，然后发送 `Show` 控制消息。
    ///
    /// **非阻塞**：拉进程 + 握手在独立线程执行，避免阻塞托盘事件所在的主线程。
    /// 重复请求不会产生第二个实例（[`Self::ensure_running`] 单槽位判定）。
    pub fn request_show(self: &Arc<Self>, app: &AppHandle) {
        self.mark_shown();
        let manager = Arc::clone(self);
        let app = app.clone();
        let spawn = std::thread::Builder::new()
            .name("mirrorstar-ui-spawn".to_string())
            .spawn(move || match manager.ensure_running(&app) {
                Ok(pid) => {
                    tracing::info!(pid, "UI 进程已就绪，发送显示指令");
                    let show = UiMessage::Control(UiControl {
                        action: ControlAction::Show,
                    });
                    if let Err(e) = manager.send(&show) {
                        tracing::warn!(error = %e, "发送显示指令失败");
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, exe = %manager.exe.display(), "拉起 UI 进程失败（不影响壁纸与托盘）");
                }
            });
        if let Err(e) = spawn {
            tracing::warn!(error = %e, "创建 UI 进程拉起线程失败");
        }
    }

    /// 请求切换主窗口：确保进程已拉起，然后发送 `Toggle` 控制消息。
    ///
    /// 与 [`Self::request_show`] 的区别：**不调用 `mark_shown`**——窗口最终可见性由 UI
    /// 侧上报的 `WindowShown` / `WindowHidden` 决定（一次 Toggle 可能隐藏窗口）。
    /// **非阻塞**：拉进程 + 握手在独立线程执行，避免阻塞托盘事件所在的主线程。
    pub fn request_toggle(self: &Arc<Self>, app: &AppHandle) {
        let manager = Arc::clone(self);
        let app = app.clone();
        let spawn = std::thread::Builder::new()
            .name("mirrorstar-ui-toggle".to_string())
            .spawn(move || match manager.ensure_running(&app) {
                Ok(pid) => {
                    tracing::info!(pid, "UI 进程已就绪，发送切换指令");
                    let toggle = UiMessage::Control(UiControl {
                        action: ControlAction::Toggle,
                    });
                    if let Err(e) = manager.send(&toggle) {
                        tracing::warn!(error = %e, "发送切换指令失败");
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, exe = %manager.exe.display(), "拉起 UI 进程失败（不影响壁纸与托盘）");
                }
            });
        if let Err(e) = spawn {
            tracing::warn!(error = %e, "创建 UI 进程切换线程失败");
        }
    }

    /// 确保 UI 进程在运行：已在运行则直接返回其 pid；否则 spawn + 握手 + 启泵。
    ///
    /// # 锁范围（SD-34）
    ///
    /// 仅 spawn 与状态登记短暂持锁；最长 [`HANDSHAKE_TIMEOUT`] 的 Hello 握手在锁外执行
    /// （槽位以 `Starting` 占位）。并发的 `ensure_running` 在 `state_cv` 上等待占位落地
    /// 后复用同一实例，仍保证「至多一个实例」；`is_running` / `running_pid` 只短暂加锁，
    /// 不会被慢冷启动阻塞。
    fn ensure_running(self: &Arc<Self>, app: &AppHandle) -> Result<u32, MirrorStarError> {
        // 阶段 1（持锁，短）：复用运行实例 / 等待并发冷启动握手结束 / 认领启动权 spawn。
        let spawned = {
            let mut state = self.lock_state();
            loop {
                match &*state {
                    UiState::Running(running) => return Ok(running.pid),
                    UiState::Starting { .. } => {
                        state = self.state_cv.wait(state).unwrap_or_else(|e| e.into_inner());
                    }
                    UiState::Stopped => break,
                }
            }
            let spawned = self.spawn_child()?;
            *state = UiState::Starting {
                pid: spawned.pid,
                cancelled: false,
            };
            spawned
        };
        let SpawnedUi {
            pid,
            mut child,
            writer,
            receiver,
            job,
        } = spawned;

        // 阶段 2（不持锁）：Hello 握手。分片轮询以响应 shutdown 取消。
        let hello = match self.perform_handshake(&writer, &receiver, pid) {
            Ok(hello) => hello,
            Err(e) => {
                if self.starting_cancelled(pid) {
                    tracing::info!(pid, "UI 进程冷启动已被 shutdown 取消，回收子进程");
                } else {
                    tracing::error!(error = %e, "等待 UI 进程握手超时或失败");
                }
                let _ = child.kill();
                let _ = child.wait();
                self.finish_starting(pid);
                return Err(e);
            }
        };
        tracing::info!(
            pid,
            client = %hello.client,
            capabilities = hello.capabilities,
            "UI 进程握手成功"
        );

        // 阶段 3（持锁，短）：登记 Running 并启动协议泵线程。
        let mut state = self.lock_state();
        if !starting_claim_active(&state, pid) {
            // 握手完成前已被 shutdown 取消：回收子进程并保持 Stopped。
            drop(state);
            tracing::info!(pid, "UI 进程握手完成时已被取消（shutdown），回收子进程");
            let _ = child.kill();
            let _ = child.wait();
            self.finish_starting(pid);
            return Err(MirrorStarError::ProcessSpawnFailed(
                "UI 进程冷启动在握手期间被取消".to_string(),
            ));
        }
        *state = UiState::Running(RunningUi {
            pid,
            child,
            writer: writer.clone(),
            _job: job,
        });

        // 协议泵线程：持续消费 UI → 壳 的请求并回响应；UI 侧上报的窗口可见性控制在此更新计时。
        // 用 `Weak` 回指管理器，避免"管理器 → 线程 → 管理器"的强引用环。
        let weak = Arc::downgrade(self);
        let app_for_pump = app.clone();
        let pump = std::thread::Builder::new()
            .name("mirrorstar-ui-pump".to_string())
            .spawn(move || pump_loop(receiver, writer, app_for_pump, weak, pid));
        if let Err(e) = pump {
            tracing::error!(error = %e, "启动 UI 协议泵线程失败，回收进程");
            if let UiState::Running(mut running) = std::mem::replace(&mut *state, UiState::Stopped)
            {
                let _ = running.child.kill();
                let _ = running.child.wait();
            }
            self.state_cv.notify_all();
            return Err(MirrorStarError::ProcessSpawnFailed(format!(
                "启动协议泵线程失败: {}",
                e
            )));
        }
        self.state_cv.notify_all();
        Ok(pid)
    }

    /// spawn UI 子进程并搭好管道 / 读取线程 / Job 守卫（仍处于 `Stopped` 时调用）。
    ///
    /// 任一步失败均回收已 spawn 的子进程并返回错误，不修改槽位状态。
    fn spawn_child(&self) -> Result<SpawnedUi, MirrorStarError> {
        let mut child = Command::new(&self.exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // stderr 继承：UI 进程日志与主进程共用同一控制台/日志重定向目标。
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                MirrorStarError::ProcessSpawnFailed(format!(
                    "启动 {} 失败: {}",
                    self.exe.display(),
                    e
                ))
            })?;
        let pid = child.id();

        // 壳侧 Job Object：把 UI 子进程纳入 `KILL_ON_JOB_CLOSE` 作业，壳进程退出/崩溃时
        // 由内核兜底回收 UI 及其全部后代（UI 再 spawn 的预览 mpv / msedgewebview2 因 Job
        // 继承同属本作业）。**尽力而为**：若壳自身已处于不允许嵌套的 Job 中，关联会失败，
        // 此时仅告警不阻断（退化为原有"下次启动清理"路径）。
        let job = UiJobGuard::new();
        if let Some(job) = job.as_ref() {
            if let Err(e) = job.assign(&child) {
                tracing::warn!(
                    error = %e,
                    "UI 子进程纳入 Job Object 失败（壳退出时无内核级兜底回收）"
                );
            }
        }

        // 取管道句柄（piped 时必存在）。
        let stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(MirrorStarError::ProcessSpawnFailed(
                    "UI 进程 stdin 管道缺失".to_string(),
                ));
            }
        };
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(MirrorStarError::ProcessSpawnFailed(
                    "UI 进程 stdout 管道缺失".to_string(),
                ));
            }
        };
        let writer = Arc::new(Mutex::new(BufWriter::new(stdin)));
        // 读取端交给 Task 1 的带超时接收器（独立读取线程）。
        let receiver = MessageReceiver::spawn(BufReader::new(stdout));
        Ok(SpawnedUi {
            pid,
            child,
            writer,
            receiver,
            job,
        })
    }

    /// 执行 Hello 握手（不持 `state` 锁，最长 [`HANDSHAKE_TIMEOUT`]）。
    ///
    /// 双方各发一次、各读一次 Hello。等待分片为 [`HANDSHAKE_POLL`]，每片之间检查
    /// 启动占位是否已被 `shutdown()` 取消，保证退出路径不被慢启动拖住。
    fn perform_handshake(
        &self,
        writer: &Arc<Mutex<BufWriter<std::process::ChildStdin>>>,
        receiver: &MessageReceiver,
        pid: u32,
    ) -> Result<Hello, MirrorStarError> {
        let our_hello = UiMessage::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            capabilities: capability::EVENT_PUSH | capability::REQUEST_RESPONSE,
            client: "mirrorstar-wallpaper".to_string(),
        });
        self.write_to(writer, &our_hello)?;

        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        loop {
            if self.starting_cancelled(pid) {
                return Err(MirrorStarError::ProcessSpawnFailed(
                    "UI 进程冷启动被 shutdown 取消".to_string(),
                ));
            }
            let remaining = match deadline.checked_duration_since(Instant::now()) {
                Some(remaining) => remaining,
                None => {
                    return Err(MirrorStarError::IpcTimeout(format!(
                        "等待 UI 协议消息超时（{}ms）",
                        HANDSHAKE_TIMEOUT.as_millis()
                    )))
                }
            };
            match receiver.recv_timeout(remaining.min(HANDSHAKE_POLL)) {
                Ok(UiMessage::Hello(hello)) => {
                    if hello.protocol_version != PROTOCOL_VERSION {
                        // 版本不匹配：双方以明确错误终止并记录日志。
                        tracing::error!(
                            their = hello.protocol_version,
                            ours = PROTOCOL_VERSION,
                            client = %hello.client,
                            "UI 协议版本不匹配，终止本次握手"
                        );
                        return Err(MirrorStarError::IpcError(format!(
                            "UI 协议版本不匹配（UI={} 壳={}）",
                            hello.protocol_version, PROTOCOL_VERSION
                        )));
                    }
                    return Ok(hello);
                }
                Ok(other) => {
                    return Err(MirrorStarError::IpcError(format!(
                        "握手期间收到非 Hello 消息: {:?}",
                        other
                    )));
                }
                Err(MirrorStarError::IpcTimeout(_)) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// 指定启动占位是否已失效（被 shutdown 取消或状态已非本 pid 的 Starting）。
    fn starting_cancelled(&self, pid: u32) -> bool {
        !starting_claim_active(&self.lock_state(), pid)
    }

    /// 把仍属于 `pid` 的 `Starting` 占位回落为 `Stopped` 并唤醒等待者。
    fn finish_starting(&self, pid: u32) {
        let mut state = self.lock_state();
        if matches!(&*state, UiState::Starting { pid: p, .. } if *p == pid) {
            *state = UiState::Stopped;
            self.state_cv.notify_all();
        }
    }

    /// 发送一条协议消息到 UI 进程（未运行或握手未完成时 `IpcNotConnected`）。
    pub fn send(&self, message: &UiMessage) -> Result<(), MirrorStarError> {
        let writer = {
            let state = self.lock_state();
            match &*state {
                UiState::Running(running) => running.writer.clone(),
                UiState::Starting { .. } => {
                    return Err(MirrorStarError::IpcNotConnected(
                        "UI 进程尚未完成握手".to_string(),
                    ))
                }
                UiState::Stopped => {
                    return Err(MirrorStarError::IpcNotConnected(
                        "UI 进程未运行".to_string(),
                    ))
                }
            }
        };
        self.write_to(&writer, message)
    }

    fn write_to(
        &self,
        writer: &Arc<Mutex<BufWriter<std::process::ChildStdin>>>,
        message: &UiMessage,
    ) -> Result<(), MirrorStarError> {
        let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
        write_message(&mut *guard, message)
    }

    /// 标记窗口已隐藏（开始空闲计时）。
    fn mark_hidden(&self) {
        *self
            .last_hidden_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// 标记窗口已显示（清除空闲计时）。
    fn mark_shown(&self) {
        *self
            .last_hidden_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 空闲检查：托盘隐藏超时则请求并回收 UI 进程（内存归零）。
    pub fn tick_idle(&self) {
        let running = self.is_running();
        let hidden_for = self
            .last_hidden_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed());
        if should_exit_idle(running, hidden_for, self.idle_timeout) {
            tracing::info!(
                timeout_secs = self.idle_timeout.as_secs(),
                "UI 进程空闲超时，退出以回收内存"
            );
            self.shutdown();
        }
    }

    /// 请求 UI 进程正常退出并回收（幂等）。应用退出与空闲退出共用。
    pub fn shutdown(&self) {
        // 先尽力发 Exit，让其走正常退出路径（若已断开则忽略）。
        let exit = UiMessage::Control(UiControl {
            action: ControlAction::Exit,
        });
        let _ = self.send(&exit);

        let running = {
            let mut state = self.lock_state();
            match &mut *state {
                UiState::Running(_) => match std::mem::replace(&mut *state, UiState::Stopped) {
                    UiState::Running(running) => Some(running),
                    _ => None,
                },
                UiState::Starting { cancelled, .. } => {
                    // 冷启动握手进行中（SD-34）：置取消位并唤醒等待者；握手线程在下一
                    // 分片轮询（≤ HANDSHAKE_POLL）发现取消后自行回收子进程并回落 Stopped。
                    *cancelled = true;
                    self.state_cv.notify_all();
                    None
                }
                UiState::Stopped => None,
            }
        };
        if let Some(mut running) = running {
            // 给正常退出留极短窗口，随后强制终止兜底（进程已死时 kill 返回 Err，忽略）。
            let _ = running.child.kill();
            let _ = running.child.wait();
            tracing::info!(pid = running.pid, "UI 进程已回收");
        }
        self.mark_shown();
    }

    /// 泵线程退出回调：若退出的是当前实例，则回收句柄并清除计时。
    fn on_pump_exit(&self, pid: u32) {
        let running = {
            let mut state = self.lock_state();
            let is_current = matches!(&*state, UiState::Running(running) if running.pid == pid);
            if is_current {
                match std::mem::replace(&mut *state, UiState::Stopped) {
                    UiState::Running(running) => Some(running),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(mut running) = running {
            let status = running.child.try_wait().ok().flatten();
            let _ = running.child.kill();
            let _ = running.child.wait();
            self.mark_shown();
            // 关闭主窗口是常态操作（管道断开时进程可能仍在收尾，由壳回收句柄），
            // 只有非 0 退出码才视为异常，避免正常关闭刷 WARN。
            if matches!(status, Some(s) if !s.success()) {
                tracing::warn!(
                    pid = running.pid,
                    status = ?status,
                    "UI 进程异常退出（连接断开），等待下次按需拉起"
                );
            } else {
                tracing::info!(
                    pid = running.pid,
                    status = ?status,
                    "UI 进程已退出（连接断开），等待下次按需拉起"
                );
            }
        }
    }
}

/// 协议泵：读 UI → 壳 的消息并处理，直到连接断开或停止。
fn pump_loop(
    receiver: MessageReceiver,
    writer: Arc<Mutex<BufWriter<std::process::ChildStdin>>>,
    app: AppHandle,
    weak: std::sync::Weak<UiProcessManager>,
    pid: u32,
) {
    loop {
        match receiver.recv_timeout(PUMP_POLL) {
            Ok(UiMessage::Request(request)) => {
                // 业务命令分发：同步等待（泵线程为独立 std 线程，不经异步运行时线程）。
                let response =
                    tauri::async_runtime::block_on(bridge::handle_request(&app, &request));
                let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(e) = write_message(&mut *guard, &UiMessage::Response(response)) {
                    tracing::warn!(error = %e, "回写命令响应失败，结束协议泵");
                    break;
                }
            }
            Ok(UiMessage::Control(control)) => {
                // UI 侧上报窗口可见性，用于空闲退出计时。
                if let Some(manager) = weak.upgrade() {
                    match control.action {
                        ControlAction::WindowHidden => manager.mark_hidden(),
                        ControlAction::WindowShown => manager.mark_shown(),
                        // Show/Hide/Toggle/Exit 由壳侧发出，不应从 UI 侧收到；忽略。
                        ControlAction::Show
                        | ControlAction::Hide
                        | ControlAction::Toggle
                        | ControlAction::Exit => {}
                    }
                }
            }
            // Hello（重复）/ Response / Event 不应由 UI 侧发出，忽略。
            Ok(_) => {}
            Err(MirrorStarError::IpcTimeout(_)) => continue,
            Err(e) => {
                // 连接断开是 UI 进程退出时的正常路径，细节降 DEBUG；
                // 进程退出/异常判定统一由 on_pump_exit 记录。
                tracing::debug!(error = %e, "UI 协议泵读取结束");
                break;
            }
        }
    }
    if let Some(manager) = weak.upgrade() {
        manager.on_pump_exit(pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_parsing_falls_back_on_invalid() {
        let default = Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS);
        assert_eq!(
            idle_timeout_from(Some("60"), default),
            Duration::from_secs(60)
        );
        assert_eq!(
            idle_timeout_from(Some(" 120 "), default),
            Duration::from_secs(120)
        );
        // 0 / 负数 / 非数字 / 缺失 → 回退默认
        assert_eq!(idle_timeout_from(Some("0"), default), default);
        assert_eq!(idle_timeout_from(Some("abc"), default), default);
        assert_eq!(idle_timeout_from(None, default), default);
    }

    #[test]
    fn ui_job_guard_creation_succeeds_and_drops() {
        // Windows Job Object 可用性：创建 + 配置 KILL_ON_JOB_CLOSE 应成功，
        // Drop 关闭句柄不 panic（无成员时不误杀）。
        let guard = UiJobGuard::new();
        assert!(guard.is_some(), "Job Object（KILL_ON_JOB_CLOSE）应能创建");
        drop(guard);
    }

    #[test]
    fn tray_toggle_debounce_accepts_first_and_after_gap() {
        let t0 = Instant::now();
        let gap = Duration::from_millis(300);
        // 首次（无历史）放行
        assert!(should_accept_tray_toggle(None, t0, gap));
        // 299ms 内拒绝
        assert!(!should_accept_tray_toggle(
            Some(t0),
            t0 + Duration::from_millis(299),
            gap
        ));
        // 恰好 300ms 放行
        assert!(should_accept_tray_toggle(
            Some(t0),
            t0 + Duration::from_millis(300),
            gap
        ));
    }

    #[test]
    fn should_exit_idle_requires_running_and_hidden_beyond_threshold() {
        let timeout = Duration::from_secs(300);
        assert!(!should_exit_idle(
            false,
            Some(Duration::from_secs(600)),
            timeout
        ));
        assert!(!should_exit_idle(true, None, timeout));
        assert!(!should_exit_idle(
            true,
            Some(Duration::from_secs(299)),
            timeout
        ));
        assert!(should_exit_idle(
            true,
            Some(Duration::from_secs(300)),
            timeout
        ));
        assert!(should_exit_idle(
            true,
            Some(Duration::from_secs(600)),
            timeout
        ));
    }

    #[test]
    fn starting_state_does_not_block_read_only_queries() {
        // SD-34：冷启动握手在锁外执行（Starting 占位），is_running / running_pid /
        // send 均只短暂加锁，不会被最长 10s 的握手阻塞。
        let manager = Arc::new(UiProcessManager::new(
            std::path::PathBuf::from("nonexistent-mirrorstar-ui.exe"),
            Duration::from_secs(300),
        ));
        *manager.lock_state() = UiState::Starting {
            pid: 4321,
            cancelled: false,
        };

        let start = Instant::now();
        let running = manager.is_running();
        let pid = manager.running_pid();
        let send_result = manager.send(&UiMessage::Control(UiControl {
            action: ControlAction::Show,
        }));
        let elapsed = start.elapsed();

        assert!(
            !running,
            "Starting（握手未完成）不视为运行：事件转发惰性丢弃"
        );
        assert_eq!(pid, Some(4321), "Starting 阶段 pid 已可用于前台授权");
        assert!(
            matches!(send_result, Err(MirrorStarError::IpcNotConnected(_))),
            "握手未完成时 send 应返回 IpcNotConnected 而非阻塞，实际: {:?}",
            send_result
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "只读查询不得被握手占位阻塞，实际耗时: {:?}",
            elapsed
        );
    }

    #[test]
    fn shutdown_during_starting_marks_cancelled_and_wakes_waiters() {
        // SD-34：握手期间调用 shutdown → 置 cancelled 并唤醒等待者，
        // 由握手线程回收子进程后回落 Stopped。
        let manager = Arc::new(UiProcessManager::new(
            std::path::PathBuf::from("nonexistent-mirrorstar-ui.exe"),
            Duration::from_secs(300),
        ));
        *manager.lock_state() = UiState::Starting {
            pid: 77,
            cancelled: false,
        };
        assert!(!manager.starting_cancelled(77));

        manager.shutdown();

        {
            let state = manager.lock_state();
            assert!(
                matches!(
                    &*state,
                    UiState::Starting {
                        pid: 77,
                        cancelled: true
                    }
                ),
                "shutdown 应标记 Starting 取消"
            );
            assert!(
                !starting_claim_active(&state, 77),
                "取消后的占位不得再被视为有效启动"
            );
        }
        assert!(
            manager.starting_cancelled(77),
            "取消后握手分片应能观察到取消"
        );

        // 握手线程清理：回落 Stopped 并唤醒等待者。
        manager.finish_starting(77);
        assert!(matches!(*manager.lock_state(), UiState::Stopped));
        assert_eq!(manager.running_pid(), None);
    }

    #[test]
    fn spawn_child_failure_keeps_state_stopped() {
        // 可执行文件不存在 → spawn 失败返回 Err，槽位保持 Stopped（不残留 Starting）。
        let manager = UiProcessManager::new(
            std::path::PathBuf::from("nonexistent-mirrorstar-ui.exe"),
            Duration::from_secs(300),
        );
        let err = manager.spawn_child().err();
        assert!(
            matches!(err, Some(MirrorStarError::ProcessSpawnFailed(_))),
            "不存在的可执行文件应返回 ProcessSpawnFailed，实际: {:?}",
            err
        );
        assert!(matches!(*manager.lock_state(), UiState::Stopped));
        assert!(!manager.is_running());
        assert_eq!(manager.running_pid(), None);
    }
}
