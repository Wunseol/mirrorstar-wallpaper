//! 壁纸轮换调度器运行时（src-tauri 侧，设计 §5 / §6 / §13 / §16）。
//!
//! 职责边界（DR-1）：调度器是"换壁纸动作"的唯一决策者（WHEN / WHICH / HOW），
//! 渲染执行完全下放给 `WallpaperEngine`（原子交换或回退）。纯决策逻辑（采样 /
//! boot 解析 / playback 持久化）在 `mirrorstar_core::scheduler` 与
//! `mirrorstar_core::config::playback`，本模块只负责把决策串联成单个后台任务。
//!
//! ## 结构
//!
//! - [`SchedulerHandle`]：进程级共享句柄，暴露给命令层 / 托盘 / setup。持有
//!   - `playback`（权威单元播放状态，命令层与调度器共享）；
//!   - `manual_tx`（手动"下一张"请求通道）；
//!   - `wake`（通知调度器重算 deadline / 处理 config / 暂停 / 编排变化）。
//!   - `config_manager` / `engine` / `desktop` 引用。
//! - `run_loop`：单个 tokio 任务，负责启动对账 → 开机解析一次 → 主循环。
//!
//! ## 主循环
//!
//! 每次醒来后重新读取 `AppConfig` 并刷新镜像、对齐单元（编排 / 显示器变化）、
//! 计算下一次定时 deadline，然后 `select!` 等待：
//! - 定时到点 → 对每个参与单元执行轮换（已因非暂停进入此分支）；
//! - 通知（config / 暂停 / 池成员 / 编排变化）→ 失效重建采样器（DR-23）+ 重算 deadline；
//! - 手动下一张 → 对目标单元执行一次换图（不受暂停限制，DR-9 / DR-20）。
//!
//! ## 暂停抑制（DR-9 / 设计 §10 Layer 2）
//!
//! `pause_reasons` 非空时抑制**定时**轮换触发（换图动作暂停）；手动下一张不受限。
//! 位图清空后重算 deadline（不补时，DR-38）——本实现通过每次醒来重读暂停位图与
//! 重算 deadline 达成"无漂移、不补时"；托盘暂停切换经 `wake` 立即唤醒，全屏 /
//! 电池暂停期间定时到点自动抑制、下一次到点再判断（幂等，避免过度唤醒）。
//!
//! ## 应用路径（DR-33 原子交换）
//!
//! `apply_to_display` 不再自带编排，而是委托共享模块
//! [`crate::wallpaper_switch::switch_wallpaper`]（手动「设为壁纸」与轮播共用）：
//! 目标为 WorkerW 动画类壁纸时走原子交换（旧壁纸保持占位到新壁纸首帧就绪），
//! Native / Web / 纯净模式 / 无旧窗时自动回退既有先关后设路径。per-display
//! guard、同目标短路与 Busy 语义均由共享编排统一处理。失败保持旧壁纸、游标已
//! 推进跳过（DR-19）。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mirrorstar_core::config::{DisplayInfo, PlaybackState, PlaybackStore, Unit};
use mirrorstar_core::layout::{self, LayoutMonitor, LayoutPlane};
use mirrorstar_core::scheduler::{
    filter_candidates, invalidate_sampler, resolve_boot, sample_next, BootDecision, PoolEntry,
    SamplerState,
};
use mirrorstar_core::{
    AppConfig, Arrangement, ConfigManager, DesktopIntegrator, MirrorStarError, ScalingMode,
    WallpaperEngine, WallpaperSource, WallpaperType,
};
use tauri::Emitter;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::Notify;

/// `wallpaper-rotated` 事件负载（DR-30）。
#[derive(serde::Serialize, Clone)]
pub struct RotatedPayload {
    pub key: String,
    pub wallpaper_id: String,
}

/// 调度器共享句柄（命令层 / 托盘 / setup 与调度器任务之间通信的唯一入口）。
pub struct SchedulerHandle {
    /// 权威单元播放状态（`Unit` 即采样器状态；命令层与调度器经 `Mutex` 共享）。
    pub playback: Arc<Mutex<PlaybackState>>,
    /// 播放状态持久化 store（`playback.toml`，独立于 config 热重载，DR-15）。
    pub store: PlaybackStore,
    /// 手动"下一张"请求通道（`Option<String>` = 目标单元 key，`None` = 主/唯一单元）。
    pub manual_tx: UnboundedSender<Option<String>>,
    /// 活跃池切换后的"立即换图"请求通道（`String` = 目标单元 key）。
    ///
    /// 与 `manual_tx` 分开：切池要求「按新池立即生效」，而池内仅 1 张时
    /// `sample_next` 会返回 `None`（池 <2 不参与轮换），无法复用"下一张"路径。
    /// 通道有缓冲，避免 `Notify` 在主循环忙碌时丢失请求。
    pub pool_apply_tx: UnboundedSender<String>,
    /// 唤醒信号：config / 暂停 / 池成员 / 编排变化 → `notify_waiters()`。
    pub wake: Arc<Notify>,

    config_manager: Arc<ConfigManager>,
    engine: Arc<tokio::sync::Mutex<WallpaperEngine>>,
    desktop: Arc<Mutex<DesktopIntegrator>>,
    /// 手动请求接收端，由 `start()` 取出交给主循环任务。
    manual_rx: Mutex<Option<UnboundedReceiver<Option<String>>>>,
    /// 活跃池"立即换图"接收端，由 `start()` 取出交给主循环任务。
    pool_apply_rx: Mutex<Option<UnboundedReceiver<String>>>,
}

impl SchedulerHandle {
    /// 构造调度器句柄；加载 `playback.toml`（损坏 / 旧版回退默认，DR-32）。
    pub fn new(
        config_manager: Arc<ConfigManager>,
        engine: Arc<tokio::sync::Mutex<WallpaperEngine>>,
        desktop: Arc<Mutex<DesktopIntegrator>>,
    ) -> Arc<Self> {
        let store = PlaybackStore::new();
        let playback = Arc::new(Mutex::new(store.load()));
        let (manual_tx, manual_rx) = mpsc::unbounded_channel();
        let (pool_apply_tx, pool_apply_rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            playback,
            store,
            manual_tx,
            pool_apply_tx,
            wake: Arc::new(Notify::new()),
            config_manager,
            engine,
            desktop,
            manual_rx: Mutex::new(Some(manual_rx)),
            pool_apply_rx: Mutex::new(Some(pool_apply_rx)),
        })
    }

    /// 启动调度器主循环（单个后台 tokio 任务）。仅可调用一次。
    ///
    /// 启动顺序（设计 §16）：读 config / playback → 启动对账（DR-34）→ 对齐单元 →
    /// `resolve_boot()` 一次 apply → 进入主循环并订阅 `wake` / 手动通道。
    pub fn start(self: &Arc<Self>, app: tauri::AppHandle) {
        let handle = self.clone();
        tauri::async_runtime::spawn(async move {
            // 手动通道接收端（创建句柄时生成，取一次）。
            let manual_rx = match handle.manual_rx.lock().map(|mut r| r.take()) {
                Ok(Some(rx)) => rx,
                _ => {
                    tracing::error!("调度器：手动通道接收端已被取走或锁中毒，跳过主循环");
                    return;
                }
            };
            let pool_apply_rx = match handle.pool_apply_rx.lock().map(|mut r| r.take()) {
                Ok(Some(rx)) => rx,
                _ => {
                    tracing::error!("调度器：活跃池通道接收端已被取走或锁中毒，跳过主循环");
                    return;
                }
            };
            run_loop(handle, app, manual_rx, pool_apply_rx).await;
        });
    }

    // ── 命令层触发的单元状态变更（set_active_pool / set_rotation_enabled） ─────

    /// 设置单元生效池（DR-35）。`pool_id = None` → 回退隐式"全部"池。
    /// 命令层已校验 key 合法（孤儿单元拒绝）；此处仅校验池存在。
    ///
    /// 写后立即落盘 + 请求主循环「按新池立即换图」+ `wake` 唤醒重算 deadline /
    /// 失效重建采样器（DR-23）。立即换图走独立通道而非 `Notify`：主循环忙碌时
    /// `notify_waiters` 会丢失唤醒，通道有缓冲可保证请求最终被处理。
    pub fn set_unit_active_pool(
        &self,
        key: &str,
        pool_id: Option<String>,
    ) -> Result<(), MirrorStarError> {
        if let Some(pid) = &pool_id {
            if self.config_manager.get_pool(pid).is_none() {
                return Err(MirrorStarError::InvalidArgument {
                    reason: format!("池不存在: {pid}"),
                });
            }
        }
        {
            let mut play = self.playback.lock().unwrap_or_else(|e| e.into_inner());
            let unit = play.ensure_unit(key.to_string());
            unit.active_pool = pool_id;
            // 切池即失效本单元采样器（DR-23）：旧池的游标 / 洗牌袋对本池无意义。
            // 立即清理可避免「等待下一轮 wake 才重置」期间的跨池残留采样。
            let mut sampler = SamplerState {
                order_cursor: unit.order_cursor.clone(),
                bag_remaining: unit.bag_remaining.clone(),
            };
            invalidate_sampler(&mut sampler, unit.current_wallpaper_id.as_deref());
            unit.order_cursor = sampler.order_cursor;
            unit.bag_remaining = sampler.bag_remaining;
        }
        self.flush_playback();
        let _ = self.pool_apply_tx.send(key.to_string());
        self.wake.notify_waiters();
        Ok(())
    }

    /// 设置单元是否参与轮换。写后立即落盘 + `wake` 唤醒调度器重算 deadline。
    pub fn set_unit_enabled(&self, key: &str, enabled: bool) {
        {
            let mut play = self.playback.lock().unwrap_or_else(|e| e.into_inner());
            let unit = play.ensure_unit(key.to_string());
            unit.enabled = enabled;
        }
        self.flush_playback();
        self.wake.notify_waiters();
    }

    /// 手动「设为壁纸」成功后同步单元状态（DR-5 锚点 / DR-23 失效重建）。
    ///
    /// 手动设壁纸只经渲染引擎、不经过调度器采样；若不回写单元状态，「下一张」会从
    /// 陈旧游标推进，与用户实际看到的壁纸脱节（游标缺失时更会回到池中第一张）。
    /// 此方法把该单元：
    /// - `current_wallpaper_id` 置为该壁纸；
    /// - 采样游标锚定到该壁纸并清空洗牌袋（与 [`invalidate_sampler`] 在
    ///   `current_id = Some(wallpaper_id)` 下的语义一致，DR-23）。
    ///
    /// 不写历史栈——保持既有「上一张」语义不变；写后立即落盘。
    pub fn note_manual_set(&self, key: &str, wallpaper_id: &str) {
        {
            let mut play = self.playback.lock().unwrap_or_else(|e| e.into_inner());
            apply_manual_anchor(&mut play, key, wallpaper_id);
        }
        self.flush_playback();
    }

    // ── 上一张（prev_wallpaper，边界表 1/3/4/5/6/7/8/9/10/11/12） ─────────

    /// 回退上一张：pop 历史栈顶经 [`apply_wallpaper_to_unit`] 应用；栈空返回 None。
    ///
    /// 边界：prev 消费即 pop 不放回（3/10）；只读历史栈、与采样算法无关（4）；
    /// 不受暂停限制（5/6）；按单元隔离（7）；目标已删除 / apply 真失败则继续 pop 下一个
    /// （8/9）；prev 目标即当前视为无效回退继续找更早（12）。成功后 emit
    /// `wallpaper-rotated` 并落盘 `playback.toml`（暂停态下播放器维持暂停，DR-20）。
    /// 显示器被并发换图占用（Busy，瞬时态）时恢复入栈返回 None，不吞历史条目。
    ///
    /// 循环主体提取为 [`pop_history_until_applied`]（apply 步骤注入闭包），单测
    /// 用假 apply 覆盖边界 1/3/8/9——无需构造 Tauri App。历史依据：测试中构造
    /// 真实 Wry App（或 tauri::test::mock_app）会单态化 Builder::build 海量代码，
    /// 触发 rustc 1.98 LLVM 优化 ICE（write.rs:847）且产物加载即崩 0xc0000139。
    pub async fn prev_wallpaper(&self, key: &str, app: &tauri::AppHandle) -> Option<String> {
        // 布局平面与调度器主循环一致：配置编排 + 真实显示器枚举 → layout::plan。
        let plane = {
            let arrangement = self.config_manager.get_config().arrangement;
            let displays = {
                let desktop = self.desktop.lock().unwrap_or_else(|e| e.into_inner());
                desktop.enumerate_displays()
            };
            let monitors: Vec<LayoutMonitor> = displays.iter().map(LayoutMonitor::from).collect();
            layout::plan(arrangement, &monitors)
        };

        let target = pop_history_until_applied(&self.playback, key, |t| {
            // 闭包内先取 plane 的引用再移入 async 块（FnMut 需可重复调用，
            // 不能把非 Copy 的 LayoutPlane 直接移入）。
            let plane = &plane;
            async move {
                apply_wallpaper_to_unit(
                    self, plane, key, &t, /* record_history = */ false, app,
                )
                .await
            }
        })
        .await?;
        emit_rotated(app, key, &target);
        self.flush_playback();
        Some(target)
    }

    // ── playback 防抖落盘（DR-29 简化：轮换/开机低频，直接原子写，PS1） ────────

    pub(crate) fn flush_playback(&self) {
        let state = match self.playback.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let Err(e) = self.store.save(&state) {
            tracing::warn!(error = %e, "playback.toml 保存失败，内存态继续运行（PS1）");
        }
    }
}

