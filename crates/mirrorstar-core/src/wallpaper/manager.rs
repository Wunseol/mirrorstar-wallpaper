use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;

use crate::audio::volume::VolumeControl;
use crate::config::normalize_path_key;
use crate::config::settings::{Arrangement, AudioConfig, VideoConfig, VideoQuality};
use crate::desktop::native_wallpaper;
use crate::desktop::DesktopIntegrator;
use crate::wallpaper::gif::GifRenderer;
use crate::wallpaper::image::ImageRenderer;
use crate::wallpaper::video::VideoRenderer;
use crate::wallpaper::web::WebRenderer;
use crate::wallpaper::{
    GifMemoryStrategy, LivenessProbe, PauseCommand, PauseReason, PauseSender, ScalingMode,
    WallpaperRenderer, WallpaperSource, WallpaperState, WallpaperType,
    DEFAULT_BALANCED_KEEP_FRAMES,
};
use crate::MirrorStarError;

pub use super::mode_dispatch::{
    determine_wallpaper_mode, determine_wallpaper_mode_with_workerw_override, WallpaperMode,
};

/// 创建渲染器所需的配置快照（用于在 engine 锁外创建渲染器）
///
/// 由 `WallpaperEngine::renderer_config()` 产生，传给 `construct_renderer` /
/// `build_new_renderer` 在 engine 锁外执行耗时操作。
pub struct RendererConfig {
    pub volume_control: Arc<Mutex<VolumeControl>>,
    pub desktop: Arc<Mutex<DesktopIntegrator>>,
    pub gif_memory_strategy: GifMemoryStrategy,
    pub gif_balanced_keep_frames: usize,
    /// v41-W-012: GIF 帧像素内存预算上限（MB），由配置传入
    pub gif_max_memory_mb: usize,
    /// 新建渲染器的初始音量 (0.0~1.0)
    pub audio_volume: f32,
    /// 新建渲染器的初始静音状态
    pub audio_muted: bool,
    /// 新建渲染器的初始播放速度（1.0 = 常速）
    pub video_speed: f32,
    /// 新建渲染器的视频画质档位
    pub video_quality: VideoQuality,
    /// 新建视频渲染器的 HDR 直通开关（实验，默认 false）
    pub video_hdr_passthrough: bool,
}

/// GIF 内存管理配置（内部加锁，允许 `&self` 更新）
///
/// 此前 `gif_memory_strategy` 与 `gif_balanced_keep_frames` 为引擎直接字段，
/// `set_gif_memory_strategy` 需 `&mut self`，调用方（`update_config`）必须持有
/// engine 的 tokio Mutex 写锁，阻塞其他引擎命令（如切换壁纸）。
///
/// 现将两个字段合并为 `GifMemoryConfig` 并用 `std::sync::Mutex` 包裹，
/// `set_gif_memory_strategy` 改为 `&self`（仅锁内部 Mutex），调用方可用
/// `try_lock()` 获取 engine 引用而不阻塞其他命令。
#[derive(Debug, Clone)]
pub(crate) struct GifMemoryConfig {
    pub strategy: GifMemoryStrategy,
    pub keep_frames: usize,
    /// v41-W-012: GIF 帧像素内存预算上限（MB）
    pub max_memory_mb: usize,
}

/// `prepare_set_wallpaper` 的预备数据（W04 修复：用于将 `play()` 移出 engine 锁范围）
///
/// 由 `WallpaperEngine::prepare_set_wallpaper` 在 engine 锁内产生，
/// 传给 `construct_renderer` 在 engine 锁外执行耗时操作（含 `play()`，
/// 最长达 8s 的 IPC 连接（wp-proc WebView2 冷启动）），最后由 `WallpaperEngine::complete_set_wallpaper`
/// 在 engine 锁内完成嵌入与注册。
///
/// 仅供三阶段 WorkerW 回退路径使用；Native 目标由共享切换编排直接走 Native 窄入口
/// （`set_native_wallpaper_for_display`），不经过本原语。
///
/// # 三阶段流程（W04）
///
/// ```ignore
/// // 阶段 1（持 engine 锁）：关闭现有壁纸 + 获取配置快照
/// let pending = engine.prepare_set_wallpaper(display_id, source, wp_type)?;
/// drop(engine);  // 释放 engine 锁
///
/// // 阶段 2（锁外执行 play()，最长达 8s 的 IPC 连接（wp-proc WebView2 冷启动））
/// let renderer = construct_renderer(source, wp_type, scaling_mode, &pending.config, false)?;
///
/// // 阶段 3（重新获取 engine 锁）：嵌入 WorkerW + 注册状态
/// let mut engine = state.wallpaper_engine.lock().await;
/// engine.complete_set_wallpaper(
///     renderer, display_id, source, wp_type, pending.defer_clear_native,
/// )?;
/// ```
pub struct SetWallpaperPending {
    /// 渲染器配置快照
    pub config: RendererConfig,
    /// 是否延迟清除旧的系统壁纸（旧 Native → 新 WorkerW 时置 true）。
    ///
    /// 消除"先关后设"间隙帧：`prepare_set_wallpaper` 关闭旧壁纸时**不立即清除**
    /// 系统壁纸（旧画面保持显示），待新 WorkerW 窗嵌入后再由
    /// `complete_set_wallpaper` 补清除（见 DR-33 原子交换 / 轮换丝滑度审计）。
    /// 仅当旧壁纸为 Native 模式且新目标为 WorkerW 时启用；旧 WorkerW / 无旧壁纸 /
    /// 新目标为 Native 时恒为 false。
    pub defer_clear_native: bool,
}

// ── 原子交换（DR-33 方案 C / DR-40 双窗安全）───────────────────────────────
//
// 供"壁纸轮换调度器"的 apply 使用，消除换壁纸时的无壁纸窗口。三段式：
//   A `WallpaperEngine::embed_atomic_into`（锁内嵌入 + after_embed/loadfile）
//   B `wait_new_ready`（锁外首帧就绪）
//   C `WallpaperEngine::commit_atomic_swap`（锁内换槽 + terminate 旧）
// 详见方法与 `build_new_renderer` / `wait_new_ready`。

/// 原子交换的最大首帧就绪等待超时（视频 mpv 冷启动 + loadfile 渲染，锁外等待）
pub const ATOMIC_SWAP_READY_TIMEOUT: Duration = Duration::from_secs(8);

/// 进行中的原子交换数量（全局静态计数器）
///
/// 原子交换阶段 A→C（`embed_atomic_into` 嵌入新窗 → `commit_atomic_swap` 换槽）
/// 期间计数 +1，结束后 -1；`> 0` 表示有交换进行中。改为计数而非布尔值，是因为
/// 手动"设为壁纸"与轮播可能在不同显示器上并发交换——先完成的那个不能把仍在其
/// 他显示器上进行的交换误标为"已结束"。
///
/// src-tauri 全屏终止/恢复检测到计数 `> 0` 时跳过本次操作（事件会重复触发，
/// 可容忍偶发跳过）。防止全屏处置在原子交换期间重建 WorkerW / 冷启动 mpv，导致
/// commit 前校验失败（"新窗父窗口已非当前 WorkerW"）或新窗首帧等待超时。
/// 增减由 src-tauri 共享编排（`src-tauri/src/wallpaper_switch.rs`）的 RAII 守卫负责。
pub static ATOMIC_SWAP_IN_PROGRESS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// 原子交换准备结果（阶段 1 `prepare_atomic_swap` 的返回值）
pub enum AtomicSwapPrepare {
    /// 可进行原子交换：新渲染器就绪后可一键换槽，旧壁纸全程占位
    Swap(AtomicSwapPending),
    /// 无法原子交换（Native 模式无 hwnd 可压底 / 该 display 暂无壁纸），
    /// 调用方应回退到三阶段流程（先关后设）。
    /// `old_renderer_id` 仍可由调用方用于"同目标短路"判断。
    Fallback { old_renderer_id: Option<String> },
}

/// 阶段 1 产出的原子交换待办数据
pub struct AtomicSwapPending {
    /// 渲染器配置快照（供锁外构建新渲染器）
    pub config: RendererConfig,
    /// 是否需在创建新渲染器前清除原生壁纸（原子交换路径恒为 `false`）
    pub clear_native: bool,
    /// 当前旧渲染器 id（由 `wallpaper_sources` 派生），供 `build_new_renderer`
    /// 短路"新图 == 旧图"以及 `commit_atomic_swap` 换槽。
    pub old_renderer_id: Option<String>,
    /// 当前显示器记录的缩放模式（`scaling_mode_for`，含 "all"/默认回退），
    /// 供 `build_new_renderer` 短路"同图同模式"。
    pub old_scaling_mode: ScalingMode,
}

/// `build_new_renderer` 的返回值
pub enum BuildOutcome {
    /// 构建成功，新渲染器已 `play()`，待调用方锁外 `wait_new_ready`
    Ready(Box<dyn WallpaperRenderer>),
    /// 新图与旧图相同（id 一致）**且缩放模式一致**，无需更换——短路跳过整个 swap
    Skip,
}

/// 纯净壁纸模式的运行态快照（D7）。
///
/// `WallpaperEngine::pure_mode` 为 `Some` 即"当前处于纯净壁纸模式"，是该模式是否
/// 活跃的**权威状态**（进程级 `pure_mode::is_active()` 标志只用于给调度器 / 状态守卫
/// 做无锁短路判断）。
///
/// # 字段职责
///
/// - `lifted`：本次从 WorkerW 摘出并置顶的（显示器ID, 窗口句柄）列表。退出时逐个
///   交给 `DesktopIntegrator::reattach_after_pure_mode` 按 `arrangement` 嵌回。
/// - `arrangement`：进入时的排列方式快照。退出回嵌必须沿用进入时的排列（模式内
///   用户不可改配置），避免用退出时刻的排列错误地重新布局窗口。
/// - `paused_videos`：进入时因"临时覆盖窗已接管呈现"而被本模式暂停的原视频显示器。
///   退出（或进入失败回滚）时仅对这些、且暂停位图为空、仍非 `Terminated` 的渲染器
///   补发 Resume（SD-30 + 消除双实例解码：原窗口暂停后不再与覆盖窗重复解码/出声）。
///
/// Native 静态图片的临时呈现窗口不在此结构中，单独存于
/// [`WallpaperEngine::pure_mode_temp`]（自带渲染器句柄，无需回嵌，直接终止即可）。
pub(crate) struct PureModeState {
    /// 已摘出并置顶的壁纸窗口：显示器ID -> 句柄
    pub(crate) lifted: Vec<(String, HWND)>,
    /// 进入时的壁纸排列方式快照（退出回嵌沿用）
    pub(crate) arrangement: Arrangement,
    /// 进入时被本模式暂停（原为 Playing）的原视频显示器列表
    pub(crate) paused_videos: Vec<String>,
}

// SAFETY: PureModeState 含 HWND（窗口句柄），windows-rs 将其建模为裸指针
// （`*mut c_void`），故默认不满足 `Send`。
//
// Send 安全性：`HWND` 本质是指针大小的**句柄令牌**（不透明整数），其值可安全地跨线程
// 传递——它不指向 Rust 拥有的内存，不携带 Rust 可变状态，复制/移动该值不会产生数据
// 竞争。`String` / `Arrangement` 本身即 `Send`。
//
// 访问约束：本结构只由 `WallpaperEngine::pure_mode` 持有，而 `WallpaperEngine` 的
// 所有访问都经 `Arc<tokio::sync::Mutex<WallpaperEngine>>` 串行化（`&mut self` 借用），
// 因此 `lifted` 的写入（`enter_pure_mode`）与读取（`exit_pure_mode` /
// `abort_pure_mode`）在同一锁内串行执行，不存在并发读写。真正的 Win32 窗口操作
// （`detach_for_pure_mode` / `reattach_after_pure_mode`）统一委托给
// `DesktopIntegrator`，其跨线程安全性与锁内阻塞风险已在 `desktop/mod.rs` 的
// `unsafe impl Send for DesktopIntegrator` 处完整论证（D-004 / v41-D-009）。
//
// Sync 不需要：`Mutex<T>: Sync` 只要求 `T: Send`；调用方不会直接共享
// `&PureModeState` 引用（本结构也不实现 `Sync`）。
unsafe impl Send for PureModeState {}

/// 壁纸引擎，管理所有壁纸实例的生命周期
///
/// # 状态字段职责划分（v41-W-009）
///
/// `WallpaperEngine` 持有两类状态，新开发者需明确区分应操作哪一类：
///
/// - **engine 级状态**（直接字段）：描述壁纸引擎整体运行时配置与活跃壁纸注册表，
///   由 `wallpaper_engine` tokio Mutex 锁保护，所有读写必须在 engine 锁内串行执行。
///   包括：
///   - `wallpapers` / `wallpaper_mode` / `wallpaper_sources` / `wallpaper_scaling_modes`：
///     活跃壁纸实例与模式/来源/缩放注册表
///   - `pause_senders`：per-renderer 快速控制发送端映射（同时是渲染器共享状态的入口）
///   - `pause_reasons` / `gif_config` / `arrangement` / `interaction_mode`：引擎级配置
///   - `global_state_changed`：全局状态变更 broadcast 通道
///
/// - **渲染器共享状态**（间接持有，通过 `pause_senders` 中的
///   `PauseSender.shared_state`）：类型为 `Arc<RwLock<RendererState>>`，存储单个
///   渲染器的实时运行时状态（`state` / `volume` / `pre_mute_volume`），供快速路径
///   （pause/resume/volume/mute）在不获取 engine 锁的情况下读取与更新。`PauseSender`
///   通过 `&self`（engine 锁的共享借用）访问，pause 线程持有 clone 的 sender 直接
///   读写共享状态。
///
/// **判断准则**：修改引擎整体配置或壁纸注册表 → 操作 engine 级直接字段（持 engine 锁）；
/// 仅读写单个渲染器的实时状态/音量 → 通过 `PauseSender` 操作渲染器共享状态（无需
/// engine 锁，但需通过 `&self` 借用保证 `pause_senders` HashMap 访问串行化）。
///
/// # 锁顺序约定
///
/// 为避免死锁，获取锁时必须遵循以下顺序（从外到内）：
///
/// 1. `AppState.wallpaper_engine` (tokio::sync::Mutex) — 最外层锁
/// 2. `WallpaperEngine` 内部锁（如有）
/// 3. `AppState.desktop` (std::sync::Mutex) — 在 engine 锁内获取
///
/// 快速路径方法（pause/resume/volume/mute）通过 `self.pause_senders` 操作，
/// 需要获取 engine 锁（通过 `&self` 访问）。
///
/// # 锁获取路径审查（Task 19.2）
///
/// - `set_native_wallpaper_for_display` / `close_wallpaper`：在 engine 锁内获取
///   `desktop` 锁（`embed_wallpaper` / `remove_wallpaper` 等），遵循
///   engine → desktop 顺序，符合约定。
/// - `*_fast` 方法（`pause_wallpaper_fast` 等）：作为 `&self` 方法，
///   通过 engine 锁访问 `pause_senders`，不获取 desktop 锁。
/// - `shutdown` / `Drop`：在 engine 锁内获取 `desktop` 锁，符合顺序。
///
/// # 已知例外（无死锁风险）
///
/// `get_displays`/`check_desktop_status` 命令、WorkerW 兜底检查任务、Explorer 重启监控
/// 直接获取 `desktop` 锁而不持有 engine 锁，不会形成锁环，无死锁风险。
///
/// # 注意事项
///
/// Tauri 命令层的快速路径方法（`pause_wallpaper` / `resume_wallpaper` /
/// `get_wallpaper_state` 等）获取 engine 锁后调用 `*_fast` 方法。
/// Win32 回调（全屏检测、电源监控）和托盘菜单通过全局 `SHARED_ENGINE`
/// 使用 `blocking_lock()` 获取 engine 锁后调用 `pause_all_fast` / `resume_all_fast`。
///
/// # 锁中毒策略（v41-W-011）
///
/// `WallpaperEngine` 内部所有 `Mutex` / `RwLock` 访问统一使用
/// `unwrap_or_else(|e| e.into_inner())` 恢复中毒锁，而非 `unwrap()` panic。
/// 这与 `wallpaper/mod.rs` 顶部"锁中毒恢复策略（W-011）"段落一致，确保锁中毒
/// （仅由 panic-in-lock 触发，概率极低）不会沿调用链传播为进程 panic。
///
/// **权衡**：保留中毒数据（可能半写入不一致）vs 默认值回退（丢失运行时状态）。
/// 选择保留策略的原因是渲染器运行时状态（`WallpaperState` / `volume`）丢失会
/// 导致壁纸停止响应，影响用户可见性；中毒发生后用户可手动重启应用恢复一致性。
/// 详见 `mod.rs` 顶部段落对未来改进方向（配置类数据改用 `Default::default()` 回退）的说明。
pub struct WallpaperEngine {
    /// 活跃壁纸实例：显示器ID -> 渲染器
    pub(crate) wallpapers: HashMap<String, Box<dyn WallpaperRenderer>>,
    /// 桌面集成器引用
    pub(crate) desktop: Arc<Mutex<DesktopIntegrator>>,
    /// 音量控制器（缓存 COM 接口）
    pub(crate) volume_control: Arc<Mutex<VolumeControl>>,
    /// 壁纸排列方式
    pub(crate) arrangement: Arrangement,
    /// 是否处于交互模式（默认 false = 穿透模式）
    pub(crate) interaction_mode: bool,
    /// 每个显示器的壁纸模式跟踪
    pub(crate) wallpaper_mode: HashMap<String, WallpaperMode>,
    /// 活跃壁纸的来源和类型：显示器ID -> (WallpaperSource, WallpaperType)
    pub(crate) wallpaper_sources: HashMap<String, (WallpaperSource, WallpaperType)>,
    /// GIF 内存管理配置（内部 Mutex 加锁，`set_gif_memory_strategy` 改为 `&self`）
    pub(crate) gif_config: std::sync::Mutex<GifMemoryConfig>,
    /// 新建渲染器的初始音量（配置为唯一真相源，由 `set_playback_settings` 从 AppConfig 种入）
    pub(crate) audio_volume: f32,
    /// 新建渲染器的初始静音状态（配置为唯一真相源，由 `set_playback_settings` 从 AppConfig 种入）
    pub(crate) audio_muted: bool,
    /// 新建渲染器的初始播放速度（配置为唯一真相源，由 `set_playback_settings` 从 AppConfig 种入）
    pub(crate) video_speed: f32,
    /// 新建渲染器的视频画质档位（配置为唯一真相源）
    pub(crate) video_quality: VideoQuality,
    /// 新建视频渲染器的 HDR 直通开关（配置为唯一真相源，实验项默认 false）
    pub(crate) video_hdr_passthrough: bool,
    /// 快速控制发送端映射：显示器ID -> PauseSender
    ///
    /// # v41-W-004 调用方契约（重要）
    ///
    /// `pause_senders` 是普通 `HashMap`，自身不带并发保护。所有读写操作
    /// **必须** 在 `wallpaper_engine` 锁（`&self` 或 `&mut self` 借用）持有期间
    /// 串行执行，否则可能产生数据竞争：
    ///
    /// - **insert**（`embed_and_register_renderer`）：注册新渲染器时调用，必须持锁
    /// - **remove**（`close_wallpaper`）：移除渲染器时调用，必须持锁
    /// - **get / iter**（`fast_path.rs` 中的所有 `pause_*_fast` / `resume_*_fast` /
    ///   `set_volume_fast` / `toggle_mute_fast` / `get_wallpaper_state_fast` /
    ///   `any_playing` / `paused_displays`）：读取/遍历 sender，必须持锁
    /// - **clear**（`shutdown`）：清空所有 sender，必须持锁
    ///
    /// 原设计文档化"HashMap 操作未在锁内完整事务化，remove 失败 sender 时若
    /// 并发 insert 新 sender 可能误删"——本设计选择保留 `HashMap` 而非升级为
    /// `BTreeMap`，原因是引擎锁已串行化所有访问，无并发风险。新增任何访问
    /// `pause_senders` 的方法 **必须** 通过 `&self`（engine 锁的共享借用）访问，
    /// 不得脱离锁单独持有引用。
    ///
    /// 若未来需要脱离 engine 锁访问（如并行查询），需先将此字段升级为
    /// `RwLock<HashMap<String, PauseSender>>` 或类似并发容器。
    pub(crate) pause_senders: HashMap<String, PauseSender>,
    /// 暂停原因位图（协调 fullscreen / power / tray 多状态机）
    pub(crate) pause_reasons: std::sync::Mutex<PauseReason>,
    /// 单屏手动暂停集合（SD-31）：UI `pause_wallpaper` 暂停的显示器 id 集合。
    ///
    /// 与全局 `pause_reasons` 位图正交：位图表达 fullscreen / battery / tray 的全局
    /// 暂停语义（`pause_all_fast` / `resume_all_fast` 协调），本集合表达「用户在界面上
    /// 暂停了某块屏」。两者任一命中均视为该屏应保持暂停：
    /// - 轮换换槽 / legacy 注册（`apply_pause_reasons_to`）对集合内显示器补发 Pause；
    /// - 全局恢复（`resume_all_fast`）跳过集合内显示器，不把用户暂停误恢复为播放态；
    /// - 用户显式恢复（`resume_wallpaper_fast`）、壁纸删除（`close_wallpaper_by_path`）
    ///   与退出清理（`cleanup_internal`）时解除对应标记。
    pub(crate) manual_paused: std::sync::Mutex<HashSet<String>>,
    /// 全局状态变更通道
    ///
    /// 所有 PauseSender 的 `notify_state_changed` 通过 per-renderer 转发任务
    /// 汇聚到此全局通道。Tauri 层在应用启动时调用 `subscribe_state_changes()`
    /// 获取一个 receiver，spawn 一个 tokio task 持续 recv()，收到 display_id
    /// 后 emit `wallpaper-state-changed` 事件刷新前端 UI。
    ///
    /// 设计要点：
    /// - 容量 64：broadcast 通道满时新消息替换最旧未读消息（lag by），
    ///   不阻塞 sender，适合短时间内的多次状态变更通知。
    /// - 全局单通道：避免为每个新壁纸 spawn 新订阅任务（易泄漏），Tauri 层
    ///   只订阅一次即可接收所有渲染器的状态变更。
    /// - 转发任务在 `embed_and_register_renderer` 中 spawn，订阅该 PauseSender
    ///   的 `subscribe_state_changes()` 后转发到本通道；PauseSender drop 时
    ///   转发任务的 receiver 收到 Closed 自动退出。
    global_state_changed: tokio::sync::broadcast::Sender<String>,
    /// 每个显示器当前生效的缩放模式（含 `"all"` 兜底键）
    ///
    /// 由 `set_scaling_mode` / `note_applied_scaling`（原子交换 / 三阶段回退 /
    /// Native 窄入口成功路径）/ `seed_scaling_modes` / `restore_scaling_modes`
    /// 及各缩放记忆辅助方法维护。查找链见 [`Self::scaling_mode_for`]。
    pub(crate) wallpaper_scaling_modes: HashMap<String, ScalingMode>,
    /// 纯净壁纸模式运行态：`Some` 即"处于模式"（权威状态，见 [`PureModeState`]）。
    ///
    /// 由 [`WallpaperEngine::enter_pure_mode`] 写入、[`WallpaperEngine::exit_pure_mode`] /
    /// [`WallpaperEngine::abort_pure_mode`] 取出，天然提供进入/退出幂等语义。
    pub(crate) pure_mode: Option<PureModeState>,
    /// HDR 直通切换时处于暂停态的视频显示器（SD-14）：恢复播放时须重建 mpv
    /// 才能应用新的启动参数。`revive_renderer` 成功、`register_renderer_maps`
    /// （新渲染器直接读取最新配置）、`close_wallpaper_with_clear` 与退出清理时移除。
    pub(crate) pending_hdr_rebuild: HashSet<String>,
    /// 纯净壁纸模式的临时呈现渲染器（D4）：显示器ID -> 渲染器。
    ///
    /// 用于给"使用原生 API 静态图片（`WallpaperMode::Native`、没有窗口）"的显示器
    /// 补一个可置顶的 `ImageRenderer` 窗口。**绝不**注册进 `wallpapers` /
    /// `pause_senders` / `wallpaper_sources` / `wallpaper_mode` 等权威状态映射——
    /// 它们不参与壁纸状态机、轮换、暂停位图，只在本模式生命周期内存在，退出/中止
    /// 时逐个 `terminate()` 并清空。
    pub(crate) pure_mode_temp: Vec<(String, Box<dyn WallpaperRenderer>)>,
}

