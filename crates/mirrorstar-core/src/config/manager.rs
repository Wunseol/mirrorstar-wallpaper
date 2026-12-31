//! 配置与壁纸库管理
//!
//! `ConfigManager` 负责应用配置（`AppConfig`）与壁纸库（`WallpaperLibrary`）的
//! 加载、持久化、热重载与增删改查。配置文件采用 TOML 格式：
//! - `config.toml`：应用配置
//! - `wallpapers.toml`：壁纸库
//!
//! 写入采用临时文件 + `sync_all` fsync + rename 的原子写入方案（配合 fs2 文件锁
//! 串行化并发写入），`sync_all` 确保数据刷盘后再 rename，避免半写入状态。配置更新
//! 带 300ms 防抖；壁纸库变更立即落盘。
//!
//! 热重载逻辑（`start_watching`/周期性保存）见 `hot_reload.rs`，通过 `impl ConfigManager`
//! 扩展在此模块之外，因此本模块的字段以 `pub(crate)` 暴露给同 crate 的 `hot_reload`。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::config::settings::{AppConfig, Arrangement};
use crate::wallpaper::WallpaperType;
use crate::MirrorStarError;

// ════════════════════════════════════════════════════════════════════════════
// Internal constants
// ════════════════════════════════════════════════════════════════════════════
// 集中定义本模块使用的常量，便于查阅与维护。

/// 配置防抖窗口（毫秒）
const CONFIG_SAVE_DEBOUNCE_MS: u64 = 300;

/// 配置文件大小上限（1 MiB），`load_config` / `load_library` 共用
///
/// 防止 OOM 攻击：超过此上限的文件在读取阶段即被拒绝（详见 `load_config`）。
const MAX_CONFIG_FILE_SIZE: u64 = 1024 * 1024;

/// 配置变更回调类型
///
/// 由 Tauri 层设置，热重载成功后调用以 emit `config-changed` 事件通知前端。
pub(crate) type ConfigChangedCallback = Arc<dyn Fn() + Send + Sync>;

/// C01 修复：配置加载错误回调类型
///
/// 由 Tauri 层设置，`load_config`/`load_library` 解析失败但已回退到默认配置时调用，
/// 以 emit `config-load-error` 事件通知前端展示告警。携带 [`ConfigLoadError`] 参数。
pub(crate) type ConfigErrorCallback = Arc<dyn Fn(ConfigLoadError) + Send + Sync>;

// ════════════════════════════════════════════════════════════════════════════
// C01 修复：配置加载错误信息
// ════════════════════════════════════════════════════════════════════════════

/// 配置加载错误类型（区分 `config.toml` 与 `wallpapers.toml`）
///
/// C01 修复：`load_config`/`load_library` 解析失败但已回退到默认配置时，
/// 返回此枚举以便调用方区分错误来源，构造用户友好的告警消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKind {
    /// 应用配置（`config.toml`）
    Config,
    /// 壁纸库（`wallpapers.toml`）
    Library,
}

/// 配置加载错误信息（解析失败但已回退到默认配置）
///
/// C01 修复：原先 `load_config`/`load_library` 在 TOML 解析失败时仅 `tracing::warn!`
/// 并静默返回默认配置，用户无感知地丢失配置。现改为返回此结构，由调用方通过回调
/// 通知前端展示告警 toast，让用户知道发生了什么（配置被重置 / 壁纸列表为空）。
///
/// 应用仍回退到默认配置保证可启动，不会因配置损坏而崩溃。
#[derive(Debug, Clone)]
pub struct ConfigLoadError {
    /// 文件路径
    pub path: PathBuf,
    /// 错误类型（config / library）
    pub kind: ConfigKind,
    /// 错误消息（来自 `toml::de::Error` 的 Display）
    pub message: String,
}

// ════════════════════════════════════════════════════════════════════════════
// 数据模型
// ════════════════════════════════════════════════════════════════════════════

/// 壁纸库条目
///
/// 对应前端 `WallpaperEntry` 类型，字段命名与 serde 序列化格式保持一致。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WallpaperEntry {
    /// 唯一 ID（UUID v4 字符串）
    pub id: String,
    /// 壁纸文件绝对路径
    pub file_path: String,
    /// 壁纸类型
    pub wallpaper_type: WallpaperType,
    /// 所属显示器 ID（None 表示未指定）
    #[serde(default)]
    pub display_id: Option<String>,
    /// 添加时间（UNIX 秒，字符串形式以便 TOML 序列化）
    pub added_at: String,
    /// 缩略图路径（生成前为空字符串）
    #[serde(default)]
    pub thumbnail: String,
    /// 文件大小（字节）
    #[serde(default)]
    pub file_size: u64,
    /// 媒体元数据（可选）
    #[serde(default)]
    pub metadata: Option<WallpaperMetadata>,
    /// 所属池 id 列表（DR-24）。`#[serde(default)]` 兼容旧版 `wallpapers.toml`
    ///（反序列化缺失该段时回退为空）。
    #[serde(default)]
    pub groups: Vec<String>,
    /// 原始来源路径（SD-53）：外部文件被复制进托管目录时记录其原始路径，
    /// 用于按规范化源路径去重（UC-004 3c）；源文件本就在 `data_dir` 内时为 None。
    /// 旧版 `wallpapers.toml` 缺失该字段反序列化回退 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    /// v5.0 C-PERF-003: 规范化路径（小写 + 统一分隔符），用于快速查找。
    /// 派生字段，不参与序列化，load_library / add_wallpaper 时计算。
    #[serde(skip)]
    pub normalized_path: String,
}

/// 壁纸媒体元数据
///
/// 记录壁纸的分辨率、时长、帧数等信息，用于前端展示与缩放计算。
/// 所有字段均为 `Option`，未能采集的字段为 `None`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WallpaperMetadata {
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub frame_count: Option<u32>,
}

/// 壁纸池（DR-3/DR-24）
///
/// 池是壁纸的有序子集；`member_ids` 顺序即用户自定义播放顺序（DR-3）。
/// 持久化于 `wallpapers.toml` 的 `pools` 段，由 `ConfigManager` 的 `RwLock` 保护。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Pool {
    /// 池唯一 ID（UUID v4 字符串）
    pub id: String,
    /// 池名称
    pub name: String,
    /// 成员壁纸 id 的有序列表（顺序即播放顺序）；写入时去重（保留首次出现顺序，DR-24）
    #[serde(default)]
    pub member_ids: Vec<String>,
}

impl Pool {
    /// 成员去重（DR-24）：就地去重 `member_ids`，保留首次出现顺序。
    ///
    /// 写入池（`create_pool` / `update_pool`）前调用，供命令层 CRUD 复用。
    pub fn validate(&mut self) {
        let mut seen = std::collections::HashSet::with_capacity(self.member_ids.len());
        self.member_ids.retain(|id| seen.insert(id.clone()));
    }
}

/// 壁纸库
///
/// 持久化到 `wallpapers.toml`，由 `ConfigManager` 的 `RwLock` 保护并发访问。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct WallpaperLibrary {
    /// 壁纸条目列表
    #[serde(default)]
    pub wallpapers: Vec<WallpaperEntry>,
    /// 壁纸池列表；`#[serde(default)]` 兼容旧版 `wallpapers.toml`（无 pools 段回退为空）
    #[serde(default)]
    pub pools: Vec<Pool>,
}

/// 显示器信息
///
/// 由 `desktop` 模块的 `enumerate_displays()` 填充，对应前端 `DisplayInfo` 类型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DisplayInfo {
    /// 显示器唯一 ID（Windows 设备名，如 `\\.\DISPLAY1`）
    pub id: String,
    /// 友好名称（如 "显示器 1"）
    pub name: String,
    /// 宽度（像素）
    pub width: u32,
    /// 高度（像素）
    pub height: u32,
    /// 屏幕左上角 X 坐标（虚拟桌面坐标）
    pub x: i32,
    /// 屏幕左上角 Y 坐标（虚拟桌面坐标）
    pub y: i32,
    /// 是否为主显示器
    pub is_primary: bool,
    /// DPI（每英寸像素数，默认 96）
    pub dpi: u32,
}

// ════════════════════════════════════════════════════════════════════════════
// ConfigManager
// ════════════════════════════════════════════════════════════════════════════

