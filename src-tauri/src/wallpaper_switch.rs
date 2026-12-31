//! 壁纸切换的共享编排（手动「设为壁纸」与轮播共用）。
//!
//! ## 职责
//!
//! 把"换一张壁纸"这一动作的完整编排从 `scheduler` / `commands` 中抽出：
//! 路由决策（Native / 原子交换 / 三阶段回退）→ 构建渲染器 → 嵌入 → 首帧就绪 →
//! 换槽。调用方只需提供目标（display / source / type / scaling）与策略
//! （[`SwitchPolicy`]），拿到 [`SwitchOutcome`]。
//!
//! ## 路由（[`decide_route`]）
//!
//! - 目标为 Native 模式（静态图片走系统 API）→ 锁内 [`WallpaperEngine::set_wallpaper`]
//!   （快，不构建 WorkerW 渲染器）。
//! - WorkerW 目标且类型为 Web 或纯净壁纸模式活跃 → 旧"先关后设"三阶段回退
//!   （Web 无内容首帧信号；纯净模式避免原子换槽在 commit 时终止已被摘出/置顶的旧窗）。
//! - 其余 WorkerW 动画目标（Video / Gif / WorkerW Image）→ 原子交换（旧壁纸保持
//!   占位到新壁纸首帧就绪），无旧窗 / 旧 Native 时自动回退三阶段。
//!
//! ## 原子交换三段式（DR-33 / DR-40）
//!
//! 锁内 `prepare_atomic_swap` → 锁外 `build_new_renderer` → 锁内
//! `embed_atomic_into`（阶段 A）→ 锁外 `wait_new_ready`（阶段 B）→ 锁内
//! `commit_atomic_swap`（阶段 C）。任何失败都保持旧壁纸原封不动。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::commands::wallpaper::{ComGuard, DisplaySettingGuard};
use mirrorstar_core::config::ConfigManager;
use mirrorstar_core::ui_proto::events as ui_events;
use mirrorstar_core::wallpaper::manager::{
    construct_renderer, determine_wallpaper_mode_with_workerw_override, WallpaperMode,
};
use mirrorstar_core::{
    build_new_renderer, wait_new_ready, AtomicSwapPrepare, BuildOutcome, MirrorStarError,
    ScalingMode, WallpaperEngine, WallpaperRenderer, WallpaperSource, WallpaperType,
    ATOMIC_SWAP_IN_PROGRESS, ATOMIC_SWAP_READY_TIMEOUT,
};
use tauri::Emitter;

/// 原子交换进行中守卫（RAII，计数型）。
///
/// 构造时 `ATOMIC_SWAP_IN_PROGRESS` 计数 +1，Drop 时 -1；计数 `> 0` 即存在进行中的
/// 交换。用计数而非布尔值，是因为手动设壁纸与轮播可能在不同显示器并发交换——
/// 先结束的那个不应把仍在进行的交换误标为"已结束"。在 [`switch_wallpaper`] 的
/// 原子交换路径（阶段 A 嵌入 → B 首帧就绪 → C commit）创建，确保：
/// - 全屏终止/恢复检测到计数 `> 0` 时跳过本次（state.rs 见 terminate_all_fast_blocking /
///   resume_all_fast_blocking），避免交换期间重建 WorkerW / 冷启动 mpv
/// - 任何错误路径（wait_new_ready 失败 / commit 校验失败）退出作用域时自动 -1，
///   不会残留计数卡死后续全屏处置
pub(crate) struct AtomicSwapInProgressGuard;