/// display-id 解析纯逻辑（单一真相源，抽出便于单测各分支）
///
/// 回退链：显式非空 → 当前活跃壁纸 display_id → 主显示器真实 id → 兜底空串。
/// 空串视为「未指定」，任何一环为空串都继续向下回退；三者皆无时返回空串，
/// 保证无显示器环境下行为与改动前一致且不 panic。
pub(crate) fn resolve_display_id_from(
    explicit: Option<String>,
    first_active: Option<&str>,
    primary: Option<&str>,
) -> String {
    if let Some(id) = explicit {
        if !id.is_empty() {
            return id;
        }
    }
    if let Some(id) = first_active {
        if !id.is_empty() {
            return id.to_string();
        }
    }
    if let Some(id) = primary {
        if !id.is_empty() {
            return id.to_string();
        }
    }
    String::new()
}

/// 纯净模式视频临时覆盖的创建判定（纯函数，便于单测）。
///
/// `Span` 下各屏目标矩形都是同一个全虚拟屏；首个成功创建的临时视频覆盖已覆盖
/// 整个虚拟桌面，其余屏继续创建只会产生重叠的重复解码/渲染窗口。`PerMonitor` /
/// `AllSame` 仍需逐屏各建一个覆盖该屏矩形。
fn should_create_span_video_overlay(arrangement: Arrangement, already_created: bool) -> bool {
    !(arrangement == Arrangement::Span && already_created)
}

/// 桌面层自愈时单个渲染器窗口的健康判定结果。
///
/// 由纯函数 [`classify_renderer_health`] 产生，供
/// [`WallpaperEngine::heal_desktop_layer`] 逐屏分流：
/// - [`RendererHealth::Attached`]：窗口句柄存在且 `IsWindow` 为真，只需重新嵌入
///   （恢复坐标与 DefView z 锚点）；
/// - [`RendererHealth::Dead`]：句柄缺失或已被销毁（Explorer 重启 / Win+Tab 抬起
///   桌面会连带销毁挂在桌面层下的子窗口），需要重建渲染器。
///
/// 之所以把判定抽成不触碰 Win32 的纯函数：`IsWindow` 的调用留在调用方（需要
/// `unsafe`），判定结果可在单测里四象限覆盖，避免测试依赖真实桌面环境。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RendererHealth {
    /// 窗口仍存活（句柄存在且 `IsWindow` 为真）
    Attached,
    /// 窗口已销毁或句柄缺失
    Dead,
}

/// 判定渲染器窗口健康状态（纯函数，便于单测）。
///
/// `hwnd_present` 表示 `renderer.hwnd()` 是否返回了句柄；`is_window` 表示该句柄
/// 的 `IsWindow` 结果。只有两者同时为真才视为存活，否则一律按已销毁处理
/// （句柄缺失时渲染器必然不可用，保守走重建路径）。
fn classify_renderer_health(hwnd_present: bool, is_window: bool) -> RendererHealth {
    if hwnd_present && is_window {
        RendererHealth::Attached
    } else {
        RendererHealth::Dead
    }
}

impl WallpaperEngine {
    /// 创建新的壁纸引擎
    pub fn new(
        desktop: Arc<Mutex<DesktopIntegrator>>,
        volume_control: Arc<Mutex<VolumeControl>>,
    ) -> Self {
        // 全局状态变更通道：容量 64，所有渲染器的 notify_state_changed
        // 通过转发任务汇聚到此通道，Tauri 层只订阅一次。
        let (global_state_changed, _) = tokio::sync::broadcast::channel::<String>(64);
        // 新建渲染器的初始播放设置取配置默认值（0.8 / false / 1.0），
        // 启动后由 `set_playback_settings` 从 AppConfig 覆盖。
        let audio = AudioConfig::default();
        let video = VideoConfig::default();
        Self {
            wallpapers: HashMap::new(),
            desktop,
            volume_control,
            arrangement: Arrangement::PerMonitor,
            interaction_mode: false,
            wallpaper_mode: HashMap::new(),
            wallpaper_sources: HashMap::new(),
            gif_config: std::sync::Mutex::new(GifMemoryConfig {
                strategy: GifMemoryStrategy::default(),
                keep_frames: DEFAULT_BALANCED_KEEP_FRAMES,
                max_memory_mb: crate::wallpaper::gif_decode::DEFAULT_MAX_GIF_MEMORY_MB,
            }),
            audio_volume: audio.volume,
            audio_muted: audio.muted,
            video_speed: video.speed,
            video_quality: video.quality,
            video_hdr_passthrough: video.hdr_passthrough,
            pause_senders: HashMap::new(),
            pause_reasons: std::sync::Mutex::new(PauseReason(0)),
            manual_paused: std::sync::Mutex::new(HashSet::new()),
            global_state_changed,
            wallpaper_scaling_modes: HashMap::new(),
            pending_hdr_rebuild: HashSet::new(),
            pure_mode: None,
            pure_mode_temp: Vec::new(),
        }
    }

    /// 设置 GIF 内存管理策略（改为 `&self` + 内部 Mutex 加锁）
    ///
    /// 此前 `set_gif_memory_strategy` 需 `&mut self`，调用方必须持有 engine
    /// 的 tokio Mutex 写锁（`lock().await`），阻塞其他引擎命令。改为 `&self` 后，
    /// 调用方可用 `try_lock()` 获取 engine 引用，锁忙时跳过实时更新（非关键：
    /// 下次创建壁纸时从 ConfigManager 读取正确值）。
    ///
    /// 内部使用 `std::sync::Mutex` 保护 `GifMemoryConfig`，锁持有时间极短
    /// （仅字段赋值），不会阻塞其他线程。
    pub fn set_gif_memory_strategy(
        &self,
        strategy: GifMemoryStrategy,
        keep_frames: usize,
        max_memory_mb: usize,
    ) {
        let mut config = self.gif_config.lock().unwrap_or_else(|e| e.into_inner());
        config.strategy = strategy;
        config.keep_frames = keep_frames;
        config.max_memory_mb = max_memory_mb;
        tracing::info!(
            ?strategy,
            keep_frames,
            max_memory_mb,
            "已更新 GIF 内存管理策略"
        );
    }

    /// 设置视频画质档位，并实时下发给所有活跃视频渲染器。
    ///
    /// 配置为唯一真相源：`update_config` / 配置热重载在更新 ConfigManager 后调用本方法，
    /// 既更新新建渲染器的默认档位，也对当前播放中的 mpv 下发 `scale`/`cscale`/
    /// `hdr-compute-peak`。相同档位直接返回（幂等）。
    pub fn set_video_quality(&mut self, quality: VideoQuality) {
        if self.video_quality == quality {
            return;
        }
        self.video_quality = quality;
        for renderer in self.wallpapers.values_mut() {
            renderer.set_video_quality(quality);
        }
    }

    /// 设置 HDR 直通开关，并对**正在播放**的视频壁纸立即重建生效（SD-14）。
    ///
    /// - 相同取值直接返回（幂等）；
    /// - 对所有存在渲染器的视频显示器更新渲染器标志；
    /// - 仅实际运行态为 `Playing` 的渲染器走 `terminate → play → reembed → after_embed`
    ///   重建（mpv 启动参数只能在重建时改变）；
    /// - 暂停态的渲染器**不立即重建**（不打断全屏 / 电池暂停，也不因重建把暂停态误恢复），
    ///   而是记入 `pending_hdr_rebuild`，待恢复播放时由 `resume_all_fast` /
    ///   `resume_wallpaper_fast` 改走 `rebuild_renderer` 用新参数重启（此前仅置标志，
    ///   恢复走 PauseCommand::Resume 只发 IPC resume，mpv 仍用旧启动参数）；
    /// - `Terminated` 的渲染器只更新标志：恢复时 `revive_terminated` 会 `play()` 使用新标志；
    /// - 重建失败只记录 error，不回滚配置值、不阻塞设置保存。
    pub fn set_hdr_passthrough(&mut self, enabled: bool) {
        if self.video_hdr_passthrough == enabled {
            return;
        }
        self.video_hdr_passthrough = enabled;
        tracing::info!(enabled, "HDR 直通开关已更新");

        // 先收集 display_id，避免遍历 wallpaper_sources 时与随后 &mut self 调用借用冲突。
        let mut display_ids: Vec<String> = self
            .wallpaper_sources
            .iter()
            .filter(|(display_id, (_, wallpaper_type))| {
                *wallpaper_type == WallpaperType::Video
                    && self.wallpapers.contains_key(display_id.as_str())
            })
            .map(|(display_id, _)| display_id.clone())
            .collect();
        display_ids.sort();

        for display_id in display_ids {
            let base_state = match self.wallpapers.get_mut(&display_id) {
                Some(renderer) => {
                    renderer.set_hdr_passthrough(enabled);
                    renderer.state()
                }
                None => continue,
            };
            if base_state == WallpaperState::Terminated {
                // 恢复路径 revive_terminated 会以新标志 play()，无需待重建标记。
                continue;
            }
            let runtime_state = self.runtime_state_for(&display_id);
            if runtime_state == WallpaperState::Terminated {
                continue;
            }
            if runtime_state != WallpaperState::Playing {
                // 暂停态：不重建（不强行播放），记录待恢复时重建（SD-14）。
                self.pending_hdr_rebuild.insert(display_id.clone());
                tracing::info!(
                    display_id,
                    enabled,
                    "HDR 直通切换：视频处于暂停态，标记待恢复时按新参数重建"
                );
                continue;
            }
            if let Err(e) = self.rebuild_renderer(&display_id, "HDR 直通切换后重启视频壁纸失败")
            {
                tracing::error!(
                    display_id,
                    error = %e,
                    "HDR 直通切换后重建视频壁纸失败（配置已保存，下次播放使用新标志）"
                );
                continue;
            }
            tracing::info!(display_id, enabled, "HDR 直通切换：视频壁纸已按新参数重建");
        }
    }

    /// 读取指定显示器渲染器的运行时状态（SD-14）。
    ///
    /// 快路径 `PauseCommand::Pause` / `Resume` 只更新 `PauseSender` 共享态（`base.state`
    /// 保持不变），故优先读共享态；`Initializing` 或缺失时回落渲染器自身 `state()`。
    fn runtime_state_for(&self, display_id: &str) -> WallpaperState {
        match self.pause_senders.get(display_id).map(|s| s.state()) {
            Some(state) if state != WallpaperState::Initializing => state,
            _ => self
                .wallpapers
                .get(display_id)
                .map(|r| r.state())
                .unwrap_or(WallpaperState::Terminated),
        }
    }

    /// 种入新建渲染器的初始播放设置（音量 / 静音 / 速度）。
    ///
    /// 配置为唯一真相源：所有新建渲染器路径（手动设壁纸、轮换、开机恢复、
    /// 纯净模式临时视频覆盖窗）都通过 [`Self::renderer_config`] 读取本字段快照。
    /// 非法速度回退 1.0（与 `VideoConfig::validate` 一致）。
    /// 非有限音量回退默认值（NaN/Inf 会污染 WASAPI 调用）。
    pub fn set_playback_settings(&mut self, volume: f32, muted: bool, speed: f32) {
        // 非有限音量回退默认值：clamp 对 NaN 无收敛作用，NaN 会一路传到 WASAPI。
        let volume = if volume.is_finite() {
            volume
        } else {
            AudioConfig::default().volume
        };
        self.audio_volume = volume.clamp(0.0, 1.0);
        self.audio_muted = muted;
        // 非法速度回退 1.0（与 VideoConfig::validate 一致）。
        self.video_speed = if crate::config::validation::validate_speed(speed).is_ok() {
            speed
        } else {
            1.0
        };
    }

    /// 按最新配置同步播放设置种子，并把**发生变化的字段**广播到运行中渲染器（SD-15）。
    ///
    /// 与 [`Self::set_playback_settings`] 的「只种入新建渲染器」不同：热重载 /
    /// `update_config` 修改 `audio.volume` / `audio.muted` / `video.speed` 时，
    /// 运行中的渲染器也须跟随（与 `apply_playback_setting` 命令同口径），否则
    /// 配置 / UI 显示新值而画面音量 / 静音 / 速度仍是旧值。
    ///
    /// 仅广播相对引擎当前种子发生变化的字段（无变化零下发，避免无关配置更新
    /// 重复发送音量 / 静音 / 速度命令）。单屏失败仅记录 warn（尽力同步）。
    pub fn sync_playback_settings(&mut self, volume: f32, muted: bool, speed: f32) {
        let volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            AudioConfig::default().volume
        };
        let speed = if crate::config::validation::validate_speed(speed).is_ok() {
            speed
        } else {
            1.0
        };
        let volume_changed = (self.audio_volume - volume).abs() > f32::EPSILON;
        let muted_changed = self.audio_muted != muted;
        let speed_changed = (self.video_speed - speed).abs() > f32::EPSILON;

        self.set_playback_settings(volume, muted, speed);