/// 配置管理器
///
/// 线程安全：所有可变状态通过 `RwLock`/`Mutex`/`AtomicBool` 保护，
/// 可被多线程共享（通常通过 `Arc<ConfigManager>` 在 Tauri 命令间传递）。
///
/// 字段以 `pub(crate)` 暴露，供同 crate 的 `hot_reload` 模块直接访问。
pub struct ConfigManager {
    /// 应用配置（`Arc<RwLock<AppConfig>>` 支持并发读写 + 跨线程共享）
    pub(crate) config: Arc<RwLock<AppConfig>>,
    /// 壁纸库
    pub(crate) wallpaper_library: Arc<RwLock<WallpaperLibrary>>,
    /// 配置文件路径（`config.toml`）
    pub(crate) config_path: PathBuf,
    /// 壁纸库文件路径（`wallpapers.toml`）
    pub(crate) library_path: PathBuf,
    /// 配置脏标记：true 表示有待落盘的配置修改
    pub(crate) dirty: Arc<AtomicBool>,
    /// 上次配置保存时间（用于 300ms 防抖）
    pub(crate) last_save_time: Mutex<Option<Instant>>,
    /// 配置热重载成功后的回调（由 Tauri 层设置以 emit 事件通知前端）
    ///
    /// 使用 `Arc<dyn Fn() + Send + Sync>` 以便在持读锁期间克隆回调、释放读锁后再调用，
    /// 避免回调内重入 `set_on_config_changed`（取写锁）导致同线程死锁（C-019）。
    pub(crate) on_config_changed: Arc<RwLock<Option<ConfigChangedCallback>>>,
    /// C01 修复：配置加载错误回调（由 Tauri 层设置以 emit `config-load-error` 事件）
    ///
    /// `load_config`/`load_library` 解析失败但已回退到默认配置时调用。使用
    /// `Arc<RwLock<Option<...>>>` 以便 watcher 线程通过 Arc clone 读取回调引用。
    pub(crate) on_config_error: Arc<RwLock<Option<ConfigErrorCallback>>>,
    /// C01 修复：构造时捕获的待处理配置加载错误（回调设置前发生的错误）
    ///
    /// `new_in_dir` 调用 `load_config`/`load_library` 时回调尚未设置（Tauri setup
    /// 在构造之后才注册回调），因此将错误暂存于此，待 `set_on_config_error` 设置后
    /// 由 Tauri setup 调用 `drain_pending_config_errors` 取出并立即 emit。
    /// 热重载路径若回调未设置（理论上不会，但防御性处理）也会将错误存入此处。
    pub(crate) pending_config_errors: Arc<std::sync::Mutex<Vec<ConfigLoadError>>>,
    /// 文件监视器（Option<RecommendedWatcher> 允许 take 后 drop 停止监视）
    pub(crate) watcher: Arc<std::sync::Mutex<Option<notify::RecommendedWatcher>>>,
    /// 上次内部保存时间戳：watcher 线程检测到 2s 窗口内的文件事件时跳过 reload，
    /// 避免"内部保存 → 触发文件事件 → 重新加载"的循环（C-093）。
    pub(crate) last_internal_save: Arc<Mutex<Option<Instant>>>,
    /// 周期性保存线程运行标志（C-110：从 static 迁移为实例字段，实现多实例隔离）
    ///
    /// C-016：初始值为 `false`（构造时未启动周期保存线程）。
    /// `start_periodic_save` 在 spawn 前置 `true`，spawn 失败时由
    /// `cleanup_after_periodic_save_spawn_failure` 重置为 `false`；
    /// `shutdown_periodic_save` / `Drop` 置 `false`。初始值与实际状态
    /// 一致，避免 `Drop` 误判线程已启动而阻塞 join。
    pub(crate) periodic_save_running: Arc<AtomicBool>,
    /// 周期性保存线程退出信号 sender（C-110：从 static 迁移为实例字段）
    pub(crate) periodic_save_shutdown_tx: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    /// 配置落盘互斥锁：串行化 flush / maybe_save_config / 周期性保存任务，
    /// 消除"读 in-memory 配置 → 写磁盘"窗口期内的并发覆盖竞态。
    /// 使用 Arc 以便克隆到周期性保存线程（hot_reload.rs）。
    /// v5.0 C-PERF-005: 拆分为独立锁，避免 config 与 library 落盘互相阻塞。
    /// 两者写入不同文件（config.toml vs wallpapers.toml），无数据一致性冲突。
    pub(crate) config_save_mutex: Arc<std::sync::Mutex<()>>,
    /// v5.0 C-PERF-005: library 落盘互斥锁，串行化 wallpapers.toml 落盘。
    /// 与 config_save_mutex 独立，避免 thumbnail 批量更新等密集 library 落盘
    /// 阻塞前端 config 修改的 maybe_save_config。
    pub(crate) library_save_mutex: Arc<std::sync::Mutex<()>>,
    /// v5.0 C-PERF-002: library 防抖保存标志
    ///
    /// `add_wallpaper` / `remove_wallpaper` 标记 dirty 而不立即落盘，
    /// 由周期保存线程或显式 `flush_library` 落盘。
    /// 单次 Tauri 命令（add_wallpaper / remove_wallpaper）在命令返回前
    /// 显式调用 `flush_library` 保证用户操作立即持久化；批量场景（drag-drop）
    /// 可每文件 `mark_library_dirty` 后统一 `flush_library` 一次。
    /// 使用 `Arc<AtomicBool>` 以便克隆到周期性保存线程（与 `dirty` 字段一致）。
    pub(crate) library_dirty: Arc<AtomicBool>,
}

// ════════════════════════════════════════════════════════════════════════════
// 数据根（便携化）
// ════════════════════════════════════════════════════════════════════════════
// 应用便携化后，所有用户数据（config.toml、wallpapers.toml、wallpapers\、
// thumbnails\、logs\）均收束到安装目录（exe 所在目录），而非 %APPDATA%。

/// 全局数据根（便携化）：OnceLock 缓存，应用启动时由 `init_data_root` 显式设置，
/// 否则懒解析（`resolve_data_root`）并缓存。
static DATA_ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// 显式设置数据根（应用启动时调用一次）。
pub fn init_data_root(dir: std::path::PathBuf) {
    let _ = DATA_ROOT.set(dir);
}