/// 回退循环主体：从单元历史栈 pop 栈顶，经 `apply`（返回 [`UnitApplyResult::Applied`]
/// 表示应用成功）决定是否返回；栈空返回 None（边界 1/3/8/9：栈空→None；
/// 消费即 pop 不放回；apply 失败 / 目标已删除 → 继续 pop 下一个可用历史）。
///
/// 边界 8/9/12 的"失败继续 pop"只针对真失败（`Failed`：目标已删除 / 换图失败 /
/// 同目标短路）；`Busy`（显示器被并发换图占用，瞬时态）不吞历史——把条目恢复入栈并
/// 返回 None，用户稍后重试仍可命中该条目，避免并发窗口内有效历史被永久消耗。
///
/// `apply` 注入闭包而非硬编码 [`apply_wallpaper_to_unit`]，单测可注入假 apply
/// 覆盖边界语义，无需构造 Tauri App——测试中构造 App 会单态化 Builder::build
/// 海量代码，触发 rustc 1.98 LLVM 优化 ICE 且产物加载即崩（0xc0000139 排查结论）。
async fn pop_history_until_applied<F, Fut>(
    playback: &Arc<Mutex<PlaybackState>>,
    key: &str,
    mut apply: F,
) -> Option<String>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = UnitApplyResult>,
{
    loop {
        let target = {
            let mut play = playback.lock().unwrap_or_else(|e| e.into_inner());
            let unit = play.ensure_unit(key.to_string());
            match unit.history.pop() {
                Some(t) => t,
                None => return None,
            }
        };
        match apply(target.clone()).await {
            UnitApplyResult::Applied => return Some(target),
            // 真失败（目标已删除 / 换图失败 / 同目标短路）：继续找更早历史（边界 8/9/12）
            UnitApplyResult::Failed => continue,
            // 显示器正忙（并发换图占用，瞬时态）：恢复入栈不吞条目，本次返回无上一张，
            // 稍后重试可再次弹出该条目（防 Busy 吞历史）。
            UnitApplyResult::Busy => {
                let mut play = playback.lock().unwrap_or_else(|e| e.into_inner());
                play.ensure_unit(key.to_string()).push_history(&target);
                tracing::info!(
                    key,
                    wallpaper_id = %target,
                    "prev 目标显示器正忙，恢复入栈待重试（不吞历史）"
                );
                return None;
            }
        }
    }
}

/// 无副作用地批量置位布局单元的 `enabled`（供测试复用；生产路径不再使用——单元默认
/// 全开，用户按需经 `SchedulerHandle::set_unit_enabled` 单独开关是唯一控制通道）。
/// 单元不存在则经 `ensure_unit` 新建后启用；不落盘、不唤醒。
#[cfg(test)]
fn set_layout_units_enabled(play: &mut PlaybackState, keys: &[String]) {
    for key in keys {
        play.ensure_unit(key.clone()).enabled = true;
    }
}

/// 手动「设为壁纸」成功后同步单元状态的纯逻辑（供 [`SchedulerHandle::note_manual_set`]
/// 调用，可独立单测——无需构造 Tauri App / [`SchedulerHandle`]）。
///
/// 把 `key` 单元的当前壁纸置为 `wallpaper_id`，并清空洗牌袋、把顺序游标锚定到该壁纸
/// （与 [`invalidate_sampler`] 在 `current_id = Some(wallpaper_id)` 下的语义一致，DR-23）。
/// 不改动历史栈——保持既有「上一张」语义不变（DR-5 锚点）。
fn apply_manual_anchor(play: &mut PlaybackState, key: &str, wallpaper_id: &str) {
    let unit = play.ensure_unit(key.to_string());
    unit.current_wallpaper_id = Some(wallpaper_id.to_string());
    let mut sampler = SamplerState {
        order_cursor: unit.order_cursor.clone(),
        bag_remaining: unit.bag_remaining.clone(),
    };
    invalidate_sampler(&mut sampler, Some(wallpaper_id));
    unit.order_cursor = sampler.order_cursor;
    unit.bag_remaining = sampler.bag_remaining;
}

// ── 布局：消费 mirrorstar_core::layout 的 LayoutPlane（多屏排列布局域）────────
//
// 单元划分 / 窗口矩形 / 主显示器等布局规则统一由 `layout::plan` 计算（纯函数、可
// 单测），调度器仅消费其结果，不再自行实现"编排 → 单元"映射（DR-2 布局域收敛）。

// ── 候选 / 采样辅助（纯决策，复用 mirrorstar_core::scheduler）────────────────

/// 由生效池解析候选 `PoolEntry`：显式池按 `member_ids` 顺序、隐式"全部"池按壁纸库顺序
///（顺序均用于 Sequential 采样，DR-5）。已删除 / 缺文件者交由 `filter_candidates` 剔除。
fn build_pool_entries(cm: &ConfigManager, active_pool: Option<&str>) -> Vec<PoolEntry> {
    match active_pool {
        Some(pid) => {
            let by_id: HashMap<String, mirrorstar_core::config::WallpaperEntry> = cm
                .get_wallpapers()
                .into_iter()
                .map(|e| (e.id.clone(), e))
                .collect();
            cm.get_pool(pid)
                .into_iter()
                .flat_map(|p| p.member_ids)
                .filter_map(|id| {
                    by_id.get(&id).map(|e| PoolEntry {
                        id: e.id.clone(),
                        ty: e.wallpaper_type,
                        path: e.file_path.clone(),
                    })
                })
                .collect()
        }
        None => cm
            .get_wallpapers()
            .into_iter()
            .map(|e| PoolEntry {
                id: e.id,
                ty: e.wallpaper_type,
                path: e.file_path,
            })
            .collect(),
    }
}

/// 过滤后候选数（Web 剔除 + 文件缺失剔除，DR-18）；用于 boot 决策的池 ≥1 / ≥2 判断。
fn pool_count(cm: &ConfigManager, active_pool: Option<&str>) -> usize {
    filter_candidates(build_pool_entries(cm, active_pool).iter().collect()).len()
}

// ── 主循环 ──────────────────────────────────────────────────────────────────

async fn run_loop(
    handle: Arc<SchedulerHandle>,
    app: tauri::AppHandle,
    mut manual_rx: UnboundedReceiver<Option<String>>,
    mut pool_apply_rx: UnboundedReceiver<String>,
) {
    // 启动阶段：读配置 + 对账 + 对齐单元 + 开机解析一次（设计 §16）。
    let cfg = handle.config_manager.get_config();
    let mut layout = LayoutPlane::default();
    reconcile_and_align(&handle, cfg.arrangement, &mut layout);
    invalidate_all_samplers(&handle, &layout);
    // 引擎构造默认 per_monitor；boot / 轮换会快照 renderer_config 读引擎内部
    // arrangement，此处先同步顶层配置，避免 Span / AllSame 几何错位（P0-2）。
    handle.engine.lock().await.set_arrangement(cfg.arrangement);
    // 启动期先把上次主屏视频壁纸的首帧写为系统静态壁纸（Task 4），避免启动桌面空窗。
    // 内部所有失败路径仅记日志，不阻塞后续 apply_boot。
    apply_startup_boot_frame(&handle, &layout).await;
    // 记录已生效的排列：主循环据此检测排列变更并按新布局即时重建。
    let mut applied_arrangement = cfg.arrangement;
    apply_boot(&handle, &layout, &app).await;
    // v17 启动关键路径埋点：boot 壁纸已应用（首个 apply 完成）
    mirrorstar_core::perf::mark_boot_stage("boot_wallpaper_applied");
    handle.flush_playback();

    let mut next_rotation: Option<Instant> = None;

    // 显示器热插拔检测：以启动时枚举结果初始化"已知集合"，避免首个 tick
    // 误报为变化；此后每 3 秒轮询一次（Windows 侧消息窗口为 message-only 窗口，收不到
    // WM_DISPLAYCHANGE 广播，故用轮询）。错过 tick 直接跳过，不补跑。
    let mut known_display_ids: Vec<String> = display_ids(&enumerate_displays(&handle));
    let mut display_check = tokio::time::interval(Duration::from_secs(3));
    display_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // 每次醒来重读配置（热重载 / config 命令 / watcher 均落在此处生效）。
        let cfg = handle.config_manager.get_config();
        // 多屏排列变更即时生效：同步引擎排列 → 对齐布局 → 立即按新布局
        // 重建渲染器（关闭不再属于新布局的渲染器，并按各单元当前壁纸重新应用；不重新
        // 采样，不改变用户当前壁纸）。排列未变化时不触发任何重建，避免无谓重建/闪屏。
        let arr_changed = arrangement_changed(applied_arrangement, cfg.arrangement);
        if arr_changed {
            applied_arrangement = cfg.arrangement;
            handle.engine.lock().await.set_arrangement(cfg.arrangement);
        }
        if reconcile_and_align(&handle, cfg.arrangement, &mut layout) {
            handle.flush_playback();
        }
        if arr_changed {
            rebuild_for_layout(&handle, &layout, &app).await;
            // 布局/单元迁移已完成：通知 UI 重新拉取单元状态，避免继续显示迁移前快照。
            if let Err(e) = app.emit("units-changed", ()) {
                tracing::warn!(
                    error = %e,
                    "推送 units-changed 事件失败（UI 侧单元状态可能滞后）"
                );
            }
        }

        // 暂停抑制（Layer 2，DR-9）：pause_reasons 非空 → 不安排定时轮换。
        // 纯净壁纸模式期间同样不安排定时轮换（DR-9 同效），模式退出后由 wake 重算 deadline。
        // 纯模式判断无需 engine 锁，`||` 短路时跳过加锁。
        let suppressed = mirrorstar_core::pure_mode::is_active() || {
            let engine = handle.engine.lock().await;
            !engine.pause_reasons_snapshot().is_empty()
        };

        let can_time = cfg.rotation.enabled && !suppressed && has_rotatable_unit(&handle, &layout);

        let desired: Option<Instant> = if can_time {
            match next_rotation {
                // 保留已定案且尚未到期的 timer（sleep_until 无漂移）。
                Some(t) if t > Instant::now() => Some(t),
                _ => {
                    let t = Instant::now() + rotation_interval(&cfg);
                    next_rotation = Some(t);
                    Some(t)
                }
            }
        } else {
            next_rotation = None;
            None
        };

        let wake = handle.wake.clone();
        let notified = wake.notified();
        tokio::pin!(notified);
        let manual_fut = manual_rx.recv();
        tokio::pin!(manual_fut);
        let pool_apply_fut = pool_apply_rx.recv();
        tokio::pin!(pool_apply_fut);

        let mut sleep: Pin<Box<dyn Future<Output = ()> + Send>> = match desired {
            Some(t) => {
                let delay = t.saturating_duration_since(Instant::now());
                Box::pin(tokio::time::sleep(delay))
            }
            None => Box::pin(std::future::pending()),
        };

        enum Why {
            Timed,
            Wake,
            Manual(Option<Option<String>>),
            PoolApply(Option<String>),
            DisplayCheck,
        }

        let why = tokio::select! {
            _ = &mut sleep => Why::Timed,
            _ = &mut notified => Why::Wake,
            m = &mut manual_fut => Why::Manual(m),
            k = &mut pool_apply_fut => Why::PoolApply(k),
            _ = display_check.tick() => Why::DisplayCheck,
        };

        match why {
            Why::Timed => {
                // B3 / DR-38（3.2）：到点执行前重读暂停位图。若在此期间被暂停
                // （全屏 / 电池 / 托盘），跳过本轮（幂等），回到循环顶部重算 deadline
                // 并等待下次唤醒，避免暂停期误换图。
                // 纯净壁纸模式期间同样不触达定时轮换（DR-9 同效），模式退出后由 wake 重算 deadline。
                // 纯模式判断无需 engine 锁，`||` 短路时跳过加锁。
                let suppressed_now = mirrorstar_core::pure_mode::is_active() || {
                    let engine = handle.engine.lock().await;
                    !engine.pause_reasons_snapshot().is_empty()
                };
                if suppressed_now {
                    next_rotation = None;
                } else {
                    let interval = rotation_interval(&handle.config_manager.get_config());
                    next_rotation = Some(Instant::now() + interval);
                    rotate_all(&handle, &layout, &app).await;
                    handle.flush_playback();
                }
            }
            Why::Wake => {
                // config / 暂停 / 池成员 / 编排变化：整体失效重建（DR-23）+ 重算 deadline。
                invalidate_all_samplers(&handle, &layout);
                next_rotation = None;
            }
            Why::DisplayCheck => {
                // 显示器热插拔：仅当 id 集合真正变化时推送新列表并即时生效
                //（与排列变更一致）；集合未变化不做任何副作用，避免误触发重建 / 闪屏。
                let displays = enumerate_displays(&handle);
                let current_ids = display_ids(&displays);
                if display_set_changed(&known_display_ids, &current_ids) {
                    known_display_ids = current_ids;
                    // 拓扑变化：先失效 DesktopIntegrator 的 5s 显示器缓存，确保随后
                    // reconcile/重建/嵌入使用最新显示器列表而非旧缓存。
                    {
                        let mut desktop = handle.desktop.lock().unwrap_or_else(|e| e.into_inner());
                        desktop.invalidate_display_cache();
                    }
                    // 热插拔发生在 `tokio::select!` 等待期，循环顶部的 reconcile 用的是
                    // 旧显示器集 → 此处 layout 已过期。重建前必须按新显示器集重新对账，
                    // 否则 `rebuild_for_layout` 无法关闭已拔出显示器的渲染器（残留 / 可能
                    // 回写），且下一轮顶部虽修正 layout 也不会再重建（无自愈）。
                    if reconcile_and_align(&handle, cfg.arrangement, &mut layout) {
                        handle.flush_playback();
                    }
                    // 按新布局即时重建（关闭已拔出显示器的渲染器，并按各单元当前壁纸重新应用）。
                    if let Err(e) = app.emit("displays-changed", &displays) {
                        tracing::warn!(
                            error = %e,
                            "推送 displays-changed 事件失败（UI 侧显示器列表可能滞后）"
                        );
                    }
                    invalidate_all_samplers(&handle, &layout);
                    next_rotation = None;
                    rebuild_for_layout(&handle, &layout, &app).await;
                    handle.flush_playback();
                }
            }
            Why::Manual(m) => {
                match m {
                    None => {
                        // 通道关闭（handle 全部 drop = 应用退出中）。
                        tracing::info!("手动'下一张'通道关闭，调度器主循环退出");
                        break;
                    }
                    Some(key) => {
                        // 纯壁纸模式门控（A4）：手动"下一张"虽不受**暂停**抑制
                        //（DR-20/DR-28 语义），但纯净壁纸模式下必须抑制——轮换会
                        // terminate 被摘出的渲染器并换槽（commit_atomic_swap 校验的是
                        // 新窗父窗口，拦不下该场景），导致置顶失效、退出时回嵌悬空。
                        // 模式内画面与置顶状态不可被壁纸变更破坏。
                        if mirrorstar_core::pure_mode::is_active() {
                            tracing::info!(
                                key = ?key,
                                "纯净壁纸模式运行中，跳过手动『下一张壁纸』（模式内画面与置顶状态保持）"
                            );
                        } else {
                            let target = resolve_target_key(&layout, key);
                            if let Some(k) = target {
                                sample_and_apply_unit(&handle, &layout, &k, &app).await;
                            }
                        }
                        handle.flush_playback();
                    }
                }
            }
            Why::PoolApply(key) => {
                // 通道关闭（handle 全部 drop = 应用退出中）。
                let Some(key) = key else {
                    tracing::info!("活跃池通道关闭，调度器主循环退出");
                    break;
                };
                // N3：切换活跃池后立即按新池换一张，让设置在界面上即时可见。
                // 与手动"下一张"同门控：暂停不抑制，纯净壁纸模式内跳过
                //（模式内画面与置顶状态不可被壁纸变更破坏）。
                if mirrorstar_core::pure_mode::is_active() {
                    tracing::info!(
                        key = %key,
                        "纯净壁纸模式运行中，跳过活跃池切换的立即换图"
                    );
                } else if let Some(k) = resolve_target_key(&layout, Some(key)) {
                    apply_unit_pool_now(&handle, &layout, &k, &app).await;
                }
                handle.flush_playback();
            }
        }
    }
}