impl AtomicSwapInProgressGuard {
    pub(crate) fn new() -> Self {
        ATOMIC_SWAP_IN_PROGRESS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for AtomicSwapInProgressGuard {
    fn drop(&mut self) {
        // 守卫成对创建/销毁，正常不会下溢；debug 断言兜底捕获误用。
        let previous = ATOMIC_SWAP_IN_PROGRESS.fetch_sub(1, Ordering::SeqCst);
        debug_assert!(previous > 0, "ATOMIC_SWAP_IN_PROGRESS 计数下溢");
    }
}

/// 切换路由（纯函数 [`decide_route`] 的输出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchRoute {
    /// 目标为 Native 模式：锁内 `set_wallpaper`（系统 API，零渲染器）
    Native,
    /// 原子交换：旧壁纸占位到新壁纸首帧就绪
    Atomic,
    /// 旧"先关后设"三阶段回退
    Legacy,
}

/// 路由决策（纯函数，便于单测）。
///
/// 规则：
/// - Native 模式 → [`SwitchRoute::Native`]；
/// - WorkerW 目标且（类型为 Web 或纯净模式活跃）→ [`SwitchRoute::Legacy`]；
/// - 其余 → [`SwitchRoute::Atomic`]。
pub(crate) fn decide_route(
    mode: WallpaperMode,
    wallpaper_type: WallpaperType,
    pure_mode_active: bool,
) -> SwitchRoute {
    if mode == WallpaperMode::Native {
        return SwitchRoute::Native;
    }
    if wallpaper_type == WallpaperType::Web || pure_mode_active {
        return SwitchRoute::Legacy;
    }
    SwitchRoute::Atomic
}

/// 切换结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchOutcome {
    /// 已切换（Native 设置 / 原子交换换槽 / 三阶段完成）
    Switched,
    /// 同目标短路：目标与当前壁纸一致（含缩放模式），未重建
    Skipped,
    /// 该显示器正在切换（per-display guard 被占用），未做任何操作
    Busy,
}

/// 切换策略（调用方语义差异）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct SwitchPolicy {
    /// 构建渲染器前是否从配置同步一次播放设置（音量 / 静音 / 速度）。
    ///
    /// 手动命令需要（配置是播放设置的真相源，消除与 UI 异步写入的竞态）；
    /// 轮播不需要（渲染器配置快照已由引擎维护）。
    pub sync_playback_settings: bool,
    /// 目标屏**无旧壁纸**时，是否在构建前清除系统壁纸。
    ///
    /// 必须按调用方保留改动前语义：
    /// - 手动「设为壁纸」：改动前旧异步入口恒 `clear_native=true`，故为 `true`；
    /// - 调度器轮播：三阶段回退路径关闭旧壁纸后不再提前清除（历史 `pending.clear_native`
    ///   恒为 `false`），故为 `false`。
    ///
    /// 注意 `clear_native_wallpaper` 是**整机** SPI：轮播若误清，会把其它显示器
    /// 正在使用的 Native 壁纸一并清空，且构建期露出黑屏。
    pub clear_native_when_no_old: bool,
}

impl SwitchPolicy {
    /// 手动「设为壁纸」：同步播放设置（Native 路由不构建渲染器，无需同步）；
    /// 无旧壁纸时按改动前语义先清系统壁纸。
    pub const MANUAL: Self = Self {
        sync_playback_settings: true,
        clear_native_when_no_old: true,
    };
    /// 调度器轮播：不同步播放设置；无旧壁纸时保持系统壁纸（不清）。
    pub const SCHEDULER: Self = Self {
        sync_playback_settings: false,
        clear_native_when_no_old: false,
    };
    /// 缩放模式变更重建（视频屏）：沿用引擎已同步的播放设置种子，不额外从配置
    /// 同步；缩放重建只作用于已有壁纸的显示器，不涉及无旧壁纸时的系统壁纸清除。
    pub const SCALING: Self = Self {
        sync_playback_settings: false,
        clear_native_when_no_old: false,
    };
}

/// 共享编排的运行环境（手动 vs 轮播的差异项）。
///
/// 汇总调用方独有的可选依赖，避免编排入口参数过多：
/// - `app`：手动命令的 `AppHandle`（Web `wallpaper-loading` 提示），轮播传 `None`；
/// - `config_manager`：手动命令的配置管理器（播放设置真相源），轮播传 `None`
///   （轮播的播放设置已由 `apply_wallpaper_to_unit` 预先同步）。
pub(crate) struct SwitchEnv<'a> {
    pub app: Option<&'a tauri::AppHandle>,
    pub config_manager: Option<&'a Arc<ConfigManager>>,
}