        // 顺序：先音量后静音——音量 > 0 会清除静音标记，若先静音再下发非零音量
        // 会把刚设置的静音清掉（与 UI「拖音量取消静音」语义一致）。因此仅改音量
        // 而配置仍为静音时也须在音量之后重下静音目标值，避免把静音状态冲掉。
        if volume_changed {
            if let Err(e) = self.broadcast_set_volume_fast(volume) {
                tracing::warn!(error = %e, "同步音量到运行中渲染器部分失败");
            }
        }
        if muted_changed || volume_changed {
            if let Err(e) = self.broadcast_set_mute_fast(muted) {
                tracing::warn!(error = %e, "同步静音到运行中渲染器部分失败");
            }
        }
        if speed_changed {
            for renderer in self.wallpapers.values_mut() {
                renderer.set_speed(speed);
            }
        }
    }

    /// 获取 GIF 内存管理策略（读取内部 Mutex 保护的字段）
    #[cfg(test)]
    pub(crate) fn gif_memory_strategy(&self) -> GifMemoryStrategy {
        self.gif_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .strategy
    }

    /// 获取 GIF 平衡模式保留帧数（读取内部 Mutex 保护的字段）
    #[cfg(test)]
    pub(crate) fn gif_balanced_keep_frames(&self) -> usize {
        self.gif_config
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keep_frames
    }

    /// 设置壁纸排列方式。
    ///
    /// 由 src-tauri 通用配置路径同步调用（多屏排列布局域，引擎同步不再挂在轮换
    /// reconcile 上）：`update_config` / `update_arrangement` / 热更新回调，使渲染
    /// 嵌入层遵循顶层 `AppConfig.arrangement`。
    pub fn set_arrangement(&mut self, arrangement: Arrangement) {
        self.arrangement = arrangement;
        // 同步桌面活跃壁纸登记中的排列值，避免 Explorer 重启 / 桌面自愈时按旧排列回嵌。
        let mut desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
        desktop.update_active_arrangement(arrangement);
        drop(desktop);
        tracing::info!(?arrangement, "壁纸排列方式已切换");
    }

    /// 读取当前壁纸排列方式（由调度器编排同步驱动）。
    pub fn arrangement(&self) -> Arrangement {
        self.arrangement
    }

    /// 多显示器拓扑下静态图片是否应强制走 WorkerW 渲染器。
    ///
    /// Native 使用整机 `SystemParametersInfoW` 与全局清除，无法按显示器独立设置；
    /// 多屏时静态图片改走 WorkerW，单屏仍保留 Native 零资源路径。
    pub fn prefer_workerw_for_static(&self) -> bool {
        let desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
        desktop.enumerate_displays().len() > 1
    }

    /// 排列切换后按新布局同步全部活跃窗口几何。
    ///
    /// `same_target` 短路只比较来源/类型/缩放，不包含排列与窗口几何；因此排列变化后
    /// 即使壁纸未换，也必须把所有活跃 WorkerW 渲染器重新定位到新排列目标矩形。
    /// 坐标计算与嵌入共用 `worker_w::calculate_embed_coords`，单屏失败仅告警不阻断其余屏。
    pub fn sync_arrangement_geometry(&mut self) {
        if self.wallpapers.is_empty() {
            return;
        }
        let windows: Vec<(String, HWND)> = self
            .wallpapers
            .iter()
            .filter_map(|(display_id, renderer)| {
                renderer.hwnd().map(|hwnd| (display_id.clone(), hwnd))
            })
            .collect();
        if windows.is_empty() {
            return;
        }
        let rects = {
            let mut desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
            desktop.arrangement_window_rects(&windows, self.arrangement)
        };
        for (display_id, (x, y, w, h)) in rects {
            let Some(renderer) = self.wallpapers.get_mut(&display_id) else {
                continue;
            };
            if let Err(e) = renderer.set_position(x, y, w, h) {
                tracing::warn!(
                    display_id = %display_id,
                    x,
                    y,
                    w,
                    h,
                    error = %e,
                    "排列切换同步窗口几何失败，继续处理其余显示器"
                );
            }
        }
    }

    /// 设置指定显示器的缩放模式（同步部分：Native SPI / GIF/Image 渲染器 / 缩放记忆）
    ///
    /// 视频壁纸的缩放需要重启 mpv（重建渲染器），由壳层共享切换编排
    /// （`src-tauri/src/wallpaper_switch.rs`）在 engine 锁外构建并原子换槽；
    /// 本方法对视频只记录缩放记忆后返回 `Ok`，不再持锁执行同步重建。
    pub fn set_scaling_mode(
        &mut self,
        display_id: &str,
        mode: ScalingMode,
    ) -> Result<(), MirrorStarError> {
        // 先取旧记忆（Native 切换失败时作为回滚目标），再立即记录用户本次意图。
        // 必须在写入新值之前取，保证回退语义与实际生效值一致（不重复查找）。
        let original_mode = self.scaling_mode_for(display_id);
        // 记录用户选择的缩放模式：即使当前**无活跃壁纸**也写入，使后续
        // set_wallpaper（轮换 / 网格「设为壁纸」/ 启动恢复）的缺省回退能取到
        // 用户最新设置，而不是停留在旧值。
        self.wallpaper_scaling_modes
            .insert(display_id.to_string(), mode);

        // 检查是否为 Native 模式
        if self.is_native_mode(display_id) {
            // Native 模式重新调用 set_native_wallpaper 应用新缩放模式
            let native_path = match self.wallpaper_sources.get(display_id) {
                Some((WallpaperSource::File(path), _)) => Some(path.clone()),
                _ => None,
            };
            if let Some(path) = native_path {
                tracing::info!(display_id, ?mode, "Native 模式重新设置壁纸以应用新缩放模式");
                // TODO: 原生壁纸模式暂不支持指定显示器，降级为主屏
                if let Err(e) = native_wallpaper::set_native_wallpaper(&path, mode, None) {
                    // SD-16：Native SPI 失败回滚缩放记忆为原模式，避免引擎记忆与
                    // 磁盘 / UI（命令 Err 后回滚）分叉。
                    self.wallpaper_scaling_modes
                        .insert(display_id.to_string(), original_mode);
                    return Err(e);
                }
            }
            return Ok(());
        }

        // 视频壁纸缩放须重建渲染器（mpv 启动参数绑定缩放模式），由壳层共享编排
        // 处理；本方法只记录缩放记忆，不在此处同步重建。
        if let Some((_, WallpaperType::Video)) = self.wallpaper_sources.get(display_id) {
            tracing::debug!(
                display_id,
                ?mode,
                "视频缩放由共享切换编排重建渲染器，核心层仅记录缩放记忆"
            );
            return Ok(());
        }

        // 其他 WorkerW 模式（Gif/Image）：直接调用渲染器
        if let Some(renderer) = self.wallpapers.get_mut(display_id) {
            renderer.set_scaling_mode(mode);
        }
        Ok(())
    }

    /// 读取引擎当前缩放记忆完整快照（壳层广播缩放失败回滚用）。
    pub fn scaling_modes_snapshot(&self) -> HashMap<String, ScalingMode> {
        self.wallpaper_scaling_modes.clone()
    }

    /// 按引擎快照整体恢复缩放记忆（广播缩放任一分屏失败时回滚）。
    ///
    /// 与 [`Self::restore_scaling_modes`] 的差异：后者按配置映射恢复；本方法恢复
    /// 调用前的运行时快照（含运行时临时键），调用后不记录 info 日志。
    pub fn restore_scaling_modes_snapshot(&mut self, snapshot: &HashMap<String, ScalingMode>) {
        self.wallpaper_scaling_modes = snapshot.clone();
    }

    /// 记录 `display_id = "all"` 广播全部成功后的兜底缩放模式。
    ///
    /// 兜底键供无精确项的显示器使用；调用方在逐屏应用全部成功后写入，
    /// 避免循环内各屏 `original_mode` 被新 `"all"` 污染。
    pub fn record_all_scaling_mode(&mut self, mode: ScalingMode) {
        self.wallpaper_scaling_modes.insert("all".to_string(), mode);
    }

    /// 设置指定显示器的播放速度
    pub fn set_speed(&mut self, display_id: &str, speed: f32) -> Result<(), MirrorStarError> {
        if let Some(renderer) = self.wallpapers.get_mut(display_id) {
            renderer.set_speed(speed);
        }
        Ok(())
    }

    /// 对全部活跃显示器应用播放速度（`display_id = "all"` 广播语义）。
    ///
    /// 与命令层广播语义一致：单个显示器失败仅记录 warn 并继续处理其余显示器，
    /// 最终返回首个错误；无活跃显示器时为 no-op 返回 `Ok`。
    ///
    /// 同时同步引擎级 `video_speed`，保证此后新建的渲染器继承同一速度（与
    /// `set_playback_settings` 的语义保持单一真相源）。
    pub fn set_speed_for_all(&mut self, speed: f32) -> Result<(), MirrorStarError> {
        self.video_speed = speed;
        let (_, first_err) = super::fast_path::collect_per_display(
            self.active_display_ids(),
            "广播播放速度对单个显示器失败，继续处理其余显示器",
            |id| self.set_speed(id, speed),
        );
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// 设置交互模式
    pub fn set_interaction_mode(&mut self, enabled: bool) -> Result<(), MirrorStarError> {
        self.interaction_mode = enabled;
        // 纯净模式契约（D2）：模式内强制关闭鼠标穿透。此时已置顶的窗口不得再被打开
        // `WS_EX_TRANSPARENT`（否则会破坏"任意点击退出"的拦截）。故仅更新字段（供
        // `exit_pure_mode` 按 `!self.interaction_mode` 正确还原穿透），跳过对已置顶窗口的
        // 交互/穿透切换。
        if self.pure_mode.is_some() {
            tracing::info!(
                enabled,
                "纯净壁纸模式进行中：仅记录交互模式，跳过对已置顶窗口的穿透/交互切换"
            );
            return Ok(());
        }
        for renderer in self.wallpapers.values_mut() {
            // 各渲染器的 set_interaction_mode 内部已映射为 set_mouse_passthrough(!enabled)，
            // 故仅需单次下发，避免重复切换穿透。
            renderer.set_interaction_mode(enabled);
        }
        tracing::info!(enabled, "切换交互模式");
        Ok(())
    }

    /// 读取当前交互模式运行态（SD-36，供 UI 进程重启后的启动快照回填开关）。
    pub fn interaction_mode(&self) -> bool {
        self.interaction_mode
    }

    /// 切换交互模式
    pub fn toggle_interaction(&mut self) -> Result<bool, MirrorStarError> {
        let new_mode = !self.interaction_mode;
        self.set_interaction_mode(new_mode)?;
        Ok(new_mode)
    }

    /// 检查指定显示器是否使用原生壁纸模式
    pub fn is_native_mode(&self, display_id: &str) -> bool {
        matches!(
            self.wallpaper_mode.get(display_id),
            Some(WallpaperMode::Native)
        )
    }

    /// 读取当前全局暂停原因位图快照（调度器轮换抑制用，DR-9 / 设计 §10 Layer 2）。
    ///
    /// 位图仅由 `pause_all_fast` / `resume_all_fast` 在 engine 锁内读写，
    /// 此处短暂加锁读取；锁中毒时中性回退为"无暂停"（`PauseReason(0)`），
    /// 避免调度器因读取暂停状态而 panic（DR-32 健壮性）。
    ///
    /// 返回空位图表示轮换不被抑制；非空（FULLSCREEN / BATTERY / TRAY 任一）表示
    /// 调度器应抑制定时间隔触发的轮换（手动下一张不受限，DR-9）。
    pub fn pause_reasons_snapshot(&self) -> PauseReason {
        self.pause_reasons
            .lock()
            .map(|g| *g)
            .unwrap_or(PauseReason(0))
    }

    /// 该显示器是否处于用户手动暂停（SD-31）。
    pub fn is_manually_paused(&self, display_id: &str) -> bool {
        self.manual_paused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(display_id)
    }

    /// 读取单屏手动暂停集合快照（SD-31，供恢复路径逐屏判断，避免持锁遍历）。
    pub(crate) fn manual_paused_snapshot(&self) -> HashSet<String> {
        self.manual_paused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 标记显示器进入用户手动暂停（SD-31）。
    pub(crate) fn mark_manual_paused(&self, display_id: &str) {
        self.manual_paused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(display_id.to_string());
    }

    /// 解除显示器的用户手动暂停标记（SD-31）。
    pub(crate) fn clear_manual_paused(&self, display_id: &str) {
        self.manual_paused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(display_id);
    }

    /// 对指定显示器当前渲染器补发 Pause（SD-31，保持手动暂停语义）。
    ///
    /// 重建 / 复活路径（`rebuild_renderer` / `revive_terminated`）会把共享状态同步为
    /// Playing；若该屏处于用户手动暂停，需补发 Pause 让新渲染器回到暂停态。
    /// 返回 `false` 表示无 pause_sender 或发送失败。
    pub(crate) fn re_pause_display(&self, display_id: &str) -> bool {
        match self.pause_senders.get(display_id) {
            Some(sender) => match sender.send(PauseCommand::Pause) {
                Ok(()) => true,
                Err(e) => {
                    tracing::error!(display_id, error = %e, "保持手动暂停：补发 Pause 失败");
                    false
                }
            },
            None => false,
        }
    }

    /// 指定显示器的渲染器窗口是否已失效（SD-27）。
    ///
    /// 与 [`Self::heal_desktop_layer`] 的 `RendererHealth::Dead` 同口径：`hwnd()` 缺失或
    /// `IsWindow` 为假即视为失效（Explorer 重启 / Win+Tab 抬起桌面会连带销毁壁纸窗口）。
    /// 渲染器不存在时返回 `false`（无可重建目标，由调用方按原流程处理）。
    pub(crate) fn renderer_window_dead(&self, display_id: &str) -> bool {
        let Some(renderer) = self.wallpapers.get(display_id) else {
            return false;
        };
        let hwnd = renderer.hwnd();
        matches!(
            classify_renderer_health(
                hwnd.is_some(),
                hwnd.is_some_and(|h| unsafe { IsWindow(h).as_bool() })
            ),
            RendererHealth::Dead
        )
    }

    /// 将配置中持久化的「按显示器缩放模式」种入运行时记忆。
    ///
    /// 配置（`AppConfig.scaling.modes`）是持久化真相源：对已存在的同 key
    /// **以配置值覆盖**，避免运行时残留值遮挡配置（例如本次启动前临时的
    /// `set_scaling_mode` 调用）。启动时在配置加载后调用一次。
    ///
    /// 特殊键 `"all"`（全部显示器 / 新显示器兜底）原样种入，由
    /// [`Self::scaling_mode_for`] 的查找链在无精确项时兜底。
    pub fn seed_scaling_modes(&mut self, modes: &BTreeMap<String, ScalingMode>) {
        for (display_id, mode) in modes {
            self.wallpaper_scaling_modes
                .insert(display_id.clone(), *mode);
        }
        tracing::info!(count = modes.len(), "已种入按显示器缩放模式配置");
    }

    /// 用配置快照整体替换按显示器的缩放记忆（SD-16 回滚用）。
    ///
    /// 与 [`Self::seed_scaling_modes`] 的「合并覆盖」不同：回滚时被失败调用新增的键
    /// （如 `"all"` / 新显示器键）也必须消失，否则引擎记忆残留新值。
    pub fn restore_scaling_modes(&mut self, modes: &BTreeMap<String, ScalingMode>) {
        self.wallpaper_scaling_modes = modes
            .iter()
            .map(|(display_id, mode)| (display_id.clone(), *mode))
            .collect();
        tracing::info!(count = modes.len(), "已按配置快照恢复按显示器缩放模式记忆");
    }

    /// 按最新配置同步按显示器的缩放模式，并把差异下发给活跃渲染器（SD-25）。
    ///
    /// 配置（`AppConfig.scaling.modes`）是持久化真相源：热重载 / `update_config`
    /// 改动 `scaling.modes`（非缩放面板路径）时，除覆盖引擎记忆外，还须对**生效模式
    /// 发生变化**的活跃显示器应用新缩放——否则当前壁纸画面仍按旧模式绘制，且
    /// `same_target` 以新 map 判定为同目标而短路，重设同一壁纸也无法纠正。
    ///
    /// 非视频屏（Native / GIF / WorkerW Image）在此直接同步应用；
    /// **视频屏**的缩放变化需要锁外重建渲染器（原子换槽），由壳层共享切换编排
    /// 处理：本方法把其 `(display_id, 新模式)` 放入返回值，并先把该屏记忆恢复为
    /// 调用前生效值，保证后续 `switch_wallpaper` 不会因 `same_target` 短路。
    /// 调用方逐个重建：成功后编排写回新记忆，失败保留调用前记忆。
    ///
    /// 仅对实际活跃且生效模式变化的显示器处理（无变化时零副作用，不重启视频）；
    /// 非视频屏失败记录 warn 并继续其余显示器，失败屏保留回滚后的原模式记忆以
    /// 与实际运行态一致（与 `set_scaling_mode` 的 SD-16 语义一致）。
    pub fn sync_scaling_modes(
        &mut self,
        modes: &BTreeMap<String, ScalingMode>,
    ) -> Vec<(String, ScalingMode)> {
        let effective = |id: &str| {
            modes
                .get(id)
                .or_else(|| modes.get("all"))
                .copied()
                .unwrap_or_default()
        };
        let pending: Vec<(String, ScalingMode, ScalingMode)> = self
            .active_display_ids()
            .into_iter()
            .filter_map(|id| {
                let current = self.scaling_mode_for(&id);
                let next = effective(&id);
                (current != next).then_some((id, current, next))
            })
            .collect();
        // 先整体种入配置快照（覆盖非活跃键 / 删除键 / "all" 兜底），再逐个应用差异。
        self.seed_scaling_modes(modes);
        let mut video_rebuilds = Vec::new();
        for (id, old_mode, new_mode) in pending {
            // 先恢复为变更前记忆，让 set_scaling_mode / 共享编排以正确 original_mode
            // 记录与回滚。
            self.wallpaper_scaling_modes.insert(id.clone(), old_mode);
            let is_video = self
                .wallpaper_sources
                .get(&id)
                .is_some_and(|(_, t)| *t == WallpaperType::Video);
            if is_video {
                // 视频缩放需锁外重建渲染器，交由壳层共享编排执行；先保持旧生效值，
                // 待重建成功后由编排写回新值（失败保持旧值）。
                video_rebuilds.push((id, new_mode));
                continue;
            }
            if let Err(e) = self.set_scaling_mode(&id, new_mode) {
                tracing::warn!(
                    display_id = %id,
                    error = %e,
                    mode = ?new_mode,
                    "同步缩放模式到活跃显示器失败，保留回滚后的实际模式"
                );
            }
        }
        video_rebuilds
    }

    /// 读取指定显示器当前生效的缩放模式（DR-25，调度器轮换 apply 继承用）。
    ///
    /// 查找链：`精确 display_id` → 特殊键 `"all"`（全部显示器 / 新显示器兜底）
    /// → `ScalingMode::default()`。未记录时回退默认（Fill），与手动
    /// `set_wallpaper` 的默认路径一致。
    pub fn scaling_mode_for(&self, display_id: &str) -> ScalingMode {
        self.wallpaper_scaling_modes
            .get(display_id)
            .or_else(|| self.wallpaper_scaling_modes.get("all"))
            .copied()
            .unwrap_or_default()
    }

    /// 获取创建渲染器所需的配置快照（用于在 engine 锁外创建渲染器）
    pub fn renderer_config(&self) -> RendererConfig {
        // gif_config 使用内部 Mutex 保护，锁持有时间极短（仅读取字段）
        let gif = self.gif_config.lock().unwrap_or_else(|e| e.into_inner());
        RendererConfig {
            volume_control: self.volume_control.clone(),
            desktop: self.desktop.clone(),
            gif_memory_strategy: gif.strategy,
            gif_balanced_keep_frames: gif.keep_frames,
            gif_max_memory_mb: gif.max_memory_mb,
            audio_volume: self.audio_volume,
            audio_muted: self.audio_muted,
            video_speed: self.video_speed,
            video_quality: self.video_quality,
            video_hdr_passthrough: self.video_hdr_passthrough,
        }
    }

    /// 阶段 1：准备设置壁纸（W04 修复：在 engine 锁内执行，为锁外 `play()` 做准备）
    ///
    /// 完成以下操作：
    /// 1. 关闭该显示器上已有的壁纸（含原生壁纸清除）
    /// 2. 决定壁纸模式（Native 或 WorkerW）
    /// 3. 获取渲染器配置快照（`RendererConfig`，含 `Arc` 引用克隆，不持有 engine 借用）
    /// 4. 计算 `defer_clear_native`（旧 Native → 新 WorkerW 的延迟清除标志）
    ///
    /// 调用方在获取返回值后应释放 engine 锁，在锁外调用 `construct_renderer`
    /// （含 `play()`），再重新获取锁调用 `complete_set_wallpaper`。
    ///
    /// 仅供三阶段 WorkerW 回退路径使用；Native 目标由共享切换编排直接走
    /// `set_native_wallpaper_for_display`（锁内系统 API，无需 `play()`）。
    pub fn prepare_set_wallpaper(
        &mut self,
        display_id: &str,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
    ) -> Result<SetWallpaperPending, MirrorStarError> {
        // 职责 0：记录旧壁纸模式（必须在 close_wallpaper 移除 wallpaper_mode 之前读取）
        //
        // 用于"延迟清除"判定（旧 Native → 新 WorkerW）：关闭旧 Native 壁纸时不立即
        // 清除系统壁纸，待新 WorkerW 窗嵌入后由 complete_set_wallpaper 补清除，
        // 消除"先关后设"期间桌面露默认背景的间隙帧（轮换丝滑度审计 Task 3 结论）。
        let old_mode_was_native = self.has_wallpaper(display_id)
            && self.wallpaper_mode.get(display_id) == Some(&WallpaperMode::Native);

        // 新壁纸模式（纯函数，仅计算一次供职责 1/2/4 复用；多屏静态图强制 WorkerW）
        let mode = determine_wallpaper_mode_with_workerw_override(
            source,
            wallpaper_type,
            self.prefer_workerw_for_static(),
        );

        // 职责 1：关闭现有壁纸
        // 旧 Native 壁纸的清除延后到新窗嵌入后（defer_clear_native=true 分支在
        // complete_set_wallpaper 中补调 clear_native_wallpaper），此处不立即清除，
        // 旧画面保持显示直至新窗覆盖。
        // 延迟清除判定：仅"旧 Native → 新 WorkerW"需要。新 Native 模式由
        // set_native_wallpaper_internal 直接覆盖旧壁纸，无需清除。
        let defer_clear_native = old_mode_was_native && mode == WallpaperMode::WorkerW;

        if self.has_wallpaper(display_id) {
            // 延迟清除仅适用于"旧 Native → 新 WorkerW"；其余场景 close 时立即清除
            self.close_wallpaper_with_clear(display_id, !defer_clear_native)?;
        }

        // 职责 3：获取配置快照（Arc 克隆，不持有 engine 借用）
        let config = self.renderer_config();

        Ok(SetWallpaperPending {
            config,
            defer_clear_native,
        })
    }

    /// 阶段 3：完成设置壁纸（W04 修复：在 engine 锁内执行嵌入与注册）
    ///
    /// 将已 `play()` 的渲染器嵌入 WorkerW 并注册到 engine。
    /// 仅适用于 WorkerW 模式（Native 模式由 `set_native_wallpaper_internal` 处理）。
    ///
    /// `defer_clear_native` 由调用方从 `prepare_set_wallpaper` 返回的
    /// `SetWallpaperPending::defer_clear_native` 传入：为 true 表示旧壁纸是 Native
    /// 且切换前未立即清除（`prepare_set_wallpaper` 关闭旧壁纸时跳过清除），须在新窗
    /// 嵌入成功后补调 `clear_native_wallpaper`，消除"先关后设"间隙帧。
    pub fn complete_set_wallpaper(
        &mut self,
        renderer: Box<dyn WallpaperRenderer>,
        display_id: &str,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
        defer_clear_native: bool,
    ) -> Result<(), MirrorStarError> {
        self.embed_and_register_renderer(renderer, display_id, source, wallpaper_type)?;

        // 补清除：新 WorkerW 窗已嵌入（覆盖全屏），此刻清除旧系统壁纸不会产生
        // 可见间隙。清除失败仅记录日志（系统壁纸残留被新窗完全覆盖，用户不可见）。
        if defer_clear_native {
            // raised desktop 下 clear_native_wallpaper 内部会跳过 SPI 调用，避免销毁刚嵌入壁纸的 WorkerW。
            if let Err(e) = native_wallpaper::clear_native_wallpaper() {
                tracing::warn!(
                    error = %e,
                    display_id,
                    "延迟清除旧原生壁纸失败（残留壁纸已被新 WorkerW 窗覆盖）"
                );
            }
        }

        Ok(())
    }

    /// 检查指定显示器是否已有壁纸
    pub fn has_wallpaper(&self, display_id: &str) -> bool {
        self.wallpapers.contains_key(display_id) || self.wallpaper_mode.contains_key(display_id)
    }

    /// 同目标短路判定：目标壁纸与当前壁纸完全一致（来源/类型 + 缩放模式）。
    ///
    /// 供共享切换编排（`src-tauri/src/wallpaper_switch.rs`）在构建渲染器前短路：
    /// 仅比较 `renderer_id` 会漏掉"同一张图、用户改了缩放模式"的场景（必须重建
    /// 才能让新缩放模式生效），故同时比较 [`Self::scaling_mode_for`]。
    pub fn same_target(
        &self,
        display_id: &str,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
        scaling_mode: ScalingMode,
    ) -> bool {
        let source_matches = self
            .wallpaper_sources
            .get(display_id)
            .is_some_and(|(s, t)| renderer_id(s, *t) == renderer_id(source, wallpaper_type));
        if !source_matches || self.scaling_mode_for(display_id) != scaling_mode {
            return false;
        }
        // SD-07：已有渲染器已终止 / 窗口失效时不短路——子进程崩溃或渲染器被终止后
        // 重设同一壁纸必须走重建，否则返回 Skipped、画面保持冻结（Native 模式无渲染器，
        // 跳过此检查）。
        if let Some(renderer) = self.wallpapers.get(display_id) {
            if renderer.state() == WallpaperState::Terminated {
                return false;
            }
            let hwnd_alive = renderer
                .hwnd()
                .is_none_or(|h| unsafe { IsWindow(h).as_bool() });
            if !hwnd_alive {
                return false;
            }
        }
        // 静态图片在单屏↔多屏拓扑变化后 Native/WorkerW 目标模式可能变化；同图同缩放
        // 但模式不一致时也必须重建（否则 Native 全局 SPI 或旧窗口几何会保留）。
        if wallpaper_type == WallpaperType::Image {
            let target_mode = determine_wallpaper_mode_with_workerw_override(
                source,
                wallpaper_type,
                self.prefer_workerw_for_static(),
            );
            return self.wallpaper_mode.get(display_id) == Some(&target_mode);
        }
        true
    }

    /// 读取指定显示器当前视频壁纸的来源（非视频或无记录时返回 `None`）。
    ///
    /// 供壳层共享切换编排判断缩放模式变更是否需要重建视频渲染器。
    pub fn video_source_for(&self, display_id: &str) -> Option<WallpaperSource> {
        self.wallpaper_sources
            .get(display_id)
            .filter(|(_, t)| *t == WallpaperType::Video)
            .map(|(s, _)| s.clone())
    }

    /// 返回当前存在活跃壁纸（WorkerW 或原生）的全部显示器 id。
    ///
    /// 供调度器在多屏排列变更时按新布局关闭"不再属于新布局"的渲染器
    /// （多屏排列即时生效，Task 5）。以 `wallpaper_mode` 为权威集合——两种模式
    /// （WorkerW 嵌入 / 原生设置）均写入该映射，与 `cleanup_internal` 一致。
    pub fn active_display_ids(&self) -> Vec<String> {
        self.wallpaper_mode.keys().cloned().collect()
    }

    /// 返回第一个活跃壁纸的 display_id（FE-001 修复）
    ///
    /// 用于命令层在 `display_id` 为 `None` 时回退查找当前活跃壁纸所在的显示器。
    /// HashMap 迭代顺序不保证，但单显示器场景（最常见）下唯一键即为所需值；
    /// 多显示器场景下前端应显式传入 `display_id`，避免依赖此回退。
    pub fn first_active_display_id(&self) -> Option<&str> {
        self.wallpapers.keys().next().map(|s| s.as_str())
    }

    /// 统一 display-id 解析器（单一真相源）
    ///
    /// 将「未指定 / 空串」的 display_id 规范化为真实显示器 id，回退链：
    /// 显式非空 → 当前活跃壁纸 display_id（`first_active_display_id`）
    /// → 主显示器真实 id（`primary_display_id`）→ 兜底空串（无显示器时）。
    /// 手动 / 轮换 / 启动恢复三条设置路径统一复用本方法，保证状态 HashMap
    /// 键一致，`""` 永不作为合法键。
    pub fn resolve_display_id(&self, display_id: Option<String>) -> String {
        resolve_display_id_from(
            display_id,
            self.first_active_display_id(),
            self.primary_display_id().as_deref(),
        )
    }

    /// 返回主显示器的真实 id（`is_primary == true` 项）
    ///
    /// 取自自由函数 `crate::desktop::enumerate_displays()`（不持锁，安全），
    /// 对齐 `layout::plan` / `layout::validate_unit_key` 的「缺省回退主显示器」约定。
    /// 无显示器（枚举为空 / 无主屏标记）时返回 `None`。
    fn primary_display_id(&self) -> Option<String> {
        crate::desktop::enumerate_displays()
            .into_iter()
            .find(|d| d.is_primary)
            .map(|d| d.id)
    }

    /// 订阅全局状态变更通知
    ///
    /// 返回全局 `broadcast::Receiver<String>`，payload 为 `display_id`。
    /// 所有渲染器的 `PauseSender::notify_state_changed` 通过 per-renderer
    /// 转发任务（在 `embed_and_register_renderer` 中 spawn）汇聚到此全局通道。
    ///
    /// # 调用时机
    ///
    /// Tauri 层在应用启动时（`setup` hook）调用**一次**，spawn 一个 tokio
    /// task 持续 `recv()`，收到消息后 emit `wallpaper-state-changed` 事件
    /// 以刷新前端 UI。新设置的壁纸会自动通过转发任务接入本通道，无需重新订阅。
    ///
    /// 注意：broadcast 通道的 `subscribe()` 每次返回新的 receiver，
    /// 仅接收订阅之后发送的消息（不接收历史消息）。
    pub fn subscribe_state_changes(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.global_state_changed.subscribe()
    }

    /// 设置原生壁纸（快速路径，不需要移出锁外）
    ///
    /// # 职责边界（N-004）
    ///
    /// 此方法是 Native 模式的具体执行入口，仅负责：
    /// 1. 调用 `native_wallpaper::set_native_wallpaper` 写入系统注册表
    /// 2. 在 `wallpaper_mode` / `wallpaper_sources` 中记录状态
    ///
    /// 不负责模式分发（Native vs WorkerW）——模式分发由共享切换编排
    /// （`src-tauri/src/wallpaper_switch.rs`）完成：路由为 Native 后调用 core 的
    /// Native 窄入口 [`Self::set_native_wallpaper_for_display`]（内部先关闭旧壁纸
    /// 再调本方法）。
    ///
    /// 调用者：
    /// - `mode_dispatch.rs::set_native_wallpaper_for_display`（Native 窄入口）
    pub fn set_native_wallpaper_internal(
        &mut self,
        display_id: &str,
        path: &str,
        scaling_mode: ScalingMode,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
    ) -> Result<(), MirrorStarError> {
        tracing::info!(display_id, path, "设置原生壁纸");
        // TODO: 原生壁纸模式暂不支持指定显示器，降级为主屏
        native_wallpaper::set_native_wallpaper(path, scaling_mode, None)?;
        self.wallpaper_mode
            .insert(display_id.to_string(), WallpaperMode::Native);
        self.wallpaper_sources
            .insert(display_id.to_string(), (source.clone(), wallpaper_type));
        // SD-04：写回本显示器实际生效的缩放模式（与 commit_atomic_swap 对齐），
        // 避免 Native 路径不回写导致后续轮换 / 设图退回默认 Fill。
        self.note_applied_scaling(display_id, scaling_mode);
        Ok(())
    }

    /// 记录本显示器成功应用的缩放模式（SD-04）。
    ///
    /// 仅当目标值与当前生效值不同才写回 per-display 条目，避免把 `"all"` / 默认回退
    /// 物化成具体键（与 `commit_atomic_swap` 的写回语义一致）。
    pub fn note_applied_scaling(&mut self, display_id: &str, scaling_mode: ScalingMode) {
        if self.scaling_mode_for(display_id) != scaling_mode {
            self.wallpaper_scaling_modes
                .insert(display_id.to_string(), scaling_mode);
        }
    }

    /// 嵌入 WorkerW 渲染器并记录状态
    ///
    /// 封装 WorkerW 嵌入的公共逻辑：
    /// 1. 获取 desktop 锁嵌入壁纸窗口
    /// 2. 嵌入失败时回滚（terminate 渲染器）
    /// 3. 记录 wallpaper_mode、wallpaper_sources、wallpapers
    /// 4. 将 PauseSender 注册到 self.pause_senders（原生壁纸返回 None 时不注册）
    pub fn embed_and_register_renderer(
        &mut self,
        mut renderer: Box<dyn WallpaperRenderer>,
        display_id: &str,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
    ) -> Result<(), MirrorStarError> {
        if let Some(hwnd) = renderer.hwnd() {
            let embed_result = {
                let mut desktop = self.desktop.lock().map_err(|e| {
                    MirrorStarError::DesktopIntegration(format!("获取桌面集成器锁失败: {}", e))
                })?;
                desktop.embed_wallpaper(hwnd, display_id, self.arrangement)
            };
            if let Err(e) = embed_result {
                if let Err(terminate_err) = renderer.terminate() {
                    tracing::warn!(
                        error = %terminate_err,
                        "嵌入失败后回滚终止渲染器也失败（错误已被原始嵌入错误覆盖）"
                    );
                }
                return Err(e);
            }
        }

        // 根因 E：嵌入 WorkerW 壁纸层完成后调用 after_embed 钩子。
        //
        // 视频壁纸的 mpv 现以 `--idle=yes` 启动（空窗口、不加载文件），本钩子在此
        // 通过 IPC `loadfile` 加载视频文件，确保视频纹理在窗口已稳定嵌入后才创建。
        // 若在嵌入前加载文件，mpv 会在窗口 `SetParent` 重父化 + `SetWindowPos` 缩放
        // 时创建 4K 视频纹理，触发 D3D11 纹理创建失败（E_OUTOFMEMORY 0x8007000e）
        // → 桌面黑屏。其他渲染器的 after_embed 为 no-op。
        //
        // 钩子失败（如 IPC 未连接）时回滚：终止渲染器并返回错误，与嵌入失败回滚一致。
        if let Err(e) = renderer.after_embed() {
            tracing::error!(
                error = %e,
                display_id,
                "after_embed 钩子执行失败（嵌入后加载视频失败），回滚终止渲染器"
            );
            if let Err(terminate_err) = renderer.terminate() {
                tracing::warn!(error = %terminate_err, "after_embed 失败后回滚终止渲染器也失败");
            }
            return Err(e);
        }

        self.register_renderer_maps(renderer, display_id, source, wallpaper_type);
        Ok(())
    }

    /// 全屏终止恢复路径：重新嵌入 WorkerW 并注册渲染器
    ///
    /// 全屏终止（`terminate_all_fast`）时渲染器被终止（state → Terminated），
    /// 退出全屏后 `resume_all_fast` 对 Terminated 渲染器先 `play()` 完整重启，
    /// 再调用本方法补齐 `embed_and_register_renderer` 的剩余步骤：
    ///
    /// 1. 重新嵌入 WorkerW 壁纸层（`embed_wallpaper`；原生图片 hwnd 为 None 时跳过）
    /// 2. 调用 `after_embed` 钩子（视频渲染器通过 IPC `loadfile` 重新加载视频）
    /// 3. 重建 PauseSender 并注册到 `pause_senders`（旧 sender drop → 旧 mpsc
    ///    channel 关闭 → 旧 pause 线程的 `blocking_recv()` 返回 None 自动退出，
    ///    无泄漏）
    ///
    /// 任一返回 `Err` 的步骤失败时回滚：终止渲染器并将渲染器放回 `wallpapers`，
    /// 保持 engine 状态一致。
    ///
    /// 注意：不修改 `wallpaper_mode` / `wallpaper_sources` / `wallpaper_scaling_modes`
    ///（全屏终止前已存在）。
    pub(crate) fn reembed_and_register_renderer(
        &mut self,
        display_id: &str,
    ) -> Result<(), MirrorStarError> {
        let mut renderer = self.wallpapers.remove(display_id).ok_or_else(|| {
            MirrorStarError::DesktopIntegration(format!(
                "重新嵌入失败：渲染器不存在 ({display_id})"
            ))
        })?;

        // 1. 重新嵌入 WorkerW 壁纸层（与 embed_and_register_renderer 一致；
        //    原生图片 hwnd=None 时跳过，不视为失败）
        if let Some(hwnd) = renderer.hwnd() {
            let embed_result = {
                let mut desktop = self.desktop.lock().map_err(|e| {
                    MirrorStarError::DesktopIntegration(format!("获取桌面集成器锁失败: {}", e))
                })?;
                desktop.embed_wallpaper(hwnd, display_id, self.arrangement)
            };
            if let Err(e) = embed_result {
                if let Err(terminate_err) = renderer.terminate() {
                    tracing::warn!(
                        error = %terminate_err,
                        "reembed 失败后回滚终止渲染器也失败（错误已被原始嵌入错误覆盖）"
                    );
                }
                self.wallpapers.insert(display_id.to_string(), renderer);
                return Err(e);
            }
        }

        // 2. after_embed 钩子：视频渲染器从头 loadfile 加载视频（不再续播，见 video.rs after_embed 注释）；
        //    网页渲染器为 no-op；其他渲染器使用 trait 默认实现（Ok）。
        if let Err(e) = renderer.after_embed() {
            tracing::error!(
                error = %e,
                display_id,
                "reembed after_embed 钩子执行失败（嵌入后加载视频失败），回滚终止渲染器"
            );
            if let Err(terminate_err) = renderer.terminate() {
                tracing::warn!(
                    error = %terminate_err,
                    "reembed after_embed 失败后回滚终止渲染器也失败"
                );
            }
            self.wallpapers.insert(display_id.to_string(), renderer);
            return Err(e);
        }

        // 3. 重建 PauseSender（替换旧 sender；返回 None 时不插入、不视为失败）
        if let Some(sender) = renderer.create_pause_sender(display_id) {
            self.register_pause_sender(sender, display_id);
        }

        self.wallpapers.insert(display_id.to_string(), renderer);
        tracing::info!(display_id, "全屏恢复：渲染器已重新嵌入并注册");
        Ok(())
    }

    /// 复活一个已被终止（`WallpaperState::Terminated`，`hwnd()` 为空）的渲染器。
    ///
    /// 由 `fast_path.rs::resume_all_fast` 的 Terminated 分支抽取而来（纯净壁纸模式
    /// `enter_pure_mode` 对"被全屏应用终止 / 子进程崩溃"的显示器同样需要先重建再置顶，
    /// 见 D3），行为与原内联实现**逐行一致**：
    ///
    /// 1. `play()` 完整重启渲染器（视频渲染器在 `after_embed` 时通过 IPC `loadfile` 从头加载，不续播）
    /// 2. `reembed_and_register_renderer` 重新嵌入 WorkerW、执行 `after_embed`
    ///    （IPC `loadfile` 重新加载视频）并重建 PauseSender
    /// 3. 将共享状态同步为 `Playing` 并 `notify_state_changed` 通知前端 UI
    ///
    /// # 暂停位图
    ///
    /// **不触碰** `pause_reasons`：本方法只负责"重建渲染器窗口"，暂停/恢复位图由
    /// 调用方（`resume_all_fast` / `enter_pure_mode`）自行协调，避免把无关语义
    /// 塞入位图。
    ///
    /// # 错误处理
    ///
    /// 任一失败分支均记录与原实现相同的 `error` 日志并返回 `Err`（调用方负责聚合
    /// 为 `failed` 列表或向上传播）。
    pub(crate) fn revive_terminated(&mut self, display_id: &str) -> Result<(), MirrorStarError> {
        self.revive_renderer(display_id, "全屏终止后重启壁纸失败")
    }

    /// [`Self::revive_terminated`] 的通用实现：`reason` 用作错误日志前缀。
    ///
    /// 全屏恢复、HDR 直通切换重建等路径共用同一套 play → reembed → 状态同步流程，
    /// 但日志前缀应体现真实触发原因（避免"全屏终止后"误导其它场景）。
    fn revive_renderer(&mut self, display_id: &str, reason: &str) -> Result<(), MirrorStarError> {
        // 先通过 `get_mut().map(|r| r.play())` 得到 `Option<Result<..>>`：
        // 闭包返回 play() 的 Result，借用随 map 调用结束而释放，之后才能
        // 以 `&mut self` 调用 reembed_and_register_renderer（避免借用冲突）。
        match self.wallpapers.get_mut(display_id).map(|r| r.play()) {
            Some(Ok(())) => {
                match self.reembed_and_register_renderer(display_id) {
                    Ok(()) => {
                        // 此处 get 返回 reembed 替换后的新 sender；将共享状态
                        // 同步为 Playing 并通知前端 UI。
                        if let Some(sender) = self.pause_senders.get(display_id) {
                            sender.set_state(WallpaperState::Playing);
                            sender.notify_state_changed(display_id);
                        }
                        // 重建后的 play() 使用最新 HDR 直通标志，待重建标记已消费。
                        self.pending_hdr_rebuild.remove(display_id);
                        Ok(())
                    }
                    Err(e) => {
                        tracing::error!(display_id, error = %e, "{}：重新嵌入失败", reason);
                        Err(e)
                    }
                }
            }
            Some(Err(e)) => {
                tracing::error!(display_id, error = %e, "{}", reason);
                Err(e)
            }
            None => {
                tracing::error!(display_id, "{}：渲染器不存在", reason);
                Err(MirrorStarError::DesktopIntegration(format!(
                    "{}：渲染器不存在 ({display_id})",
                    reason
                )))
            }
        }
    }

    /// 采集"应为播放"的视频渲染器探针快照（display_id 升序，便于测试确定性）。
    ///
    /// 只收集 `state() == Playing` 且 `liveness_probe()` 返回 `Some` 的显示器：
    /// - Terminated（已被全屏处置终止）不参与——由既有恢复路径负责；
    /// - Paused 不参与——暂停时时钟本就不前进，属预期；
    /// - 图片 / GIF / 网页渲染器探针为 `None`，自然不入集。
    ///
    /// 之所以把"逐屏可能阻塞的 IPC 查询"收敛到本方法并只在调用方显式采样时执行：
    /// 看护/退出编排持有上一轮快照做比较，判定策略留在调用方（引擎只提供原语），
    /// 避免引擎自行起线程或缓存采样引入额外状态。排序保证多屏结果稳定，便于断言。
    pub fn probe_playing_videos(&mut self) -> Vec<(String, LivenessProbe)> {
        let mut probes: Vec<(String, LivenessProbe)> = self
            .wallpapers
            .iter_mut()
            .filter(|(_, renderer)| renderer.state() == WallpaperState::Playing)
            .filter_map(|(display_id, renderer)| {
                renderer
                    .liveness_probe()
                    .map(|probe| (display_id.clone(), probe))
            })
            .collect();
        probes.sort_by(|a, b| a.0.cmp(&b.0));
        probes
    }

    /// 返回状态为 `Terminated` 的渲染器显示器 id（升序）。
    ///
    /// SD-07：子进程异常退出后 `state()` 已同步为 `Terminated`（见
    /// [`crate::wallpaper::SubprocessRendererBase`]），存活看护据此识别需要重建的
    /// 渲染器；全屏终止等有意终止由调用方（暂停位图为空判定）排除。
    pub fn terminated_renderer_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .wallpapers
            .iter()
            .filter(|(_, renderer)| renderer.state() == WallpaperState::Terminated)
            .map(|(display_id, _)| display_id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// 异常退出（`Terminated`）渲染器自愈：复用 `terminate → revive` 重建链路。
    ///
    /// 与 [`Self::heal_stalled_renderer`] 同族（不新增渲染器逻辑）；**不触碰**
    /// `pause_reasons` 位图，暂停语义由调用方（存活看护已确认位图为空）保证。
    pub fn heal_terminated_renderer(&mut self, display_id: &str) -> Result<(), MirrorStarError> {
        self.rebuild_renderer(display_id, "渲染器异常退出后重建失败")
    }

    /// 自愈停滞的视频渲染器（重建渲染器，复用既有"全屏终止后恢复"链路）。
    ///
    /// 顺序：`terminate()`（失败仅 warn 并继续）→ `revive_terminated(display_id)`
    /// （`play()` + `reembed_and_register_renderer()` + PauseSender 状态同步）。
    ///
    /// **禁止**在渲染器仍存活时直接调用 `play()`：`VideoRenderer::play()` 无条件
    /// spawn 新 mpv 进程/窗口，会产生第二个 mpv。故必须先 `terminate()`。
    /// **不触碰** `pause_reasons` 位图：自愈只重建渲染器，暂停语义由调用方保证。
    pub fn heal_stalled_renderer(
        &mut self,
        display_id: &str,
        prev_time_pos: f64,
        curr_time_pos: f64,
        source: &str,
    ) -> Result<(), MirrorStarError> {
        tracing::warn!(
            display_id,
            prev_time_pos,
            curr_time_pos,
            source,
            "检测到视频壁纸输出停滞，执行自愈（重建渲染器）"
        );
        self.rebuild_renderer(display_id, "视频停滞自愈重启壁纸失败")
    }

    /// 重建指定显示器的渲染器（`terminate` + `revive_terminated` 的最小抽取）。
    ///
    /// 抽取自 [`Self::heal_stalled_renderer`] 的"终止后重建"主体，供多处复用、
    /// 避免出现两份渲染器重建逻辑：
    /// - [`Self::heal_stalled_renderer`]：视频输出停滞自愈（先打出停滞上下文日志）；
    /// - [`Self::heal_desktop_layer`]：桌面层自愈中渲染器窗口已被销毁的分支；
    /// - [`Self::set_hdr_passthrough`]：直通开关切换后重建正在播放的视频。
    ///
    /// 先终止：`terminate` 会置 Terminated 状态 + `ipc.quit` + `stop_process`
    /// （超时强杀）。失败不阻断——即便进程未能优雅退出，随后 `revive_terminated`
    /// 的 `play()` 仍会尝试重建；强杀兜底在 `stop_process` 内已尽力，终止失败
    /// 仅 warn 保留证据。
    ///
    /// `reason` 透传给 revive 的错误日志前缀，避免非全屏场景沿用"全屏终止后"文案。
    pub(crate) fn rebuild_renderer(
        &mut self,
        display_id: &str,
        reason: &str,
    ) -> Result<(), MirrorStarError> {
        if let Some(renderer) = self.wallpapers.get_mut(display_id) {
            if let Err(e) = renderer.terminate() {
                tracing::warn!(
                    display_id,
                    error = %e,
                    "重建渲染器：终止旧渲染器失败，继续尝试重建"
                );
            }
        }
        self.revive_renderer(display_id, reason)
    }

    /// 引擎级桌面层统一自愈入口：重初始化桌面句柄 → 修复已脱离的存活窗口 → 重建已销毁渲染器。
    ///
    /// 背景：Explorer 重启、Win+Tab 抬起/放下桌面、锁屏-解锁、睡眠唤醒都会销毁
    /// `Progman`/`WorkerW`；壁纸窗口是它们的子窗口，会一并被销毁。仅靠
    /// `DesktopIntegrator::check_and_reinitialize` 只能重嵌**存活**窗口，无法让已销毁
    /// 的渲染器复活，结果就是壁纸永久消失。本方法是唯一编排入口：先重初始化桌面
    /// 句柄，再按窗口健康状态分流，必要时复用 `terminate` + `revive_terminated` 链路
    /// 重建渲染器（与 `heal_stalled_renderer` 同一套原语，不新增渲染器逻辑）。
    ///
    /// 返回值 `bool` 表示桌面句柄是否被实际重初始化（透传 `check_and_reinitialize`）。
    ///
    /// # 不做无谓重嵌（避免周期性抖动）
    ///
    /// 存活窗口**只有已脱离桌面层**（`is_attached_to_wallpaper_layer` 为假）时才重嵌：
    /// - 句柄失效触发的重初始化路径中，`check_and_reinitialize` 已把存活窗口重新嵌入，
    ///   此处再嵌一次是重复的 `SetParent` + z 序重排（会短暂把窗口抬到兄弟顶部）；
    /// - 300s 兜底轮询每次都会走到本方法，若无条件重嵌，会每 5 分钟制造一次
    ///   重排/合成抖动（视频宿主还可能因 `SWP_FRAMECHANGED` 闪一帧）。
    ///
    /// 附着判定只确认父窗口正确，不能保证 z 序仍然正确（运行期可能被 DefView
    /// 重建、第三方置顶工具等外部因素抬高）。因此仍附着的窗口会先做一次**零写入**
    /// 的 z 序体检（`reassert_zorder`）：仅在检测到 z 序错误时才重断言锚点
    ///（`ZOrderRepair::Fixed`，只做 z 序写入、不重嵌）；宿主已变
    ///（`ZOrderRepair::NeedsReembed`）才落到下面的重嵌逻辑；重断言失败
    ///（`ZOrderRepair::Failed`）只记 `warn` 不重嵌（避免每 5 分钟抖动）。
    ///
    /// # 锁顺序（重要）
    ///
    /// `check_and_reinitialize` 与逐屏重嵌都在 `self.desktop` 锁内执行，而重建路径
    /// 会经 `revive_terminated` → `reembed_and_register_renderer` **再次获取同一把
    /// `desktop` 锁**。故重初始化必须放进独立作用域、取到返回值后立即释放锁；
    /// 若在锁内直接进入逐屏循环会自死锁（`std::sync::Mutex` 不可重入）。
    /// 逐屏的重嵌/重建也各自"取锁 → 用 → 释放"，不在同一锁作用域内串联。
    ///
    /// # 暂停语义
    ///
    /// `pause_reasons` 非空时**不**重建已终止的渲染器：保持全屏 / 电池暂停语义，
    /// 避免自愈把"本应保持暂停"的壁纸复活。读锁失败时按"暂停中"保守处理。
    /// 暂停期间被销毁的窗口（`RendererHealth::Dead`）不在此处重建，改由暂停解除后的
    /// `resume_all_fast` 检测 `hwnd` 失效并重建（SD-27）。
    ///
    /// 单屏手动暂停（`manual_paused`）不阻止重建（桌面/锁屏事件后仍需恢复窗口），
    /// 但重建成功后会补发 Pause 保持暂停态（SD-31）。
    ///
    /// # 失败处理
    ///
    /// 单屏失败仅记录 `error!` 并继续（best-effort），不中断其余显示器，也不修改
    /// `wallpaper_mode` / `wallpaper_sources` / `pause_reasons` / `wallpaper_scaling_modes`。
    pub fn heal_desktop_layer(&mut self) -> Result<bool, MirrorStarError> {
        // 1. 纯净壁纸模式：临时覆盖窗是顶层窗口、不挂在桌面层下，重嵌反而会破坏模式。
        if self.pure_mode.is_some() {
            tracing::debug!("纯净壁纸模式运行中，跳过桌面层自愈");
            return Ok(false);
        }

        // 2. 重初始化桌面句柄。独立作用域确保锁在逐屏循环前释放——
        //    下面的重建路径会再次获取同一把 desktop 锁（见方法注释"锁顺序"）。
        let did_reinit = {
            let mut desktop = self.desktop.lock().map_err(|e| {
                MirrorStarError::DesktopIntegration(format!("获取桌面集成器锁失败: {}", e))
            })?;
            desktop.check_and_reinitialize()?
        };

        // 3. 暂停判定：读失败按"暂停中"保守处理。
        let paused = match self.pause_reasons.lock() {
            Ok(reasons) => !reasons.is_empty(),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "读取暂停原因失败，按暂停中保守处理：仅修复脱离窗口，不重建渲染器"
                );
                true
            }
        };

        // 4. 先克隆 display_id 列表，避免遍历时与 `&mut self` 的方法调用冲突。
        let display_ids: Vec<String> = self.wallpapers.keys().cloned().collect();

        let mut healed = 0usize;
        let mut skipped = 0usize;
        let mut failed = 0usize;
        for display_id in display_ids {
            let hwnd = self.wallpapers.get(&display_id).and_then(|r| r.hwnd());
            let health = classify_renderer_health(
                hwnd.is_some(),
                hwnd.is_some_and(|h| unsafe { IsWindow(h).as_bool() }),
            );
            match health {
                RendererHealth::Attached => {
                    let Some(hwnd) = hwnd else {
                        // classify_renderer_health 对 None 必判 Dead，此分支不可达；
                        // 保留 continue 而非 unwrap，避免未来判定变化时 panic。
                        continue;
                    };
                    // 仍正确挂在壁纸层下 → 无需重嵌（见方法注释"不做无谓重嵌"）。
                    let attached = self
                        .desktop
                        .lock()
                        .map(|desktop| desktop.is_attached_to_wallpaper_layer(hwnd))
                        .unwrap_or(false);
                    if attached {
                        // 附着只说明父窗口对；z 序可能被外部改变（DefView 重建、第三方工具置顶等）。
                        let repair = self
                            .desktop
                            .lock()
                            .map(|desktop| desktop.reassert_zorder(hwnd))
                            .unwrap_or(crate::desktop::worker_w::ZOrderRepair::NotApplicable);
                        match repair {
                            crate::desktop::worker_w::ZOrderRepair::Ok
                            | crate::desktop::worker_w::ZOrderRepair::NotApplicable => {
                                skipped += 1;
                                continue;
                            }
                            crate::desktop::worker_w::ZOrderRepair::Fixed => {
                                healed += 1;
                                tracing::info!(
                                    display_id,
                                    "桌面层自愈：壁纸 z 序被外部改变，已重断言锚点（未重嵌）"
                                );
                                continue;
                            }
                            crate::desktop::worker_w::ZOrderRepair::Failed => {
                                failed += 1;
                                tracing::warn!(
                                    display_id,
                                    "桌面层自愈：z 序重断言失败，壁纸可能仍在 DefView 之上遮挡桌面图标"
                                );
                                continue;
                            }
                            crate::desktop::worker_w::ZOrderRepair::NeedsReembed => {}
                        }
                    }
                    // 半脱离（仍在但父级不对，如历史上半摘出残留）→ 重嵌恢复。
                    let embed_result = self
                        .desktop
                        .lock()
                        .map_err(|e| {
                            MirrorStarError::DesktopIntegration(format!(
                                "获取桌面集成器锁失败: {}",
                                e
                            ))
                        })
                        .and_then(|mut desktop| {
                            desktop.embed_wallpaper(hwnd, &display_id, self.arrangement)
                        });
                    match embed_result {
                        Ok(()) => healed += 1,
                        Err(e) => {
                            failed += 1;
                            tracing::error!(
                                display_id,
                                error = %e,
                                "桌面层自愈：重嵌脱离窗口失败，继续修复其余显示器"
                            );
                        }
                    }
                }
                RendererHealth::Dead => {
                    // 暂停中不重建：保持全屏 / 电池暂停语义。
                    if paused {
                        tracing::debug!(display_id, "暂停中，跳过重建");
                        continue;
                    }
                    match self.rebuild_renderer(&display_id, "桌面层自愈重启壁纸失败") {
                        Ok(()) => {
                            healed += 1;
                            // SD-31：用户手动暂停的显示器重建后补发 Pause 保持暂停态
                            // （revive 路径会把共享状态同步为 Playing）。
                            if self.is_manually_paused(&display_id)
                                && !self.re_pause_display(&display_id)
                            {
                                tracing::warn!(
                                    display_id,
                                    "桌面层自愈：重建后保持手动暂停补发 Pause 失败"
                                );
                            }
                        }
                        Err(e) => {
                            failed += 1;
                            tracing::error!(
                                display_id,
                                error = %e,
                                "桌面层自愈：重建渲染器失败，继续修复其余显示器"
                            );
                        }
                    }
                }
            }
        }

        if did_reinit || healed > 0 || failed > 0 {
            tracing::info!(did_reinit, healed, skipped, failed, "桌面层自愈完成");
        } else {
            // 无实际变化（如 Explorer 临时创建/销毁非当前壁纸层 WorkerW）：降噪为 debug
            tracing::debug!(
                did_reinit,
                healed,
                skipped,
                failed,
                "桌面层自愈无实际变化（临时 WorkerW 销毁等事件，跳过重复重嵌）"
            );
        }
        Ok(did_reinit)
    }

    /// 为 PauseSender spawn 状态变更转发任务并注册到 `pause_senders`。
    ///
    /// 抽象自 `embed_and_register_renderer` / `reembed_and_register_renderer` 的
    /// 公共逻辑（DR-33 原子交换 `commit_atomic_swap` 亦复用之）：将 PauseSender 的
    /// `state_changed` broadcast 通道转发到全局通道。`Handle::try_current()` 使
    /// 同步测试（无 tokio runtime）环境跳过 spawn。转发任务在 sender 被
    /// `close_wallpaper` drop 时因 `recv()` 返回 `Closed` 自动退出，无泄漏。
    fn register_pause_sender(&mut self, sender: PauseSender, display_id: &str) {
        let rx = sender.subscribe_state_changes();
        let global_tx = self.global_state_changed.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut rx = rx;
                while let Ok(display_id) = rx.recv().await {
                    // send 失败仅因无订阅者（Tauri 层未启动或已退出），静默忽略
                    let _ = global_tx.send(display_id);
                }
            });
        }
        self.pause_senders.insert(display_id.to_string(), sender);
    }

    /// 将已完成嵌入的渲染器一次性注册进 engine 各 map（WorkerW 模式）。
    ///
    /// 抽象自 `embed_and_register_renderer` 的注册逻辑（DR-33 原子交换
    /// `commit_atomic_swap` 亦复用之）。写入 `wallpaper_mode` / `wallpaper_sources` /
    /// `pause_senders` / `wallpapers`；不负责嵌入（embed）与 `after_embed` 钩子，
    /// 由调用方在达到会失败前完成。
    fn register_renderer_maps(
        &mut self,
        mut renderer: Box<dyn WallpaperRenderer>,
        display_id: &str,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
    ) {
        // 新渲染器创建时已读取最新配置（含 HDR 直通），旧的待重建标记不再需要。
        self.pending_hdr_rebuild.remove(display_id);
        self.wallpaper_mode
            .insert(display_id.to_string(), WallpaperMode::WorkerW);
        self.wallpaper_sources
            .insert(display_id.to_string(), (source.clone(), wallpaper_type));
        if let Some(sender) = renderer.create_pause_sender(display_id) {
            self.register_pause_sender(sender, display_id);
        }
        self.wallpapers.insert(display_id.to_string(), renderer);
        // SD-05：所有注册路径（legacy 三阶段 / 原子交换换槽）统一按全局暂停原因位图
        // 对新渲染器补发暂停，避免 legacy 新建（Web / 纯模式 / 无旧窗回退）绕过暂停态。
        self.apply_pause_reasons_to(display_id);
    }

    /// 阶段 1（锁内，廉价）：准备原子交换的配置快照，旧壁纸保持不动。
    ///
    /// 原子交换（方案 C，DR-33 §8.4）用于"轮换 apply"时消除无壁纸窗口：旧壁纸
    /// 全程不 close/不 hide/不 pause、不离开槽位，继续盖住屏幕作为占位；返回的
    /// `config` 快照供调用方在引擎锁外构建新渲染器。
    ///
    /// - **绝不关闭旧壁纸**（与 `prepare_set_wallpaper` 不同，那是阶段 1 先关旧）。
    /// - 记录当前旧渲染器 `id`（由 `wallpaper_sources` 派生），供 `build_new_renderer`
    ///   短路新图 == 旧图，以及 `commit_atomic_swap` 换槽。
    /// - 记录该显示器当前缩放模式快照（`scaling_mode_for`，含 "all"/默认回退），
    ///   供 `build_new_renderer` 判定"同图同模式"才短路。
    ///
    /// # 回退
    ///
    /// 仅当该 display 当前存在 WorkerW（含 hwnd 可压底）渲染器时才返回 `Swap`；
    /// Native 模式（无 hwnd 可压底）或无现有壁纸时返回 `Fallback`，调用方应回退
    /// 到三阶段流程（先关后设）。
    pub fn prepare_atomic_swap(&mut self, display_id: &str) -> AtomicSwapPrepare {
        let old_renderer_id = self
            .wallpaper_sources
            .get(display_id)
            .map(|(s, t)| renderer_id(s, *t));

        // 需要"旧 WorkerW 保持压底占位"才可原子交换；Native 无 hwnd 或暂无壁纸 → 回退
        if !self.wallpapers.contains_key(display_id) || self.is_native_mode(display_id) {
            return AtomicSwapPrepare::Fallback { old_renderer_id };
        }

        let config = self.renderer_config();
        let old_scaling_mode = self.scaling_mode_for(display_id);
        AtomicSwapPrepare::Swap(AtomicSwapPending {
            config,
            clear_native: false,
            old_renderer_id,
            old_scaling_mode,
        })
    }

    /// 阶段 A（锁内）：嵌入新窗并点火（after_embed / loadfile），旧壁纸保持占位。
    ///
    /// 原子交换三段式的首段：在引擎锁内将新窗以 `HWND_BOTTOM` 藏入旧壁纸之下，
    /// 然后触发 `after_embed`（视频：IPC `loadfile`）。返回后调用方可在引擎锁外
    /// `wait_new_ready` 等待首帧就绪。
    ///
    /// 本方法**不登记新窗**、**不从 `self.wallpapers` 移除旧窗**、**不 terminate 旧窗**
    /// ——这些留给 `commit_atomic_swap`（阶段 C）。任何失效步骤返回 `Err` 并
    /// terminate 新窗，旧壁纸仍在 map、原封不动（DR-40：A/B 阶段旧窗始终占位）。
    ///
    /// 所有权：调用方传入 `new_renderer`，本方法借用执行嵌入后原样返回（仍由调用方持有），
    /// 复用同一对象做 `wait_new_ready` 与 `commit_atomic_swap`。
    pub fn embed_atomic_into(
        &mut self,
        mut new_renderer: Box<dyn WallpaperRenderer>,
        display_id: &str,
    ) -> Result<Box<dyn WallpaperRenderer>, MirrorStarError> {
        // 1. 新窗藏入旧壁纸之下（HWND_BOTTOM）。嵌入失败 → 终止新窗并返回 Err，旧壁纸未动
        if let Some(hwnd) = new_renderer.hwnd() {
            let embed_result = {
                let mut desktop = self.desktop.lock().map_err(|e| {
                    MirrorStarError::DesktopIntegration(format!("获取桌面集成器锁失败: {}", e))
                })?;
                // pending 语义：只嵌入不登记，commit 成功时才由 commit_atomic_swap 登记
                desktop.embed_wallpaper_pending(hwnd, display_id, self.arrangement)
            };
            if let Err(e) = embed_result {
                tracing::warn!(error = %e, display_id, "原子交换：阶段 A 新窗嵌入失败，终止新窗、保持旧壁纸");
                let _ = new_renderer.terminate();
                return Err(e);
            }
        }

        // 2. after_embed（视频 loadfile；失败 terminate 新窗、旧壁纸未动）
        if let Err(e) = new_renderer.after_embed() {
            tracing::error!(error = %e, display_id, "原子交换：阶段 A after_embed 失败，终止新窗、保持旧壁纸");
            let _ = new_renderer.terminate();
            return Err(e);
        }

        tracing::info!(display_id, "原子交换：阶段 A 完成（新窗已嵌入并 loadfile）");
        Ok(new_renderer)
    }

    /// 阶段 C（锁内）：一次性换槽 old→new（DR-33 步骤 C，DR-40 双窗安全）。
    ///
    /// 前置条件：新渲染器已由调用方完成阶段 A（`embed_atomic_into`：嵌入 + loadfile）
    /// 与阶段 B（引擎锁外 `wait_new_ready`：首帧就绪）。
    ///
    /// 执行步骤（换槽临界区）：
    /// 0. 纯净壁纸模式复核：阶段 B 期间若用户进入纯净模式（旧窗可能已被摘出/置顶），
    ///    弃置新窗并取消换槽，避免 terminate 已置顶的旧窗导致 `lifted` 悬空
    /// 1. DR-40 commit 前校验：新窗父窗口仍为当前 WorkerW，否则放弃 commit（terminate 新窗）。
    ///    校验先于换槽，校验失败时旧壁纸仍在 map 未动，无需回滚，也不会因 Drop 误杀旧壁纸
    ///    校验通过后在同一 desktop 锁作用域内把 pending 窗登记进 `active_wallpapers`
    /// 2. 校验通过后才 `self.wallpapers.remove(display_id)` 取旧（P1-5：A/B 阶段旧窗始终在 map）
    /// 3. 一次换槽（复用 `register_renderer_maps`，不先关旧）
    /// 4. 按当前全局 `PauseReason` 位图对新渲染器补发暂停（DR-20）
    /// 5. 写回本显示器缩放模式记忆（`wallpaper_scaling_modes`，仅在与当前生效值
    ///    不同时写，避免把 "all"/默认回退物化成 per-display 条目）
    /// 6. terminate 旧渲染器（失败则强毁旧 hwnd 兜底）
    ///
    /// 任何失效步骤在换槽前返回 `Err` 并 terminate 新渲染器；旧壁纸全程在 map、未动，
    /// 无需重嵌回滚。换槽后无 `Err` 路径，返回 `Ok(())`。
    pub fn commit_atomic_swap(
        &mut self,
        mut new_renderer: Box<dyn WallpaperRenderer>,
        display_id: &str,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
        scaling_mode: ScalingMode,
    ) -> Result<(), MirrorStarError> {
        // 纯净壁纸模式复核：路由只在入口判定一次，阶段 B 在锁外等待首帧期间用户
        // 可能已进入纯净模式（旧窗被 `detach_for_pure_mode` 置顶/摘出）。此时若继续
        // 换槽并 terminate 旧窗，会让 pure_mode.lifted 指向已销毁窗口。弃置新窗、
        // 保持旧壁纸与纯模式登记原样。
        if crate::pure_mode::is_active() {
            tracing::warn!(
                display_id,
                "原子交换：阶段 B 期间进入纯净壁纸模式，弃置新窗、取消换槽"
            );
            let _ = new_renderer.terminate();
            return Err(MirrorStarError::DesktopIntegration(
                "原子交换已取消：期间进入纯净壁纸模式".to_string(),
            ));
        }

        // DR-40 commit 前校验：新窗父窗口仍为当前 WorkerW，否则放弃 commit（terminate 新窗）。
        // 校验必须先于换槽：若先 remove 旧窗，校验失败路径上 old_renderer 随函数返回被 Drop，
        // Drop 会终止旧壁纸进程（VideoRenderer::drop），导致屏幕空白且轮换永不提交。
        // 同一 desktop 锁作用域内完成"校验 → 登记 pending 窗"：pending 窗此前未入
        // `active_wallpapers`，只有校验通过才转为正式登记；失败时登记表仍指向旧窗。
        if let Some(hwnd) = new_renderer.hwnd() {
            let parent_ok = {
                let mut desktop = self.desktop.lock().map_err(|e| {
                    MirrorStarError::DesktopIntegration(format!("获取桌面集成器锁失败: {}", e))
                })?;
                let ok = desktop.is_attached_to_wallpaper_layer(hwnd);
                if ok {
                    desktop.commit_active_wallpaper(display_id, hwnd, self.arrangement);
                }
                ok
            };
            if !parent_ok {
                tracing::warn!(
                    display_id,
                    "原子交换：commit 前校验失败（新窗父窗口已非当前壁纸层），弃置新窗"
                );
                let _ = new_renderer.terminate();
                return Err(MirrorStarError::DesktopIntegration(
                    "原子交换 commit 前校验失败：新窗父窗口已非当前壁纸层".to_string(),
                ));
            }
        }

        // 换槽临界区：校验通过后才从 map 取出旧窗（P1-5）。A/B 阶段旧窗始终在 map 占位。
        let old_renderer = self.wallpapers.remove(display_id);
        let old_hwnd = old_renderer.as_ref().and_then(|r| r.hwnd());

        // 一次换槽（复用注册逻辑，不先关旧；register_renderer_maps 内部已按全局
        // PauseReason 位图对新渲染器补发暂停，DR-20 / SD-05）
        self.register_renderer_maps(new_renderer, display_id, source, wallpaper_type);

        // 写回缩放模式记忆，使后续 scaling_mode_for 反映本显示器实际生效的模式。
        // 仅在目标值与当前生效值不同时写：否则每次换图都会把 "all"/默认回退
        // 物化成 per-display 条目，导致后续修改 "all" 缩放对该屏失效。
        self.note_applied_scaling(display_id, scaling_mode);

        // terminate 旧渲染器（失败强毁旧 hwnd 兜底）
        if let Some(mut old) = old_renderer {
            if let Err(e) = old.terminate() {
                tracing::warn!(error = %e, display_id, "原子交换：终止旧渲染器失败，强毁旧窗口兜底");
                if let Some(old_hwnd) = old_hwnd {
                    unsafe {
                        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(old_hwnd);
                    }
                }
            }
        }

        tracing::info!(display_id, "原子交换：换槽完成（old→new）");
        Ok(())
    }

    /// 按当前全局暂停原因位图 / 单屏手动暂停集合，对指定显示器的渲染器补发暂停命令
    /// （DR-20 / SD-31）。
    ///
    /// 原子交换提交新渲染器时，若全局处于暂停态（位图非空）或该屏被用户手动暂停
    /// （`manual_paused` 命中），新壁纸须跟随暂停，避免轮换换槽 / legacy 重注册
    /// 把暂停中的壁纸恢复播放。
    fn apply_pause_reasons_to(&self, display_id: &str) {
        let paused =
            !self.pause_reasons_snapshot().is_empty() || self.is_manually_paused(display_id);
        if !paused {
            return;
        }
        if let Some(sender) = self.pause_senders.get(display_id) {
            if let Err(e) = sender.send(PauseCommand::Pause) {
                tracing::warn!(error = %e, display_id, "对新注册渲染器补发暂停失败");
            }
        }
    }

    /// 关闭指定显示器上的壁纸（立即清除系统壁纸）。
    ///
    /// 同步清理 4 个 per-display_id HashMap：pause_senders / wallpaper_mode /
    /// wallpaper_sources / wallpapers，确保关闭后无残留运行态。
    /// 缩放模式记忆（`wallpaper_scaling_modes`）是用户偏好而非运行态，关闭壁纸时**保留**
    /// （SD-04：否则 legacy / Native 路径关闭后下次轮换 / 设图会静默退回默认 Fill）。
    ///
    /// 等价于 `close_wallpaper_with_clear(display_id, true)`——Native 壁纸关闭时
    /// 同步清除系统壁纸设置。需要"关闭但不立即清除"（延迟清除，用于轮换丝滑度
    /// 修复）时请使用私有实现 `close_wallpaper_with_clear(display_id, false)`。
    pub fn close_wallpaper(&mut self, display_id: &str) -> Result<(), MirrorStarError> {
        self.close_wallpaper_with_clear(display_id, true)
    }

    /// 关闭指定显示器上的壁纸，可控制是否清除系统壁纸。
    ///
    /// `clear_native=false` 用于"先关后设"延迟清除场景：关闭旧 Native 壁纸时保留
    /// 系统壁纸（旧画面保持显示），待新 WorkerW 窗嵌入后再由调用方补清除。
    /// 所有其他调用点传入 `true` 保持原语义。
    fn close_wallpaper_with_clear(
        &mut self,
        display_id: &str,
        clear_native: bool,
    ) -> Result<(), MirrorStarError> {
        // SD-45：先取出待清理登记，任一清理步骤失败时完整恢复（避免返回 Err 却已把
        // 壁纸登记清空留下半更新状态：调用方重试/回滚时会把该屏误判为无壁纸）。
        let pause_sender = self.pause_senders.remove(display_id);
        let pending_hdr = self.pending_hdr_rebuild.remove(display_id);
        let mode = self.wallpaper_mode.remove(display_id);
        let source = self.wallpaper_sources.remove(display_id);
        // SD-04：保留 wallpaper_scaling_modes（按显示器的用户缩放偏好），关闭壁纸
        // 不应清除记忆——否则 legacy / Native 关闭后下次轮换 / 设图会退回默认 Fill，
        // 与 config.scaling.modes / UI 显示脱节。W-008 回退以入口处快照的
        // original_mode 为准，不依赖 close 清空该映射。

        let rollback = |this: &mut Self,
                        renderer: Option<Box<dyn WallpaperRenderer>>,
                        mode: Option<WallpaperMode>,
                        source: Option<(WallpaperSource, WallpaperType)>,
                        pause_sender: Option<PauseSender>,
                        pending_hdr: bool| {
            if let Some(renderer) = renderer {
                this.wallpapers.insert(display_id.to_string(), renderer);
            }
            if let Some(mode) = mode {
                this.wallpaper_mode.insert(display_id.to_string(), mode);
            }
            if let Some(source) = source {
                this.wallpaper_sources
                    .insert(display_id.to_string(), source);
            }
            if let Some(sender) = pause_sender {
                this.pause_senders.insert(display_id.to_string(), sender);
            }
            if pending_hdr {
                this.pending_hdr_rebuild.insert(display_id.to_string());
            }
        };

        if let Some(WallpaperMode::Native) = mode {
            if clear_native {
                // 原生壁纸：清除系统壁纸设置
                // raised desktop 下 clear_native_wallpaper 内部会跳过 SPI 调用，避免销毁其他显示器正在使用的 WorkerW。
                if let Err(e) = native_wallpaper::clear_native_wallpaper() {
                    rollback(self, None, mode, source, pause_sender, pending_hdr);
                    return Err(e);
                }
                tracing::info!(display_id, "关闭原生壁纸");
            } else {
                // 延迟清除：保留系统壁纸，待新窗嵌入后补清除
                tracing::debug!(display_id, "关闭原生壁纸（延迟清除，待新窗嵌入后补清）");
            }
        } else {
            let renderer = self.wallpapers.remove(display_id);
            if let Some(mut renderer) = renderer {
                // WorkerW 壁纸：尝试全部清理步骤，收集失败信息（不 fail-fast）
                let mut errors: Vec<String> = Vec::new();
                if let Err(e) = renderer.terminate() {
                    errors.push(format!("terminate: {}", e));
                }
                match self.desktop.lock() {
                    Ok(mut desktop) => {
                        if let Err(e) = desktop.remove_wallpaper(display_id) {
                            errors.push(format!("remove_wallpaper: {}", e));
                        }
                    }
                    Err(e) => errors.push(format!("desktop_lock: {}", e)),
                }
                if !errors.is_empty() {
                    tracing::warn!(display_id, errors = ?errors, "关闭 WorkerW 壁纸部分失败，回滚登记");
                    rollback(
                        self,
                        Some(renderer),
                        mode,
                        source,
                        pause_sender,
                        pending_hdr,
                    );
                    return Err(MirrorStarError::DesktopIntegration(format!(
                        "close_wallpaper 部分失败: {}",
                        errors.join("; ")
                    )));
                }
                tracing::info!(display_id, "关闭 WorkerW 壁纸");
            }
        }
        Ok(())
    }

    /// 按文件路径关闭正在运行的壁纸
    /// 用于删除壁纸时关闭其运行实例
    ///
    /// W13 修复：路径比较前进行规范化（lowercase + 统一分隔符为 `\`），
    /// 避免 `C:/a/b.mp4` 与 `c:\a\b.mp4` 因大小写/分隔符差异无法匹配。
    /// 不使用 `std::fs::canonicalize` 因其要求文件存在（删除场景文件可能已不存在）。
    pub fn close_wallpaper_by_path(&mut self, path: &str) -> Result<(), MirrorStarError> {
        let normalized_target = normalize_path_key(path);
        // SD-03：多屏运行同一壁纸（AllSame / Span 或 PerMonitor 多屏同图）时，
        // 收集全部匹配的显示器逐个关闭，避免 find_map 只关首个导致其余屏继续播放已删文件。
        let mut display_ids: Vec<String> = self
            .wallpaper_sources
            .iter()
            .filter_map(|(display_id, (source, _))| match source {
                WallpaperSource::File(p) if normalize_path_key(p) == normalized_target => {
                    Some(display_id.clone())
                }
                _ => None,
            })
            .collect();
        display_ids.sort();

        let (_, first_err) = super::fast_path::collect_per_display(
            display_ids,
            "关闭匹配壁纸失败，继续关闭其余显示器",
            |display_id| {
                tracing::info!(path = %path, display_id = %display_id, "关闭正在运行的壁纸");
                // SD-31：壁纸被删除 → 同时解除该屏的用户手动暂停标记（避免后续新壁纸
                // 被残留标记自动暂停）。
                self.clear_manual_paused(display_id);
                self.close_wallpaper(display_id)
            },
        );
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // ── 纯净壁纸模式编排（D3 / D4 / D7 / D8）───────────────────────────────
    //
    // 设计要点：
    // - **权威状态**：`self.pure_mode` 为 `Some` 即"处于模式"，进入/退出据此幂等。
    // - **标志时序（D7）**：`pure_mode::set_active(true)` 必须在任何置顶动作**之前**
    //   置位（使并发的调度器/状态守卫立即开始抑制），`set_active(false)` 必须在
    //   全部回嵌**完成之后**清除（使任何读方观察到的"活跃"都对应一致窗口层级）。
    // - **失败回滚**：逐屏置顶，任一屏失败即把已摘出的窗口全部嵌回、清标志并返回
    //   `Err`，不留"半进入"状态。
    // - **零 resize（D1）**：摘出/置顶复用 `pure_mode` 原语，矩形保持进入前不变。

    /// 进入纯净壁纸模式：把正在播放的壁纸窗口摘出 WorkerW 并置顶全屏。
    ///
    /// 幂等：已处于模式（`self.pure_mode.is_some()`）时直接返回 `Ok(())`。
    ///
    /// # 前置校验（D8）
    ///
    /// `wallpaper_mode` 为空（当前没有任何显示器设置壁纸）→ 返回
    /// [`MirrorStarError::InvalidArgument`]，记录 warn，不进入模式。
    ///
    /// # 执行顺序（见 D3 / D4 / D7）
    ///
    /// 1. `pure_mode::set_active(true)`（**早于任何置顶**）
    /// 2. 遍历 `wallpapers`：`hwnd()` 为空的渲染器先 [`Self::revive_terminated`] 重建，
    ///    再 `DesktopIntegrator::detach_for_pure_mode` 摘出 + 置顶；**视频显示器例外**
    ///    （架构 D1）：不摘出，原窗口全程留在 WorkerW，改由临时顶层渲染器覆盖，覆盖窗
    ///    接管呈现后暂停原视频窗口（消除双实例解码/双路音频），退出时恢复
    /// 3. Native 静态图片（无窗口）→ 为"有 Native 记录且没有 WorkerW 壁纸"的显示器
    ///    创建临时 `ImageRenderer` 窗口并置顶（见 [`Self::enter_pure_mode_temp_windows`]）
    /// 4. 全部成功后：关闭鼠标穿透（D2）、注册置顶窗口表（供 TaskbarCreated 重断言）、
    ///    写入 `self.pure_mode`
    ///
    /// # 暂停语义（SD-30）
    ///
    /// 暂停位图非空（全屏 / 电池 / 托盘暂停）时：**不复活**已终止（无窗口）的渲染器，
    /// 也**不为视频创建会播放的临时覆盖窗**（不启动新 mpv），仅对仍存活的非视频窗口
    /// 做摘出置顶（呈现当前静止画面）。这样退出纯净模式后不会出现"暂停原因仍在、壁纸
    /// 却已被复活为播放态"的漂移（全屏调和此时 level 未变、走 NoOp 不会补处置）。
    ///
    /// 任一步失败 → 回滚（嵌回已摘出窗口 + 终止已建临时渲染器 + 恢复被暂停的原视频 +
    /// 清标志）并返回原错误。
    pub fn enter_pure_mode(&mut self) -> Result<(), MirrorStarError> {
        // 幂等：已处于模式，无操作
        if self.pure_mode.is_some() {
            return Ok(());
        }

        // 前置校验：没有任何壁纸时拒绝进入（D8）
        if self.wallpaper_mode.is_empty() {
            tracing::warn!("纯净壁纸模式：当前没有任何壁纸，拒绝进入");
            return Err(MirrorStarError::InvalidArgument {
                reason: "当前没有任何壁纸，无法进入纯净壁纸模式".into(),
            });
        }

        // 标志必须早于置顶（D7）：置位后调度器/状态守卫立即开始抑制轮换与自动暂停
        crate::pure_mode::set_active(true);

        // 进入时快照排列方式：退出回嵌沿用（模式内用户不可改配置）
        let arrangement = self.arrangement();
        // SD-30：进入时快照暂停位图（模式内全屏/电源判定被守卫跳过，位图冻结）
        let paused = !self.pause_reasons_snapshot().is_empty();
        // 先收集 display_id，避免遍历 self.wallpapers 与后续 &mut self 调用借用冲突
        let display_ids: Vec<String> = self.wallpapers.keys().cloned().collect();

        let mut lifted: Vec<(String, HWND)> = Vec::new();
        // 进入时被本模式暂停的原视频显示器（退出/回滚时恢复，见 resume_pure_mode_paused_videos）
        let mut paused_videos: Vec<String> = Vec::new();
        // Span 视频只需一个全虚拟屏临时覆盖，避免 N 块屏各建一个重叠覆盖窗。
        let mut span_video_overlay_created = false;
        for display_id in &display_ids {
            // 无窗口（被全屏终止 / 子进程崩溃）
            let no_hwnd = self
                .wallpapers
                .get(display_id)
                .map(|r| r.hwnd().is_none())
                .unwrap_or(false);
            if no_hwnd {
                // SD-30：暂停原因活跃时不复活（不 spawn 新进程），保持死亡态至位图清空后
                // 由既有恢复路径（resume_all_fast / 存活看护）处理。
                if paused {
                    tracing::info!(
                        display_id,
                        "纯净壁纸模式：存在暂停原因（位图非空），跳过已终止渲染器的复活与呈现"
                    );
                    continue;
                }
                // 仅在需要时复活；失败即整体失败（回滚已摘出的窗口）
                if let Err(e) = self.revive_terminated(display_id) {
                    tracing::error!(display_id, error = %e, "纯净壁纸模式：重建渲染器失败，回滚");
                    self.rollback_pure_mode_enter(lifted, arrangement, paused_videos);
                    return Err(e);
                }
            }

            // 架构 D1：视频显示器**原窗口全程不搬动**（不摘出、不 SetParent /
            // SetWindowPos / ShowWindow）。实测"把视频窗口摘出 WorkerW 并置顶"会毒化
            // 本会话的 WorkerW 子层（之后该层不再产出可呈现帧，且退出侧的重建 / 回嵌 /
            // 窗口级唤醒手段均被证伪），而顶层窗口呈现正常（置顶期间画面在动）。故纯净
            // 模式的视频呈现改用**临时顶层渲染器覆盖**：原窗口留在 WorkerW 保持原位
            //（`wallpapers` / `wallpaper_sources` / `wallpaper_mode` / `active_wallpapers`
            // / `pause_senders` 条目全程不变），覆盖窗接管呈现后暂停原窗口以避免双实例
            // 解码，退出时销毁覆盖窗口并恢复原窗口即原样显露。
            if matches!(
                self.wallpaper_sources.get(display_id),
                Some((_, WallpaperType::Video))
            ) {
                // SD-30：暂停原因活跃时不新建覆盖渲染器（否则等于绕过暂停位图启动新 mpv
                // 播放）；原窗口保持进入前状态（暂停 / 终止），由既有恢复路径接管。
                if paused {
                    tracing::info!(
                        display_id,
                        "纯净壁纸模式：存在暂停原因（位图非空），跳过视频临时覆盖窗（不启动新解码实例）"
                    );
                    continue;
                }
                if !should_create_span_video_overlay(arrangement, span_video_overlay_created) {
                    // Span：首个全虚拟屏覆盖窗已覆盖本显示器，无需再建重叠解码实例；
                    // 但本显示器原视频窗口仍在 WorkerW 中解码 → 同样暂停，否则仍会
                    // 有 N 路原实例 + 1 路覆盖实例在同时解码/出声。
                    tracing::info!(
                        display_id,
                        "纯净壁纸模式：Span 视频已由首个全虚拟屏覆盖窗口承接，跳过重复创建"
                    );
                    if self.pause_original_video_for_pure_mode(display_id) {
                        paused_videos.push(display_id.clone());
                    }
                    continue;
                }
                // 目标矩形（复用 `pure_mode_target_rect`：Span 用虚拟屏整屏，否则取该
                // 显示器矩形）。临时窗口初始在 +32000 离屏，不能用 GetWindowRect 取目标矩形。
                let Some((x, y, w, h)) = self.pure_mode_target_rect(display_id, arrangement) else {
                    tracing::error!(
                        display_id,
                        "纯净壁纸模式：未找到显示器矩形，放弃临时视频覆盖（原窗口不受影响）"
                    );
                    continue;
                };
                // 配置快照复用既有无副作用的 `renderer_config()`（`prepare_set_wallpaper`
                // 亦用之），避免调用 prepare 本体引入关闭旧壁纸等副作用。
                let config = self.renderer_config();
                let scaling = self.scaling_mode_for(display_id);
                let Some(source) = self
                    .wallpaper_sources
                    .get(display_id)
                    .map(|(s, _)| s.clone())
                else {
                    continue;
                };
                // 顺序 play → lift_window_to_rect → after_embed：与 boot"窗口稳定嵌入后
                // loadfile"语义一致，避免离屏先加载的呈现竞态。全程 best-effort：失败即
                // 终止该临时渲染器并放弃本显示器覆盖（error!），不回滚整个进入流程。
                let mut renderer = match construct_renderer(
                    &source,
                    WallpaperType::Video,
                    scaling,
                    &config,
                    false,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::error!(
                            display_id,
                            error = %e,
                            "纯净壁纸模式：创建临时视频覆盖渲染器失败（放弃本显示器覆盖，原窗口不受影响）"
                        );
                        continue;
                    }
                };
                let Some(hwnd) = renderer.hwnd() else {
                    tracing::error!(
                        display_id,
                        "纯净壁纸模式：临时视频覆盖渲染器无句柄（放弃本显示器覆盖）"
                    );
                    let _ = renderer.terminate();
                    continue;
                };
                // 与 embed_wallpaper Step 1 同源：去边框 + 去任务栏（NOACTIVATE/TOOLWINDOW）。
                // 覆盖窗是视频宿主窗口（mpv 以 --wid 渲染其子窗口）；宿主创建即隐藏，
                // 去边框/去任务栏保证 lift_window_to_rect 显示后不出现任务栏项或边框。
                if let Err(e) = crate::desktop::window::make_borderless(hwnd) {
                    tracing::warn!(
                        display_id,
                        error = %e,
                        "纯净壁纸模式：覆盖窗去边框失败（仅美观受影响，继续置顶）"
                    );
                }
                crate::desktop::window::remove_from_taskbar(hwnd);
                // 根因（SubTask 2.12）：mpv 的 `auto-window-resize`（默认 yes）会在载入
                // 视频时按工作区（任务栏占 40px）与视频 16:9 自适配窗口，覆写应用设定的
                // 几何（实测 1920x1080 被改为 1848x1040@(36,20)）。实测在 loadfile **之前**
                // 设 `auto-window-resize=no` 可稳定保持 1920x1080（14/14 采样，画面非黑且在动、
                // 无黑边）；loadfile 之后再设无效。故必须在置顶后、`after_embed()`（loadfile）
                // 之前关闭该属性（best-effort，失败仅 warn 继续）。
                if let Err(e) = renderer.disable_auto_window_resize() {
                    tracing::warn!(
                        display_id,
                        error = %e,
                        "纯净壁纸模式：禁用 mpv 自动窗口适配失败（覆盖窗可能不严格全屏，继续）"
                    );
                }
                if let Err(e) = crate::pure_mode::lift_window_to_rect(hwnd, x, y, w, h) {
                    tracing::error!(
                        display_id,
                        error = %e,
                        "纯净壁纸模式：临时视频覆盖窗口置顶失败（放弃本显示器覆盖，原窗口不受影响）"
                    );
                    let _ = renderer.terminate();
                    continue;
                }
                if let Err(e) = renderer.after_embed() {
                    tracing::error!(
                        display_id,
                        error = %e,
                        "纯净壁纸模式：临时视频覆盖 loadfile 失败（放弃本显示器覆盖，原窗口不受影响）"
                    );
                    let _ = renderer.terminate();
                    continue;
                }
                tracing::info!(
                    display_id,
                    "进入纯净壁纸模式：视频改用临时渲染器覆盖（原窗口不搬动）"
                );
                self.pure_mode_temp.push((display_id.clone(), renderer));
                // 覆盖窗已成功接管呈现 → 暂停原视频窗口：原 mpv 停止解码/渲染与出声，
                // 纯模式期间只有覆盖窗一个解码实例（原为 2N / N+1 双实例）。
                if self.pause_original_video_for_pure_mode(display_id) {
                    paused_videos.push(display_id.clone());
                }
                if arrangement == Arrangement::Span {
                    span_video_overlay_created = true;
                }
                continue;
            }

            // 摘出 + 置顶（保持矩形不变，不隐藏）
            let detach_result = {
                let mut desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
                desktop.detach_for_pure_mode(display_id)
            };
            match detach_result {
                Ok(hwnd) => lifted.push((display_id.clone(), hwnd)),
                Err(e) => {
                    tracing::error!(display_id, error = %e, "纯净壁纸模式：摘出置顶窗口失败，回滚");
                    self.rollback_pure_mode_enter(lifted, arrangement, paused_videos);
                    return Err(e);
                }
            }
        }

        // Native 静态图片的临时呈现窗口（D4 / D8）
        if let Err(e) = self.enter_pure_mode_temp_windows(arrangement, &lifted) {
            self.rollback_pure_mode_enter(lifted, arrangement, paused_videos);
            return Err(e);
        }

        // F5：进入后必须至少覆盖一个显示器（摘出窗口或临时呈现窗口），否则为"空模式"——
        // 会置位标志、安装输入钩子并抑制轮换，却没有任何窗口被覆盖，必须回滚拒绝。
        // 注意：`rollback_pure_mode_enter` 以值接收 `lifted`（此分支 `return`，
        // 故后续成功路径仍可继续使用 `lifted`）。
        if lifted.is_empty() && self.pure_mode_temp.is_empty() {
            tracing::warn!(
                "纯净壁纸模式：没有可覆盖的壁纸窗口（无活跃窗口且无临时呈现窗口），拒绝进入并回滚"
            );
            self.rollback_pure_mode_enter(lifted, arrangement, paused_videos);
            return Err(MirrorStarError::InvalidArgument {
                reason: "没有可覆盖的壁纸窗口，拒绝进入纯净壁纸模式".into(),
            });
        }

        // 关闭鼠标穿透（D2）：置顶窗若保持 WS_EX_TRANSPARENT，点击会落到下层桌面
        for (display_id, _) in &lifted {
            if let Some(renderer) = self.wallpapers.get_mut(display_id) {
                renderer.set_mouse_passthrough(false);
            }
        }

        // 注册置顶窗口（覆盖式写入），供 TaskbarCreated 广播后重断言 Z 序
        let all_hwnds = self.collect_pure_mode_hwnds(&lifted);
        crate::pure_mode::register_lifted(&all_hwnds);

        // 日志必须在 `lifted` move 进 `PureModeState` 之前按局部变量计算数量，
        // 并按实际进入路径给出文案（摘出置顶 / 临时覆盖窗 / 两者混合）。
        let lifted_count = lifted.len();
        let temp_count = self.pure_mode_temp.len();
        let entry_msg = if lifted_count > 0 {
            format!(
                "已进入纯净壁纸模式（{lifted_count} 个壁纸窗口已摘出并置顶全屏，{temp_count} 个临时覆盖窗）"
            )
        } else if temp_count > 0 {
            format!("已进入纯净壁纸模式（{temp_count} 个显示器使用临时覆盖窗，原壁纸窗口未搬动）")
        } else {
            format!(
                "已进入纯净壁纸模式（{lifted_count} 个壁纸窗口已摘出并置顶全屏，{temp_count} 个临时覆盖窗）"
            )
        };
        tracing::info!(
            displays = lifted_count,
            temp_windows = temp_count,
            "{}",
            entry_msg
        );
        self.pure_mode = Some(PureModeState {
            lifted,
            arrangement,
            paused_videos,
        });
        Ok(())
    }

    /// 为 Native 静态图片创建临时呈现窗口并置顶（`enter_pure_mode` 的第 3 步，D4 / D8）。
    ///
    /// 仅当 `wallpaper_mode` 中存在 `WallpaperMode::Native`（原生 API 静态图片，没有
    /// 窗口）时才创建工作；创建方式为 `ImageRenderer::new` + `play()`
    /// （**不**走 `construct_renderer`，避免其 `ensure_desktop_ready` 对 WorkerW 的
    /// 重试依赖与副作用）。
    ///
    /// # 覆盖范围（D4 / D8）
    ///
    /// - `arrangement == Span`：创建 **1 个**跨虚拟屏窗口（矩形取
    ///   [`crate::pure_mode::virtual_screen_rect`]）
    /// - 否则：逐屏（`desktop::enumerate_displays`）为"**有 Native 记录**且
    ///   **没有 WorkerW 壁纸窗口**"的显示器各创建一个窗口；既无 WorkerW 壁纸也无
    ///   Native 记录的显示器保持桌面原样（不覆盖）
    ///
    /// # 失败
    ///
    /// 任一临时窗口创建失败 → 终止本次失败的渲染器并把错误上抛给 `enter_pure_mode`
    /// （由其统一回滚，此时已创建成功的临时渲染器已在 `pure_mode_temp` 中，会被一并
    /// 终止）。已创建的临时渲染器存入 `self.pure_mode_temp`，**绝不**注册进权威状态
    /// 映射，也不写入 `lifted`（它们不需要回嵌，只需终止）。
    fn enter_pure_mode_temp_windows(
        &mut self,
        arrangement: Arrangement,
        lifted: &[(String, HWND)],
    ) -> Result<(), MirrorStarError> {
        /// 单个临时呈现窗口的创建目标（显示器ID + 图片路径 + 目标屏幕矩形）。
        struct TempWindowTarget {
            display_id: String,
            path: String,
            rect: (i32, i32, i32, i32),
        }

        // 收集 Native 静态图片记录：display_id -> 文件路径
        let native_records: Vec<(String, String)> = self
            .wallpaper_mode
            .iter()
            .filter(|(_, mode)| **mode == WallpaperMode::Native)
            .filter_map(|(display_id, _)| {
                match self.wallpaper_sources.get(display_id) {
                    Some((WallpaperSource::File(path), _)) => {
                        Some((display_id.clone(), path.clone()))
                    }
                    // URL 来源的 Native 记录不适用（原生壁纸只支持本地文件）
                    _ => None,
                }
            })
            .collect();
        if native_records.is_empty() {
            return Ok(());
        }
        // lifted 只作只读参考（判断"该显示器是否已有 WorkerW 壁纸窗口"）
        let lifted_ids: Vec<&str> = lifted.iter().map(|(id, _)| id.as_str()).collect();

        // 计算临时窗口目标（见局部结构 `TempWindowTarget`）。统一经
        // [`Self::pure_mode_target_rect`] 取矩形（与视频覆盖分支同一实现）。
        let mut targets: Vec<TempWindowTarget> = Vec::new();
        if arrangement == Arrangement::Span {
            // Span：一个跨虚拟屏的窗口即可铺满全部显示器
            let (native_display_id, path) = &native_records[0];
            let rect = self
                .pure_mode_target_rect(native_display_id, arrangement)
                .expect("Span 模式下 virtual_screen_rect 恒返回有效矩形");
            targets.push(TempWindowTarget {
                display_id: native_display_id.clone(),
                path: path.clone(),
                rect,
            });
        } else {
            for display in crate::desktop::enumerate_displays() {
                // 已有 WorkerW 壁纸窗口的显示器：其窗口已置顶，不再叠加
                if lifted_ids.contains(&display.id.as_str()) {
                    continue;
                }
                // 仅"有 Native 记录"的显示器补窗口（D8：两者皆无的显示器不覆盖）
                let Some((_, path)) = native_records
                    .iter()
                    .find(|(display_id, _)| *display_id == display.id)
                else {
                    continue;
                };
                let Some(rect) = self.pure_mode_target_rect(&display.id, arrangement) else {
                    continue;
                };
                targets.push(TempWindowTarget {
                    display_id: display.id.clone(),
                    path: path.clone(),
                    rect,
                });
            }
        }

        for target in targets {
            let TempWindowTarget {
                display_id,
                path,
                rect: (x, y, w, h),
            } = target;
            let mut renderer = ImageRenderer::new(path, self.scaling_mode_for(&display_id));
            if let Err(e) = renderer.play() {
                tracing::error!(display_id, error = %e, "纯净壁纸模式：临时呈现窗口播放失败");
                if let Err(te) = renderer.terminate() {
                    tracing::warn!(error = %te, "临时呈现窗口创建失败后终止渲染器也失败");
                }
                return Err(e);
            }
            let Some(hwnd) = renderer.hwnd() else {
                let _ = renderer.terminate();
                return Err(MirrorStarError::DesktopIntegration(format!(
                    "临时呈现窗口无句柄: {display_id}"
                )));
            };
            // 与 embed_wallpaper Step 1 同源：去边框 + 去任务栏（NOACTIVATE/TOOLWINDOW）。
            // 临时呈现窗是新顶层窗口，默认带标题栏；不做这两步会在纯净模式里露出窗口边框。
            if let Err(e) = crate::desktop::window::make_borderless(hwnd) {
                tracing::warn!(
                    display_id,
                    error = %e,
                    "纯净壁纸模式：临时呈现窗去边框失败（仅美观受影响，继续置顶）"
                );
            }
            crate::desktop::window::remove_from_taskbar(hwnd);
            if let Err(e) = crate::pure_mode::lift_window_to_rect(hwnd, x, y, w, h) {
                tracing::error!(display_id, error = %e, "纯净壁纸模式：临时呈现窗口置顶失败");
                if let Err(te) = renderer.terminate() {
                    tracing::warn!(error = %te, "临时呈现窗口置顶失败后终止渲染器也失败");
                }
                return Err(e);
            }
            self.pure_mode_temp.push((display_id, Box::new(renderer)));
        }
        Ok(())
    }

    /// 暂停被纯净模式临时覆盖接管的原视频渲染器；返回是否由本模式暂停（计入退出恢复列表）。
    ///
    /// 架构 D1 下视频原窗口留在 WorkerW 不被搬动，覆盖窗接管呈现后若不暂停原窗口，
    /// 同一视频会被原 mpv 与覆盖 mpv **双实例解码**（2N / N+1 实例：CPU/GPU 翻倍、
    /// 双路音频叠加）。覆盖窗已成功 `loadfile` 后调用本方法暂停原窗口以消除重复
    /// 解码与出声。
    ///
    /// 仅当共享态为 `Playing` 时发送 `PauseCommand::Pause` 并返回 `true`：
    /// - 已 `Paused`（托盘 / 全屏暂停）或 `Terminated`（全屏终止 / 崩溃）：本模式不接管
    ///   其暂停语义，退出时也不得误恢复（SD-30）；
    /// - 无 `PauseSender`（Native 等）或发送失败：仅告警，不影响覆盖窗呈现。
    fn pause_original_video_for_pure_mode(&self, display_id: &str) -> bool {
        let Some(sender) = self.pause_senders.get(display_id) else {
            tracing::warn!(
                display_id,
                "纯净壁纸模式：原视频渲染器无 PauseSender，无法暂停（原窗口可能继续解码）"
            );
            return false;
        };
        let state = sender.state();
        if state != WallpaperState::Playing {
            tracing::info!(
                display_id,
                state = ?state,
                "纯净壁纸模式：原视频渲染器非播放态，无需暂停"
            );
            return false;
        }
        match sender.send(PauseCommand::Pause) {
            Ok(()) => {
                tracing::info!(
                    display_id,
                    "纯净壁纸模式：已暂停原视频窗口（覆盖窗独占解码，消除双实例）"
                );
                true
            }
            Err(e) => {
                tracing::warn!(
                    display_id,
                    error = %e,
                    "纯净壁纸模式：暂停原视频渲染器失败（覆盖窗继续呈现）"
                );
                false
            }
        }
    }

    /// 退出（或进入失败回滚）时恢复被纯净模式暂停的原视频渲染器。
    ///
    /// - 暂停位图非空（全屏 / 电池 / 托盘暂停仍生效）：保持暂停不恢复（SD-30）；
    /// - 共享态为 `Terminated`（期间崩溃 / 被终止）：跳过，由存活看护 / 既有恢复路径处理；
    /// - 共享态为 `Paused` 或 `Playing`（Pause 命令在 pause 线程可能尚未处理完，
    ///   此时仍读 Playing）：补发 `Resume`。`Resume` 幂等，且与先前的 `Pause` 在同一
    ///   通道内有序，最终状态必为播放。
    fn resume_pure_mode_paused_videos(&self, paused_videos: Vec<String>) {
        if paused_videos.is_empty() {
            return;
        }
        if !self.pause_reasons_snapshot().is_empty() {
            tracing::info!(
                count = paused_videos.len(),
                "纯净壁纸模式：暂停原因仍存在，保持原视频渲染器暂停状态（不恢复）"
            );
            return;
        }
        for display_id in paused_videos {
            let Some(sender) = self.pause_senders.get(&display_id) else {
                continue;
            };
            if sender.state() == WallpaperState::Terminated {
                tracing::info!(
                    display_id,
                    "纯净壁纸模式：原视频渲染器已终止，跳过恢复（交由存活看护重建）"
                );
                continue;
            }
            match sender.send(PauseCommand::Resume) {
                Ok(()) => tracing::info!(display_id, "纯净壁纸模式：已恢复原视频窗口播放"),
                Err(e) => tracing::warn!(
                    display_id,
                    error = %e,
                    "纯净壁纸模式：恢复原视频渲染器失败"
                ),
            }
        }
    }

    /// 进入失败的统一回滚：嵌回已摘出窗口、终止已建临时渲染器、恢复被暂停的原视频、清标志。
    ///
    /// 逐个 best-effort（失败仅 warn，不阻断回滚），最后清除进程级标志，使失败的
    /// 进入操作不遗留"半进入"状态。**调用后必定丢弃 `lifted`**（以值接收），
    /// 保证不会被误用于后续成功路径。`paused_videos` 为进入过程中已暂停的原视频
    /// 显示器：在终止临时渲染器之后统一恢复（与正常退出同一恢复语义，避免回滚后
    /// 原视频停在 Paused）。
    fn rollback_pure_mode_enter(
        &mut self,
        lifted: Vec<(String, HWND)>,
        arrangement: Arrangement,
        paused_videos: Vec<String>,
    ) {
        for (display_id, hwnd) in lifted {
            let reattach_result = {
                let mut desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
                desktop.reattach_after_pure_mode(&display_id, hwnd, arrangement)
            };
            if let Err(e) = reattach_result {
                // F1b：回滚路径同样兜底——进入失败不得留下仍置顶遮挡桌面的窗口。
                // 复用共享 helper（仅对有效句柄隐藏，隐藏失败补 warn，随后记 error）。
                crate::desktop::hide_window_on_reattach_failure(
                    &display_id,
                    hwnd,
                    &e,
                    "纯净壁纸模式进入失败回滚：嵌回壁纸窗口失败",
                );
            }
        }
        for (display_id, mut renderer) in self.pure_mode_temp.drain(..) {
            if let Err(e) = renderer.terminate() {
                tracing::warn!(
                    display_id,
                    error = %e,
                    "纯净壁纸模式进入失败回滚：终止临时渲染器失败"
                );
            }
        }
        self.resume_pure_mode_paused_videos(paused_videos);
        crate::pure_mode::set_active(false);
    }

    /// 汇总当前置顶窗口句柄（`lifted` + 临时呈现窗口），供
    /// [`crate::pure_mode::register_lifted`] 注册。
    fn collect_pure_mode_hwnds(&self, lifted: &[(String, HWND)]) -> Vec<HWND> {
        let mut hwnds: Vec<HWND> = lifted.iter().map(|(_, hwnd)| *hwnd).collect();
        for (_, renderer) in &self.pure_mode_temp {
            if let Some(hwnd) = renderer.hwnd() {
                hwnds.push(hwnd);
            }
        }
        hwnds
    }

    /// 计算纯净壁纸模式覆盖窗口的目标屏幕矩形（单一实现，供视频覆盖分支与临时呈现窗口复用）。
    ///
    /// - `arrangement == Span`：整个虚拟屏矩形（[`crate::pure_mode::virtual_screen_rect`]），
    ///   恒为 `Some`；
    /// - 否则：按 `display_id` 在 [`crate::desktop::enumerate_displays`] 中查该显示器矩形，
    ///   查不到返回 `None`（调用方据此放弃该显示器的覆盖）。
    fn pure_mode_target_rect(
        &self,
        display_id: &str,
        arrangement: Arrangement,
    ) -> Option<(i32, i32, i32, i32)> {
        if arrangement == Arrangement::Span {
            Some(crate::pure_mode::virtual_screen_rect())
        } else {
            crate::desktop::enumerate_displays()
                .into_iter()
                .find(|d| d.id == display_id)
                .map(|d| (d.x, d.y, d.width as i32, d.height as i32))
        }
    }

    /// 退出纯净壁纸模式：按进入时记录的排列把窗口嵌回 WorkerW 并恢复穿透设置。
    ///
    /// 幂等：`self.pure_mode` 为 `None` 时直接返回 `Ok(())`。
    ///
    /// # 执行顺序（D7）
    ///
    /// 1. 逐个把 `lifted` 的窗口交给 `DesktopIntegrator::reattach_after_pure_mode`
    ///    嵌回（best-effort，失败仅 warn 并继续，含 F1 隐藏兜底）
    /// 2. `terminate()` 并清空全部临时呈现渲染器（含架构 D1 的视频临时覆盖窗口——
    ///    销毁覆盖窗口后，WorkerW 中全程未被搬动的原视频窗口即原样显露）
    /// 3. 恢复进入时被本模式暂停的原视频渲染器（仅暂停位图为空时；见
    ///    [`Self::resume_pure_mode_paused_videos`]）
    /// 4. 按 `interaction_mode` 还原鼠标穿透（`set_mouse_passthrough(!interaction_mode)`）
    /// 5. `clear_lifted()` → `set_active(false)`（**标志清除晚于回嵌完成**）
    pub fn exit_pure_mode(&mut self) -> Result<(), MirrorStarError> {
        // 临时诊断埋点：整个 exit_pure_mode 总耗时起点
        let trace_total = Instant::now();
        let Some(state) = self.pure_mode.take() else {
            return Ok(());
        };
        let PureModeState {
            lifted,
            arrangement,
            paused_videos,
        } = state;

        // 1. 嵌回 WorkerW（沿用进入时的排列方式，D1 的几何由 embed_wallpaper 重新计算）
        // 临时诊断埋点：回嵌 lifted 窗口耗时
        let trace_reattach = Instant::now();
        for (display_id, hwnd) in &lifted {
            let reattach_result = {
                let mut desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
                desktop.reattach_after_pure_mode(display_id, *hwnd, arrangement)
            };
            if let Err(e) = reattach_result {
                // F1：嵌回失败即降级兜底。该窗口仍带 HWND_TOPMOST，若继续置顶会遮挡桌面，
                // 而此时模式标志与输入钩子均已撤除，用户没有任何输入退出路径——故必须
                // best-effort 隐藏它（复用共享 helper：仅对有效句柄操作，隐藏失败补 warn）。
                crate::desktop::hide_window_on_reattach_failure(
                    display_id,
                    *hwnd,
                    &e,
                    "退出纯净壁纸模式：嵌回 WorkerW 失败（下一次设置壁纸或重启应用后恢复）",
                );
            }
        }
        tracing::info!(target: "mirrorstar::exit_trace", "EXIT-TRACE ph=reattach ms={}", trace_reattach.elapsed().as_millis());

        // 2. 销毁临时呈现渲染器（不注册进权威状态，直接终止）。
        // 架构 D1：视频显示器的原窗口全程留在 WorkerW、未被搬动（不进入 `lifted`），其
        // 纯净模式呈现由这里 drain 的"临时顶层覆盖渲染器"承担；销毁覆盖窗口后原视频窗口
        // 即原样显露并继续播放，无需回嵌/重建。
        for (display_id, mut renderer) in self.pure_mode_temp.drain(..) {
            // 临时诊断埋点：单个临时渲染器终止耗时（视频渲染器走 3s/8s 子进程停止路径）
            let trace_temp = Instant::now();
            // 先同步隐藏临时覆盖窗：video 的 terminate() 会 IPC quit 并最多等待 mpv 若干秒，
            // 等待期间覆盖窗仍置顶可见且可被鼠标拖动、持续遮挡桌面图标。隐藏不依赖 mpv 退出。
            if let Some(hwnd) = renderer.hwnd() {
                crate::desktop::hide_window_for_pure_mode_exit(&display_id, hwnd);
                tracing::info!(
                    target: "mirrorstar::exit_trace",
                    "EXIT-TRACE ph=hide_temp_window display_id={}",
                    display_id
                );
            }
            let kind = if renderer.process_pid().is_some() {
                "video"
            } else {
                "image"
            };
            if let Err(e) = renderer.terminate() {
                tracing::warn!(display_id, error = %e, "退出纯净壁纸模式：终止临时渲染器失败");
            }
            tracing::info!(
                target: "mirrorstar::exit_trace",
                "EXIT-TRACE ph=temp_terminate ms={} id={} kind={}",
                trace_temp.elapsed().as_millis(),
                display_id,
                kind
            );
        }

        // 3. 恢复进入时为消除双实例解码而暂停的原视频渲染器（先终止覆盖窗再恢复，
        //    避免恢复期间再次出现双实例解码/双路音频）。暂停位图非空时保持暂停。
        self.resume_pure_mode_paused_videos(paused_videos);

        // 4. 还原穿透：配置为穿透模式时恢复穿透，交互模式下保持非穿透。
        // SD-55：对**全部**渲染器下发（含未进入 lifted 的视频显示器原窗口与 Native），
        // 模式内 `set_interaction_mode` 只记录字段不下发，视频显示器原窗口与 lifted
        // 之外的渲染器同样可能停留在进入前的穿透状态，必须按最新记录值统一还原。
        let restore_passthrough = !self.interaction_mode;
        for renderer in self.wallpapers.values_mut() {
            renderer.set_mouse_passthrough(restore_passthrough);
        }

        // 5. 清标志（晚于回嵌完成，D7）
        crate::pure_mode::clear_lifted();
        crate::pure_mode::set_active(false);

        // 临时诊断埋点：整个 exit_pure_mode 总耗时
        tracing::info!(target: "mirrorstar::exit_trace", "EXIT-TRACE ph=exit_pure_mode_total ms={}", trace_total.elapsed().as_millis());
        tracing::info!(displays = lifted.len(), "已退出纯净壁纸模式");
        Ok(())
    }

    /// 中止纯净壁纸模式（应用退出路径专用）。
    ///
    /// 与 [`Self::exit_pure_mode`] 的区别：**不做回嵌**。应用退出时已摘出的窗口随后
    /// 由 `cleanup_internal` 统一终止（对已摘出窗口的 `remove_wallpaper` 的
    /// `SetParent(None) + SW_HIDE` 幂等安全），此时再嵌回桌面纯属浪费且可能触发
    /// 一次多余的 Explorer 交互。
    ///
    /// 只做三件事：终止全部临时呈现渲染器、清空置顶窗口注册表、清除进程级标志；
    /// 每个失败仅 warn（退出路径不阻断）。
    pub fn abort_pure_mode(&mut self) {
        let had_state = self.pure_mode.take().is_some();
        let temp_count = self.pure_mode_temp.len();
        for (display_id, mut renderer) in self.pure_mode_temp.drain(..) {
            if let Err(e) = renderer.terminate() {
                tracing::warn!(display_id, error = %e, "中止纯净壁纸模式：终止临时渲染器失败");
            }
        }
        crate::pure_mode::clear_lifted();
        crate::pure_mode::set_active(false);
        if had_state {
            tracing::info!(
                temp_windows = temp_count,
                "已中止纯净壁纸模式（不做回嵌，窗口随后由退出清理统一终止）"
            );
        }
    }

    /// 查询当前是否处于纯净壁纸模式（供 src-tauri 编排层读取）。
    pub fn is_pure_mode_active(&self) -> bool {
        self.pure_mode.is_some()
    }

    /// 查询当前是否至少有一个显示器已设置壁纸（供编排层 / 测试钩子判断"是否可进入纯净壁纸模式"）。
    ///
    /// 语义：`wallpaper_mode` 非空即表示至少有一个显示器已应用壁纸——WorkerW 类型在窗口
    /// 嵌入时写入该映射（因此非空同时意味着窗口已就位），Native 类型在设置系统壁纸时写入
    /// （无需窗口）。纯净壁纸模式的前置校验与"开机应用完成后才进入"的探针都用本方法。
    pub fn has_any_wallpaper(&self) -> bool {
        !self.wallpaper_mode.is_empty()
    }

    /// 是否存在仍存活的壁纸窗口（`hwnd()` 非空且 `IsWindow` 为真）。
    ///
    /// 用于视频全屏 terminate 后判定桌面是否已无任何动态窗口，以决定能否安全写
    /// 系统静态壁纸：全屏处置对视频走 `pause_for_fullscreen` → `terminate` 销毁宿主
    /// 窗口后 `hwnd()` 返回 `None`；图片 / GIF 仅暂停，窗口仍存活。
    ///
    /// 不获取任何锁：调用方（`terminate_all_fast_blocking`）已持有 engine 锁。
    pub fn has_live_wallpaper_window(&self) -> bool {
        self.wallpapers
            .values()
            .any(|r| r.hwnd().is_some_and(|h| unsafe { IsWindow(h).as_bool() }))
    }

    /// 内部清理：关闭所有壁纸、恢复桌面、清除快速路径发送端
    ///
    /// `shutdown()` 和 `Drop` 都调用此方法，确保一致的清理行为。
    /// 使用 `close_wallpaper` 逐个关闭（包含 terminate + remove_wallpaper + clear_native），
    /// 比直接 drain 更完整（会调用 desktop.remove_wallpaper）。
    ///
    /// v13.0：在 `pause_senders.clear()` 后追加 `wallpaper_scaling_modes.clear()`，
    /// 两个 clear() 对称调用作为 shutdown 路径的 safety net（即使 close_wallpaper
    /// 逐个清理时遗漏，此处兜底确保无残留）。
    fn cleanup_internal(&mut self) {
        // 收集所有活跃壁纸的显示器ID（包括原生模式和 WorkerW 模式）
        let display_ids: Vec<String> = self.wallpaper_mode.keys().cloned().collect();
        // 统计失败的 display_id（best-effort 清理，不阻断退出）
        let mut failed_ids: Vec<&str> = Vec::new();
        for display_id in &display_ids {
            if let Err(e) = self.close_wallpaper(display_id) {
                tracing::error!(display_id, error = %e, "关闭壁纸失败");
                failed_ids.push(display_id);
            }
        }
        if !failed_ids.is_empty() {
            tracing::warn!(failed = ?failed_ids, count = failed_ids.len(), "cleanup 阶段部分壁纸关闭失败");
        }
        // 清除快速路径发送端
        self.pause_senders.clear();
        // SD-31：退出清理单屏手动暂停集合，与 pause_senders 对称。
        self.manual_paused
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        // SD-14：清空待重建 HDR 标记。
        self.pending_hdr_rebuild.clear();
        // v13.0: 与 pause_senders.clear() 对称，清空 scaling mode 记录
        self.wallpaper_scaling_modes.clear();
        // 恢复桌面：lock 成功时由 restore_original_wallpaper 处理（无原始壁纸时已自行 refresh），
        // lock 中毒时降级为 refresh_desktop 兜底。
        // D12: restore_original_wallpaper 返回 Result<(), MirrorStarError>，
        // 恢复失败时记录 warn 但允许继续退出（shutdown 路径不阻断）。
        match self.desktop.lock() {
            Ok(d) => {
                if let Err(e) = d.restore_original_wallpaper() {
                    tracing::warn!(error = %e, "恢复原始壁纸失败，继续退出");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "desktop lock 中毒，尝试 refresh_desktop 兜底");
                crate::desktop::worker_w::refresh_desktop();
            }
        }
    }

    /// 关闭所有壁纸并清理（用于应用退出）
    pub fn shutdown(&mut self) {
        // 退出路径先中止纯净壁纸模式：**不回嵌**（窗口随后由 cleanup_internal 统一
        // 终止，对已摘出窗口的 remove_wallpaper 的 SetParent(None)+SW_HIDE 幂等安全），
        // 只终止临时呈现渲染器并清除进程级标志 / 置顶窗口注册表。
        self.abort_pure_mode();
        self.cleanup_internal();
        tracing::info!("WallpaperEngine 已关闭所有壁纸");
    }
}