fn rotation_interval(cfg: &AppConfig) -> Duration {
    Duration::from_secs(u64::from(cfg.rotation.interval_minutes.max(1)) * 60)
}

// ── 启动对账（DR-34）与单元对齐 ─────────────────────────────────────────────

/// DR-22：计算编排切换时"来源单元 → 目标单元"的迁移对列表（纯函数，供单测）。
///
/// - `AllSame/Span → PerMonitor`：`all` 分发到**所有** live 显示器单元（DR-22
///   "从 all 分发到各屏，游标/袋重建"）；
/// - `PerMonitor → AllSame/Span`：主屏单元 → `all`（主屏无 current 时由
///   [`choose_merge_source`] 在调用侧回退到首个有壁纸的屏）；
/// - `PerMonitor → PerMonitor`：主屏变化时 old primary → new primary；
/// - 其余：无迁移。
fn resolve_migrations(
    prev_arrangement: Arrangement,
    arrangement: Arrangement,
    prev_primary: Option<&str>,
    new_primary: Option<&str>,
    live_keys: &[String],
    had_all_unit: bool,
) -> Vec<(String, String)> {
    match (prev_arrangement, arrangement) {
        (Arrangement::AllSame | Arrangement::Span, Arrangement::PerMonitor) => {
            if !had_all_unit {
                return Vec::new();
            }
            let mut targets: Vec<String> = live_keys
                .iter()
                .filter(|key| key.as_str() != layout::ALL_UNIT_KEY)
                .cloned()
                .collect();
            targets.sort();
            targets.dedup();
            targets
                .into_iter()
                .map(|dst| (layout::ALL_UNIT_KEY.to_string(), dst))
                .collect()
        }
        (Arrangement::PerMonitor, Arrangement::AllSame | Arrangement::Span) => prev_primary
            .map(|pk| vec![(pk.to_string(), layout::ALL_UNIT_KEY.to_string())])
            .unwrap_or_default(),
        (Arrangement::PerMonitor, Arrangement::PerMonitor) => match (prev_primary, new_primary) {
            (Some(old), Some(new)) if old != new => vec![(old.to_string(), new.to_string())],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// 每屏独立 → 全局排列时选择合并来源：主屏优先，主屏无当前壁纸时回退到首个有
/// 当前壁纸的 live 显示器单元（按 key 排序保证确定性）。
fn choose_merge_source(
    primary: Option<&str>,
    prev_live_keys: &[String],
    has_current: impl Fn(&str) -> bool,
) -> Option<String> {
    if let Some(primary_key) = primary {
        if has_current(primary_key) {
            return Some(primary_key.to_string());
        }
    }
    let mut keys: Vec<&String> = prev_live_keys
        .iter()
        .filter(|key| key.as_str() != layout::ALL_UNIT_KEY && has_current(key))
        .collect();
    keys.sort();
    keys.first().map(|key| (*key).as_str().to_string())
}

/// 按当前排列枚举显示器，经布局域 `layout::plan` 建立 / 对齐单元映射；清理引用已删
/// 壁纸 / 已删池的条目并回退；排列切换时按 DR-22 迁移主屏 / `all` 单元状态到目标单元。
///
/// 引擎同步（`engine.set_arrangement`）已剥离——那是配置变更的副作用，统一在
/// `update_config` / `update_arrangement` / 热更新路径处理（多屏排列布局域收敛）。
fn reconcile_and_align(
    handle: &SchedulerHandle,
    arrangement: Arrangement,
    layout: &mut LayoutPlane,
) -> bool {
    // DR-22 迁移需在上次映射被覆盖前快照"来源"侧状态。
    let mut changed = false;
    let prev_arrangement = layout.arrangement;
    let prev_primary = layout.primary.clone();
    let prev_live_keys: Vec<String> = layout.unit_displays.keys().cloned().collect();
    let had_all_unit = layout.unit_displays.contains_key(layout::ALL_UNIT_KEY);

    let displays = {
        let desktop = match handle.desktop.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        desktop.enumerate_displays()
    };
    // 单元划分规则收敛到布局域（纯函数，可单测）。
    let monitors: Vec<LayoutMonitor> = displays.iter().map(LayoutMonitor::from).collect();
    *layout = layout::plan(arrangement, &monitors);

    // 对齐到已建 / 新建单元。孤儿单元（已拔屏 / 编排不再覆盖）不做任何降级、直接保留，
    // 回归"默认全开"模型（它们不在 layout::unit_keys，天然不参与轮换迭代）；清理已删池 /
    // 已删壁纸引用（DR-34）。
    let mut play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
    let cm = &handle.config_manager;
    let mut live_keys: Vec<String> = layout.unit_displays.keys().cloned().collect();
    live_keys.sort();
    for k in &live_keys {
        if !play.units.contains_key(k) {
            changed = true;
        }
        play.ensure_unit(k.clone());
    }

    // DR-22：编排切换时迁移单元状态，避免 current 丢失导致开机从池重选而非延续。
    // `PerMonitor → global` 优先主屏；主屏无 current 时回退首个有 current 的屏。
    let mut migrations = resolve_migrations(
        prev_arrangement,
        arrangement,
        prev_primary.as_deref(),
        layout.primary.as_deref(),
        &live_keys,
        had_all_unit,
    );
    if prev_arrangement == Arrangement::PerMonitor
        && matches!(arrangement, Arrangement::AllSame | Arrangement::Span)
    {
        let has_current = |key: &str| {
            play.units
                .get(key)
                .and_then(|unit| unit.current_wallpaper_id.as_ref())
                .is_some()
        };
        if let Some(better) =
            choose_merge_source(prev_primary.as_deref(), &prev_live_keys, has_current)
        {
            migrations = vec![(better, layout::ALL_UNIT_KEY.to_string())];
        }
    }
    for (src_key, dst_key) in migrations {
        if src_key == dst_key {
            continue;
        }
        changed = true;
        let Some(src) = play.units.get(&src_key).cloned() else {
            continue;
        };
        if let Some(dst) = play.units.get_mut(&dst_key) {
            dst.current_wallpaper_id = src.current_wallpaper_id.clone();
            dst.active_pool = src.active_pool.clone();
            dst.order_cursor = src.order_cursor.clone();
            dst.bag_remaining = src.bag_remaining.clone();
            dst.enabled = src.enabled;
        }
    }

    // current / active_pool / order_cursor / bag_remaining 一致性：剔除引用已删
    // 壁纸 / 已删池的条目（DR-34 / DR-35）。
    for u in play.units.values_mut() {
        if scrub_unit_refs(
            u,
            |id| cm.get_wallpaper(id).is_some(),
            |pid| cm.get_pool(pid).is_some(),
        ) {
            changed = true;
        }
    }
    changed
}

/// 单元条目的引用失效清理（纯函数，DR-34 / DR-35）：剔除引用已删壁纸 / 已删池
/// 的游标与会话残留，避免轮换关闭时残留引用原样写回 `playback.toml`。
///
/// - `current_wallpaper_id` 引用已删壁纸 → `None`；
/// - `active_pool` 引用已删池 → `None`（回退"全部"池）；
/// - `order_cursor` 引用已删壁纸 → `None`；
/// - `bag_remaining` 过滤掉已删壁纸的 id（保留仍存在的）。
///
/// 存活判定由调用方以 `wallpaper_live` / `pool_live` 闭包注入，使本函数保持纯且可单测。
fn scrub_unit_refs(
    unit: &mut Unit,
    wallpaper_live: impl Fn(&str) -> bool,
    pool_live: impl Fn(&str) -> bool,
) -> bool {
    let mut changed = false;
    if let (Some(id), true) = (
        unit.current_wallpaper_id.as_deref(),
        unit.current_wallpaper_id.is_some(),
    ) {
        if !wallpaper_live(id) {
            unit.current_wallpaper_id = None;
            changed = true;
        }
    }
    if let Some(pid) = unit.active_pool.as_deref() {
        if !pid.is_empty() && !pool_live(pid) {
            // 指向已删池 → 回退"全部"池（None）
            unit.active_pool = None;
            changed = true;
        }
    }
    // DR-34 对账扩展：order_cursor / bag_remaining 中引用已删壁纸的残留一并清理。
    if let Some(id) = unit.order_cursor.as_deref() {
        if !wallpaper_live(id) {
            unit.order_cursor = None;
            changed = true;
        }
    }
    let old_len = unit.bag_remaining.len();
    unit.bag_remaining.retain(|id| wallpaper_live(id));
    changed || unit.bag_remaining.len() != old_len
}

/// 失效重建所有单元的采样器（DR-23）：清袋，游标锚定到当前壁纸。
fn invalidate_all_samplers(handle: &SchedulerHandle, layout: &LayoutPlane) {
    let mut play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
    for key in layout::unit_keys(layout) {
        let unit = play.ensure_unit(key);
        let mut sampler = SamplerState {
            order_cursor: unit.order_cursor.clone(),
            bag_remaining: unit.bag_remaining.clone(),
        };
        invalidate_sampler(&mut sampler, unit.current_wallpaper_id.as_deref());
        unit.order_cursor = sampler.order_cursor;
        unit.bag_remaining = sampler.bag_remaining;
    }
}

// ── 开机 / 唤醒解析（一次 apply，DR-12 / DR-18 / DR-21）─────────────────────

/// 启动期主屏视频首帧跟踪的目标单元 key（纯函数）。
///
/// - `PerMonitor`：`layout.primary` 优先，缺失时回退 `layout.display_order.first()`；
/// - `AllSame` / `Span`：全局单元 [`layout::ALL_UNIT_KEY`]；
/// - 空布局（无主屏且无显示器顺序）→ `None`。
fn startup_primary_unit_key(layout: &LayoutPlane) -> Option<String> {
    match layout.arrangement {
        Arrangement::PerMonitor => layout
            .primary
            .clone()
            .or_else(|| layout.display_order.first().cloned()),
        Arrangement::AllSame | Arrangement::Span => Some(layout::ALL_UNIT_KEY.to_string()),
    }
}

/// 启动期把上次主屏视频壁纸的首帧通过注册表持久化为系统静态壁纸（Task 4）。
///
/// 必须在 [`apply_boot`] 之前调用：先让系统桌面有一张静态画面，随后视频渲染器
/// 嵌入 WorkerW 覆盖桌面，避免启动阶段桌面空窗（黑屏 / 旧壁纸残留）。
///
/// 采用注册表持久化（`persist_native_wallpaper`，不调用 `SystemParametersInfoW`、
/// 不广播 `WM_SETTINGCHANGE`），因此不会触发 Win11 raised desktop 的 WorkerW 重建。
///
/// 所有失败路径仅记录日志并返回，**绝不**中断 / 阻塞 `apply_boot`：
/// - 主屏单元无 `current_wallpaper_id` / 壁纸已删除 / 非 `Video` → 直接返回；
/// - 首帧缓存尚未生成 → info 后返回；
/// - 注册表持久化失败 → warn 后返回。
async fn apply_startup_boot_frame(handle: &SchedulerHandle, layout: &LayoutPlane) {
    let cfg = handle.config_manager.get_config();
    // 解析主屏单元 key：PerMonitor 优先主屏（否则首个显示器），全局编排为 "all"。
    let Some(key) = startup_primary_unit_key(layout) else {
        return;
    };

    let current = {
        let play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
        play.units
            .get(&key)
            .and_then(|u| u.current_wallpaper_id.clone())
    };
    let Some(wallpaper_id) = current else {
        return;
    };
    let Some(entry) = handle.config_manager.get_wallpaper(&wallpaper_id) else {
        return;
    };
    if entry.wallpaper_type != WallpaperType::Video {
        return;
    }
    let Some(frame_path) = mirrorstar_core::config::boot_frame_cache_path(&entry.file_path) else {
        return;
    };
    if !frame_path.exists() {
        tracing::info!(
            key = %key,
            wallpaper_id = %wallpaper_id,
            "视频首帧缓存尚未生成，跳过启动期系统静态壁纸写入"
        );
        return;
    }

    // display_id 回退链与布局域一致：primary → 首个显示器 → 条目记录 → 空串。
    let display_id = layout
        .primary
        .clone()
        .or_else(|| layout.display_order.first().cloned())
        .or_else(|| entry.display_id.clone())
        .unwrap_or_default();
    let scaling = cfg
        .scaling
        .modes
        .get(&display_id)
        .or_else(|| cfg.scaling.modes.get("all"))
        .copied()
        .unwrap_or(ScalingMode::Fill);

    let frame_str = frame_path.to_string_lossy().to_string();
    // 注册表持久化首帧（不触发桌面重建）：本进程尚无动态壁纸窗口，安全。
    match tokio::task::spawn_blocking(move || {
        mirrorstar_core::desktop::native_wallpaper::persist_native_wallpaper(&frame_str, scaling)
    })
    .await
    {
        Ok(Ok(())) => {
            crate::state::set_latest_video_frame(crate::state::LatestVideoFrame {
                display_id: display_id.clone(),
                wallpaper_id: wallpaper_id.clone(),
                frame_path,
                scaling_mode: scaling,
            });
            tracing::info!(
                key = %key,
                wallpaper_id = %wallpaper_id,
                display_id = %display_id,
                scaling = ?scaling,
                "启动期已通过注册表持久化视频首帧（不触发桌面重建）"
            );
        }
        Ok(Err(e)) => tracing::warn!(
            key = %key,
            wallpaper_id = %wallpaper_id,
            error = %e,
            "启动期视频首帧注册表持久化失败（不影响后续壁纸应用）"
        ),
        Err(e) => tracing::warn!(
            key = %key,
            wallpaper_id = %wallpaper_id,
            error = %e,
            "启动期视频首帧持久化任务 join 失败（不影响后续壁纸应用）"
        ),
    }
}

async fn apply_boot(handle: &SchedulerHandle, layout: &LayoutPlane, app: &tauri::AppHandle) {
    let boot_started = std::time::Instant::now();
    let cfg = handle.config_manager.get_config();
    let mut units = 0usize;
    let mut applied = 0usize;
    let mut failed = 0usize;
    for key in layout::unit_keys(layout) {
        units += 1;
        let unit = handle
            .playback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .units
            .get(&key)
            .cloned();
        let Some(unit) = unit else { continue };

        let count = pool_count(&handle.config_manager, unit.active_pool.as_deref());
        // 过滤后 ≥1 / ≥2 用 pool_count（已剔除 Web 与缺文件）。
        let pool_ge_two = count >= 2;
        let pool_ge_one = count >= 1;

        let current_exists = unit
            .current_wallpaper_id
            .as_ref()
            .is_some_and(|id| handle.config_manager.get_wallpaper(id).is_some());
        let current_is_web = unit
            .current_wallpaper_id
            .as_ref()
            .and_then(|id| handle.config_manager.get_wallpaper(id))
            .is_some_and(|e| e.wallpaper_type == WallpaperType::Web);

        let decision = resolve_boot(
            current_exists,
            unit.current_wallpaper_id.as_deref(),
            current_is_web,
            cfg.rotation.enabled,
            cfg.rotation.on_boot,
            unit.enabled,
            if pool_ge_two {
                2
            } else if pool_ge_one {
                1
            } else {
                0
            },
        );

        // 开机决策落日志：排查真机"启动后桌面空窗"时，需区分是 boot 未恢复上次壁纸，
        // 还是用户随后手动设置。decision 在 match 中会被 move，故此处借用生成标签。
        let (decision_label, wallpaper_id) = match &decision {
            BootDecision::Restore(id) => ("restore", Some(id.clone())),
            BootDecision::Advance => ("advance", None),
            BootDecision::None => ("none", None),
        };
        tracing::info!(
            key = %key,
            current_exists,
            decision = decision_label,
            wallpaper_id = ?wallpaper_id,
            pool_count = count,
            "开机壁纸解析结果"
        );

        let unit_started = std::time::Instant::now();
        match decision {
            BootDecision::Restore(id) => {
                let result = apply_wallpaper_to_unit(
                    handle, layout, &key, &id, /* record_history = */ true, app,
                )
                .await;
                if result == UnitApplyResult::Applied {
                    emit_rotated(app, &key, &id);
                    applied += 1;
                } else {
                    failed += 1;
                }
                let result_label = match result {
                    UnitApplyResult::Applied => "applied",
                    UnitApplyResult::Failed => "failed",
                    UnitApplyResult::Busy => "busy",
                };
                tracing::info!(
                    key = %key,
                    result = result_label,
                    elapsed_ms = unit_started.elapsed().as_millis() as u64,
                    "开机壁纸应用完成"
                );
            }
            BootDecision::Advance => {
                // sample_and_apply_unit 内部 emit rotated；返回 Some(id) 表示应用成功，
                // None 表示无可换（池不足 / 采样为空 / apply 失败），仅用于日志区分。
                let result = sample_and_apply_unit(handle, layout, &key, app).await;
                let result_label = if result.is_some() {
                    applied += 1;
                    "applied"
                } else {
                    "skipped"
                };
                tracing::info!(
                    key = %key,
                    result = result_label,
                    elapsed_ms = unit_started.elapsed().as_millis() as u64,
                    "开机壁纸应用完成"
                );
            }
            BootDecision::None => {
                tracing::info!(
                    key = %key,
                    result = "none",
                    elapsed_ms = unit_started.elapsed().as_millis() as u64,
                    "开机壁纸应用完成"
                );
            }
        }
    }

    tracing::info!(
        units,
        applied,
        failed,
        total_ms = boot_started.elapsed().as_millis() as u64,
        "开机壁纸应用汇总"
    );

    // 启动期内存埋点：开机壁纸应用完成，标签带上各单元当前壁纸类型。
    // 先取出 current id 并释放 playback 锁，再查配置解析类型，避免跨锁嵌套。
    let current_ids: Vec<(String, Option<String>)> = {
        let play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
        layout::unit_keys(layout)
            .into_iter()
            .map(|key| {
                let id = play
                    .units
                    .get(&key)
                    .and_then(|u| u.current_wallpaper_id.clone());
                (key, id)
            })
            .collect()
    };
    let mut parts: Vec<String> = Vec::with_capacity(current_ids.len());
    for (key, id) in current_ids {
        let ty = id
            .as_deref()
            .and_then(|id| handle.config_manager.get_wallpaper(id))
            .map(|e| match e.wallpaper_type {
                WallpaperType::Video => "Video",
                WallpaperType::Gif => "Gif",
                WallpaperType::Web => "Web",
                WallpaperType::Image => "Image",
            })
            .unwrap_or("none");
        parts.push(format!("{key}:{ty}"));
    }
    let type_summary = if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join(",")
    };
    mirrorstar_core::perf::mark_lifecycle(&format!("boot_wallpaper_applied {type_summary}"));
}

// ── 排列变更即时重建─────────────────────────────────────────────────

/// 排列是否发生变化（同值短路）：仅当已生效排列与当前配置排列不同才需重建，
/// 避免无谓重建 / 闪屏。
fn arrangement_changed(applied: Arrangement, current: Arrangement) -> bool {
    applied != current
}

// ── 显示器热插拔检测─────────────────────────────────────────────────

/// 提取显示器 id 列表（顺序不保证，集合比较由 [`display_set_changed`] 归一）。
fn display_ids(displays: &[DisplayInfo]) -> Vec<String> {
    displays.iter().map(|d| d.id.clone()).collect()
}

/// 显示器 id 集合是否发生变化（纯函数，顺序无关）。
///
/// 排序后逐项比较，忽略枚举顺序差异；集合相同返回 `false`（同值短路，避免周期性
/// 检测误触发重建 / 闪屏）。
fn display_set_changed(prev: &[String], next: &[String]) -> bool {
    let mut a: Vec<&str> = prev.iter().map(String::as_str).collect();
    let mut b: Vec<&str> = next.iter().map(String::as_str).collect();
    a.sort_unstable();
    b.sort_unstable();
    a != b
}

/// 枚举当前显示器列表（加锁取 `DesktopIntegrator` 后调用）。
fn enumerate_displays(handle: &SchedulerHandle) -> Vec<DisplayInfo> {
    let desktop = handle.desktop.lock().unwrap_or_else(|e| e.into_inner());
    desktop.enumerate_displays()
}

/// 计算"不再属于新布局"的渲染器显示器 id（纯函数，供单测）。
///
/// `active` 为引擎当前活跃壁纸的显示器 id；`layout.unit_displays` 的并集为新布局
/// 覆盖范围。返回 `active` 中不在覆盖范围内的项（例如已拔出的显示器）。
fn stale_renderer_displays(active: &[String], layout: &LayoutPlane) -> Vec<String> {
    let covered: HashSet<&str> = layout
        .unit_displays
        .values()
        .flat_map(|v| v.iter().map(String::as_str))
        .collect();
    active
        .iter()
        .filter(|id| !covered.contains(id.as_str()))
        .cloned()
        .collect()
}

/// 关闭不再属于新布局的渲染器（引擎侧，不依赖 Tauri App，可单测）。
///
/// 排列切换时（如多屏 → 单屏、显示器被拔出）旧布局覆盖的显示器可能已不在新布局内，
/// 其渲染器须关闭，避免残留窗口覆盖无意义的屏幕区域。
async fn close_stale_renderers(handle: &SchedulerHandle, layout: &LayoutPlane) {
    let active = {
        let engine = handle.engine.lock().await;
        engine.active_display_ids()
    };
    let stale = stale_renderer_displays(&active, layout);
    if stale.is_empty() {
        return;
    }
    let mut engine = handle.engine.lock().await;
    for id in &stale {
        if let Err(e) = engine.close_wallpaper(id) {
            tracing::warn!(
                display_id = %id,
                error = %e,
                "排列切换：关闭不再属于新布局的渲染器失败（保持其余渲染器）"
            );
        }
    }
}

/// 多屏排列变更后按新布局立即重建渲染器（即时生效）。
///
/// 步骤：
/// 1. 关闭不再属于新布局的渲染器（[`close_stale_renderers`]）；
/// 2. 对每个新布局单元，用其**当前** `current_wallpaper_id` 重新应用
///    （[`apply_wallpaper_to_unit`]，`record_history = false`）——不重新采样，
///    不改变用户当前壁纸。
///
/// 在各单元当前壁纸与目标显示器相同时由 apply 路径短路，不产生换槽（无闪屏）。
async fn rebuild_for_layout(
    handle: &SchedulerHandle,
    layout: &LayoutPlane,
    app: &tauri::AppHandle,
) {
    close_stale_renderers(handle, layout).await;

    for key in layout::unit_keys(layout) {
        let current = handle
            .playback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .units
            .get(&key)
            .and_then(|u| u.current_wallpaper_id.clone());
        let Some(id) = current else { continue };
        // 重建非轮换：不记录历史、不 emit rotated（避免误报"已换壁纸"），
        // 逐屏的 wallpaper-state-changed 由 apply_wallpaper_to_unit 内部按需发出。
        let _ = apply_wallpaper_to_unit(
            handle, layout, &key, &id, /* record_history = */ false, app,
        )
        .await;
    }

    // `same_target` 短路只比较来源/类型/缩放，不包含排列与窗口几何；排列变化后必须
    // 对所有活跃窗口（含被 apply 跳过的屏）按新排列重新定位，否则 Span 残留/无法切出。
    let mut engine = handle.engine.lock().await;
    engine.sync_arrangement_geometry();
}

// ── 轮换执行 ───────────────────────────────────────────────────────────────

async fn rotate_all(handle: &SchedulerHandle, layout: &LayoutPlane, app: &tauri::AppHandle) {
    for key in layout::unit_keys(layout) {
        if unit_is_rotatable(handle, &key) {
            sample_and_apply_unit(handle, layout, &key, app).await;
        }
    }
}

/// 单单元轮换：采样 → apply（原子交换 / 回退）→ 更新 current → emit。
/// 返回被换到的壁纸 id；返回 `None` 表示无可换（池 <2 / 采样返回 None / apply 失败）。
async fn sample_and_apply_unit(
    handle: &SchedulerHandle,
    layout: &LayoutPlane,
    key: &str,
    app: &tauri::AppHandle,
) -> Option<String> {
    let (order, active_pool, cursor, bag, current_id) = {
        let mut play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
        let unit = play.ensure_unit(key.to_string());
        (
            handle.config_manager.get_config().rotation.order,
            unit.active_pool.clone(),
            unit.order_cursor.clone(),
            unit.bag_remaining.clone(),
            unit.current_wallpaper_id.clone(),
        )
    };

    let mut sampler = SamplerState {
        order_cursor: cursor,
        bag_remaining: bag,
    };
    let entries = build_pool_entries(&handle.config_manager, active_pool.as_deref());
    let filtered = filter_candidates(entries.iter().collect());
    let target = sample_next(order, &filtered, &mut sampler, current_id.as_deref());

    // 回写采样状态（无论 target，游标 / 袋已推进——DR-19 失败时游标跳过防原地卡死）。
    {
        let mut play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
        let unit = play.ensure_unit(key.to_string());
        unit.order_cursor = sampler.order_cursor;
        unit.bag_remaining = sampler.bag_remaining;
    }

    let target = target?;
    match apply_wallpaper_to_unit(
        handle, layout, key, &target, /* record_history = */ true, app,
    )
    .await
    {
        UnitApplyResult::Applied => {
            emit_rotated(app, key, &target);
            Some(target)
        }
        _ => None,
    }
}

/// 切池"立即换图"的目标决策（纯函数，便于单测）。
///
/// 与 [`sample_next`] 的差异：轮换入口要求池 ≥2（DR-14），而切池是用户显式操作，
/// 池内仅 1 张时也应立即应用该张（否则用户看不到任何变化）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PoolApplyPlan {
    /// 保持现图（池内无可用候选，或唯一候选就是当前壁纸）。
    Keep,
    /// 直接应用指定壁纸（池内仅 1 张可用候选且与当前不同）。
    Apply(String),
    /// 交给常规轮换采样（池 ≥2，`sample_next` 自动排除当前壁纸）。
    Sample,
}

fn plan_pool_apply(candidates: &[PoolEntry], current_id: Option<&str>) -> PoolApplyPlan {
    match candidates.len() {
        0 => PoolApplyPlan::Keep,
        1 => {
            let only = &candidates[0].id;
            if Some(only.as_str()) == current_id {
                PoolApplyPlan::Keep
            } else {
                PoolApplyPlan::Apply(only.clone())
            }
        }
        _ => PoolApplyPlan::Sample,
    }
}

/// 切换活跃池后的立即换图（N3）：把该单元切到新池的一张可用壁纸。
///
/// 调用前 `unit.active_pool` 已更新且采样器已失效（见
/// [`SchedulerHandle::set_unit_active_pool`]）；本函数只负责按新池挑一张并应用。
/// 单屏 / 全局编排的显示器解析与 emit 复用 [`apply_wallpaper_to_unit`] 路径。
async fn apply_unit_pool_now(
    handle: &SchedulerHandle,
    layout: &LayoutPlane,
    key: &str,
    app: &tauri::AppHandle,
) {
    let (active_pool, current_id) = {
        let play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
        let unit = play.units.get(key);
        (
            unit.and_then(|u| u.active_pool.clone()),
            unit.and_then(|u| u.current_wallpaper_id.clone()),
        )
    };
    let entries = build_pool_entries(&handle.config_manager, active_pool.as_deref());
    let candidates = filter_candidates(entries.iter().collect());

    match plan_pool_apply(&candidates, current_id.as_deref()) {
        // 空池 / 唯一候选即现图：保持现图，不做无意义的重建（避免闪屏）。
        PoolApplyPlan::Keep => {}
        PoolApplyPlan::Apply(id) => {
            if apply_wallpaper_to_unit(
                handle, layout, key, &id, /* record_history = */ true, app,
            )
            .await
                == UnitApplyResult::Applied
            {
                emit_rotated(app, key, &id);
            }
        }
        // 池 ≥2：复用轮换采样（排除当前壁纸，游标 / 洗牌袋已按新池失效重建）。
        PoolApplyPlan::Sample => {
            sample_and_apply_unit(handle, layout, key, app).await;
        }
    }
}

/// 轮换 apply 的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyOutcome {
    /// 已换槽成功（旋转生效，emit rotated）
    Swapped,
    /// 同目标短路（新图 == 旧图，未换）
    Skipped,
    /// 该显示器正在切换（手动 set_wallpaper / 另一轮换占用），静默跳过
    Busy,
}