/// 共享切换编排主入口。
///
/// 流程：
/// 1. 获取 per-display [`DisplaySettingGuard`]；被占用说明该屏正在切换 → 返回
///    [`SwitchOutcome::Busy`]（不返回 Err：轮播需要静默跳过）。
/// 2. 锁内同目标短路（[`WallpaperEngine::same_target`]）→ [`SwitchOutcome::Skipped`]。
/// 3. Web 目标在通过 guard + 短路后发送 `wallpaper-loading` 提示（仅手动传入 app）。
/// 4. 按 [`decide_route`] 路由到 Native / 原子交换 / 三阶段回退。
pub(crate) async fn switch_wallpaper(
    env: SwitchEnv<'_>,
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    display_id: &str,
    source: &WallpaperSource,
    wallpaper_type: WallpaperType,
    scaling_mode: ScalingMode,
    policy: SwitchPolicy,
) -> Result<SwitchOutcome, MirrorStarError> {
    // B2：per-display guard 贯穿全程，防手动 / 轮播同屏并发。
    let _guard = match DisplaySettingGuard::acquire(display_id.to_string()) {
        Ok(guard) => guard,
        Err(e) => {
            tracing::info!(display_id, error = %e, "切换跳过：显示器正在切换");
            return Ok(SwitchOutcome::Busy);
        }
    };

    // 同目标短路：来源/类型与缩放模式都一致 → 不重建、不闪烁。
    // 多屏下静态图片强制走 WorkerW：单屏 Native ↔ 多屏 WorkerW 模式变化由
    // `same_target` 一并判定（模式不一致不会短路）。
    let force_workerw_for_static = {
        let eng = engine.lock().await;
        if eng.same_target(display_id, source, wallpaper_type, scaling_mode) {
            return Ok(SwitchOutcome::Skipped);
        }
        eng.prefer_workerw_for_static()
    };

    // Web 冷启动（WebView2 5-15s）提示：放在 guard + 同目标短路之后，避免
    // Busy / 重复点击当前壁纸时闪出无意义的加载提示。
    if wallpaper_type == WallpaperType::Web {
        if let Some(app) = env.app {
            #[derive(Clone, serde::Serialize)]
            struct WebLoadingPayload<'a> {
                display_id: &'a str,
                message: &'a str,
            }
            if let Err(e) = app.emit(
                ui_events::WALLPAPER_LOADING,
                WebLoadingPayload {
                    display_id,
                    message: "正在初始化网页壁纸引擎，预计 5-15 秒...",
                },
            ) {
                tracing::warn!(error = %e, "emit wallpaper-loading 失败");
            }
        }
    }

    let mode = determine_wallpaper_mode_with_workerw_override(
        source,
        wallpaper_type,
        force_workerw_for_static,
    );
    let route = decide_route(
        mode,
        wallpaper_type,
        mirrorstar_core::pure_mode::is_active(),
    );
    tracing::info!(display_id, ?wallpaper_type, ?route, "切换壁纸（共享编排）");

    match route {
        SwitchRoute::Native => {
            // `set_wallpaper` 的 Native 分支会先关闭旧壁纸（视频 terminate 最长 8s）
            // 再调用 SystemParametersInfo，属阻塞操作，必须在 blocking 线程执行，
            // 不占用 tokio worker 线程。
            let engine = engine.clone();
            let display = display_id.to_string();
            let src = source.clone();
            tokio::task::spawn_blocking(move || {
                let mut eng = engine.blocking_lock();
                eng.set_native_wallpaper_for_display(&display, &src, wallpaper_type, scaling_mode)
            })
            .await
            .map_err(|e| MirrorStarError::TaskJoin(format!("任务 join 失败: {}", e)))??;
            Ok(SwitchOutcome::Switched)
        }
        SwitchRoute::Legacy => {
            legacy_workerw_switch(
                engine,
                env.config_manager,
                display_id,
                source,
                wallpaper_type,
                scaling_mode,
                policy,
            )
            .await
        }
        SwitchRoute::Atomic => {
            // 阶段 1（锁内，廉价）：可选播放设置同步 + 准备快照；旧壁纸保持占位。
            let prepared = {
                let mut eng = engine.lock().await;
                if policy.sync_playback_settings {
                    if let Some(cm) = env.config_manager {
                        let cfg = cm.get_config();
                        eng.set_playback_settings(
                            cfg.audio.volume,
                            cfg.audio.muted,
                            cfg.video.speed,
                        );
                    }
                }
                eng.prepare_atomic_swap(display_id)
            };

            let pending = match prepared {
                AtomicSwapPrepare::Swap(pending) => pending,
                AtomicSwapPrepare::Fallback { .. } => {
                    // 无旧窗 / 旧 Native → 回退三阶段（旧系统壁纸延迟清除）。
                    return legacy_workerw_switch(
                        engine,
                        env.config_manager,
                        display_id,
                        source,
                        wallpaper_type,
                        scaling_mode,
                        policy,
                    )
                    .await;
                }
            };

            // 阶段 2（锁外）：构建新渲染器并 play（不持引擎锁）。
            let build_source = source.clone();
            let built =
                tokio::task::spawn_blocking(move || -> Result<BuildOutcome, MirrorStarError> {
                    let _com = ComGuard::new();
                    build_new_renderer(&build_source, wallpaper_type, scaling_mode, &pending)
                })
                .await
                .map_err(|e| MirrorStarError::TaskJoin(format!("任务 join 失败: {}", e)))??;

            match built {
                BuildOutcome::Skip => Ok(SwitchOutcome::Skipped),
                BuildOutcome::Ready(renderer) => {
                    // 阶段 A→C 全程置"原子交换进行中"计数，全屏处置检测到 > 0 时跳过。
                    let _swap_guard = AtomicSwapInProgressGuard::new();
                    // 阶段 A（锁内）：嵌入新窗 + after_embed/loadfile，旧壁纸保持占位。
                    let mut renderer = {
                        let mut eng = engine.lock().await;
                        eng.embed_atomic_into(renderer, display_id)?
                    };
                    // 阶段 B（锁外）：等待首帧就绪。
                    let waited = tokio::task::spawn_blocking(
                        move || -> (Result<(), MirrorStarError>, Box<dyn WallpaperRenderer>) {
                            let result = wait_new_ready(
                                &mut renderer,
                                ATOMIC_SWAP_READY_TIMEOUT,
                                Duration::from_millis(100),
                            );
                            (result, renderer)
                        },
                    )
                    .await
                    .map_err(|e| MirrorStarError::TaskJoin(format!("任务 join 失败: {}", e)))?;
                    let (ready, mut renderer) = waited;
                    if let Err(e) = ready {
                        // 首帧失败：由本层终止新窗，旧壁纸原封不动。
                        let _ = renderer.terminate();
                        return Err(e);
                    }
                    // 阶段 C（锁内）：一次换槽 old→new + 补发暂停 + terminate 旧。
                    // 失败时 commit 内部已处置新窗，不再重复 terminate。
                    let mut eng = engine.lock().await;
                    eng.commit_atomic_swap(
                        renderer,
                        display_id,
                        source,
                        wallpaper_type,
                        scaling_mode,
                    )?;
                    Ok(SwitchOutcome::Switched)
                }
            }
        }
    }
}