/// 构造并播放渲染器（公共逻辑，不含状态注册）
///
/// 封装四种壁纸类型的渲染器构造 + `play()` 调用，由壳层共享切换编排在 engine
/// 锁外调用（原子交换 `build_new_renderer` 与三阶段回退 `legacy_workerw_switch`）。
///
/// # 参数
///
/// - `source`：壁纸来源（文件路径或 URL）
/// - `wallpaper_type`：壁纸类型（穷尽 match，新增类型时编译器强制更新）
/// - `scaling_mode`：缩放模式
/// - `config`：渲染器配置快照（由 `WallpaperEngine::renderer_config()` 产生）
/// - `clear_native`：是否在创建 Video/Gif/Web 渲染器前清除原生壁纸。
///   - `true`：调用方确认需要清除（三阶段回退且无旧壁纸时按策略清除）
///   - `false`：调用方确认不需要清除（原子交换旧壁纸仍占位 / 三阶段回退关闭旧
///     Native 后已延迟清除）
///   - Image 类型不受此参数影响（WorkerW Image 不涉及原生壁纸清除）
///
/// # 返回
///
/// 返回已调用 `play()` 的渲染器（`Box<dyn WallpaperRenderer>`），调用方
/// 负责后续的嵌入与状态注册。
pub fn construct_renderer(
    source: &WallpaperSource,
    wallpaper_type: WallpaperType,
    scaling_mode: ScalingMode,
    config: &RendererConfig,
    clear_native: bool,
) -> Result<Box<dyn WallpaperRenderer>, MirrorStarError> {
    /// 按需清除原生壁纸（失败仅 warn，不阻断新渲染器创建）。
    fn clear_native_if_needed(clear_native: bool, warn_message: &'static str) {
        if clear_native {
            if let Err(e) = native_wallpaper::clear_native_wallpaper() {
                tracing::warn!(error = %e, "{}", warn_message);
            }
        }
    }

    match wallpaper_type {
        WallpaperType::Image => {
            if let WallpaperSource::File(path) = source {
                // Image WorkerW 分支不涉及原生壁纸清除（Native 分支由调用方处理）
                ensure_desktop_ready(&config.desktop)?;
                let mut renderer = ImageRenderer::new(path.clone(), scaling_mode);
                renderer.play()?;
                Ok(Box::new(renderer))
            } else {
                Err(MirrorStarError::DesktopIntegration(
                    "静态图片壁纸仅支持本地文件".to_string(),
                ))
            }
        }
        WallpaperType::Video => {
            if let WallpaperSource::File(path) = source {
                clear_native_if_needed(clear_native, "创建视频壁纸前清除原生壁纸失败");
                ensure_desktop_ready(&config.desktop)?;
                let mut renderer = VideoRenderer::new(
                    path.clone(),
                    scaling_mode,
                    Some(config.volume_control.clone()),
                    config.audio_volume,
                    config.audio_muted,
                    config.video_speed,
                    config.video_quality,
                );
                // HDR 直通标志须在 play() 前设置：启动参数在 play() 内构建。
                renderer.set_hdr_passthrough(config.video_hdr_passthrough);
                renderer.play()?;
                Ok(Box::new(renderer))
            } else {
                Err(MirrorStarError::DesktopIntegration(
                    "视频壁纸仅支持本地文件".to_string(),
                ))
            }
        }
        WallpaperType::Gif => {
            if let WallpaperSource::File(path) = source {
                clear_native_if_needed(clear_native, "创建 GIF 壁纸前清除原生壁纸失败");
                ensure_desktop_ready(&config.desktop)?;
                let mut renderer = GifRenderer::with_strategy(
                    path.clone(),
                    scaling_mode,
                    config.gif_memory_strategy,
                    config.gif_balanced_keep_frames,
                    config.gif_max_memory_mb,
                );
                // GIF 未播放时 set_speed 仅赋值字段，play 内定时器按该速度生效
                renderer.set_speed(config.video_speed);
                renderer.play()?;
                Ok(Box::new(renderer))
            } else {
                Err(MirrorStarError::DesktopIntegration(
                    "GIF 壁纸仅支持本地文件".to_string(),
                ))
            }
        }
        WallpaperType::Web => {
            let source_str = match source {
                WallpaperSource::File(path) => path.clone(),
                WallpaperSource::Url(url) => url.clone(),
            };
            clear_native_if_needed(clear_native, "创建网页壁纸前清除原生壁纸失败");
            ensure_desktop_ready(&config.desktop)?;

            // 冷启动路径：启动 wp-proc 子进程 + WebView2 初始化（典型 5-15s）
            let mut renderer = WebRenderer::new(
                source_str,
                scaling_mode,
                config.audio_volume,
                config.audio_muted,
            );
            renderer.play()?;
            Ok(Box::new(renderer))
        }
    }
}