/// 单元级 apply 的结果（聚合单元内全部显示器的 [`ApplyOutcome`]）。
///
/// 供 [`pop_history_until_applied`] 区分"真失败（继续找更早历史）"与
/// "瞬时忙碌（不可吞历史，恢复入栈待重试）"，防 Busy 吞掉有效历史条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitApplyResult {
    /// 至少一屏换槽成功（current 已更新，prev 命中）
    Applied,
    /// 真失败：目标已删除 / 无显示器 / 任一屏 Err / 全部同目标短路（边界 8/9/12）
    Failed,
    /// 全部显示器被并发换图操作占用（瞬时态，prev 应恢复入栈返回 None，稍后重试）
    Busy,
}

/// 把指定壁纸应用到单元覆盖的所有显示器（AllSame / Span 顺序逐屏；PerMonitor 单屏）。
/// 任一屏成功即更新单元 current 并返回 [`UnitApplyResult::Applied`]（DR-19：单屏失败
/// 记录，其余继续）；全部显示器被并发占用返回 [`UnitApplyResult::Busy`]（prev 调用方
/// 据此恢复入栈不吞历史）；其余（目标已删除 / 无显示器 / 任一屏 Err / 全部同目标短路）
/// 返回 [`UnitApplyResult::Failed`]。
///
/// `record_history`：设置成功后是否把"被换下的旧 current"压入轮换历史栈。
/// - 旋转类路径（手动 next / 定时 rotate / boot Restore|Advance）传 `true`：旧壁纸
///   入栈成为"上一张"候选（build 回退列表）。
/// - prev 路径传 `false`：prev 是"回退导航"，**不应再入栈**它正在离开的壁纸——否则
///   连续点击 prev 时前一次 push 的 entry 会让第二次 pop 弹回刚才的壁纸，造成
///   w3→w2→w3 震荡，而非逐级回退（边界 3：连点逐级回退，prev 消费即不放回）。
async fn apply_wallpaper_to_unit(
    handle: &SchedulerHandle,
    layout: &LayoutPlane,
    key: &str,
    wallpaper_id: &str,
    record_history: bool,
    app: &tauri::AppHandle,
) -> UnitApplyResult {
    let entry = match handle.config_manager.get_wallpaper(wallpaper_id) {
        Some(e) => e,
        None => {
            tracing::warn!(key, wallpaper_id, "轮换目标壁纸已不存在，跳过");
            return UnitApplyResult::Failed;
        }
    };
    let source = WallpaperSource::File(entry.file_path.clone());
    let ty = entry.wallpaper_type;

    let displays = layout.unit_displays.get(key).cloned().unwrap_or_default();
    if displays.is_empty() {
        return UnitApplyResult::Failed;
    }

    // 主屏 id：用于记录主屏实际使用的缩放模式与首帧跟踪（Task 3）。
    let primary_id = primary_display_id(layout, &displays);

    // 配置为播放设置的真相源：轮换新建渲染器前同步一次，避免与异步配置写入的竞态。
    {
        let cfg = handle.config_manager.get_config();
        let mut engine = handle.engine.lock().await;
        engine.set_playback_settings(cfg.audio.volume, cfg.audio.muted, cfg.video.speed);
    }

    let mut any_ok = false;
    let mut any_err = false;
    let mut any_busy = false;
    // 主屏实际使用的缩放模式 / 主屏是否成功应用（Swapped / Skipped 均算成功，Busy 不算）。
    let mut primary_scaling: Option<ScalingMode> = None;
    let mut primary_applied = false;
    for disp in &displays {
        let scaling = {
            let engine = handle.engine.lock().await;
            engine.scaling_mode_for(disp) // DR-25：继承该屏当前缩放模式
        };
        let is_primary = primary_id.as_deref() == Some(disp.as_str());
        if is_primary {
            primary_scaling = Some(scaling);
        }
        let outcome = apply_to_display(&handle.engine, disp, source.clone(), ty, scaling).await;
        if is_primary
            && matches!(
                &outcome,
                Ok(ApplyOutcome::Swapped) | Ok(ApplyOutcome::Skipped)
            )
        {
            primary_applied = true;
        }
        match outcome {
            Ok(ApplyOutcome::Swapped) => {
                any_ok = true;
                let _ = app.emit("wallpaper-state-changed", disp.clone());
            }
            Ok(ApplyOutcome::Skipped) => {
                // 未换（同目标短路）：不 emit rotated、不算错误。
            }
            Ok(ApplyOutcome::Busy) => {
                // 该显示器正在切换：记录为瞬时忙碌（prev 据此不吞历史）。
                any_busy = true;
            }
            Err(e) => {
                // DR-19 skip-broken：保持旧壁纸，游标已推进。
                any_err = true;
                tracing::warn!(key, display = %disp, error = %e, "轮换 apply 失败（保持旧壁纸、游标推进跳过，DR-19）");
            }
        }
    }

    // 主屏视频首帧跟踪（Task 3）：仅当单元覆盖主屏且主屏实际应用成功时更新。
    // 非视频壁纸清除跟踪，避免 Explorer 恢复时写入过期首帧。
    //
    // 独立于 `any_ok` 判断：主屏 Skipped（同目标短路，全部 Skipped 时 any_ok 为 false）
    // 也代表主屏当前壁纸已确定，仍需同步 / 清除首帧跟踪，否则跟踪会滞后于实际画面。
    if unit_covers_primary(layout, key) && primary_applied {
        match ty {
            WallpaperType::Video => {
                let display = primary_id
                    .as_deref()
                    .or_else(|| displays.first().map(String::as_str))
                    .unwrap_or_default();
                crate::state::note_video_wallpaper_active(
                    &entry,
                    display,
                    primary_scaling.unwrap_or_default(),
                );
            }
            _ => crate::state::clear_latest_video_frame(),
        }
    }

    if any_ok {
        let mut play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(u) = play.units.get_mut(key) {
            // 入栈（单一咽喉）：记录历史仅用于旋转类前向换图（record_history=true）；
            // prev 回退传 false，不把正在离开的壁纸压栈（否则连续 prev 震荡，见函数
            // doc）。同目标短路不入栈（边界 11/12）。
            if record_history && u.current_wallpaper_id.as_deref() != Some(wallpaper_id) {
                if let Some(old) = u.current_wallpaper_id.take() {
                    u.push_history(&old);
                }
            }
            u.current_wallpaper_id = Some(wallpaper_id.to_string());
        }
        return UnitApplyResult::Applied;
    }
    if any_err {
        return UnitApplyResult::Failed;
    }
    if any_busy {
        return UnitApplyResult::Busy;
    }
    // 全部 Skipped（同目标短路，边界 12 视为无效回退）
    UnitApplyResult::Failed
}