/// 旧"先关后设"三阶段路径（Web 目标 / 纯净模式 / 无旧窗回退）。
///
/// 锁内 `prepare_set_wallpaper`（关旧 + 配置快照）→ 锁外 `construct_renderer`
/// （带 COM 初始化）→ 锁内 `complete_set_wallpaper`（嵌入注册 + 延迟清除旧系统壁纸）。
async fn legacy_workerw_switch(
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    config_manager: Option<&Arc<ConfigManager>>,
    display_id: &str,
    source: &WallpaperSource,
    wallpaper_type: WallpaperType,
    scaling_mode: ScalingMode,
    policy: SwitchPolicy,
) -> Result<SwitchOutcome, MirrorStarError> {
    // SD-45：先建后关——锁内取配置快照/旧壁纸存在性后，锁外先构建新渲染器；
    // 构建失败（WebView2/mpv 冷启动失败等）时旧壁纸原封不动（此前先 prepare 关旧，
    // 构建失败即留下"旧壁纸已关、新壁纸未设"的半更新）。构建成功后再锁内关旧并嵌入。
    let (config, build_clear_native) = {
        let mut eng = engine.lock().await;
        let had_old = eng.has_wallpaper(display_id);
        if policy.sync_playback_settings {
            if let Some(cm) = config_manager {
                let cfg = cm.get_config();
                eng.set_playback_settings(cfg.audio.volume, cfg.audio.muted, cfg.video.speed);
            }
        }
        let config = eng.renderer_config();
        // 无旧壁纸时的清除语义必须按调用方保留（见 [`SwitchPolicy::clear_native_when_no_old`]）：
        // - 手动：构建前清（改动前旧异步入口恒 clear）；
        // - 轮播：不清（历史回退路径关闭旧壁纸后 `pending.clear_native` 恒为 false）。
        // 有旧壁纸时构建阶段不提前清除原生壁纸；
        // 旧 Native → 新动态仍由 `prepare_set_wallpaper` 的 `defer_clear_native` 在嵌入后补清。
        let build_clear_native = if had_old {
            false
        } else {
            policy.clear_native_when_no_old
        };
        (config, build_clear_native)
    };

    let build_source = source.clone();
    let mut renderer = tokio::task::spawn_blocking(move || {
        let _com = ComGuard::new();
        construct_renderer(
            &build_source,
            wallpaper_type,
            scaling_mode,
            &config,
            build_clear_native,
        )
    })
    .await
    .map_err(|e| MirrorStarError::TaskJoin(format!("任务 join 失败: {}", e)))??;

    {
        let mut eng = engine.lock().await;
        let pending = match eng.prepare_set_wallpaper(display_id, source, wallpaper_type) {
            Ok(pending) => pending,
            Err(e) => {
                // 关闭旧壁纸失败：丢弃已构建的新渲染器，避免进程/窗口泄漏；旧壁纸登记已回滚。
                let _ = renderer.terminate();
                return Err(e);
            }
        };
        eng.complete_set_wallpaper(
            renderer,
            display_id,
            source,
            wallpaper_type,
            pending.defer_clear_native,
        )?;
        // SD-04：legacy 路径（Web / 纯模式 / 无旧窗回退）成功后按实际生效缩放写回记忆，
        // 与原子交换 / Native 路径对齐，避免后续轮换静默退回默认 Fill。
        eng.note_applied_scaling(display_id, scaling_mode);
    }
    Ok(SwitchOutcome::Switched)
}

