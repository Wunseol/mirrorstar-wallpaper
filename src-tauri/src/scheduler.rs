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

use std::collections::{BTreeMap, HashMap, HashSet};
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
use mirrorstar_core::ui_proto::events as ui_events;
use mirrorstar_core::{
    AppConfig, Arrangement, ConfigManager, DesktopIntegrator, MirrorStarError, ScalingMode,
    WallpaperEngine, WallpaperSource, WallpaperType,
};
use tauri::Emitter;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

/// `wallpaper-rotated` 事件来源（SD-49）：UI 仅对自动轮换弹「已自动切换壁纸」，
/// 手动操作 / 开机恢复不弹该提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RotateSource {
    /// 定时 / 删除补位等自动轮换
    Auto,
    /// 手动下一张 / 上一张 / 切换活跃池
    Manual,
    /// 开机恢复 / 开机推进
    Boot,
}

impl RotateSource {
    fn as_str(self) -> &'static str {
        match self {
            RotateSource::Auto => "auto",
            RotateSource::Manual => "manual",
            RotateSource::Boot => "boot",
        }
    }
}

/// `wallpaper-rotated` 事件负载（DR-30）。
#[derive(serde::Serialize, Clone)]
pub struct RotatedPayload {
    pub key: String,
    pub wallpaper_id: String,
    /// 事件来源（SD-49）：`auto` / `manual` / `boot`
    pub source: &'static str,
}

/// 调度器唤醒信号（SD-20）：单消费者无界通道，通知带缓冲、不丢失。
///
/// 原实现为 `Arc<tokio::sync::Notify>`：`notify_waiters()` 不保存许可，主循环忙碌
///（`rotate_all` / `rebuild_for_layout` 等数秒）期间发出的唤醒会直接丢失，导致新
/// 配置 / 池变更本轮不生效、采样器未失效。改为 unbounded mpsc：通知入队即被保留，
/// 主循环在 `select!` 中接收并在 `Why::Wake` 合并处理后回顶部重读配置。
/// 对外保留同名 `notify_waiters()`，所有调用点无需修改。
pub struct SchedulerWake {
    tx: UnboundedSender<()>,
}