/// 依据壁纸来源与类型派生渲染器唯一 id（DR-33 同目标短路用，纯函数）
///
/// 由 `AtomicSwapPending::old_renderer_id`（`prepare_atomic_swap` 在锁内从
/// `wallpaper_sources` 派生）与 `build_new_renderer` 各自计算，二者相等表示
/// "新图与旧图相同"，可短路跳过整个 swap。
pub fn renderer_id(source: &WallpaperSource, wallpaper_type: WallpaperType) -> String {
    let src = match source {
        WallpaperSource::File(p) => format!("file:{}", p),
        WallpaperSource::Url(u) => format!("url:{}", u),
    };
    format!("{:?}:{}", wallpaper_type, src)
}

/// 阶段 2（锁外）：构建新渲染器并 `play()`（DR-33 步骤 build_new）。
///
/// 复用 `construct_renderer`。失败返回 `Err`（旧壁纸原封不动，零回滚）。
/// 若新渲染器 id 与 `pending.old_renderer_id` 一致**且**缩放模式也一致，返回
/// `BuildOutcome::Skip`（短路径跳过整个 swap），不创建渲染器。
pub fn build_new_renderer(
    source: &WallpaperSource,
    wallpaper_type: WallpaperType,
    scaling_mode: ScalingMode,
    pending: &AtomicSwapPending,
) -> Result<BuildOutcome, MirrorStarError> {
    let new_renderer_id = renderer_id(source, wallpaper_type);
    if should_skip_atomic_swap(
        pending.old_renderer_id.as_deref(),
        pending.old_scaling_mode,
        &new_renderer_id,
        scaling_mode,
    ) {
        tracing::info!("原子交换：新图与旧图相同且缩放模式一致，短路跳过 swap");
        return Ok(BuildOutcome::Skip);
    }
    if pending.old_renderer_id.as_deref() == Some(new_renderer_id.as_str()) {
        tracing::info!(
            old = ?pending.old_scaling_mode,
            new = ?scaling_mode,
            "原子交换：同一图片但缩放模式变化，需重建渲染器"
        );
    }
    let renderer = construct_renderer(
        source,
        wallpaper_type,
        scaling_mode,
        &pending.config,
        pending.clear_native,
    )?;
    Ok(BuildOutcome::Ready(renderer))
}