/// 缩放模式变更单屏执行：视频屏走共享切换编排重建（锁外构建 / 原子交换），
/// 其余屏（Native / GIF / WorkerW Image / 无活跃壁纸）直接同步应用。
///
/// 视频屏重建时故意**不预先写入新缩放记忆**：`switch_wallpaper` 的 `same_target`
/// 通过比较当前生效缩放与新值判断是否需要重建；成功后由换槽 / 三阶段路径
/// `note_applied_scaling` 写回新值（SD-04），任何失败都保持旧壁纸与旧模式。
pub(crate) async fn apply_scaling_mode_to_display(
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    display_id: &str,
    mode: ScalingMode,
) -> Result<(), MirrorStarError> {
    let (video_source, original_mode) = {
        let eng = engine.lock().await;
        (
            eng.video_source_for(display_id),
            eng.scaling_mode_for(display_id),
        )
    };

    let Some(source) = video_source else {
        // 非视频屏：一次性记录缩放记忆并应用（Native SPI / GIF/Image 渲染器）。
        let mut eng = engine.lock().await;
        return eng.set_scaling_mode(display_id, mode);
    };

    tracing::info!(
        display_id,
        ?mode,
        original_mode = ?original_mode,
        "视频壁纸切换缩放模式，经共享编排重建"
    );
    match switch_wallpaper(
        SwitchEnv {
            app: None,
            config_manager: None,
        },
        engine,
        display_id,
        &source,
        WallpaperType::Video,
        mode,
        SwitchPolicy::SCALING,
    )
    .await
    {
        Ok(SwitchOutcome::Switched | SwitchOutcome::Skipped) => Ok(()),
        Ok(SwitchOutcome::Busy) => Err(MirrorStarError::DesktopIntegration(format!(
            "显示器 {} 正在切换壁纸，请稍后再试",
            display_id
        ))),
        Err(e) => {
            // 共享编排失败时旧壁纸占位 / 先建后关均保持旧壁纸与旧模式，无需二次回退。
            tracing::warn!(
                display_id,
                error = %e,
                original_mode = ?original_mode,
                "视频缩放重建失败，保持原壁纸与原模式"
            );
            Err(MirrorStarError::DesktopIntegration(format!(
                "切换缩放模式失败（已保持原模式 {:?}）：{}",
                original_mode, e
            )))
        }
    }
}