/// 解析数据根：环境变量 `MIRRORSTAR_DATA_ROOT`（dev 便利）→ `current_exe().parent()`
/// （始终使用，生产为安装目录，dev 为 `target/<debug|release>/`）→ 回退到
/// `%APPDATA%/mirrorstar`。
pub fn resolve_data_root() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("MIRRORSTAR_DATA_ROOT") {
        let p = std::path::PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
    {
        return exe_dir;
    }
    dirs::data_dir()
        .map(|d| d.join("mirrorstar"))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// 获取数据根：显式设置优先，否则懒解析并缓存。
pub fn data_root() -> std::path::PathBuf {
    DATA_ROOT.get().cloned().unwrap_or_else(|| {
        let root = resolve_data_root();
        let _ = DATA_ROOT.set(root.clone());
        root
    })
}

impl ConfigManager {
    /// 创建配置管理器
    ///
    /// 在 `data_dir()`（默认 exe 所在目录，无法取得时回退 `dirs::data_dir()/mirrorstar`）下加载或创建 `config.toml` 和
    /// `wallpapers.toml`。文件不存在时使用默认配置；解析失败时记录警告并回退到默认
    /// （避免单次配置损坏导致应用无法启动）。
    ///
    /// 实际逻辑委托给 [`new_in_dir`](Self::new_in_dir)，传入 `data_dir()` 作为数据目录。
    pub fn new() -> Result<Self, MirrorStarError> {
        Self::new_in_dir(Self::data_dir()?)
    }

    /// 创建配置管理器（指定数据目录）
    ///
    /// 与 [`new`](Self::new) 相同，但接受自定义数据目录，供集成测试使用临时目录
    /// 避免污染用户数据（C-020）。`dir` 不存在时会自动创建；`config.toml` 与
    /// `wallpapers.toml` 不存在时使用默认配置；解析失败时回退到默认配置。
    pub fn new_in_dir(dir: PathBuf) -> Result<Self, MirrorStarError> {
        std::fs::create_dir_all(&dir)?;

        let config_path = dir.join("config.toml");
        let library_path = dir.join("wallpapers.toml");

        let (config, config_err) = Self::load_config(&config_path)?;
        let (wallpaper_library, library_err) = Self::load_library(&library_path)?;

        // Bug-01 修复：全新安装（data_root）首次启动时，`config.toml` / `wallpapers.toml`
        // 并不存在——`new_in_dir` 原先只建目录、不落盘文件，导致 `start_watching`
        // 对不存在的路径调用 notify::Watcher::watch 报
        // "Input watch path is neither a file nor a directory"，热重载被静默禁用。
        // 此处仅在文件确实缺失时落盘当前默认值，使监视路径始终存在；
        // 文件存在（含损坏可解析失败）时绝不覆盖，保留既有数据与恢复路径。
        if !config_path.exists() {
            if let Err(e) = Self::save_config_to_file(&config, &config_path) {
                tracing::warn!(error = %e, path = %config_path.display(), "首次启动落盘默认 config.toml 失败");
            }
        }
        if !library_path.exists() {
            if let Err(e) = Self::save_library_to_file(&wallpaper_library, &library_path) {
                tracing::warn!(error = %e, path = %library_path.display(), "首次启动落盘默认 wallpapers.toml 失败");
            }
        }

        // C01 修复：捕获构造时的配置加载错误，待回调设置后通知前端。
        // 构造时 Tauri setup 尚未执行，on_config_error 回调未设置，
        // 因此将错误暂存于 pending_config_errors，由 setup 调用
        // drain_pending_config_errors 取出并立即 emit。
        let pending_errors = Arc::new(std::sync::Mutex::new(Vec::new()));
        if let Some(err) = config_err {
            pending_errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(err);
        }
        if let Some(err) = library_err {
            pending_errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(err);
        }

        Ok(Self {
            config: Arc::new(RwLock::new(config)),
            wallpaper_library: Arc::new(RwLock::new(wallpaper_library)),
            config_path,
            library_path,
            dirty: Arc::new(AtomicBool::new(false)),
            last_save_time: Mutex::new(None),
            on_config_changed: Arc::new(RwLock::new(None)),
            on_config_error: Arc::new(RwLock::new(None)),
            pending_config_errors: pending_errors,
            watcher: Arc::new(std::sync::Mutex::new(None)),
            last_internal_save: Arc::new(Mutex::new(None)),
            periodic_save_running: Arc::new(AtomicBool::new(false)),
            periodic_save_shutdown_tx: Arc::new(Mutex::new(None)),
            // v5.0 C-PERF-005: 拆分为 config_save_mutex + library_save_mutex
            config_save_mutex: Arc::new(std::sync::Mutex::new(())),
            library_save_mutex: Arc::new(std::sync::Mutex::new(())),
            // v5.0 C-PERF-002: library 初始未修改，dirty 为 false
            library_dirty: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 获取应用数据目录（便携化后 = 安装目录 / exe 所在目录）
    ///
    /// 配置文件、壁纸库、缩略图均存储在此目录下。
    pub fn data_dir() -> Result<PathBuf, MirrorStarError> {
        Ok(data_root())
    }

    // ── 配置读路径 ──────────────────────────────────────────────────────────

    /// 获取当前应用配置（返回克隆，调用方获得独立所有权）
    pub fn get_config(&self) -> AppConfig {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    // ── 配置写路径 ──────────────────────────────────────────────────────────

    /// 更新应用配置
    ///
    /// 替换内存中的配置并标记为脏，随后尝试防抖保存（300ms 窗口内仅首次落盘）。
    /// 防抖窗口内的后续修改由周期性保存任务（30s）或 `flush()` 兜底落盘。
    ///
    /// C-009 修复：写入内存前调用 `config.validate()`，与 `load_config` 的入口校验
    /// 对齐，避免前端注入越界值（如 `volume=1.5`、`speed=-2.0`、
    /// `balanced_keep_frames=0`）导致下游消费方行为异常。`validate()` 就地 clamp
    /// 到合法范围，不破坏调用方契约（仍返回 `Ok(())`）。
    pub fn update_config(&self, mut config: AppConfig) -> Result<(), MirrorStarError> {
        config.validate();
        // 多屏排列迁移：update_config 接收的是完整 AppConfig（顶层 arrangement 为该
        // 配置的权威取值，视为"显式设置"），因此传入 explicit = true，不让可能残留的
        // 旧键 [rotation] arrangement 覆盖调用方给定值；legacy 键无论如何都会被清除。
        config.migrate_legacy_arrangement(true);
        // 应用自身写回视为「已迁移世界」：标记置位后，写路径不得再改写用户的
        // 切换顺序选择（含手动选回的「随机（不重复）」）。
        config.rotation.order_default_migrated = true;
        let previous = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.clone()
        };
        {
            let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
            *cfg = config.clone();
        }
        self.dirty.store(true, Ordering::Relaxed);
        if let Err(e) = self.maybe_save_config() {
            // SD-38：落盘失败回滚内存配置——命令返回 Err 时保证 get_config / 后续引擎
            // 同步读到的仍是磁盘上的旧配置（仅当内存仍是本次写入值时才回滚，避免覆盖
            // 并发成功的新配置）。
            let mut cfg = self.config.write().unwrap_or_else(|e| e.into_inner());
            if *cfg == config {
                *cfg = previous;
            }
            return Err(e);
        }
        Ok(())
    }

    /// 设置配置变更回调
    ///
    /// 热重载成功后调用此回调，由 Tauri 层 emit `config-changed` 事件通知前端刷新 UI。
    pub fn set_on_config_changed(&self, callback: ConfigChangedCallback) {
        let mut slot = self
            .on_config_changed
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(callback);
    }

    /// C01 修复：设置配置加载错误回调
    ///
    /// 由 Tauri 层在 setup 阶段调用。`load_config`/`load_library` 解析失败但已回退
    /// 到默认配置时调用此回调，由 Tauri 层 emit `config-load-error` 事件通知前端
    /// 展示告警 toast。
    ///
    /// 设置回调后应立即调用 [`drain_pending_config_errors`](Self::drain_pending_config_errors)
    /// 取出构造时捕获的待处理错误并 emit，否则构造时的错误会被丢弃。
    pub fn set_on_config_error(&self, callback: ConfigErrorCallback) {
        let mut slot = self
            .on_config_error
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *slot = Some(callback);
    }

    /// C01 修复：取出待处理的配置加载错误（由 Tauri setup 在设置回调后调用）
    ///
    /// 返回构造时（回调尚未设置）捕获的配置加载错误列表，并清空内部缓冲。
    /// Tauri setup 在调用 `set_on_config_error` 后应立即调用此方法，
    /// 对返回的每个错误调用回调（或直接 emit）以通知前端。
    pub fn drain_pending_config_errors(&self) -> Vec<ConfigLoadError> {
        let mut guard = self
            .pending_config_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    /// C01 修复：通知配置加载错误（热重载路径使用，回调已设置）
    ///
    /// 若回调已设置则立即调用回调通知前端；否则将错误存入 `pending_config_errors`，
    /// 待 Tauri setup 设置回调后通过 `drain_pending_config_errors` 取出并 emit。
    ///
    /// 作为静态关联函数以便 watcher 线程（持有 Arc clone 但无 `&self`）直接调用。
    /// 先克隆 Arc<callback> 再释放读锁，回调内可重入 set_on_config_error 而不会同线程死锁。
    pub(crate) fn notify_config_error(
        on_config_error: &Arc<RwLock<Option<ConfigErrorCallback>>>,
        pending_config_errors: &Arc<std::sync::Mutex<Vec<ConfigLoadError>>>,
        error: ConfigLoadError,
    ) {
        // 先克隆 Arc<callback> 再释放读锁，回调内可重入 set_on_config_error
        // （取写锁）而不会同线程死锁。
        let callback = on_config_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .cloned();
        if let Some(callback) = callback {
            // C-003 修复：用 catch_unwind 包裹用户回调，避免回调 panic
            // 导致 watcher 线程终止、后续配置文件变更不再被监听。
            // panic 隔离逻辑由 invoke_callback_safe 统一处理。
            invoke_callback_safe(|| callback(error), "on_config_error");
        } else {
            // 回调未设置，存入 pending（防御性处理：热重载路径理论上回调已设置）
            pending_config_errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(error);
        }
    }

    // ── 壁纸库读路径 ────────────────────────────────────────────────────────

    /// 获取壁纸列表（返回克隆，读路径持读锁后立即释放）
    pub fn get_wallpapers(&self) -> Vec<WallpaperEntry> {
        self.wallpaper_library
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .wallpapers
            .clone()
    }

    /// v5.0 I-PERF-004: 按 id 查找单个壁纸条目，避免全量克隆 Vec<WallpaperEntry>。
    /// 用于 set_wallpaper / remove_wallpaper 等仅需单个条目的命令路径。
    pub fn get_wallpaper(&self, id: &str) -> Option<WallpaperEntry> {
        self.wallpaper_library
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .wallpapers
            .iter()
            .find(|w| w.id == id)
            .cloned()
    }

    /// 按规范化路径查找已有壁纸并返回其 id（SD-53 / UC-004 3c 重复文件去重）。
    ///
    /// 同时比对托管副本路径 `file_path` 与导入时记录的原始 `source_path`：
    /// 外部文件重复拖入时库内保存的是 `data_dir/wallpapers/{id}/{filename}` 托管路径，
    /// 仅比对 `file_path` 无法命中，必须把 `source_path` 纳入匹配。
    pub fn find_wallpaper_by_normalized_path(&self, path: &str) -> Option<String> {
        let norm = normalize_path_key(path);
        let lib = self
            .wallpaper_library
            .read()
            .unwrap_or_else(|e| e.into_inner());
        lib.wallpapers.iter().find_map(|w| {
            let file_key = if w.normalized_path.is_empty() {
                normalize_path_key(&w.file_path)
            } else {
                w.normalized_path.clone()
            };
            let file_hit = file_key == norm;
            let source_hit = w
                .source_path
                .as_deref()
                .is_some_and(|s| normalize_path_key(s) == norm);
            (file_hit || source_hit).then(|| w.id.clone())
        })
    }

    // ── 池读路径 ─────────────────────────────────────────────────────────────

    /// 获取全部池（返回克隆，读路径持读锁后立即释放）
    pub fn list_pools(&self) -> Vec<Pool> {
        self.wallpaper_library
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pools
            .clone()
    }

    /// 按 id 查找单个池（返回克隆）；未找到时返回 `None`
    pub fn get_pool(&self, id: &str) -> Option<Pool> {
        self.wallpaper_library
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pools
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    // ── 池写路径 ─────────────────────────────────────────────────────────────

    /// 创建池
    ///
    /// `member_ids` 写入前就地去除重复 id（DR-24，保留首次出现顺序）。
    /// `name` 为空时默认生成"池 N"。显式 `name` 与现有池重名（trim 后比较）时返回
    /// [`MirrorStarError::InvalidArgument`] 且不落盘。写后立即触发库保存（原子写）。
    pub fn create_pool(
        &self,
        name: Option<String>,
        member_ids: Vec<String>,
    ) -> Result<Pool, MirrorStarError> {
        let next_num = {
            let lib = self
                .wallpaper_library
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(n) = name.as_deref() {
                if lib.pools.iter().any(|p| p.name.trim() == n.trim()) {
                    return Err(MirrorStarError::InvalidArgument {
                        reason: format!("创建池失败：名称「{}」已存在", n.trim()),
                    });
                }
            }
            lib.pools.len() + 1
        };
        let mut pool = Pool {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.unwrap_or_else(|| format!("池 {}", next_num)),
            member_ids,
        };
        pool.validate();
        {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            lib.pools.push(pool.clone());
        }
        self.mark_library_dirty();
        self.flush_library()?;
        Ok(pool)
    }

    /// 更新池名称与/或成员列表
    ///
    /// 仅更新传入的非空字段（`name` / `member_ids`）；`member_ids` 写入前去重（DR-24）。
    /// 未找到池时返回 `Ok(None)` 且不落盘。`name` 与其他池重名（trim 后比较，排除自身）
    /// 时返回 [`MirrorStarError::InvalidArgument`] 且不落盘。写后立即触发库保存（原子写）。
    pub fn update_pool(
        &self,
        id: &str,
        name: Option<&str>,
        member_ids: Option<Vec<String>>,
    ) -> Result<Option<Pool>, MirrorStarError> {
        let updated = {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if !lib.pools.iter().any(|p| p.id == id) {
                return Ok(None);
            }
            if let Some(n) = name {
                if lib
                    .pools
                    .iter()
                    .any(|p| p.id != id && p.name.trim() == n.trim())
                {
                    return Err(MirrorStarError::InvalidArgument {
                        reason: format!("重命名池失败：名称「{}」已存在", n.trim()),
                    });
                }
            }
            let pool = lib
                .pools
                .iter_mut()
                .find(|p| p.id == id)
                .expect("存在性已在校验分支确认");
            if let Some(n) = name {
                pool.name = n.to_string();
            }
            if let Some(ids) = member_ids {
                pool.member_ids = ids;
                pool.validate();
            }
            Some(pool.clone())
        };
        if updated.is_some() {
            self.mark_library_dirty();
            self.flush_library()?;
        }
        Ok(updated)
    }

    /// 删除池
    ///
    /// 未找到池时返回 `Ok(None)` 且不落盘。写后立即触发库保存（原子写）。
    pub fn delete_pool(&self, id: &str) -> Result<Option<Pool>, MirrorStarError> {
        let removed = {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            lib.pools
                .iter()
                .position(|p| p.id == id)
                .map(|i| lib.pools.remove(i))
        };
        if removed.is_some() {
            self.mark_library_dirty();
            self.flush_library()?;
        }
        Ok(removed)
    }

    /// 按新顺序重排池列表并落盘。`ids` 必须是当前池 id 集合的完全重排
    ///（集合相等校验），否则返回错误且不落盘。
    ///
    /// 校验通过后持写锁按 `ids` 顺序重建 `pools`（保留元素本体，仅重排），
    /// 再 `mark_library_dirty` + `flush_library` 立即落盘（与 `update_pool` 写路径一致）。
    /// 当前池集合为空时，空 `ids` 视为合法（直接成功），非空 `ids` 报错。
    pub fn reorder_pools(&self, ids: Vec<String>) -> Result<(), MirrorStarError> {
        {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let current_ids: Vec<String> = lib.pools.iter().map(|p| p.id.clone()).collect();
            if !is_complete_permutation(&ids, &current_ids) {
                return Err(MirrorStarError::InvalidArgument {
                    reason: format!(
                        "重排池失败：ids 必须是当前池 id 集合的完全重排（当前 {} 个，收到 {} 个）",
                        current_ids.len(),
                        ids.len()
                    ),
                });
            }
            // 按 ids 顺序重建（position + remove 移动元素本体，兼容重复 id）
            let mut reordered = Vec::with_capacity(ids.len());
            for id in &ids {
                let pos = lib
                    .pools
                    .iter()
                    .position(|p| &p.id == id)
                    .expect("集合校验通过后 id 必然存在");
                reordered.push(lib.pools.remove(pos));
            }
            lib.pools = reordered;
        }
        self.mark_library_dirty();
        self.flush_library()?;
        Ok(())
    }

    // ── 壁纸库写路径 ────────────────────────────────────────────────────────

    /// 添加壁纸条目
    ///
    /// 不校验 ID 唯一性（允许重复 ID），追加到列表末尾后标记 dirty。
    /// v5.0 C-PERF-002: 不再立即落盘，由调用方（Tauri 命令）显式 [`flush_library`](Self::flush_library)
    /// 或周期保存线程兜底。v5.0 C-PERF-003: 在此计算 `normalized_path` 派生字段，
    /// 供 `update_thumbnail` 快速查找。
    pub fn add_wallpaper(&self, mut entry: WallpaperEntry) -> Result<(), MirrorStarError> {
        // v5.0 C-PERF-003: 计算规范化路径派生字段，供 update_thumbnail 等快速查找
        entry.normalized_path = normalize_path_key(&entry.file_path);
        {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            lib.wallpapers.push(entry);
        }
        // v5.0 C-PERF-002: 标记 dirty，由周期保存线程或显式 flush_library 落盘
        self.mark_library_dirty();
        Ok(())
    }

    /// 移除壁纸条目
    ///
    /// 移除首个 ID 匹配的条目并返回。未找到时返回 `Ok(None)`，不修改库也不标记 dirty。
    /// v5.0 C-PERF-002: 不再立即落盘，由调用方（Tauri 命令）显式
    /// [`flush_library`](Self::flush_library) 或周期保存线程兜底。
    pub fn remove_wallpaper(&self, id: &str) -> Result<Option<WallpaperEntry>, MirrorStarError> {
        let removed = {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let pos = lib.wallpapers.iter().position(|w| w.id == id);
            match pos {
                Some(i) => Some(lib.wallpapers.remove(i)),
                None => return Ok(None),
            }
        };
        // DR-11（D3）删除壁纸一致性：从所有 Pool.member_ids 移除该 id。
        // 壁纸条目本身的 `groups`（所属池引用）随条目删除一并消失，无需额外清理。
        {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            for pool in lib.pools.iter_mut() {
                pool.member_ids.retain(|m| m != id);
            }
        }
        // v5.0 C-PERF-002: 标记 dirty，由周期保存线程或显式 flush_library 落盘
        self.mark_library_dirty();
        Ok(removed)
    }

    /// 按新顺序重排壁纸库列表并落盘。`ids` 必须是当前壁纸 id 集合的完全重排
    ///（集合相等校验），否则返回错误且不落盘。
    ///
    /// 校验通过后持写锁按 `ids` 顺序重建 `wallpapers`（保留元素本体，仅重排），
    /// 再 `mark_library_dirty` + `flush_library` 立即落盘（与 `reorder_pools` 一致）。
    /// 当前壁纸集合为空时，空 `ids` 视为合法（直接成功），非空 `ids` 报错。
    pub fn reorder_wallpapers(&self, ids: Vec<String>) -> Result<(), MirrorStarError> {
        {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let current_ids: Vec<String> = lib.wallpapers.iter().map(|w| w.id.clone()).collect();
            if !is_complete_permutation(&ids, &current_ids) {
                return Err(MirrorStarError::InvalidArgument {
                    reason: format!(
                        "重排壁纸失败：ids 必须是当前壁纸 id 集合的完全重排（当前 {} 个，收到 {} 个）",
                        current_ids.len(),
                        ids.len()
                    ),
                });
            }
            // 按 ids 顺序重建（position + remove 移动元素本体，兼容重复 id）
            let mut reordered = Vec::with_capacity(ids.len());
            for id in &ids {
                let pos = lib
                    .wallpapers
                    .iter()
                    .position(|w| &w.id == id)
                    .expect("集合校验通过后 id 必然存在");
                reordered.push(lib.wallpapers.remove(pos));
            }
            lib.wallpapers = reordered;
        }
        self.mark_library_dirty();
        self.flush_library()?;
        Ok(())
    }

    /// 更新指定文件路径的壁纸缩略图
    ///
    /// 由 `add_wallpaper` 命令在后台生成缩略图后调用。未找到匹配条目时为 no-op。
    ///
    /// C09 修复：路径匹配前统一规范化（lowercase + 替换分隔符 `/` → `\`），
    /// 避免因大小写或路径分隔符差异（Windows 下 `\` vs `/`）导致匹配失败。
    pub fn update_thumbnail(
        &self,
        file_path: &str,
        thumbnail: String,
    ) -> Result<(), MirrorStarError> {
        let changed = {
            let mut lib = self
                .wallpaper_library
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let normalized = normalize_path_key(file_path);
            // v5.0 C-PERF-003: 直接比较 normalized_path 派生字段，
            // 消除迭代内每次路径规范化的堆分配（100 条目 batch 省 ~10000 次分配）
            let found = lib
                .wallpapers
                .iter_mut()
                .find(|w| w.normalized_path == normalized);
            match found {
                Some(entry) => {
                    entry.thumbnail = thumbnail;
                    true
                }
                None => false,
            }
        };
        if changed {
            self.mark_library_dirty();
            self.flush_library()?;
        }
        Ok(())
    }

    /// 清理 thumbnails 目录下的 0 字节损坏缩略图文件
    ///
    /// 扫描 `<config_path.parent()>/thumbnails/` 目录，删除所有文件大小为 0 的文件。
    /// 用于启动时清理异常中断（如进程被杀、mpv 抽帧失败）产生的损坏缩略图，
    /// 避免前端通过 `convertFileSrc` 加载 0 字节文件导致预览空白。
    ///
    /// 路径从 `self.config_path.parent()` 推导（C03：与实例数据目录一致，
    /// 避免 `new_in_dir` 创建的测试实例清理用户真实数据目录）。
    ///
    /// # 返回
    /// 成功删除的文件数量。thumbnails 目录不存在时返回 0。
    /// 单个文件删除失败仅记录 warn，不中断整体清理流程。
    fn cleanup_zero_byte_thumbnails(&self) -> Result<usize, MirrorStarError> {
        let thumb_dir = self
            .config_path
            .parent()
            .map(|p| p.join("thumbnails"))
            .ok_or_else(|| {
                MirrorStarError::ConfigWrite(
                    "config_path 无父目录，无法推导 thumbnails 目录".to_string(),
                )
            })?;

        let mut removed = 0usize;
        if thumb_dir.exists() {
            for entry in std::fs::read_dir(&thumb_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    if let Ok(metadata) = entry.metadata() {
                        if metadata.len() == 0 {
                            if let Err(e) = std::fs::remove_file(&path) {
                                tracing::warn!(
                                    error = %e,
                                    path = %path.display(),
                                    "删除损坏缩略图文件失败"
                                );
                            } else {
                                tracing::info!(
                                    path = %path.display(),
                                    "已清理 0 字节损坏缩略图文件"
                                );
                                removed += 1;
                            }
                        }
                    }
                }
            }
            if removed > 0 {
                tracing::info!(
                    count = removed,
                    "启动清理：已删除 {} 个 0 字节损坏缩略图文件",
                    removed
                );
            }
        }
        Ok(removed)
    }

    /// 清理无对应主文件的孤儿 `.lock` 文件（`atomic_write` 残留）
    ///
    /// 当 `atomic_write` 在 rename 之前崩溃或被 kill，会留下 `<name>.lock` 而
    /// 无 `<name>` 主文件；启动时扫描数据目录并清理此类残留，避免累积。
    ///
    /// 主文件判定：对每个 `.lock` 文件取 stem，检查同目录下是否存在以该 stem
    /// 为文件名（含或不含扩展名）的主文件。v41-C-003：原 `with_extension("")`
    /// 推导对 `config.lock` 得到 `config` 而非 `config.toml`，导致非孤儿被误删；
    /// 现改为 stem 匹配。v5.0 C-PERF-010：预收集 sibling 信息到 HashSet，
    /// 将检查从 O(N×M) 降为 O(N)。
    ///
    /// # 返回
    /// 成功删除的孤儿 `.lock` 文件数量。数据目录读取失败时返回 0（不阻塞启动）。
    fn cleanup_orphan_lock_files(&self) -> Result<usize, MirrorStarError> {
        let data_dir = match self.config_path.parent() {
            Some(d) => d,
            None => return Ok(0),
        };
        let entries = match std::fs::read_dir(data_dir) {
            Ok(e) => e,
            Err(_) => return Ok(0),
        };

        // - `sibling_names_set`：用于 O(1) 判断 `<stem>` 主文件是否存在
        // - `non_lock_stems`：收集所有非 .lock 文件的 file_stem，用于 O(1)
        //   判断 `<stem>.<ext>` 形式主文件是否存在
        let mut sibling_names_set: std::collections::HashSet<std::ffi::OsString> =
            std::collections::HashSet::new();
        let mut non_lock_stems: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().into() {
                let path = data_dir.join(&name);
                let is_lock = path.extension().and_then(|e| e.to_str()) == Some("lock");
                if !is_lock {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        non_lock_stems.insert(stem.to_string());
                    }
                }
                sibling_names_set.insert(name);
            }
        }
        let mut removed = 0usize;
        for name in &sibling_names_set {
            let path = data_dir.join(name);
            if path.extension().and_then(|e| e.to_str()) == Some("lock") {
                // `config.lock` 的 stem 为 `config`（去掉 `.lock` 后缀）
                let stem = match path.file_stem().and_then(|s| s.to_str()) {
                    Some(s) => s,
                    None => continue,
                };
                // 检查同目录下是否存在任意以 `<stem>` 为文件名（含或不含扩展名）的主文件
                // 主文件形式 1：`<stem>`（无扩展名，少见但理论可能）
                // 主文件形式 2：`<stem>.<ext>`（如 `config.toml`），其 file_stem == stem
                // 注意：sibling_names_set 为 HashSet<OsString>，OsString 仅实现 Borrow<OsStr>
                // 未实现 Borrow<str>，故需用 OsStr::new(stem) 将 &str 转为 &OsStr 后查询
                let has_main_file = sibling_names_set.contains(std::ffi::OsStr::new(stem))
                    || non_lock_stems.contains(stem);
                if !has_main_file {
                    tracing::debug!(
                        path = %path.display(),
                        stem,
                        "清理孤儿 .lock 文件（无对应主文件）"
                    );
                    if std::fs::remove_file(&path).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        Ok(removed)
    }

    /// 清理损坏缩略图与孤儿锁文件（启动时调用）
    ///
    /// 聚合 [`cleanup_zero_byte_thumbnails`](Self::cleanup_zero_byte_thumbnails) 与
    /// [`cleanup_orphan_lock_files`](Self::cleanup_orphan_lock_files) 两个职责，
    /// 返回两者清理总数。0 字节损坏缩略图清理失败仍传播错误；孤儿锁文件清理
    /// 内部已吞没 IO 错误返回 0，不阻塞启动。
    pub fn cleanup_corrupted_thumbnails(&self) -> Result<usize, MirrorStarError> {
        let removed = self.cleanup_zero_byte_thumbnails()?;
        let orphan_locks = self.cleanup_orphan_lock_files()?;
        Ok(removed + orphan_locks)
    }

    // ── 持久化 ──────────────────────────────────────────────────────────────

    /// 强制刷写配置（由应用退出清理 `perform_shutdown_blocking` 调用）
    ///
    /// 跳过防抖，若有未落盘修改则立即写入。
    pub fn flush(&self) -> Result<(), MirrorStarError> {
        // 并发安全：全程持有 config_save_mutex，串行化 config.toml 落盘操作
        let _save_guard = self
            .config_save_mutex
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        save_with_dirty_rollback(&self.dirty, || {
            // 克隆后 read guard 在语句结束时自动释放，避免在持锁期间执行 IO
            let config = self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            Self::save_config_to_file(&config, &self.config_path)?;
            *self
                .last_save_time
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            *self
                .last_internal_save
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            Ok(())
        })
    }

    /// 防抖保存配置（300ms 窗口）
    ///
    /// 由 `update_config` 调用。窗口内的后续调用跳过落盘，由周期性保存或 `flush` 兜底。
    fn maybe_save_config(&self) -> Result<(), MirrorStarError> {
        // 并发安全：全程持有 config_save_mutex，串行化 config.toml 落盘操作
        let _save_guard = self
            .config_save_mutex
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let now = Instant::now();
        // debounce 检查（不修改 dirty）：窗口内的后续调用跳过落盘，
        // 由周期性保存任务或 flush 兜底。dirty 标志保留原值，
        // 待防抖窗口结束后由后续调用原子地 check-and-clear。
        {
            let last = self
                .last_save_time
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(t) = *last {
                if now.duration_since(t) < Duration::from_millis(CONFIG_SAVE_DEBOUNCE_MS) {
                    return Ok(());
                }
            }
        }

        // 并发安全：原子地 check-and-clear dirty 标志，消除 check-then-act 竞态
        //（swap 之后不再 store(false)，后续并发的 dirty.store(true) 不会被清除）。
        // dirty 回滚语义由 save_with_dirty_rollback 统一处理（C-101）。
        save_with_dirty_rollback(&self.dirty, || {
            // 克隆后 read guard 在语句结束时自动释放，避免在持锁期间执行 IO
            let config = self
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            Self::save_config_to_file(&config, &self.config_path)?;
            *self
                .last_save_time
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(now);
            *self
                .last_internal_save
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(now);
            Ok(())
        })
    }

    /// 保存壁纸库到磁盘（立即写入，无防抖）
    ///
    /// v41-C-001 修复：与 `save_config` 错误传播策略对齐——写入失败时保留原内存
    /// library 不替换（本函数本身只读不写内存，自然满足"不替换"语义），仅传播
    /// 错误给调用方。调用方（`add_wallpaper`/`remove_wallpaper`/`update_thumbnail`）
    /// 在调用前已修改内存，本函数失败时内存修改保留（不回滚），由调用方决定
    /// 是否回滚或重试。`atomic_write` 失败路径已显式清理 `.tmp` 文件，避免残留。
    fn save_library(&self) -> Result<(), MirrorStarError> {
        // N-006: 全程持有 library_save_mutex，串行化 wallpapers.toml 落盘
        let _save_guard = self
            .library_save_mutex
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 克隆后 read guard 在语句结束时自动释放，避免在持锁期间执行 IO
        let lib = self
            .wallpaper_library
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let result = Self::save_library_to_file(&lib, &self.library_path);
        if result.is_ok() {
            *self
                .last_internal_save
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        result
    }

    /// v5.0 C-PERF-002: 标记 library 为 dirty，由周期保存线程或显式 `flush_library` 落盘。
    ///
    /// 由 `add_wallpaper` / `remove_wallpaper` 调用，替代原先的立即 `save_library`。
    /// 单次 Tauri 命令在返回前显式调用 [`flush_library`](Self::flush_library) 保证
    /// 用户操作立即持久化；批量场景（drag-drop）可多次 `mark_library_dirty` 后
    /// 统一 `flush_library` 一次。
    fn mark_library_dirty(&self) {
        // C-TD-012: dirty 标志统一使用 Relaxed（只关心原子性而非顺序性，与 config 系列对齐）
        self.library_dirty.store(true, Ordering::Relaxed);
    }

    /// v5.0 C-PERF-002: 显式 flush library（同步落盘，用于 drag-drop 结束、应用退出等场景）。
    ///
    /// 由 Tauri 命令（`add_wallpaper` / `remove_wallpaper`）在命令返回前调用，
    /// 确保用户操作立即持久化。采用 check-and-clear 原子操作（`swap`），dirty 为 false
    /// 时跳过落盘。保存失败时回滚 dirty 标记（C-101）由 save_with_dirty_rollback 统一处理。
    pub fn flush_library(&self) -> Result<(), MirrorStarError> {
        save_with_dirty_rollback(&self.library_dirty, || self.save_library())
    }

    /// 从文件加载应用配置
    ///
    /// 文件不存在时回退到默认配置；解析失败时不再整份回退默认，而是 best-effort
    /// 分区恢复（见 [`recover_config_from_value`]）——能解析的分区用解析值，解析失败
    /// 的分区用该分区默认值并 warn。仅当整份 TOML 结构本身非法时才回退整份默认配置。
    /// SEC-003：文件大小超过 1MB 上限时返回错误，防止 OOM 攻击。
    ///
    /// C01 修复：返回值改为 `(AppConfig, Option<ConfigLoadError>)`。分区恢复或整份
    /// 回退时若已丢失配置，返回 [`ConfigLoadError`] 以便调用方通过回调通知前端展示
    /// 告警；文件不存在时返回 `(default, None)`（非错误场景，无需告警）。
    pub(crate) fn load_config(
        path: &Path,
    ) -> Result<(AppConfig, Option<ConfigLoadError>), MirrorStarError> {
        // SEC-003 / C08：TOCTOU 安全的有界读取由 read_bounded_utf8_file 统一处理
        //（File::open + take(MAX+1) + read_to_end，单次调用消除竞态窗口）。
        let content = match read_bounded_utf8_file(path)? {
            None => return Ok((AppConfig::default(), None)),
            Some(c) => c,
        };

        // 判定顶层 `arrangement` 键是否显式出现在配置文本中：显式出现即视为用户意图
        //（即使其值恰好等于默认 per_monitor），迁移时不被旧键 [rotation] arrangement 覆盖。
        let explicit_arrangement = match toml::from_str::<toml::Value>(&content) {
            Ok(doc) => doc.get("arrangement").is_some(),
            // 文本结构非法时无从判定，交由后续恢复逻辑处理
            Err(_) => false,
        };

        match toml::from_str::<AppConfig>(&content) {
            Ok(mut config) => {
                // C02 修复：反序列化后调用 validate()，将越界值 clamp 到合法范围
                config.validate();
                // 多屏排列迁移：旧版 [rotation] arrangement 提升为顶层（BREAKING 兼容）
                config.migrate_legacy_arrangement(explicit_arrangement);
                // 默认切换顺序一次性迁移：旧版持久化的 shuffle_bag → sequential
                config.migrate_order_default();
                Ok((config, None))
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %path.display(),
                    "配置文件整体解析失败，尝试按分区恢复"
                );
                match recover_config_from_value(&content) {
                    Some(mut config) => {
                        // 分区恢复成功：保留可解析分区、仅丢弃脏分区，不视为加载失败；
                        // 原始错误已由上面的 warn 记录（不丢失原因）。
                        config.validate();
                        config.migrate_legacy_arrangement(explicit_arrangement);
                        // 默认切换顺序一次性迁移（分区恢复分支同样处理）
                        config.migrate_order_default();
                        Ok((config, None))
                    }
                    None => {
                        // 整份 TOML 结构本身非法 → 回退默认并返回加载错误
                        tracing::warn!(
                            path = %path.display(),
                            "配置文件结构非法，无法按分区恢复，回退整份默认配置"
                        );
                        Ok((
                            AppConfig::default(),
                            Some(ConfigLoadError {
                                path: path.to_path_buf(),
                                kind: ConfigKind::Config,
                                message: format!("{}", e),
                            }),
                        ))
                    }
                }
            }
        }
    }

    /// 从文件加载壁纸库
    ///
    /// 文件不存在或解析失败时回退到空库。
    /// SEC-003：文件大小超过 1MB 上限时返回错误，防止 OOM 攻击。
    ///
    /// C01 修复：返回值改为 `(WallpaperLibrary, Option<ConfigLoadError>)`。解析失败时
    /// 仍回退到空库（保证应用可启动），但同时返回 [`ConfigLoadError`] 以便调用方
    /// 通过回调通知前端展示告警，避免用户无感知地丢失壁纸列表。
    pub(crate) fn load_library(
        path: &Path,
    ) -> Result<(WallpaperLibrary, Option<ConfigLoadError>), MirrorStarError> {
        // SEC-003 / C08：TOCTOU 安全的有界读取由 read_bounded_utf8_file 统一处理
        //（与 load_config 共用，单次 File::open + take(MAX+1) + read_to_end 消除竞态窗口）。
        let content = match read_bounded_utf8_file(path)? {
            None => return Ok((WallpaperLibrary::default(), None)),
            Some(c) => c,
        };

        match toml::from_str::<WallpaperLibrary>(&content) {
            Ok(mut lib) => {
                // v5.0 C-PERF-003: 加载后计算 normalized_path 派生字段，
                // 供 update_thumbnail 快速查找。
                // #[serde(skip)] 反序列化时用 Default::default() 填充为空字符串，此处覆盖。
                for entry in lib.wallpapers.iter_mut() {
                    entry.normalized_path = normalize_path_key(&entry.file_path);
                }
                Ok((lib, None))
            }
            Err(e) => {
                let msg = format!("{}", e);
                tracing::warn!(error = %e, path = %path.display(), "壁纸库解析失败，使用空库");
                Ok((
                    WallpaperLibrary::default(),
                    Some(ConfigLoadError {
                        path: path.to_path_buf(),
                        kind: ConfigKind::Library,
                        message: msg,
                    }),
                ))
            }
        }
    }

    /// 将应用配置写入文件
    ///
    /// 供 `hot_reload` 周期性保存任务直接调用（避免借用 `&self`）。
    pub(crate) fn save_config_to_file(
        config: &AppConfig,
        path: &Path,
    ) -> Result<(), MirrorStarError> {
        let content = toml::to_string_pretty(config)?;
        atomic_write(path, &content)
    }

    /// 将壁纸库写入文件
    pub(crate) fn save_library_to_file(
        library: &WallpaperLibrary,
        path: &Path,
    ) -> Result<(), MirrorStarError> {
        let content = toml::to_string_pretty(library)?;
        atomic_write(path, &content)
    }
}

impl Drop for ConfigManager {
    fn drop(&mut self) {
        // 先停止周期保存线程，避免 drop 后线程仍访问已释放资源（C-102）
        self.shutdown_periodic_save();
        // 兜底：确保 watcher 在 ConfigManager 析构时被停止，避免 watcher 线程
        // 在主结构析构后仍访问已释放的字段（如 config / wallpaper_library）。
        // `stop_watching` 定义在 hot_reload.rs，幂等可多次调用。
        self.stop_watching();
    }
}

/// 校验 `ids` 是否为 `current` 的完全重排（`reorder_pools` / `reorder_wallpapers` 共用）。
///
/// 判定规则：长度必须一致，且 `ids` 恰好覆盖 `current` 的 id 集合（集合相等，
/// 顺序不同算合法重排）。长度不同、缺失、多余均判定为非法。
fn is_complete_permutation(ids: &[String], current: &[String]) -> bool {
    if ids.len() != current.len() {
        return false;
    }
    let current_set: std::collections::HashSet<&str> = current.iter().map(|s| s.as_str()).collect();
    ids.iter().all(|id| current_set.contains(id.as_str()))
}

// ════════════════════════════════════════════════════════════════════════════
// 原子写入
// ════════════════════════════════════════════════════════════════════════════

/// 规范化文件路径以便比较（字符串级别，不接触文件系统）
///
/// 行为：统一转换为 lowercase 并将 `/` 替换为 `\`，避免 `C:\Users\img.jpg` 与
/// `c:/users/img.jpg` 因大小写或分隔符差异被判为不同路径。本函数是库内路径去重、
/// 壁纸路径匹配与拖放去重的唯一实现（config / wallpaper / UI 共用）。
///
/// # 与 `thumbnail.rs::normalize_path_for_compare` 的语义差异（Task 3.2）
///
/// 两者面向不同用途，**不可互换**：
/// - 本函数（库条目路径匹配）：始终小写（不区分平台）、分隔符统一为 `\`、不裁剪尾部；
/// - `normalize_path_for_compare`（开机首帧路径的父目录比较）：分隔符统一为 `/`、
///   裁剪末尾 `/`、仅 Windows 上忽略大小写。
///
/// # 安全策略
///
/// 本函数**不调用 `std::fs::canonicalize`**，不解析符号链接 / Junction Points / 相对路径，
/// 不存在 "canonicalize 失败回退到原始路径" 的不安全分支。路径安全校验（绝对路径 /
/// 路径遍历拒绝 / 符号链接解析）由调用方在更高层负责；本函数仅用于内部
/// `WallpaperEntry::file_path` 字段的去重匹配，输入来源是已通过上层校验的库内条目。
pub fn normalize_path_key(p: &str) -> String {
    p.to_lowercase().replace('/', "\\")
}

/// 包裹回调调用以隔离 panic（C-003 / T12）
///
/// `notify_config_error` 与 `reload_config_and_library` 共用此模式：用 `catch_unwind`
/// 包裹用户提供的回调，panic 被捕获并通过 `tracing::error!` 记录后吞没，不传播给
/// 调用方（watcher / 监视线程），保证线程存活以继续处理后续事件。
///
/// `context` 参数用于日志区分回调来源（如 `"on_config_error"` / `"config changed"`）。
/// `AssertUnwindSafe` 是必要的：闭包捕获的 `Arc<dyn Fn>` 与参数对象无法自动满足
/// `UnwindSafe` 约束，但回调只读共享状态，panic 不会破坏不变量。
pub(crate) fn invoke_callback_safe<F: FnOnce()>(callback: F, context: &str) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback));
    if let Err(payload) = result {
        tracing::error!(
            payload = ?payload,
            context,
            "回调 panic，已捕获并吞没以保持监视线程存活"
        );
    }
}

/// dirty 标志 check-and-clear + 失败回滚的统一辅助（C-101）
///
/// `flush` / `maybe_save_config` / `flush_library` / 周期性保存任务（config + library）
/// 共用此模式：原子地 `swap(false)` 接管落盘责任，保存失败时 `store(true)` 回滚 dirty，
/// 避免未落盘的修改被永久丢失。
///
/// - dirty 为 false → 立即返回 `Ok(())`，不调用 `save_fn`
/// - dirty 为 true → 调用 `save_fn`；成功返回 `Ok(())`，失败回滚 dirty 后传播错误
///
/// 使用 `Ordering::Relaxed`：dirty 标志本身只关心原子性而非顺序性（C-TD-012）。
pub(crate) fn save_with_dirty_rollback(
    dirty: &AtomicBool,
    save_fn: impl FnOnce() -> Result<(), MirrorStarError>,
) -> Result<(), MirrorStarError> {
    if !dirty.swap(false, Ordering::Relaxed) {
        return Ok(());
    }
    if let Err(e) = save_fn() {
        // IO 失败时回滚 dirty 标记，避免未落盘的修改被永久丢失（C-101）
        dirty.store(true, Ordering::Relaxed);
        return Err(e);
    }
    Ok(())
}

/// best-effort 分区恢复：从（整体反序列化失败的）TOML 文本中逐段解析配置。
///
/// 用于 [`ConfigManager::load_config`] 的解析失败分支：整份 `AppConfig` 反序列化
/// 失败时，改用 `toml::Value` 逐段解析——顶层 `arrangement` 标量 +
/// `audio` / `pause` / `video` / `gif` / `rotation` / `scaling` 各表；
/// 能解析的分区用解析值，解析失败的分区保留默认值，并 `tracing::warn!` 记录被回退
/// 的分区。仅当整份 TOML 结构本身非法（无法解析为 `toml::Value` 或非表结构）时返回
/// `None`，由调用方回退整份默认配置。
fn recover_config_from_value(content: &str) -> Option<AppConfig> {
    let doc = toml::from_str::<toml::Value>(content).ok()?;
    let table = doc.as_table()?;

    let mut config = AppConfig::default();
    let mut failed: Vec<&'static str> = Vec::new();

    // 顶层 arrangement 标量
    if let Some(value) = table.get("arrangement") {
        match value.clone().try_into::<Arrangement>() {
            Ok(arrangement) => config.arrangement = arrangement,
            Err(e) => {
                tracing::warn!(error = %e, "配置分区恢复：顶层 arrangement 解析失败，回退默认");
                failed.push("arrangement");
            }
        }
    }

    recover_section(table, "audio", &mut config.audio, &mut failed);
    recover_section(table, "pause", &mut config.pause, &mut failed);
    recover_section(table, "video", &mut config.video, &mut failed);
    recover_section(table, "gif", &mut config.gif, &mut failed);
    recover_section(table, "rotation", &mut config.rotation, &mut failed);
    recover_section(table, "scaling", &mut config.scaling, &mut failed);

    if !failed.is_empty() {
        tracing::warn!(sections = ?failed, "配置分区恢复：以上分区解析失败已回退默认值");
    }
    Some(config)
}

/// [`recover_config_from_value`] 的分区解析辅助：解析 `table[key]` 到 `target`，
/// 失败时保留 `target` 默认值并把分区名记入 `failed`。
fn recover_section<T>(
    table: &toml::Table,
    key: &'static str,
    target: &mut T,
    failed: &mut Vec<&'static str>,
) where
    T: serde::de::DeserializeOwned,
{
    let Some(value) = table.get(key) else {
        return;
    };
    match value.clone().try_into::<T>() {
        Ok(parsed) => *target = parsed,
        Err(e) => {
            tracing::warn!(section = key, error = %e, "配置分区恢复：分区解析失败，回退该分区默认值");
            failed.push(key);
        }
    }
}

/// 读取文件内容为 UTF-8 字符串，带大小上限（SEC-003 / C08：消除 TOCTOU 窗口）
///
/// `load_config` 与 `load_library` 共用的有界读取辅助。原实现先用 `metadata()`
/// 检查大小再 `read_to_string`，两次调用之间文件可能被替换为更大的内容（TOCTOU
/// 攻击窗口）。现改为单次 `File::open` + `read_to_end` + `.take(MAX_SIZE + 1)`
/// 限制读取字节数，消除 OOM 风险：
/// - 文件不存在 → 返回 `Ok(None)`，由调用方回退到默认配置（不视为错误）
/// - 读取字节数 > `MAX_CONFIG_FILE_SIZE` → 返回 `Err(ConfigParse)`（读取被截断不会 OOM）
/// - 非 UTF-8 → 返回 `Err(Io(InvalidData))`（与原 `read_to_string` 行为一致）
/// - 其他 IO 错误 → 传播
fn read_bounded_utf8_file(path: &Path) -> Result<Option<String>, MirrorStarError> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        // 文件不存在时返回 None，由调用方回退到默认配置
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    use std::io::Read;
    let mut buf = Vec::new();
    // .take(MAX_CONFIG_FILE_SIZE + 1) 限制最多读取上限 + 1 字节，消除 OOM 风险；
    // 若实际读取字节数 > MAX_CONFIG_FILE_SIZE，则文件超过上限。
    file.take(MAX_CONFIG_FILE_SIZE + 1).read_to_end(&mut buf)?;
    if buf.len() > MAX_CONFIG_FILE_SIZE as usize {
        return Err(MirrorStarError::ConfigParse(format!(
            "文件超过 {} 字节上限（读取 {} 字节）",
            MAX_CONFIG_FILE_SIZE,
            buf.len()
        )));
    }

    // 转为字符串：非 UTF-8 文件视为 IO InvalidData 错误（与原 read_to_string 行为一致）
    let content = String::from_utf8(buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(content))
}

/// 原子写入文件
///
/// 使用独立锁文件（`<path>.lock`）串行化并发写入，再通过临时文件 + rename 实现原子替换。
/// 锁文件与目标文件分离，避免 Windows 上对打开文件的 rename 冲突。
/// `unlock()` 来自 fs2 crate 的 `FileExt` trait，clippy 的 `incompatible_msrv` lint
/// 误将其当作 std API（std 自 1.89.0 起才有 `FileExt::unlock`），但本项目 MSRV 为 1.80，
/// 且此处使用的是 fs2 的实现，故抑制该 lint。
///
/// 锁文件复用：使用 `OpenOptions::new().create(true).truncate(false)` 打开既有的
/// `<path>.lock` 文件（不存在则创建，存在则不截断复用）。锁文件在首次创建后保留在
/// 数据目录中，后续写入复用同一文件，不会累积。文件锁通过 fs2 的 `lock_exclusive`
/// / `unlock` 串行化并发写入，进程退出后锁自动释放。
///
/// # 历史
///
/// - v41-C-002：用 `File::create + write_all + sync_all` 替代 `std::fs::write`，
///   在 rename 前显式 sync_all 确保数据刷盘，避免异常退出时缓冲区未刷盘丢数据。
/// - v41-C-001：写入失败时显式清理可能的部分写入 `.tmp` 文件。
/// - C07：rename 失败时清理残留的临时文件，避免数据目录累积 `.tmp` 文件。
///
/// `playback.rs` 的 `PlaybackStore::save` 复用本实现（不再各自维护重复逻辑）。
#[allow(clippy::incompatible_msrv)]
pub(crate) fn atomic_write(path: &Path, content: &str) -> Result<(), MirrorStarError> {
    let lock_path = path.with_extension("lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock_file.lock_exclusive()?;

    let temp_path = path.with_extension("tmp");
    let result = (|| -> Result<(), MirrorStarError> {
        // 先写临时文件 → sync_all → rename（任一步失败均清理 .tmp）
        use std::io::Write;
        let write_result = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&temp_path)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            // 显式 drop file 句柄，确保 Windows 上 rename 前文件不被占用
            //（Windows 文件锁机制要求关闭句柄后才能 rename）。
            drop(file);
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&temp_path);
            return Err(e.into());
        }
        if let Err(e) = std::fs::rename(&temp_path, path) {
            let _ = std::fs::remove_file(&temp_path);
            return Err(e.into());
        }
        Ok(())
    })();

    if let Err(e) = lock_file.unlock() {
        tracing::warn!(error = %e, "释放文件锁失败");
    }
    result
}

// ════════════════════════════════════════════════════════════════════════════
// 测试
// ════════════════════════════════════════════════════════════════════════════

/// 跨模块共享的测试辅助（C-TD-011）
///
/// `manager.rs` 与 `hot_reload.rs` 的测试模块共用此辅助构造临时 ConfigManager，
/// 避免两份实现各自维护。统一采用 `ConfigManager::new_in_dir` 路径，与生产构造
/// 保持一致（直接结构体构造会绕过 `new_in_dir` 的默认加载逻辑，难以发现构造路径
/// 回归）。临时目录以纳秒时间戳命名，避免并发测试冲突。
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// 构造使用临时目录的 ConfigManager（避免污染用户数据目录）
    pub(crate) fn make_temp_config_manager() -> ConfigManager {
        let dir = std::env::temp_dir().join(format!(
            "mirrorstar_cm_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        ConfigManager::new_in_dir(dir).expect("构造 ConfigManager 失败")
    }
}

#[cfg(test)]
mod tests;