/// "同目标短路"判定（纯函数）：新旧渲染器 id 与缩放模式均一致时才可跳过 swap。
///
/// 仅比较 id 会漏掉"同一张图片、用户改了缩放模式"的场景——此时必须重建渲染器
/// 才能让新缩放模式生效。
fn should_skip_atomic_swap(
    old_id: Option<&str>,
    old_scaling: ScalingMode,
    new_id: &str,
    new_scaling: ScalingMode,
) -> bool {
    old_id == Some(new_id) && old_scaling == new_scaling
}

/// 阶段 3（锁外）：等待新渲染器首帧就绪（DR-33 步骤 wait_new_ready）。
///
/// - 视频：复用 [`VideoRenderer::poll_first_frame_ready`]（trait 覆写，内部轮询
///   mpv 至 `width>0 且 idle-active=false`）；每 `poll_interval` 查询一次。
/// - 图片 / GIF：覆写为轮询首次 WM_PAINT 绘制完成标志（`first_frame_ready`），
///   确保换槽前新窗首帧已绘制并可见。
/// - 网页：trait 默认实现立即返回就绪（wp-proc WebView2 渲染异步，无内容渲染
///   信号上报，见轮换丝滑度审计结论，已知限制）。
///
/// 失败或超时返回 `Err`（旧壁纸照常显示，零回滚），由调用方 `terminate` 新渲染器。
pub fn wait_new_ready(
    renderer: &mut Box<dyn WallpaperRenderer>,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<(), MirrorStarError> {
    if renderer.poll_first_frame_ready()? {
        return Ok(());
    }
    let deadline = Instant::now() + timeout;
    loop {
        std::thread::sleep(poll_interval);
        if renderer.poll_first_frame_ready()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(MirrorStarError::DesktopIntegration(
                "原子交换：新渲染器首帧就绪等待超时".to_string(),
            ));
        }
    }
}