/// 逐屏应用 core `sync_scaling_modes` 返回的待重建视频屏。
///
/// 配置同步路径（`update_config` / 热重载）在释放 engine 锁后调用；单屏失败仅记录
/// warn（core 已把该屏记忆保持在调用前生效值，与实际运行态一致）。
pub(crate) async fn rebuild_pending_scaling_modes(
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    pending: Vec<(String, ScalingMode)>,
) {
    for (display_id, mode) in pending {
        if let Err(e) = apply_scaling_mode_to_display(engine, &display_id, mode).await {
            tracing::warn!(
                display_id = %display_id,
                error = %e,
                mode = ?mode,
                "配置同步缩放模式到视频壁纸失败，保留原模式"
            );
        }
    }
}

/// 对全部活跃显示器应用缩放模式（`display_id = "all"` 广播语义 + SD-16 整批回滚）。
///
/// 单屏失败记录 warn 并继续其余屏，最终返回首错；任一屏失败时把已成功屏运行态
/// 回滚到调用前模式，并将引擎缩放记忆整体恢复为调用前快照（清掉本次写入的精确键
/// 与 `"all"` 变更）。全部成功后才写 `"all"` 兜底键。
pub(crate) async fn apply_scaling_mode_for_all(
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    mode: ScalingMode,
) -> Result<(), MirrorStarError> {
    let apply_one = |display_id: String, m: ScalingMode| {
        let engine = Arc::clone(engine);
        async move { apply_scaling_mode_to_display(&engine, &display_id, m).await }
    };
    apply_scaling_mode_for_all_with(engine, mode, &apply_one).await
}