/// 轮播的单显示器 apply（委托共享编排）。
///
/// 迁移自原三段式实现（A `embed_atomic_into` → B `wait_new_ready` → C
/// `commit_atomic_swap`），现统一由 [`crate::wallpaper_switch::switch_wallpaper`]
/// 执行（手动「设为壁纸」与轮播共用）：per-display guard、同目标短路、Native /
/// Web / 纯净模式回退与原子交换均在共享模块内完成。
///
/// 返回 `ApplyOutcome`：`Swapped` 已切换、`Skipped` 同目标短路（未换）、`Busy` 该屏
/// 正在切换（静默跳过）；`Err` 表示失败（旧壁纸原封不动，零回滚）。
async fn apply_to_display(
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    display_id: &str,
    source: WallpaperSource,
    wallpaper_type: WallpaperType,
    scaling_mode: ScalingMode,
) -> Result<ApplyOutcome, MirrorStarError> {
    use crate::wallpaper_switch::{switch_wallpaper, SwitchEnv, SwitchOutcome, SwitchPolicy};

    match switch_wallpaper(
        SwitchEnv {
            app: None,
            config_manager: None,
        },
        engine,
        display_id,
        &source,
        wallpaper_type,
        scaling_mode,
        SwitchPolicy::SCHEDULER,
    )
    .await
    {
        Ok(SwitchOutcome::Switched) => Ok(ApplyOutcome::Swapped),
        Ok(SwitchOutcome::Skipped) => Ok(ApplyOutcome::Skipped),
        Ok(SwitchOutcome::Busy) => {
            // 该显示器正在切换（手动 / 另一轮换）：静默跳过，不算错误。
            tracing::info!(display_id, "轮换跳过：显示器正在切换");
            Ok(ApplyOutcome::Busy)
        }
        Err(e) => Err(e),
    }
}

/// 手动"下一张"请求的目标单元解析（`None` = 主/唯一单元）。
///
/// 与 `layout::validate_unit_key` 的差异属有意：前者供命令层校验任意 key 合法性并
/// 返回 `Err`；本函数面向调度器内部请求，缺省（`None`）语义为"主/唯一单元"，
/// 且全局编排下零显示器时返回 `None`（无单元可换，静默忽略），而非报错。
fn resolve_target_key(layout: &LayoutPlane, key: Option<String>) -> Option<String> {
    match layout.arrangement {
        Arrangement::AllSame | Arrangement::Span => {
            if layout.unit_displays.contains_key(layout::ALL_UNIT_KEY) {
                Some(layout::ALL_UNIT_KEY.to_string())
            } else {
                None
            }
        }
        Arrangement::PerMonitor => {
            let k = match key {
                Some(k) => k,
                None => layout.primary.clone()?,
            };
            if layout.unit_displays.contains_key(&k) {
                Some(k)
            } else {
                tracing::warn!(key = %k, "手动'下一张'目标单元不存在（显示器已拔下？），忽略");
                None
            }
        }
    }
}

/// 单元是否覆盖系统主屏（纯函数，供主屏视频首帧跟踪判定）。
///
/// - `PerMonitor`：主屏 id 优先取 `layout.primary`，否则回退 `display_order.first()`；
///   仅当单元 key 等于该主屏 id 时返回 `true`。
/// - `AllSame` / `Span`：全局单元覆盖全部显示器（含主屏），恒为 `true`。
fn unit_covers_primary(layout: &LayoutPlane, key: &str) -> bool {
    match layout.arrangement {
        Arrangement::PerMonitor => {
            let primary = layout
                .primary
                .as_deref()
                .or_else(|| layout.display_order.first().map(String::as_str));
            primary == Some(key)
        }
        Arrangement::AllSame | Arrangement::Span => true,
    }
}

/// 主屏显示器 id 解析（纯函数）。
///
/// 回退链：`layout.primary` → `layout.display_order.first()` → `displays.first()`。
fn primary_display_id(layout: &LayoutPlane, displays: &[String]) -> Option<String> {
    layout
        .primary
        .clone()
        .or_else(|| layout.display_order.first().cloned())
        .or_else(|| displays.first().cloned())
}

fn unit_is_rotatable(handle: &SchedulerHandle, key: &str) -> bool {
    let play = handle.playback.lock().unwrap_or_else(|e| e.into_inner());
    let Some(unit) = play.units.get(key) else {
        return false;
    };
    if !unit.enabled {
        return false;
    }
    // 池过滤后 ≥2 张才参与轮换（DR-14）。
    pool_count(&handle.config_manager, unit.active_pool.as_deref()) >= 2
}

fn has_rotatable_unit(handle: &SchedulerHandle, layout: &LayoutPlane) -> bool {
    layout::unit_keys(layout)
        .into_iter()
        .any(|k| unit_is_rotatable(handle, &k))
}