impl SchedulerWake {
    fn new() -> (Self, UnboundedReceiver<()>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    /// 发送一次唤醒（无界通道 `send` 仅接收端关闭时失败——调度器任务退出后——静默忽略）。
    pub fn notify_waiters(&self) {
        let _ = self.tx.send(());
    }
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
    /// 通道有缓冲，避免主循环忙碌时丢失请求。
    pub pool_apply_tx: UnboundedSender<String>,
    /// 唤醒信号：config / 暂停 / 池成员 / 编排变化 → `notify_waiters()`（SD-20 缓冲不丢失）。
    pub wake: Arc<SchedulerWake>,

    config_manager: Arc<ConfigManager>,
    engine: Arc<tokio::sync::Mutex<WallpaperEngine>>,
    desktop: Arc<Mutex<DesktopIntegrator>>,
    /// 手动请求接收端，由 `start()` 取出交给主循环任务。
    manual_rx: Mutex<Option<UnboundedReceiver<Option<String>>>>,
    /// 活跃池"立即换图"接收端，由 `start()` 取出交给主循环任务。
    pool_apply_rx: Mutex<Option<UnboundedReceiver<String>>>,
    /// 唤醒信号接收端，由 `start()` 取出交给主循环任务。
    wake_rx: Mutex<Option<UnboundedReceiver<()>>>,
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
        let (wake, wake_rx) = SchedulerWake::new();
        Arc::new(Self {
            playback,
            store,
            manual_tx,
            pool_apply_tx,
            wake: Arc::new(wake),
            config_manager,
            engine,
            desktop,
            manual_rx: Mutex::new(Some(manual_rx)),
            pool_apply_rx: Mutex::new(Some(pool_apply_rx)),
            wake_rx: Mutex::new(Some(wake_rx)),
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
            let wake_rx = match handle.wake_rx.lock().map(|mut r| r.take()) {
                Ok(Some(rx)) => rx,
                _ => {
                    tracing::error!("调度器：唤醒通道接收端已被取走或锁中毒，跳过主循环");
                    return;
                }
            };
            run_loop(handle, app, manual_rx, pool_apply_rx, wake_rx).await;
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
        let in_active_pool = self.active_pool_contains(key, wallpaper_id);
        {
            let mut play = self.playback.lock().unwrap_or_else(|e| e.into_inner());
            apply_manual_anchor(&mut play, key, wallpaper_id, in_active_pool);
        }
        self.flush_playback();
    }

    /// `wallpaper_id` 是否属于 `key` 单元当前生效池的候选（SD-40 / DR-23）。
    ///
    /// 显式池按 `member_ids`，隐式池（`active_pool = None`）按隐式「全部」池
    /// （壁纸库全部条目）；未知单元按隐式池处理。
    fn active_pool_contains(&self, key: &str, wallpaper_id: &str) -> bool {
        let active_pool = {
            let play = self.playback.lock().unwrap_or_else(|e| e.into_inner());
            play.units.get(key).and_then(|u| u.active_pool.clone())
        };
        build_pool_entries(&self.config_manager, active_pool.as_deref())
            .iter()
            .any(|e| e.id == wallpaper_id)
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
        // SD-09：纯净壁纸模式门控（与下一张 / 切池立即换图一致）。模式内壁纸窗口
        // 已摘出置顶，prev 走 Legacy 路由会关闭并重建渲染器，破坏置顶 / 回嵌契约。
        if mirrorstar_core::pure_mode::is_active() {
            tracing::info!(
                key,
                "纯净壁纸模式运行中，跳过手动『上一张壁纸』（模式内画面与置顶状态保持）"
            );
            return None;
        }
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
        // SD-21：prev 成功后同步重锚（游标 = 目标、清袋）。否则游标仍停留在离开的
        // 旧 current 上，随后「下一张」会从旧位置继续（顺序循环 C → 上一张 B → 下一张
        // 得到 A 而非 C）。历史栈不改动（已由 pop 消费）。
        {
            let in_active_pool = self.active_pool_contains(key, &target);
            let mut play = self.playback.lock().unwrap_or_else(|e| e.into_inner());
            apply_manual_anchor(&mut play, key, &target, in_active_pool);
        }
        emit_rotated(app, key, &target, RotateSource::Manual);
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
/// 把 `key` 单元的当前壁纸置为 `wallpaper_id`，并清空洗牌袋。
///
/// SD-40 / DR-23：仅当 `in_active_pool`（目标属于该单元当前池候选）时把顺序游标锚定到
/// `wallpaper_id`；池外壁纸只更新当前壁纸并清袋，**游标保持不动**（否则游标指向池外
/// id，下一次顺序采样会被当作「游标失效」前跳到池首，破坏既有顺序）。
/// 不改动历史栈——保持既有「上一张」语义不变（DR-5 锚点）。
fn apply_manual_anchor(
    play: &mut PlaybackState,
    key: &str,
    wallpaper_id: &str,
    in_active_pool: bool,
) {
    let unit = play.ensure_unit(key.to_string());
    unit.current_wallpaper_id = Some(wallpaper_id.to_string());
    unit.bag_remaining.clear();
    if in_active_pool {
        unit.order_cursor = Some(wallpaper_id.to_string());
    }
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
    mut wake_rx: UnboundedReceiver<()>,
) {
    // 启动阶段：读配置 + 对账 + 对齐单元 + 开机解析一次（设计 §16）。
    let cfg = handle.config_manager.get_config();
    let mut layout = LayoutPlane::default();
    let _ = reconcile_and_align(&handle, cfg.arrangement, &mut layout);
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

    // 显示器热插拔 / 拓扑变化检测（SD-10）：以启动时枚举结果初始化"已知快照"，
    // 快照纳入 id + 分辨率 + 位置 + DPI + 主屏标记；此后每 3 秒轮询一次（Windows 侧
    // 消息窗口为 message-only 窗口，收不到 WM_DISPLAYCHANGE 广播，故用轮询）。
    // 错过 tick 直接跳过，不补跑。
    let initial_displays = enumerate_displays(&handle);
    // SD-26：启动时清理上次会话残留的缩放孤儿键（例如显示器在应用关闭期间拔出）。
    prune_orphan_scaling_modes_for_displays(&handle, &initial_displays).await;
    let mut known_display_topology: Vec<String> = display_topology_snapshot(&initial_displays);
    let mut display_check = tokio::time::interval(Duration::from_secs(3));
    display_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // SD-17：纯净模式期间检出的拓扑变化置 pending，退出模式后强制补一次布局重建
    // （即使布局形状签名未变，例如仅分辨率 / 位置变化，也需重建以重定位窗口）。
    let mut pending_layout_rebuild = false;

    loop {
        // 每次醒来重读配置（热重载 / config 命令 / watcher 均落在此处生效）。
        let cfg = handle.config_manager.get_config();
        // SD-17：纯净模式内布局冻结——不推进 `applied_arrangement`、不对账 / 迁移、
        // 不调用 `rebuild_for_layout`（其 `close_stale_renderers` 会关闭已被摘出置顶的
        // 窗口，使 `PureModeState.lifted` 留下失效句柄）。退出编排会唤醒调度器，
        // 届时按最新配置与拓扑补做（arr_changed / 形状签名变化 / pending 标记均会触发）。
        if !mirrorstar_core::pure_mode::is_active() {
            // 多屏排列变更即时生效：同步引擎排列 → 对齐布局 → 立即按新布局
            // 重建渲染器（关闭不再属于新布局的渲染器，并按各单元当前壁纸重新应用；不重新
            // 采样，不改变用户当前壁纸）。排列未变化时不触发任何重建，避免无谓重建/闪屏。
            let arr_changed = arrangement_changed(applied_arrangement, cfg.arrangement);
            if arr_changed {
                applied_arrangement = cfg.arrangement;
                handle.engine.lock().await.set_arrangement(cfg.arrangement);
            }
            // SD-11：除排列外，主屏变化（Windows 切换主显示器 / 拔掉主屏由系统提升）或
            // 单元→显示器分配变化同样改变布局形状，必须按新布局重建渲染器并通知 UI；
            // 此前只比较 Arrangement，画面与单元状态会脱节。
            let prev_layout_shape = layout_shape_signature(&layout);
            let outcome = reconcile_and_align(&handle, cfg.arrangement, &mut layout);
            if outcome.changed {
                handle.flush_playback();
            }
            let layout_changed = arr_changed
                || pending_layout_rebuild
                || layout_shape_signature(&layout) != prev_layout_shape;
            if layout_changed {
                pending_layout_rebuild = false;
                rebuild_for_layout(&handle, &layout, &app).await;
                // 布局/单元迁移已完成：通知 UI 重新拉取单元状态，避免继续显示迁移前快照。
                emit_units_changed(&app);
            }
            // SD-02（根治）：仅对「本轮 reconcile 中因壁纸被删而清空 current」的 live 单元
            // 立即补位，且遵循 DR-21 同口径门控（轮换启用 + 单元启用）。不会误伤从未设置过
            // 壁纸的空单元（例如首次安装后仅添加壁纸时被 wake 唤醒），轮换关闭时保持手动控制。
            if !outcome.cleared_current_keys.is_empty() {
                refill_scrubbed_current_units(
                    &handle,
                    &layout,
                    &app,
                    &outcome.cleared_current_keys,
                )
                .await;
                handle.flush_playback();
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
            // SD-20：唤醒改为缓冲通道（SchedulerWake），通知不会在主循环忙碌时丢失。
            _ = wake_rx.recv() => Why::Wake,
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
                // SD-20：合并排队中的重复唤醒（一次失效重建 + 重算 deadline 即可覆盖）。
                while wake_rx.try_recv().is_ok() {}
                // config / 暂停 / 池成员 / 编排变化：整体失效重建（DR-23）+ 重算 deadline。
                // 失效按当前 layout 执行（循环顶部已完成对账，避免按旧 layout 失效）。
                invalidate_all_samplers(&handle, &layout);
                next_rotation = None;
            }
            Why::DisplayCheck => {
                // SD-10：拓扑快照纳入几何（分辨率 / DPI / 相对位置 / 主屏标记），
                // 不再只比 id 集合。检测调用的是实时枚举（不走 5s 缓存），检测前
                // 仍失效缓存以确保随后 reconcile / 嵌入 / arrangement_window_rects
                // 不沿用旧拓扑缓存。
                {
                    let mut desktop = handle.desktop.lock().unwrap_or_else(|e| e.into_inner());
                    desktop.invalidate_display_cache();
                }
                let displays = enumerate_displays(&handle);
                // SD-28：枚举瞬时失败会返回空列表，不得当作"全部显示器被拔出"进入
                // 拓扑变化分支（否则空布局 → close_stale_renderers 关闭全部渲染器 +
                // 全量重建，所有壁纸闪断）。空快照视为无效，跳过本轮检测并保留已知
                // 拓扑，下一次 tick 再判。
                if !display_snapshot_usable(&displays) {
                    tracing::warn!(
                        "显示器枚举返回空列表（疑似瞬时失败），跳过本轮拓扑检测（保留已知拓扑与现有壁纸）"
                    );
                    continue;
                }
                let current_topology = display_topology_snapshot(&displays);
                if display_topology_changed(&known_display_topology, &current_topology) {
                    known_display_topology = current_topology;
                    // 拓扑变化：桌面集成器缓存已在检测前失效；额外失效 SCREEN_SIZE
                    // 全局分辨率缓存（GDI 渲染器仅靠 GDI 窗口消息失效，WorkerW 子窗口
                    // 可能收不到），确保后续重建读取新分辨率。
                    mirrorstar_core::wallpaper::invalidate_screen_size_cache();
                    // SD-26：拓扑变化后清理已消失显示器的缩放映射孤儿键（保留 "all"），
                    // 持久化并同步引擎记忆，避免显示器 id 复用继承旧缩放。
                    prune_orphan_scaling_modes_for_displays(&handle, &displays).await;
                    // SD-17：纯净模式内布局冻结——只记录新拓扑并通知 UI，不 reconcile /
                    // 不重建（`close_stale_renderers` 会关闭已摘出的置顶窗口），置 pending
                    // 待退出模式（退出编排唤醒调度器）后补做。
                    if mirrorstar_core::pure_mode::is_active() {
                        pending_layout_rebuild = true;
                        if let Err(e) = app.emit(ui_events::DISPLAYS_CHANGED, &displays) {
                            tracing::warn!(
                                error = %e,
                                "推送 displays-changed 事件失败（UI 侧显示器列表可能滞后）"
                            );
                        }
                        next_rotation = None;
                        continue;
                    }
                    // 拓扑变化发生在 `tokio::select!` 等待期，循环顶部的 reconcile 用的是
                    // 旧显示器集 → 此处 layout 已过期。重建前必须按新显示器集重新对账，
                    // 否则 `rebuild_for_layout` 无法关闭已拔出显示器的渲染器（残留 / 可能
                    // 回写），且下一轮顶部虽修正 layout 也不会再重建（无自愈）。
                    let outcome = reconcile_and_align(&handle, cfg.arrangement, &mut layout);
                    if outcome.changed {
                        handle.flush_playback();
                    }
                    // 按新布局即时重建（关闭已拔出显示器的渲染器，按新几何重定位窗口，
                    // 并按各单元当前壁纸重新应用）。
                    if let Err(e) = app.emit(ui_events::DISPLAYS_CHANGED, &displays) {
                        tracing::warn!(
                            error = %e,
                            "推送 displays-changed 事件失败（UI 侧显示器列表可能滞后）"
                        );
                    }
                    invalidate_all_samplers(&handle, &layout);
                    next_rotation = None;
                    rebuild_for_layout(&handle, &layout, &app).await;
                    // 拓扑变化可能伴随主屏提升 / 布局形状变化（SD-11）：同步通知 UI 单元状态。
                    emit_units_changed(&app);
                    if !outcome.cleared_current_keys.is_empty() {
                        refill_scrubbed_current_units(
                            &handle,
                            &layout,
                            &app,
                            &outcome.cleared_current_keys,
                        )
                        .await;
                    }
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
                                sample_and_apply_unit(
                                    &handle,
                                    &layout,
                                    &k,
                                    &app,
                                    RotateSource::Manual,
                                )
                                .await;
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
                    apply_unit_pool_now(&handle, &layout, &k, &app, RotateSource::Manual).await;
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
/// - `PerMonitor → PerMonitor`（主屏切换）与其余：无迁移（单元按显示器 id 独立持有
///   状态，主屏切换不应把旧主屏状态覆盖到新主屏单元）。
fn resolve_migrations(
    prev_arrangement: Arrangement,
    arrangement: Arrangement,
    prev_primary: Option<&str>,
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
        // PerMonitor → PerMonitor 无迁移：单元 key 是显示器 id，各屏独立持有自己的
        // 当前壁纸 / 池 / 游标。主屏切换（Windows 设为主显示器 / 拔屏提升）不应把
        // 旧主屏状态覆盖到新主屏单元（否则单元状态与各屏渲染器脱节）；DR-22 仅定义
        // 「PerMonitor ↔ AllSame/Span」跨全局单元的迁移。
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

/// 对账结果（SD-02 / SD-11）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ReconcileOutcome {
    /// 单元状态是否有变更（需落盘 `playback.toml`）。
    changed: bool,
    /// 因 `current_wallpaper_id` 指向已删壁纸而被清空的 **live** 单元 key（SD-02 补位依据）。
    cleared_current_keys: Vec<String>,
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
) -> ReconcileOutcome {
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
    let live_unit_keys: HashSet<String> = layout::unit_keys(layout).into_iter().collect();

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
            migrate_unit_state(&src, dst);
        }
    }

    // current / active_pool / order_cursor / bag_remaining 一致性：剔除引用已删
    // 壁纸 / 已删池的条目（DR-34 / DR-35）。同时记录被清空 current 的 live 单元，
    // 供 SD-02 精确补位（而非扫描所有空单元）。
    let mut cleared_current_keys: Vec<String> = Vec::new();
    for (key, unit) in play.units.iter_mut() {
        let had_current = unit.current_wallpaper_id.is_some();
        if scrub_unit_refs(
            unit,
            |id| cm.get_wallpaper(id).is_some(),
            |pid| cm.get_pool(pid).is_some(),
        ) {
            changed = true;
            if had_current && unit.current_wallpaper_id.is_none() && live_unit_keys.contains(key) {
                cleared_current_keys.push(key.clone());
            }
        }
    }
    cleared_current_keys.sort();
    ReconcileOutcome {
        changed,
        cleared_current_keys,
    }
}

/// 排列切换时迁移单元状态（SD-19，纯函数便于单测）。
///
/// 同步 `current` / `active_pool` / `enabled` / `history`，并**失效采样器**
///（洗牌袋清空、顺序游标锚定到迁移后的 current）：历史栈随单元迁移保证排列切换后
/// 「上一张」仍可用；采样器失效避免沿用旧单元的袋 / 游标导致迁移后首轮采样错位。
fn migrate_unit_state(src: &Unit, dst: &mut Unit) {
    dst.current_wallpaper_id = src.current_wallpaper_id.clone();
    dst.active_pool = src.active_pool.clone();
    dst.enabled = src.enabled;
    dst.history = src.history.clone();
    let mut sampler = SamplerState {
        order_cursor: dst.order_cursor.clone(),
        bag_remaining: dst.bag_remaining.clone(),
    };
    invalidate_sampler(&mut sampler, dst.current_wallpaper_id.as_deref());
    dst.order_cursor = sampler.order_cursor;
    dst.bag_remaining = sampler.bag_remaining;
}

/// 单元条目的引用失效清理（纯函数，DR-34 / DR-35）：剔除引用已删壁纸 / 已删池
/// 的游标与会话残留，避免轮换关闭时残留引用原样写回 `playback.toml`。
///
/// - `current_wallpaper_id` 引用已删壁纸 → `None`；
/// - `active_pool` 引用已删池 → `None`（回退"全部"池）；
/// - `order_cursor` 引用已删壁纸 → `None`；
/// - `bag_remaining` / `history` 过滤掉已删壁纸的 id（保留仍存在的）；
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
    if unit.bag_remaining.len() != old_len {
        changed = true;
    }
    // SD-19：history 同步清理已删壁纸引用，避免「上一张」反复尝试悬空条目。
    let old_history_len = unit.history.len();
    unit.history.retain(|id| wallpaper_live(id));
    if unit.history.len() != old_history_len {
        changed = true;
    }
    changed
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
                    emit_rotated(app, &key, &id, RotateSource::Boot);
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
                let result =
                    sample_and_apply_unit(handle, layout, &key, app, RotateSource::Boot).await;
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

/// 显示器拓扑快照项（id + 分辨率 + 相对位置 + DPI + 主屏标记），排序后逐项比较（SD-10）。
///
/// 仅比较 id 集合会漏掉「改分辨率 / 改 DPI / 调整显示器相对位置 / 切换主显示器」等
/// 拓扑变化，导致窗口几何 / 布局不重建。
fn display_topology_snapshot(displays: &[DisplayInfo]) -> Vec<String> {
    let mut snapshot: Vec<String> = displays
        .iter()
        .map(|d| {
            format!(
                "{}|{}x{}@{},{}|dpi{}|{}",
                d.id,
                d.width,
                d.height,
                d.x,
                d.y,
                d.dpi,
                u8::from(d.is_primary)
            )
        })
        .collect();
    snapshot.sort_unstable();
    snapshot
}

/// 显示器拓扑是否发生变化（快照已排序，顺序无关）。
fn display_topology_changed(prev: &[String], next: &[String]) -> bool {
    prev != next
}

/// 显示器枚举快照是否可用（纯函数，便于单测）。
///
/// SD-28：`EnumDisplayMonitors` 瞬时失败会返回空列表；空快照不是合法的桌面拓扑
/// （Windows 会话至少有一个主显示器），必须视为无效并跳过本轮拓扑检测，避免被
/// 当作"全部拔出"触发全量关闭重建。
fn display_snapshot_usable(displays: &[DisplayInfo]) -> bool {
    !displays.is_empty()
}

/// SD-26：清理缩放映射中已消失显示器的孤儿键（保留 `"all"` 兜底键），返回是否有删除。
///
/// 显示器拔除 / 拓扑变化后 `scaling.modes` 中残留的 `\\.\DISPLAYn` 键会被后续插回的
/// 显示器复用而继承旧缩放；UI 内存裁剪后的映射若整表写回还会永久丢失持久化项。
fn prune_orphan_scaling_modes(
    modes: &mut BTreeMap<String, ScalingMode>,
    live_ids: &[String],
) -> bool {
    let before = modes.len();
    let live: HashSet<&str> = live_ids.iter().map(|id| id.as_str()).collect();
    modes.retain(|key, _| key == "all" || live.contains(key.as_str()));
    modes.len() != before
}

/// SD-26：按当前显示器枚举清理配置中的缩放孤儿键并持久化 + 同步引擎记忆快照。
///
/// 空显示器列表（枚举瞬时失败，SD-28 同口径）不清理，避免误删全部配置。
async fn prune_orphan_scaling_modes_for_displays(
    handle: &SchedulerHandle,
    displays: &[DisplayInfo],
) {
    if !display_snapshot_usable(displays) {
        return;
    }
    let live_ids: Vec<String> = displays.iter().map(|d| d.id.clone()).collect();
    let mut cfg = handle.config_manager.get_config();
    if !prune_orphan_scaling_modes(&mut cfg.scaling.modes, &live_ids) {
        return;
    }
    let remaining = cfg.scaling.modes.len();
    if let Err(e) = handle.config_manager.update_config(cfg) {
        tracing::warn!(
            error = %e,
            "清理缩放映射孤儿键后持久化配置失败（保留内存旧映射）"
        );
        return;
    }
    let modes = handle.config_manager.get_config().scaling.modes;
    let mut engine = handle.engine.lock().await;
    engine.restore_scaling_modes(&modes);
    tracing::info!(remaining, "已清理显示器拓扑变化后的缩放映射孤儿键（SD-26）");
}

/// 布局形状签名（顺序无关）：主屏 + 单元→显示器集合（SD-11 布局变化判定）。
///
/// `unit_displays` 的显示器列表在全局编排下可能随枚举顺序变化，排序后再比较避免
/// 误判；主屏或单元划分真正变化时签名不同。
#[allow(clippy::type_complexity)]
fn layout_shape_signature(layout: &LayoutPlane) -> (Option<String>, Vec<(String, Vec<String>)>) {
    let mut units: Vec<(String, Vec<String>)> = layout
        .unit_displays
        .iter()
        .map(|(key, displays)| {
            let mut ids = displays.clone();
            ids.sort();
            (key.clone(), ids)
        })
        .collect();
    units.sort();
    (layout.primary.clone(), units)
}

/// 推送 `units-changed` 事件（SD-01 / SD-11）：布局 / 单元迁移完成后通知 UI 重拉单元状态。
fn emit_units_changed(app: &tauri::AppHandle) {
    if let Err(e) = app.emit(ui_events::UNITS_CHANGED, ()) {
        tracing::warn!(
            error = %e,
            "推送 units-changed 事件失败（UI 侧单元状态可能滞后）"
        );
    }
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
            sample_and_apply_unit(handle, layout, &key, app, RotateSource::Auto).await;
        }
    }
}

/// SD-02（根治）：删除当前壁纸后是否立即补位的决策，与 DR-21 启动填充同口径。
///
/// 只有轮换已启用且该调度单元启用时，调度器才负责自动选图补位；轮换关闭时保持
/// 「手动控制」语义，不因删除当前壁纸擅自改设库内其它壁纸。
fn should_refill_after_current_deleted(rotation_enabled: bool, unit_enabled: bool) -> bool {
    rotation_enabled && unit_enabled
}

/// SD-02（根治）：仅对「本轮 reconcile 中因壁纸被删而清空 current」的 live 单元补位。
///
/// 与旧实现（扫描所有 current 为空的单元 + 任意 wake 触发）的关键区别：
/// 1. 只处理 `cleared_current_keys`（由 `scrub_unit_refs` 精确产出），不会误伤从未
///    设置过壁纸的空单元（如首次使用仅添加壁纸触发 wake 时被擅自设图）；
/// 2. 门控与 DR-21 一致（全局轮换启用 + 单元启用），轮换关闭时保持手动控制；
/// 3. 纯净壁纸模式内跳过（模式内画面与置顶状态不可被变更；退出后由 wake 重算）。
///
/// 复用 [`apply_unit_pool_now`]：池内仅 1 张候选时直接应用，≥2 时走常规采样；
/// 池为空 / 无可用候选保持空白。调用方负责 `flush_playback`。
async fn refill_scrubbed_current_units(
    handle: &SchedulerHandle,
    layout: &LayoutPlane,
    app: &tauri::AppHandle,
    keys: &[String],
) {
    if keys.is_empty() {
        return;
    }
    if mirrorstar_core::pure_mode::is_active() {
        tracing::info!("纯净壁纸模式运行中，跳过已删当前壁纸的自动补位");
        return;
    }
    let rotation_enabled = handle.config_manager.get_config().rotation.enabled;
    let live_keys: HashSet<String> = layout::unit_keys(layout).into_iter().collect();
    for key in keys {
        if !live_keys.contains(key) {
            continue;
        }
        let unit_enabled = handle
            .playback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .units
            .get(key)
            .is_some_and(|unit| unit.enabled);
        if !should_refill_after_current_deleted(rotation_enabled, unit_enabled) {
            tracing::info!(
                key = %key,
                rotation_enabled,
                unit_enabled,
                "当前壁纸被删除但轮换未启用 / 单元停用，保持空态（手动控制语义）"
            );
            continue;
        }
        tracing::info!(key = %key, "当前壁纸被删除，立即从生效池补位（SD-02）");
        apply_unit_pool_now(handle, layout, key, app, RotateSource::Auto).await;
    }
}

/// 单单元轮换：采样 → apply（原子交换 / 回退）→ 更新 current → emit。
/// 返回被换到的壁纸 id；返回 `None` 表示无可换（池 <2 / 采样返回 None / apply 失败）。
async fn sample_and_apply_unit(
    handle: &SchedulerHandle,
    layout: &LayoutPlane,
    key: &str,
    app: &tauri::AppHandle,
    source: RotateSource,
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
            emit_rotated(app, key, &target, source);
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
    source: RotateSource,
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
                emit_rotated(app, key, &id, source);
            }
        }
        // 池 ≥2：复用轮换采样（排除当前壁纸，游标 / 洗牌袋已按新池失效重建）。
        PoolApplyPlan::Sample => {
            sample_and_apply_unit(handle, layout, key, app, source).await;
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
                let _ = app.emit(ui_events::WALLPAPER_STATE_CHANGED, disp.clone());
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

fn emit_rotated(app: &tauri::AppHandle, key: &str, wallpaper_id: &str, source: RotateSource) {
    if let Err(e) = app.emit(
        ui_events::WALLPAPER_ROTATED,
        RotatedPayload {
            key: key.to_string(),
            wallpaper_id: wallpaper_id.to_string(),
            source: source.as_str(),
        },
    ) {
        tracing::warn!(error = %e, "emit wallpaper-rotated 失败（DR-30）");
    }
}

#[cfg(test)]
mod tests;