/// 确保 WorkerW 就绪（释放 desktop 锁后 sleep 重试）
///
/// 适用场景：锁外创建渲染器（`construct_renderer`）时调用，无法访问 `&self`。
///
/// 委托给 `ensure_desktop_ready_impl`。
fn ensure_desktop_ready(desktop: &Arc<Mutex<DesktopIntegrator>>) -> Result<(), MirrorStarError> {
    ensure_desktop_ready_impl(desktop)
}

/// 确保 WorkerW 就绪的公共实现（W05：消除重复逻辑）
///
/// 首次尝试（持锁但 `check_and_reinitialize` 内部不 sleep），失败后释放锁并
/// 按递增间隔重试 6 次（100ms 起步，每次递增 50ms，总等待 1350ms），避免持锁 sleep
/// 阻塞其他 desktop 访问者。
///
/// v5.0 D-PERF-007: 重试次数从 10 减至 6，首次等待从 200ms 减至 100ms，
/// 总等待从 4250ms 降至 1350ms。D-PERF-002（Progman 直查）使首次成功率极高，
/// 重试仅在罕见场景触发，6 次足够等待 WorkerW 创建。
///
/// 由 `ensure_desktop_ready`（自由函数版本，`construct_renderer` 在锁外调用）委托。
fn ensure_desktop_ready_impl(
    desktop: &Arc<Mutex<DesktopIntegrator>>,
) -> Result<(), MirrorStarError> {
    // 首次尝试（持有锁，但 check_and_reinitialize 内部已不 sleep，仅单次查找）
    let first_result = {
        let mut desktop = desktop.lock().map_err(|e| {
            MirrorStarError::DesktopIntegration(format!("获取桌面集成器锁失败: {}", e))
        })?;
        // check_and_reinitialize 返回 bool 表示是否实际重初始化，此处不关心
        desktop.check_and_reinitialize()
    };
    if first_result.is_ok() {
        return Ok(());
    }
    let first_err = first_result.unwrap_err();
    tracing::warn!(error = %first_err, "首次查找 WorkerW 失败，开始重试（释放 desktop 锁）...");

    // v5.0 D-PERF-007: 重试 6 次（原 10 次），总等待 1350ms（原 4250ms）
    use crate::desktop::worker_w::compute_retry_wait_ms;
    for i in 0..6u32 {
        let wait_ms = compute_retry_wait_ms(i);
        std::thread::sleep(std::time::Duration::from_millis(wait_ms));
        let retry_result = {
            let mut desktop = desktop.lock().map_err(|e| {
                MirrorStarError::DesktopIntegration(format!("获取桌面集成器锁失败: {}", e))
            })?;
            // check_and_reinitialize 返回 bool 表示是否实际重初始化，此处不关心
            desktop.check_and_reinitialize()
        };
        match retry_result {
            Ok(_did_init) => {
                tracing::info!(attempt = i + 1, "重试成功，WorkerW 已找到");
                return Ok(());
            }
            Err(_) => {
                tracing::debug!(attempt = i + 1, max = 6, "等待 WorkerW 创建...");
            }
        }
    }
    tracing::error!(error = %first_err, "重试 6 次后仍未找到 WorkerW");
    Err(first_err)
}

impl Drop for WallpaperEngine {
    fn drop(&mut self) {
        self.cleanup_internal();
        tracing::info!("WallpaperEngine 已清理");
    }
}

#[cfg(test)]
mod tests;