fn emit_rotated(app: &tauri::AppHandle, key: &str, wallpaper_id: &str) {
    if let Err(e) = app.emit(
        "wallpaper-rotated",
        RotatedPayload {
            key: key.to_string(),
            wallpaper_id: wallpaper_id.to_string(),
        },
    ) {
        tracing::warn!(error = %e, "emit wallpaper-rotated 失败（DR-30）");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallpaper_switch::AtomicSwapInProgressGuard;
    use mirrorstar_core::WallpaperRenderer;

    /// 构造布局平面：PerMonitor 时 keys 即各显示器单元（primary 指向其中一个）；
    /// AllSame / Span 时以全局单元 key（`layout::ALL_UNIT_KEY`）承载全部，primary 仅作默认值。
    fn layout_with(arrangement: Arrangement, keys: &[&str], primary: Option<&str>) -> LayoutPlane {
        let mut l = LayoutPlane {
            arrangement,
            ..Default::default()
        };
        for k in keys {
            l.unit_displays
                .insert((*k).to_string(), vec![(*k).to_string()]);
            l.display_order.push((*k).to_string());
        }
        l.primary = primary.map(str::to_owned);
        l
    }

    // ── resolve_target_key（手动"下一张"目标解析）─────────────────────────

    #[test]
    fn target_all_same_always_returns_all_when_unit_exists() {
        let l = layout_with(Arrangement::AllSame, &[layout::ALL_UNIT_KEY], None);
        // AllSame 下无论 key 为何均回退全局单元
        assert_eq!(
            resolve_target_key(&l, Some("any".to_string())).as_deref(),
            Some(layout::ALL_UNIT_KEY)
        );
        assert_eq!(
            resolve_target_key(&l, None).as_deref(),
            Some(layout::ALL_UNIT_KEY)
        );
    }

    #[test]
    fn target_span_returns_none_when_all_unit_absent() {
        // Span 但无显示器（unit_displays 无 all）→ 无有效目标
        let l = layout_with(Arrangement::Span, &[], None);
        assert_eq!(resolve_target_key(&l, None), None);
    }

    #[test]
    fn target_per_monitor_defaults_to_primary() {
        let l = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("a"));
        assert_eq!(resolve_target_key(&l, None).as_deref(), Some("a"));
    }

    #[test]
    fn target_per_monitor_uses_explicit_key() {
        let l = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("a"));
        assert_eq!(
            resolve_target_key(&l, Some("b".to_string())).as_deref(),
            Some("b")
        );
    }

    #[test]
    fn target_per_monitor_unknown_key_ignored() {
        let l = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("a"));
        assert_eq!(resolve_target_key(&l, Some("ghost".to_string())), None);
    }

    // ── unit_covers_primary / primary_display_id（主屏首帧跟踪）────────────

    #[test]
    fn covers_primary_per_monitor_only_primary_unit() {
        let l = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("a"));
        assert!(unit_covers_primary(&l, "a"), "主屏单元应覆盖主屏");
        assert!(!unit_covers_primary(&l, "b"), "非主屏单元不应覆盖主屏");
    }

    #[test]
    fn covers_primary_per_monitor_falls_back_to_first_display() {
        // 无显式主屏（如枚举未标记 is_primary）→ 回退 display_order 首个
        let l = layout_with(Arrangement::PerMonitor, &["a", "b"], None);
        assert!(unit_covers_primary(&l, "a"));
        assert!(!unit_covers_primary(&l, "b"));
    }

    #[test]
    fn covers_primary_global_arrangements_always_true() {
        // AllSame / Span：全局单元覆盖全部显示器（含主屏），任意 key 均视为覆盖。
        let all_same = layout_with(Arrangement::AllSame, &[layout::ALL_UNIT_KEY], None);
        assert!(unit_covers_primary(&all_same, layout::ALL_UNIT_KEY));
        assert!(unit_covers_primary(&all_same, "anything"));
        let span = layout_with(Arrangement::Span, &[layout::ALL_UNIT_KEY], None);
        assert!(unit_covers_primary(&span, layout::ALL_UNIT_KEY));
    }

    #[test]
    fn primary_display_id_fallback_chain() {
        let mut l = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("b"));
        let displays = vec!["c".to_string()];

        // 1) 优先 layout.primary
        assert_eq!(
            primary_display_id(&l, &displays).as_deref(),
            Some("b"),
            "应优先使用 layout.primary"
        );

        // 2) 无 primary → display_order.first()
        l.primary = None;
        assert_eq!(
            primary_display_id(&l, &displays).as_deref(),
            Some("a"),
            "无主屏时应回退 display_order.first()"
        );

        // 3) 无 primary / 无 display_order → 首个显示器
        l.display_order.clear();
        assert_eq!(
            primary_display_id(&l, &displays).as_deref(),
            Some("c"),
            "无主屏与枚举顺序时应回退 displays.first()"
        );

        // 4) 全部为空 → None
        assert_eq!(primary_display_id(&l, &[]), None);
    }

    // ── startup_primary_unit_key（启动期主屏首帧目标单元）──────────────────

    #[test]
    fn startup_unit_key_per_monitor_prefers_primary() {
        let l = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("b"));
        assert_eq!(startup_primary_unit_key(&l).as_deref(), Some("b"));
    }

    #[test]
    fn startup_unit_key_per_monitor_falls_back_to_first_display() {
        let l = layout_with(Arrangement::PerMonitor, &["a", "b"], None);
        assert_eq!(startup_primary_unit_key(&l).as_deref(), Some("a"));
    }

    #[test]
    fn startup_unit_key_global_arrangement_returns_all() {
        for arrangement in [Arrangement::AllSame, Arrangement::Span] {
            let l = layout_with(arrangement, &[layout::ALL_UNIT_KEY], None);
            assert_eq!(
                startup_primary_unit_key(&l).as_deref(),
                Some(layout::ALL_UNIT_KEY),
                "全局编排应返回全局单元 key"
            );
        }
    }

    #[test]
    fn startup_unit_key_empty_layout_returns_none() {
        // 空布局（无主屏 / 无显示器顺序）→ None
        let l = LayoutPlane::default();
        assert_eq!(startup_primary_unit_key(&l), None);
    }

    // ── plan_pool_apply（N3 切池立即换图的目标决策）────────────────────────

    fn pool_entry(id: &str) -> PoolEntry {
        PoolEntry {
            id: id.to_string(),
            ty: WallpaperType::Image,
            path: format!("C:/wallpapers/{id}.jpg"),
        }
    }

    #[test]
    fn pool_apply_keeps_when_no_candidates() {
        // 空池（或全被过滤）→ 保持现图，不能把正在显示的壁纸清掉。
        assert_eq!(plan_pool_apply(&[], Some("a")), PoolApplyPlan::Keep);
        assert_eq!(plan_pool_apply(&[], None), PoolApplyPlan::Keep);
    }

    #[test]
    fn pool_apply_applies_single_candidate_when_not_current() {
        // 池内仅 1 张且非当前 → 必须直接应用（轮换入口池 <2 会返回 None，不能复用）。
        let c = vec![pool_entry("b")];
        assert_eq!(
            plan_pool_apply(&c, Some("a")),
            PoolApplyPlan::Apply("b".to_string())
        );
    }

    #[test]
    fn pool_apply_keeps_when_single_candidate_is_current() {
        let c = vec![pool_entry("b")];
        assert_eq!(plan_pool_apply(&c, Some("b")), PoolApplyPlan::Keep);
    }

    #[test]
    fn pool_apply_samples_when_multiple_candidates() {
        // 池 ≥2 → 走常规轮换采样（sample_next 自动排除当前壁纸）。
        let c = vec![pool_entry("a"), pool_entry("b")];
        assert_eq!(plan_pool_apply(&c, Some("a")), PoolApplyPlan::Sample);
    }

    // ── resolve_migrations / choose_merge_source（DR-22 编排切换迁移）──────

    fn keys(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn migration_all_same_to_per_monitor_distributes_to_all_live_displays() {
        // all → 所有 live 显示器单元（按 key 排序，含主屏与次屏）
        assert_eq!(
            resolve_migrations(
                Arrangement::AllSame,
                Arrangement::PerMonitor,
                Some("m1"),
                Some("m1"),
                &keys(&["m2", "m1"]),
                true
            ),
            vec![
                (layout::ALL_UNIT_KEY.to_string(), "m1".to_string()),
                (layout::ALL_UNIT_KEY.to_string(), "m2".to_string()),
            ]
        );
    }

    #[test]
    fn migration_span_to_per_monitor_distributes_too() {
        assert_eq!(
            resolve_migrations(
                Arrangement::Span,
                Arrangement::PerMonitor,
                Some("m1"),
                Some("m1"),
                &keys(&["m1", "m2", "m3"]),
                true
            ),
            vec![
                (layout::ALL_UNIT_KEY.to_string(), "m1".to_string()),
                (layout::ALL_UNIT_KEY.to_string(), "m2".to_string()),
                (layout::ALL_UNIT_KEY.to_string(), "m3".to_string()),
            ]
        );
    }

    #[test]
    fn migration_all_same_to_per_monitor_without_all_unit_no_migration() {
        assert!(resolve_migrations(
            Arrangement::AllSame,
            Arrangement::PerMonitor,
            Some("m1"),
            Some("m1"),
            &keys(&["m1", "m2"]),
            false
        )
        .is_empty());
    }

    #[test]
    fn migration_per_monitor_to_all_same_moves_to_all() {
        // 主屏 → all
        assert_eq!(
            resolve_migrations(
                Arrangement::PerMonitor,
                Arrangement::Span,
                Some("m2"),
                Some("m2"),
                &keys(&[layout::ALL_UNIT_KEY]),
                false
            ),
            vec![("m2".to_string(), layout::ALL_UNIT_KEY.to_string())]
        );
    }

    #[test]
    fn migration_primary_change_within_per_monitor() {
        assert_eq!(
            resolve_migrations(
                Arrangement::PerMonitor,
                Arrangement::PerMonitor,
                Some("m1"),
                Some("m2"),
                &keys(&["m1", "m2"]),
                false
            ),
            vec![("m1".to_string(), "m2".to_string())]
        );
    }

    #[test]
    fn migration_same_primary_no_move() {
        assert!(resolve_migrations(
            Arrangement::PerMonitor,
            Arrangement::PerMonitor,
            Some("m1"),
            Some("m1"),
            &keys(&["m1", "m2"]),
            false
        )
        .is_empty());
        assert!(resolve_migrations(
            Arrangement::PerMonitor,
            Arrangement::PerMonitor,
            None,
            None,
            &keys(&["m1", "m2"]),
            false
        )
        .is_empty());
    }

    #[test]
    fn migration_span_to_span_never_moves() {
        assert!(resolve_migrations(
            Arrangement::Span,
            Arrangement::Span,
            Some("m1"),
            Some("m1"),
            &keys(&[layout::ALL_UNIT_KEY]),
            true
        )
        .is_empty());
    }

    #[test]
    fn merge_source_prefers_primary_when_it_has_current() {
        let prev = keys(&["m1", "m2"]);
        let has = |k: &str| k == "m1" || k == "m2";
        assert_eq!(
            choose_merge_source(Some("m2"), &prev, has),
            Some("m2".to_string())
        );
    }

    #[test]
    fn merge_source_falls_back_to_first_non_empty_display() {
        let prev = keys(&["m2", "m1", "m3"]);
        let has = |k: &str| k == "m3" || k == "m1";
        assert_eq!(
            choose_merge_source(Some("m2"), &prev, has),
            Some("m1".to_string())
        );
    }

    #[test]
    fn merge_source_none_when_no_display_has_current() {
        let prev = keys(&["m1", "m2"]);
        assert_eq!(choose_merge_source(Some("m1"), &prev, |_| false), None);
    }

    // ── scrub_unit_refs（DR-34 引用失效清理）──────────────────────────────

    #[test]
    fn scrub_clears_dangling_current_and_cursor_and_filters_bag() {
        let mut unit = Unit {
            key: "all".to_string(),
            current_wallpaper_id: Some("gone".to_string()),
            active_pool: Some("pool-ok".to_string()),
            order_cursor: Some("gone".to_string()),
            bag_remaining: vec!["alive".to_string(), "gone".to_string(), "gone2".to_string()],
            history: Vec::new(),
            enabled: true,
        };
        let live = |id: &str| id == "alive" || id == "pool-ok"; // 壁纸与池同集判断
        assert!(scrub_unit_refs(&mut unit, live, live));
        assert_eq!(unit.current_wallpaper_id, None);
        assert_eq!(unit.order_cursor, None);
        assert_eq!(unit.bag_remaining, vec!["alive".to_string()]);
        assert_eq!(unit.active_pool.as_deref(), Some("pool-ok"));
    }

    #[test]
    fn scrub_keeps_live_cursor_and_drops_deleted_pool() {
        let mut unit = Unit {
            key: "all".to_string(),
            current_wallpaper_id: Some("alive".to_string()),
            active_pool: Some("deleted-pool".to_string()),
            order_cursor: Some("alive".to_string()),
            bag_remaining: vec!["alive".to_string()],
            history: Vec::new(),
            enabled: true,
        };
        let paper_live = |id: &str| id == "alive";
        let pool_live = |id: &str| id != "deleted-pool";
        assert!(scrub_unit_refs(&mut unit, paper_live, pool_live));
        assert_eq!(unit.current_wallpaper_id.as_deref(), Some("alive"));
        assert_eq!(unit.order_cursor.as_deref(), Some("alive"));
        assert_eq!(unit.bag_remaining, vec!["alive".to_string()]);
        assert_eq!(unit.active_pool, None);
    }

    #[test]
    fn scrub_noop_returns_false() {
        let mut unit = Unit {
            key: "all".to_string(),
            current_wallpaper_id: Some("alive".to_string()),
            active_pool: Some("pool".to_string()),
            order_cursor: Some("alive".to_string()),
            bag_remaining: vec!["alive".to_string()],
            history: Vec::new(),
            enabled: true,
        };
        let live = |id: &str| id == "alive" || id == "pool";
        // 无任何残留需清理 → 返回 false
        assert!(!scrub_unit_refs(&mut unit, live, live));
        assert_eq!(unit.current_wallpaper_id.as_deref(), Some("alive"));
        assert_eq!(unit.active_pool.as_deref(), Some("pool"));
        assert_eq!(unit.order_cursor.as_deref(), Some("alive"));
        assert_eq!(unit.bag_remaining, vec!["alive".to_string()]);
    }

    // ── reconcile_and_align：孤儿单元保留（默认全开模型）────────────────────────

    /// 孤儿单元（已拔屏 / 编排切换不再覆盖）不应被 reconcile 降级 `enabled`，须原样保留。
    ///
    /// `reconcile_and_align` 会基于枚举到的真实显示器重建 `layout.unit_displays`，无法在
    /// 单测中注入"仅含 key_A"的布局；故选用两个绝不可能等于 Windows 显示器 id（形如
    /// `\\.\DISPLAY1`）的 key `a` / `b`——它们在当前编排下恒为孤儿，从而与测试机显示器
    /// 数量解耦，稳定断言"孤儿不被降级"。
    #[test]
    fn reconcile_keeps_orphan_unit_enabled() {
        let (handle, _dir) = handle_with_two_wallpapers();
        // 隔离测试状态：清空数据根残留，仅预置 a / b 两个孤儿单元且全开（默认全开模型）。
        let mut play = handle.playback.lock().unwrap();
        play.units.clear();
        play.ensure_unit("a".to_string()).enabled = true;
        play.ensure_unit("b".to_string()).enabled = true;
        drop(play);

        let mut layout = LayoutPlane::default();
        reconcile_and_align(&handle, Arrangement::PerMonitor, &mut layout);

        let play = handle.playback.lock().unwrap();
        assert!(play.units.contains_key("a"), "孤儿单元 a 应保留");
        assert!(play.units["a"].enabled, "孤儿单元 a 不应被降级");
        assert!(play.units.contains_key("b"), "孤儿单元 b 应保留");
        assert!(play.units["b"].enabled, "孤儿单元 b 不应被降级");
    }

    // ── set_layout_units_enabled（测试辅助：批量置位布局单元 enabled）──────────

    /// 构造含两张真实图片壁纸的调度句柄（供 has_rotatable_unit / unit_is_rotatable
    /// 集成断言）。返回的 TempDir 保持文件存活至测试结束。
    fn handle_with_two_wallpapers() -> (Arc<SchedulerHandle>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir 创建失败");
        let cm = Arc::new(
            ConfigManager::new_in_dir(dir.path().to_path_buf()).expect("配置管理器创建失败"),
        );
        // 两张真实存在的图片文件（满足 filter_candidates 的"非 Web + 文件存在"条件）。
        for (id, name) in [("w1", "w1.jpg"), ("w2", "w2.jpg")] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"test").expect("写测试壁纸文件");
            cm.add_wallpaper(mirrorstar_core::config::WallpaperEntry {
                id: id.to_string(),
                file_path: path.to_string_lossy().into_owned(),
                wallpaper_type: WallpaperType::Image,
                display_id: None,
                added_at: "0".to_string(),
                thumbnail: String::new(),
                file_size: 4,
                metadata: None,
                groups: Vec::new(),
                normalized_path: String::new(),
            })
            .expect("添加测试壁纸");
        }
        let desktop = Arc::new(Mutex::new(DesktopIntegrator::new()));
        let volume = Arc::new(Mutex::new(mirrorstar_core::VolumeControl::new_disabled()));
        let engine = Arc::new(tokio::sync::Mutex::new(WallpaperEngine::new(
            desktop.clone(),
            volume,
        )));
        (SchedulerHandle::new(cm, engine, desktop), dir)
    }

    #[test]
    fn set_layout_units_enabled_enables_all_keys() {
        let mut state = PlaybackState::default();
        // 显式预置一个关闭单元（新单元默认全开，需显式关闭以测试"重新启用"路径）。
        state.ensure_unit("b".to_string()).enabled = false;
        assert!(!state.units["b"].enabled);
        // 布局启用：不存在的新建启用、已存在关闭的重新启用（无副作用：不落盘/不唤醒）。
        set_layout_units_enabled(&mut state, &["a".to_string(), "b".to_string()]);
        assert_eq!(state.units.len(), 2);
        assert!(state.units["a"].enabled);
        assert!(state.units["b"].enabled);
    }

    // ── note_manual_set / apply_manual_anchor（手动设壁纸回写单元状态，DR-5 / DR-23）──

    #[test]
    fn apply_manual_anchor_sets_current_and_reanchors_cursor() {
        let mut state = PlaybackState::default();
        apply_manual_anchor(&mut state, "m0", "w5");
        let unit = &state.units["m0"];
        assert_eq!(unit.current_wallpaper_id.as_deref(), Some("w5"));
        assert_eq!(unit.order_cursor.as_deref(), Some("w5"), "游标应锚定该壁纸");
        assert!(unit.bag_remaining.is_empty(), "洗牌袋应清空（DR-23）");
    }

    #[test]
    fn apply_manual_anchor_clears_residual_bag_and_reanchors() {
        let mut state = PlaybackState::default();
        // 构造"先前有残留袋 / 陈旧游标"的单元（模拟「下一张」已推进过的状态）。
        {
            let unit = state.ensure_unit("m0".to_string());
            unit.current_wallpaper_id = Some("w_old".to_string());
            unit.order_cursor = Some("w_old".to_string());
            unit.bag_remaining = vec!["w1".to_string(), "w2".to_string()];
            unit.history = vec!["w0".to_string()];
        }
        apply_manual_anchor(&mut state, "m0", "w9");
        let unit = &state.units["m0"];
        assert_eq!(unit.current_wallpaper_id.as_deref(), Some("w9"));
        assert_eq!(unit.order_cursor.as_deref(), Some("w9"), "陈旧游标应被重锚");
        assert!(unit.bag_remaining.is_empty(), "残留袋应清空（DR-23）");
        // 历史栈不写——保持既有「上一张」语义不变。
        assert_eq!(
            unit.history,
            vec!["w0".to_string()],
            "apply_manual_anchor 不应改动历史栈"
        );
    }

    #[test]
    fn layout_units_enabled_yields_rotatable_and_disabled_unit_excluded() {
        let (handle, _dir) = handle_with_two_wallpapers();
        // 清空可能来自 data_root 的残留，隔离测试状态（只读，不落盘）。
        handle.playback.lock().unwrap().units.clear();

        let layout = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("a"));
        // 单元默认全关 → 无可轮换单元。
        assert!(!has_rotatable_unit(&handle, &layout));

        // 联动启用两个布局单元 → 池 ≥2 张时判定可轮换。
        {
            let mut play = handle.playback.lock().unwrap();
            set_layout_units_enabled(&mut play, &["a".to_string(), "b".to_string()]);
        }
        assert!(has_rotatable_unit(&handle, &layout));
        assert!(unit_is_rotatable(&handle, "a"));
        assert!(unit_is_rotatable(&handle, "b"));

        // 单独关闭 b → 该单元不参与；其余开启单元（a）仍参与 → 全局仍可触发。
        {
            let mut play = handle.playback.lock().unwrap();
            play.units.get_mut("b").unwrap().enabled = false;
        }
        assert!(!unit_is_rotatable(&handle, "b"), "被关闭单元不应参与轮换");
        assert!(unit_is_rotatable(&handle, "a"), "其它开启单元仍应参与");
        assert!(has_rotatable_unit(&handle, &layout));

        // 全关 → 皆不参与，全局不再可触发。
        {
            let mut play = handle.playback.lock().unwrap();
            play.units.get_mut("a").unwrap().enabled = false;
        }
        assert!(!has_rotatable_unit(&handle, &layout));
        assert!(!unit_is_rotatable(&handle, "a"));
        assert!(!unit_is_rotatable(&handle, "b"));
    }

    // ── 原子交换互斥标志（ATOMIC_SWAP_IN_PROGRESS）测试 ─────────────

    /// 串行化读写全局 `ATOMIC_SWAP_IN_PROGRESS` 的测试。
    ///
    /// 该标志是进程级全局静态量，cargo test 默认多线程并行执行；若多个测试同时
    /// 置位/复位会互相干扰。所有操作该标志的测试必须先获取此锁，保证同一时刻
    /// 只有一个测试读写全局标志。guard 的 RAII Drop 在测试结束（含 panic）时自动
    /// 复位，与锁配合确保不污染后续测试。
    static ATOMIC_SWAP_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 测试 a：`AtomicSwapInProgressGuard` 置位/复位。
    ///
    /// guard 存活期间 `atomic_swap_in_progress()`（state.rs 的只读查询函数）为 true；
    /// guard drop 后为 false。
    #[test]
    fn test_atomic_swap_guard_sets_and_resets_flag() {
        let _lock = ATOMIC_SWAP_TEST_LOCK.lock().unwrap();
        // 进入时标志应为 false（上一测试经 guard Drop 复位；并行场景由锁串行化保证）。
        assert!(
            !crate::state::atomic_swap_in_progress(),
            "进入测试时全局标志应为 false"
        );
        {
            let _guard = AtomicSwapInProgressGuard::new();
            assert!(
                crate::state::atomic_swap_in_progress(),
                "guard 存活期间标志应为 true"
            );
        }
        assert!(
            !crate::state::atomic_swap_in_progress(),
            "guard drop 后标志应复位为 false"
        );
    }

    /// 测试 a（panic 路径）：guard 的 Drop 保证 panic 展开时同样自动复位，
    /// 不残留 true 卡死后续全屏处置。
    #[test]
    fn test_atomic_swap_guard_resets_flag_on_panic() {
        let _lock = ATOMIC_SWAP_TEST_LOCK.lock().unwrap();
        let result = std::panic::catch_unwind(|| {
            let _guard = AtomicSwapInProgressGuard::new();
            assert!(crate::state::atomic_swap_in_progress());
            panic!("模拟原子交换路径中途 panic");
        });
        assert!(result.is_err(), "闭包应因模拟 panic 返回 Err");
        assert!(
            !crate::state::atomic_swap_in_progress(),
            "guard Drop 应保证 panic 展开后自动复位"
        );
    }

    /// 测试 b：跳过决策判定条件。
    ///
    /// state.rs 的 `terminate_all_fast_blocking` / `resume_all_fast_blocking` 在
    /// `atomic_swap_in_progress()` 为 true 时跳过本次全屏终止/恢复并 warn 返回 None
    /// （与"锁忙跳过"语义一致，调用方不更新状态，事件会重复触发）。本测试验证该
    /// 判定条件的置位/复位行为：guard 存活期间为 true（跳过分支命中），drop 后为
    /// false（跳过分支不命中）。两函数本体因 SHARED_ENGINE 全局未设置（非测试
    /// 环境）无法直接调用，跳过分支的判定条件即 `atomic_swap_in_progress()` 的返回值。
    #[test]
    fn test_atomic_swap_flag_skip_decision() {
        let _lock = ATOMIC_SWAP_TEST_LOCK.lock().unwrap();
        // 未置位：跳过分支不命中，继续走正常路径。
        assert!(!crate::state::atomic_swap_in_progress());
        let guard = AtomicSwapInProgressGuard::new();
        // 置位期间：跳过分支命中（两函数检测到 true 时 warn 并返回 None）。
        assert!(crate::state::atomic_swap_in_progress());
        drop(guard);
        // 复位后：跳过分支不再命中。
        assert!(!crate::state::atomic_swap_in_progress());
    }

    /// 测试 c：计数语义——并发交换必须全部结束才复位为 false。
    ///
    /// 手动设壁纸与轮播可能在不同显示器并发交换：先结束的守卫不能把仍在进行的交换
    /// 误标为"已结束"。guard A/B 同时存活 → 计数 2（true）；drop A → 计数 1（仍 true）；
    /// drop B → 计数 0（false）。
    #[test]
    fn test_atomic_swap_flag_counts_concurrent_swaps() {
        let _lock = ATOMIC_SWAP_TEST_LOCK.lock().unwrap();
        assert!(!crate::state::atomic_swap_in_progress());
        let guard_a = AtomicSwapInProgressGuard::new();
        let guard_b = AtomicSwapInProgressGuard::new();
        assert!(
            crate::state::atomic_swap_in_progress(),
            "两个守卫同时存活时计数应 > 0"
        );
        drop(guard_a);
        assert!(
            crate::state::atomic_swap_in_progress(),
            "仅 drop 一个守卫后仍有交换进行中，应保持 true"
        );
        drop(guard_b);
        assert!(
            !crate::state::atomic_swap_in_progress(),
            "全部守卫 drop 后计数归零，应复位为 false"
        );
    }

    // ── prev_wallpaper（上一张回退，边界 1/3/8/9）测试 ──────────────────
    //
    // 循环主体提取为 `pop_history_until_applied`（apply 注入闭包），单测用假 apply
    // 覆盖边界语义，无需构造 Tauri App。历史依据：测试中构造真实 Wry App
    // （`tauri::Builder::default().build(...)`）或 `tauri::test::mock_app()` 都会
    // 单态化 Builder::build 海量代码，触发 rustc 1.98 LLVM 优化 ICE（write.rs:847）
    // 且产物加载即崩 0xc0000139，故不构造 App、直接测循环主体。
    // "目标已删除"在真实路径由 `apply_wallpaper_to_unit` 的 `get_wallpaper` 短路
    // （warn "轮换目标壁纸已不存在，跳过" → `UnitApplyResult::Failed`）体现；循环层
    // 统一抽象为 "Failed（真失败）继续 pop、Busy（瞬时忙碌）恢复入栈返回 None"。

    #[tokio::test]
    async fn prev_wallpaper_empty_history_returns_none() {
        let (handle, _dir) = handle_with_two_wallpapers();
        // 隔离测试状态（清除可能来自 data_root 的残留 playback）。
        {
            let mut play = handle.playback.lock().unwrap();
            play.units.clear();
            play.ensure_unit("a".to_string());
        }

        let result = pop_history_until_applied(&handle.playback, "a", |_t| async move {
            UnitApplyResult::Failed
        })
        .await;
        assert!(result.is_none(), "无历史时应返回 None（无上一张）");

        // 无副作用：历史保持空、current 不变
        let play = handle.playback.lock().unwrap();
        assert!(play.units["a"].history.is_empty());
        assert!(play.units["a"].current_wallpaper_id.is_none());
    }

    #[tokio::test]
    async fn prev_wallpaper_pops_lifo_and_continues_after_deleted() {
        let (handle, _dir) = handle_with_two_wallpapers();
        {
            let mut play = handle.playback.lock().unwrap();
            play.units.clear();
            // 按消费时间序入栈：oldest → middle → newest（栈顶 = newest）
            let unit = play.ensure_unit("a".to_string());
            unit.history = vec!["oldest".into(), "middle".into(), "newest".into()];
        }

        let attempts = Arc::new(Mutex::new(Vec::<String>::new()));
        let attempts_cb = attempts.clone();
        let result = pop_history_until_applied(&handle.playback, "a", move |t| {
            let attempts = attempts_cb.clone();
            async move {
                attempts.lock().unwrap_or_else(|e| e.into_inner()).push(t);
                UnitApplyResult::Failed // 全部 apply 失败（含目标已删除）→ 继续 pop
            }
        })
        .await;
        assert!(result.is_none(), "目标全部失败 → 回退 None");

        // 后入先出：newest → middle → oldest 逐个被尝试（均失败跳过继续）
        assert_eq!(
            *attempts.lock().unwrap(),
            vec!["newest", "middle", "oldest"],
            "应后入先出弹出，且跳过失败目标继续 pop"
        );
        // prev 消费即不放回：栈已全部弹出
        let play = handle.playback.lock().unwrap();
        assert!(play.units["a"].history.is_empty());
    }

    #[tokio::test]
    async fn prev_wallpaper_skips_failed_then_tries_existing() {
        let (handle, _dir) = handle_with_two_wallpapers();
        {
            let mut play = handle.playback.lock().unwrap();
            play.units.clear();
            // 栈顶 = deleted（apply 失败 / 已删除 → 跳过）；栈底 = w1（apply 成功）。
            // Vec::pop 自尾部弹出：vec![底, 顶] = vec!["w1", "deleted"]。
            let unit = play.ensure_unit("a".to_string());
            unit.history = vec!["w1".into(), "deleted".into()];
        }

        let result = pop_history_until_applied(&handle.playback, "a", |t| async move {
            if t == "w1" {
                UnitApplyResult::Applied
            } else {
                UnitApplyResult::Failed
            }
        })
        .await;
        assert_eq!(result.as_deref(), Some("w1"), "跳过失败目标后命中可用目标");
        let play = handle.playback.lock().unwrap();
        assert!(play.units["a"].history.is_empty());
    }

    #[tokio::test]
    async fn prev_wallpaper_busy_restores_entry_and_returns_none() {
        let (handle, _dir) = handle_with_two_wallpapers();
        {
            let mut play = handle.playback.lock().unwrap();
            play.units.clear();
            let unit = play.ensure_unit("a".to_string());
            unit.history = vec!["w1".into()];
        }

        // 全部 apply 返回 Busy（显示器被并发换图占用，瞬时态）→ 不吞历史：
        // 条目恢复入栈、返回 None（本次无上一张，稍后重试仍可命中）。
        let result =
            pop_history_until_applied(
                &handle.playback,
                "a",
                |_t| async move { UnitApplyResult::Busy },
            )
            .await;
        assert!(result.is_none(), "Busy 时应返回 None（无上一张）");

        let play = handle.playback.lock().unwrap();
        assert_eq!(
            play.units["a"].history,
            vec!["w1".to_string()],
            "Busy 不应吞掉历史条目，应恢复入栈待重试"
        );
    }

    #[tokio::test]
    async fn prev_wallpaper_applied_consumes_only_top_entry() {
        let (handle, _dir) = handle_with_two_wallpapers();
        {
            let mut play = handle.playback.lock().unwrap();
            play.units.clear();
            let unit = play.ensure_unit("a".to_string());
            unit.history = vec!["w1".into(), "w2".into()]; // 栈顶 = w2
        }

        // 第一次尝试：w2 命中（Applied）→ 仅消费 w2；w1 仍留在栈内可后续回退。
        let result = pop_history_until_applied(&handle.playback, "a", |t| async move {
            if t == "w2" {
                UnitApplyResult::Applied
            } else {
                UnitApplyResult::Failed
            }
        })
        .await;
        assert_eq!(result.as_deref(), Some("w2"));
        let play = handle.playback.lock().unwrap();
        assert_eq!(play.units["a"].history, vec!["w1".to_string()]);
    }

    /// 源标记回归测试（沿用 ST-006 / include_str! 先例：构造真实 Tauri App 会触发
    /// LLVM ICE / 0xc0000139）。锁定"连续 prev 不再震荡"的关键约束：
    /// ① prev 的 apply 以 `record_history = false` 调用（不把正在离开的壁纸压栈）；
    /// ② 旋转类路径（boot Restore / 定时与手动 next 的 sample）以 `true` 调用（旧壁纸
    ///    入栈成为"上一张"候选）；
    /// ③ 入栈动作被 `record_history &&` 门控（三者任一被误删都会破坏逐级回退语义）。
    #[test]
    fn prev_does_not_record_history_to_avoid_double_click_oscillation() {
        let src = include_str!("scheduler.rs");
        // prev 路径传 false
        assert!(
            src.contains(
                "apply_wallpaper_to_unit(self, plane, key, &t, /* record_history = */ false, app)"
            ),
            "prev 回退必须用 record_history=false（不把离开的壁纸再入栈，否则连续 prev 震荡）"
        );
        // 旋转类调用方传 true
        assert!(
            src.contains("apply_wallpaper_to_unit(&handle, layout, &key, &id, /* record_history = */ true, app)"),
            "boot Restore 路径应记录历史（true）"
        );
        assert!(
            src.contains("apply_wallpaper_to_unit(&handle, layout, key, &target, /* record_history = */ true, app)"),
            "轮换/手动 next 的 sample 路径应记录历史（true）"
        );
        // 入栈被 record_history 门控
        assert!(
            src.contains("if record_history && u.current_wallpaper_id"),
            "入栈必须以 record_history 门控（否则 prev 也会入栈）"
        );
    }

    // ── 纯净壁纸模式轮换抑制契约（DR-9 Layer 2）────────────────────────────

    /// DR-9 Layer 2：轮换排期处、到点前复核处、手动"下一张"分支与活跃池切换
    /// 立即换图分支四处门控均须含纯模式判断，使模式运行期间既不安排、也不触达
    /// 定时轮换，且手动换图 / 切池换图亦被抑制。
    #[test]
    fn rotation_gates_check_pure_mode() {
        let source = include_str!("scheduler.rs");
        // 运行期拼接搜索串，避免 include_str! 把测试自身的字面量计入匹配
        let schedule_gate = [
            "let suppressed = mirrorstar_core::pure_mode::",
            "is_active() || {",
        ]
        .join("");
        let recheck_gate = [
            "let suppressed_now = mirrorstar_core::pure_mode::",
            "is_active() || {",
        ]
        .join("");
        let manual_gate = ["if mirrorstar_core::pure_mode::", "is_active() {"].join("");
        let needle = ["mirrorstar_core::pure_mode::", "is_active()"].join("");

        // 三处门控写法各异，逐处校验精确上下文（防止统计次数时被同形重复写法蒙混）。
        assert!(
            source.contains(&schedule_gate),
            "轮换排期处应含门控上下文 {schedule_gate}"
        );
        assert!(
            source.contains(&recheck_gate),
            "到点前复核处应含门控上下文 {recheck_gate}"
        );
        assert!(
            source.contains(&manual_gate),
            "手动『下一张』分支应含门控上下文 {manual_gate}"
        );

        // 数量契约：恰好四处轮换门控（排期 / 到点复核 / 手动下一张 / 切池立即换图）。
        let count = source.matches(&needle).count();
        assert_eq!(
            count, 4,
            "排期处、到点前复核处、手动『下一张』与活跃池切换换图四处轮换门控均应含 {needle}，实际出现 {count} 次"
        );
    }

    // ── 多屏排列切换即时重建 ───────────────────────────────────────

    #[test]
    fn arrangement_changed_short_circuits_on_same_value() {
        // 同值排列不触发重建（避免无谓重建 / 闪屏）；异值触发。
        assert!(!arrangement_changed(Arrangement::Span, Arrangement::Span));
        assert!(!arrangement_changed(
            Arrangement::PerMonitor,
            Arrangement::PerMonitor
        ));
        assert!(!arrangement_changed(
            Arrangement::AllSame,
            Arrangement::AllSame
        ));
        assert!(arrangement_changed(
            Arrangement::PerMonitor,
            Arrangement::Span
        ));
        assert!(arrangement_changed(
            Arrangement::AllSame,
            Arrangement::PerMonitor
        ));
    }

    #[test]
    fn stale_renderer_displays_returns_uncovered_ids() {
        let layout = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("a"));
        // c 不在新布局覆盖范围内 → stale。
        let active = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(
            stale_renderer_displays(&active, &layout),
            vec!["c".to_string()]
        );
        // 全部被覆盖 → 无 stale（排列切换时通常如此，不产生多余关闭）。
        let covered = vec!["a".to_string(), "b".to_string()];
        assert!(stale_renderer_displays(&covered, &layout).is_empty());
    }

    #[test]
    fn stale_renderer_displays_all_stale_on_empty_layout() {
        // 新布局无任何单元（无显示器）→ 全部活跃渲染器均 stale。
        let layout = layout_with(Arrangement::Span, &[], None);
        let active = vec!["a".to_string()];
        assert_eq!(
            stale_renderer_displays(&active, &layout),
            vec!["a".to_string()]
        );
    }

    // ── 显示器热插拔检测 ───────────────────────────────────────────

    #[test]
    fn display_set_changed_ignores_order_but_detects_add_remove_swap() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        let base = ids(&["d1", "d2"]);

        // 相同集合（含顺序不同）→ 不视为变化（同值短路）。
        assert!(!display_set_changed(&base, &ids(&["d1", "d2"])));
        assert!(!display_set_changed(&base, &ids(&["d2", "d1"])));

        // 新增 / 删除 → 变化。
        assert!(display_set_changed(&base, &ids(&["d1", "d2", "d3"])));
        assert!(display_set_changed(&ids(&["d1", "d2", "d3"]), &base));

        // 数量不变但 id 变化（换屏）→ 变化。
        assert!(display_set_changed(&base, &ids(&["d1", "d9"])));

        // 空 ↔ 非空。
        assert!(display_set_changed(&[], &base));
        assert!(display_set_changed(&base, &[]));
        assert!(!display_set_changed(&[], &[]));
    }

    /// 最小测试渲染器（无窗口，`hwnd() = None` 跳过 WorkerW 嵌入），用于驱动引擎侧
    /// 渲染器注册 / 关闭，验证排列切换重建后的渲染器集合。
    struct TestRenderer {
        state: mirrorstar_core::wallpaper::WallpaperState,
    }

    impl TestRenderer {
        fn new() -> Self {
            Self {
                state: mirrorstar_core::wallpaper::WallpaperState::Playing,
            }
        }
    }

    impl WallpaperRenderer for TestRenderer {
        fn play(&mut self) -> Result<(), MirrorStarError> {
            self.state = mirrorstar_core::wallpaper::WallpaperState::Playing;
            Ok(())
        }
        fn pause(&mut self) -> Result<(), MirrorStarError> {
            self.state = mirrorstar_core::wallpaper::WallpaperState::Paused;
            Ok(())
        }
        fn resume(&mut self) -> Result<(), MirrorStarError> {
            self.state = mirrorstar_core::wallpaper::WallpaperState::Playing;
            Ok(())
        }
        fn set_position(
            &mut self,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) -> Result<(), MirrorStarError> {
            Ok(())
        }
        fn terminate(&mut self) -> Result<(), MirrorStarError> {
            self.state = mirrorstar_core::wallpaper::WallpaperState::Terminated;
            Ok(())
        }
        fn hwnd(&self) -> Option<windows::Win32::Foundation::HWND> {
            None
        }
        fn state(&self) -> mirrorstar_core::wallpaper::WallpaperState {
            self.state
        }
    }

    /// 排列切换重建的渲染器集合侧写：`close_stale_renderers` 只关闭"不再属于新布局"
    /// 的渲染器，保留仍在布局内的渲染器。
    ///
    /// 直接驱动引擎侧辅助函数，不构造 Tauri App——本模块既有说明：构造 App 会单态化
    /// `Builder::build` 海量代码，触发 rustc LLVM 优化 ICE（write.rs:847）且产物加载
    /// 即崩 0xc0000139。`apply_wallpaper_to_unit` 的"按单元重新应用"路径依赖 App 与
    /// 真实渲染器构建，此处以纯函数 `stale_renderer_displays` + 引擎关闭行为等价覆盖。
    #[tokio::test]
    async fn close_stale_renderers_closes_only_uncovered() {
        let (handle, _dir) = handle_with_two_wallpapers();
        {
            let mut engine = handle.engine.lock().await;
            for id in ["a", "b"] {
                let source = WallpaperSource::File(format!("/test/{id}.mp4"));
                engine
                    .embed_and_register_renderer(
                        Box::new(TestRenderer::new()),
                        id,
                        &source,
                        WallpaperType::Video,
                    )
                    .expect("注册测试渲染器");
            }
            assert!(engine.has_wallpaper("a"));
            assert!(engine.has_wallpaper("b"));
        }

        // 新布局仅覆盖 a（b 不再属于新布局）→ 仅 b 的渲染器应被关闭。
        let layout = layout_with(Arrangement::PerMonitor, &["a"], Some("a"));
        close_stale_renderers(&handle, &layout).await;

        let engine = handle.engine.lock().await;
        assert!(engine.has_wallpaper("a"), "仍属于新布局的渲染器应保留");
        assert!(!engine.has_wallpaper("b"), "不再属于新布局的渲染器应被关闭");
    }
}