/// 广播缩放编排通用实现（`apply_one` 便于单元测试注入逐屏结果）。
async fn apply_scaling_mode_for_all_with<F, Fut>(
    engine: &Arc<tokio::sync::Mutex<WallpaperEngine>>,
    mode: ScalingMode,
    apply_one: &F,
) -> Result<(), MirrorStarError>
where
    F: Fn(String, ScalingMode) -> Fut + Sync,
    Fut: std::future::Future<Output = Result<(), MirrorStarError>> + Send,
{
    let (originals, old_modes) = {
        let eng = engine.lock().await;
        let originals: Vec<(String, ScalingMode)> = eng
            .active_display_ids()
            .iter()
            .map(|id| (id.clone(), eng.scaling_mode_for(id)))
            .collect();
        (originals, eng.scaling_modes_snapshot())
    };

    let mut first_err: Option<MirrorStarError> = None;
    for (id, _) in &originals {
        if let Err(e) = apply_one(id.clone(), mode).await {
            tracing::warn!(
                display_id = %id,
                error = %e,
                "广播缩放模式对单个显示器失败，继续处理其余显示器"
            );
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }

    if let Some(e) = first_err {
        // SD-16：回滚已成功显示器运行态到原模式（失败屏自身已保持 / 回滚原模式）。
        for (id, original) in &originals {
            let current = {
                let eng = engine.lock().await;
                eng.scaling_mode_for(id)
            };
            if current != *original {
                if let Err(rollback_err) = apply_one(id.clone(), *original).await {
                    tracing::error!(
                        display_id = %id,
                        error = %rollback_err,
                        "广播缩放失败后回滚该显示器运行态到原模式失败"
                    );
                }
            }
        }
        // 整体恢复缩放记忆快照（同时清掉本次成功屏写入的精确键与 "all" 变更）。
        let mut eng = engine.lock().await;
        eng.restore_scaling_modes_snapshot(&old_modes);
        return Err(e);
    }

    // 全部成功：最后写 "all" 兜底键（无精确项 / 无活跃显示器时生效），
    // 避免循环内各屏 original_mode 被新 "all" 污染。
    let mut eng = engine.lock().await;
    eng.record_all_scaling_mode(mode);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_route_native_target_is_native() {
        assert_eq!(
            decide_route(WallpaperMode::Native, WallpaperType::Image, false),
            SwitchRoute::Native
        );
        // 纯净模式不影响 Native 目标路由。
        assert_eq!(
            decide_route(WallpaperMode::Native, WallpaperType::Image, true),
            SwitchRoute::Native
        );
    }

    #[test]
    fn decide_route_workerw_animation_targets_are_atomic() {
        for ty in [
            WallpaperType::Video,
            WallpaperType::Gif,
            WallpaperType::Image,
        ] {
            assert_eq!(
                decide_route(WallpaperMode::WorkerW, ty, false),
                SwitchRoute::Atomic,
                "{ty:?} WorkerW 目标应走原子交换"
            );
        }
    }

    #[test]
    fn decide_route_web_is_legacy() {
        assert_eq!(
            decide_route(WallpaperMode::WorkerW, WallpaperType::Web, false),
            SwitchRoute::Legacy
        );
    }

    #[test]
    fn decide_route_pure_mode_falls_back_to_legacy() {
        for ty in [
            WallpaperType::Video,
            WallpaperType::Gif,
            WallpaperType::Image,
            WallpaperType::Web,
        ] {
            assert_eq!(
                decide_route(WallpaperMode::WorkerW, ty, true),
                SwitchRoute::Legacy,
                "{ty:?} 在纯净模式活跃时应回退旧路径"
            );
        }
    }

    #[test]
    fn switch_policy_preserves_native_clear_semantics() {
        // 手动路径改动前恒先清系统壁纸；轮播改动前不清（整机 SPI，误清会波及其它显示器）。
        const { assert!(SwitchPolicy::MANUAL.clear_native_when_no_old) };
        const { assert!(!SwitchPolicy::SCHEDULER.clear_native_when_no_old) };
        const { assert!(SwitchPolicy::MANUAL.sync_playback_settings) };
        const { assert!(!SwitchPolicy::SCHEDULER.sync_playback_settings) };
        // 缩放重建沿用引擎已同步的播放设置种子，不涉及无旧壁纸时的系统壁纸清除。
        const { assert!(!SwitchPolicy::SCALING.clear_native_when_no_old) };
        const { assert!(!SwitchPolicy::SCALING.sync_playback_settings) };
    }

    // ── 缩放模式编排测试（共享切换编排） ──────────────────────────────────

    use mirrorstar_core::wallpaper::{
        create_pause_channel, PauseCommand, PauseSender, WallpaperRenderer, WallpaperState,
    };
    use mirrorstar_core::{DesktopIntegrator, VolumeControl};
    use windows::Win32::Foundation::HWND;

    /// 壳层缩放编排测试用 Mock 渲染器（hwnd=None 跳过 WorkerW 嵌入）
    struct MockRenderer {
        state: WallpaperState,
        scaling_mode_calls: Arc<std::sync::Mutex<Vec<ScalingMode>>>,
        pause_sender: Option<PauseSender>,
        _rx: Option<tokio::sync::mpsc::UnboundedReceiver<PauseCommand>>,
    }

    impl MockRenderer {
        fn new() -> (Self, Arc<std::sync::Mutex<Vec<ScalingMode>>>) {
            let (sender, rx, _shared) = create_pause_channel();
            let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                Self {
                    state: WallpaperState::Initializing,
                    scaling_mode_calls: Arc::clone(&calls),
                    pause_sender: Some(sender),
                    _rx: Some(rx),
                },
                calls,
            )
        }
    }

    impl WallpaperRenderer for MockRenderer {
        fn play(&mut self) -> Result<(), MirrorStarError> {
            self.state = WallpaperState::Playing;
            Ok(())
        }
        fn pause(&mut self) -> Result<(), MirrorStarError> {
            self.state = WallpaperState::Paused;
            Ok(())
        }
        fn resume(&mut self) -> Result<(), MirrorStarError> {
            self.state = WallpaperState::Playing;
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
            self.state = WallpaperState::Terminated;
            Ok(())
        }
        fn hwnd(&self) -> Option<HWND> {
            None
        }
        fn state(&self) -> WallpaperState {
            self.state
        }
        fn set_scaling_mode(&mut self, mode: ScalingMode) {
            self.scaling_mode_calls.lock().unwrap().push(mode);
        }
        fn create_pause_sender(&mut self, _display_id: &str) -> Option<PauseSender> {
            self.pause_sender.take()
        }
    }

    fn create_test_engine() -> Arc<tokio::sync::Mutex<WallpaperEngine>> {
        let desktop = Arc::new(std::sync::Mutex::new(DesktopIntegrator::new()));
        let volume_control = Arc::new(std::sync::Mutex::new(VolumeControl::new_disabled()));
        Arc::new(tokio::sync::Mutex::new(WallpaperEngine::new(
            desktop,
            volume_control,
        )))
    }

    #[tokio::test]
    async fn apply_scaling_mode_for_all_applies_to_every_active_display() {
        // 广播缩放应作用于全部活跃显示器（此处用 Gif 走核心同步应用）
        let engine = create_test_engine();
        let (r1, calls1) = MockRenderer::new();
        let (r2, calls2) = MockRenderer::new();
        {
            let mut eng = engine.lock().await;
            let src1 = WallpaperSource::File("/a.gif".to_string());
            let src2 = WallpaperSource::File("/b.gif".to_string());
            eng.embed_and_register_renderer(
                Box::new(r1),
                r"\\.\DISPLAY1",
                &src1,
                WallpaperType::Gif,
            )
            .unwrap();
            eng.embed_and_register_renderer(
                Box::new(r2),
                r"\\.\DISPLAY2",
                &src2,
                WallpaperType::Gif,
            )
            .unwrap();
        }

        apply_scaling_mode_for_all(&engine, ScalingMode::Tile)
            .await
            .unwrap();

        assert_eq!(*calls1.lock().unwrap(), vec![ScalingMode::Tile]);
        assert_eq!(*calls2.lock().unwrap(), vec![ScalingMode::Tile]);
        let eng = engine.lock().await;
        assert_eq!(eng.scaling_mode_for(r"\\.\DISPLAY1"), ScalingMode::Tile);
        assert_eq!(eng.scaling_mode_for(r"\\.\DISPLAY2"), ScalingMode::Tile);
        assert_eq!(eng.scaling_mode_for("all"), ScalingMode::Tile);
    }

    #[tokio::test]
    async fn apply_scaling_mode_for_all_no_active_displays_records_all_fallback() {
        // 无活跃显示器时仍写 "all" 兜底键，供后续新显示器 / 无精确项回退使用。
        let engine = create_test_engine();
        apply_scaling_mode_for_all(&engine, ScalingMode::Center)
            .await
            .unwrap();
        let eng = engine.lock().await;
        assert_eq!(eng.scaling_mode_for("all"), ScalingMode::Center);
        assert_eq!(eng.scaling_mode_for(r"\\.\DISPLAY9"), ScalingMode::Center);
    }

    #[tokio::test]
    async fn sd16_broadcast_scaling_rolls_back_all_on_partial_failure() {
        // SD-16：广播缩放任一分屏失败 → 已成功屏运行态与缩放记忆整体回滚。
        let engine = create_test_engine();
        let (r_gif, calls_gif) = MockRenderer::new();
        let (r_vid, _calls_vid) = MockRenderer::new();
        {
            let mut eng = engine.lock().await;
            let src_gif = WallpaperSource::File("/a.gif".to_string());
            let src_vid = WallpaperSource::File("/b.mp4".to_string());
            eng.embed_and_register_renderer(
                Box::new(r_gif),
                "display_gif",
                &src_gif,
                WallpaperType::Gif,
            )
            .unwrap();
            eng.embed_and_register_renderer(
                Box::new(r_vid),
                "display_vid",
                &src_vid,
                WallpaperType::Video,
            )
            .unwrap();
        }

        // 注入逐屏结果：Gif 屏走核心同步应用；视频屏新模式下重建失败（旧模式/旧壁纸保持）。
        let fake_apply = |display_id: String, m: ScalingMode| {
            let engine = Arc::clone(&engine);
            async move {
                if display_id == "display_vid" && m == ScalingMode::Tile {
                    return Err(MirrorStarError::DesktopIntegration(
                        "模拟视频缩放重建失败".to_string(),
                    ));
                }
                let mut eng = engine.lock().await;
                eng.set_scaling_mode(&display_id, m)
            }
        };
        let result = apply_scaling_mode_for_all_with(&engine, ScalingMode::Tile, &fake_apply).await;
        assert!(result.is_err(), "任一显示器失败应返回 Err");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("模拟视频缩放重建失败"),
            "应返回首个错误"
        );
        // Gif 屏先成功应用 Tile 后被回滚到原模式 Fill
        assert_eq!(
            *calls_gif.lock().unwrap(),
            vec![ScalingMode::Tile, ScalingMode::Fill]
        );
        let eng = engine.lock().await;
        assert_eq!(eng.scaling_mode_for("display_gif"), ScalingMode::Fill);
        assert_eq!(eng.scaling_mode_for("display_vid"), ScalingMode::Fill);
        assert!(
            eng.scaling_modes_snapshot().is_empty(),
            "缩放记忆应整体恢复为调用前快照（不残留新 all 键）"
        );
    }
}
