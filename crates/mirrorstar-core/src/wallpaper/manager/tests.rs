use super::*;
use crate::audio::volume::VolumeControl;
use crate::config::settings::Arrangement;
use crate::desktop::DesktopIntegrator;
use crate::wallpaper::{create_pause_channel, PauseSender, WallpaperState};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::HWND;

// ── 原子交换同目标短路：renderer_id（DR-33 纯函数） ────────────────────

#[test]
fn renderer_id_deterministic_and_same_source_same_id() {
    let vid_a = WallpaperType::Video;
    let src_a = WallpaperSource::File("C:/w/cat.mp4".to_string());
    // 相同来源+类型 → 相同 id（可从 wallpaper_sources 派生并稳定比较）
    assert_eq!(renderer_id(&src_a, vid_a), renderer_id(&src_a, vid_a));
    // 不同类型 → 不同 id
    let gif_same_src = renderer_id(&src_a, WallpaperType::Gif);
    assert_ne!(renderer_id(&src_a, vid_a), gif_same_src);
    // 不同来源 → 不同 id
    let src_b = WallpaperSource::File("C:/w/dog.mp4".to_string());
    assert_ne!(renderer_id(&src_a, vid_a), renderer_id(&src_b, vid_a));
    // Url 来源也稳定
    let url = WallpaperSource::Url("https://x/x.mp4".to_string());
    assert_eq!(
        renderer_id(&url, WallpaperType::Web),
        renderer_id(&url, WallpaperType::Web)
    );
}

// ── 桌面层自愈：渲染器健康判定（纯函数） ─────────────────────────────

/// 句柄存在且 `IsWindow` 为真 → Attached（只需重嵌）。
#[test]
fn classify_renderer_health_attached_when_present_and_valid() {
    assert_eq!(
        classify_renderer_health(true, true),
        RendererHealth::Attached
    );
}

/// 句柄存在但窗口已销毁 → Dead（需要重建）。
#[test]
fn classify_renderer_health_dead_when_present_but_destroyed() {
    assert_eq!(classify_renderer_health(true, false), RendererHealth::Dead);
}

/// 句柄缺失 → 无论 `is_window` 取值都按 Dead 处理（保守走重建）。
#[test]
fn classify_renderer_health_dead_when_absent() {
    assert_eq!(classify_renderer_health(false, false), RendererHealth::Dead);
    assert_eq!(classify_renderer_health(false, true), RendererHealth::Dead);
}

/// `heal_desktop_layer` 源码契约：纯净模式早退、重初始化、重建复用
/// `rebuild_renderer`，且 desktop 锁在逐屏循环前释放（重建路径会二次取锁）。
#[test]
fn heal_desktop_layer_source_contract_markers() {
    let source = include_str!("../manager.rs");
    let body = source_segment(
        source,
        "pub fn heal_desktop_layer(&mut self)",
        "/// 为 PauseSender spawn",
    );
    assert!(
        body.contains("纯净壁纸模式运行中，跳过桌面层自愈"),
        "纯净模式应早退并记录 debug"
    );
    assert!(
        body.contains("check_and_reinitialize"),
        "应先重初始化桌面句柄"
    );
    assert!(
        body.contains("rebuild_renderer"),
        "已销毁的渲染器应复用 rebuild_renderer 重建"
    );
    assert!(
        body.contains("在逐屏循环前释放"),
        "desktop 锁必须在逐屏循环前释放（重建路径会再次获取同一把锁，锁不可重入）"
    );
    // 运行期 z 序体检（零写入）+ z 序错误时重断言锚点（不重嵌）。
    // 运行期拼接搜索串，避免 include_str! 把测试自身的字面量计入匹配。
    let reassert = ["reassert_", "zorder"].join("");
    assert!(
        body.contains(&reassert),
        "仍附着的窗口应做运行期 z 序体检（{reassert}）"
    );
    let fixed_marker = ["ZOrderRepair::", "Fixed"].join("");
    assert!(
        body.contains(&fixed_marker),
        "z 序错误（{fixed_marker}）时应重断言锚点而非重嵌"
    );
}

// ── 统一 display-id 解析（单一真相源，纯函数分支） ─────────────────────

#[test]
fn resolve_display_id_from_explicit_takes_priority() {
    // ① 显式非空优先返回，忽略活跃/主屏
    assert_eq!(
        resolve_display_id_from(
            Some(r"\\.\DISPLAY2".to_string()),
            Some(r"\\.\DISPLAY1"),
            Some(r"\\.\DISPLAY1"),
        ),
        r"\\.\DISPLAY2"
    );
}

#[test]
fn resolve_display_id_from_falls_back_to_first_active() {
    // ② 显式空/None + 有活跃壁纸 → 返回活跃键
    assert_eq!(
        resolve_display_id_from(None, Some(r"\\.\DISPLAY1"), Some(r"\\.\DISPLAY9")),
        r"\\.\DISPLAY1"
    );
    assert_eq!(
        resolve_display_id_from(Some(String::new()), Some(r"\\.\DISPLAY1"), None),
        r"\\.\DISPLAY1"
    );
}

#[test]
fn resolve_display_id_from_falls_back_to_primary() {
    // ③ 显式空/None + 无活跃壁纸但有主屏 → 返回主屏 id
    assert_eq!(
        resolve_display_id_from(None, None, Some(r"\\.\DISPLAY1")),
        r"\\.\DISPLAY1"
    );
    assert_eq!(
        resolve_display_id_from(Some(String::new()), Some(""), Some(r"\\.\DISPLAY1")),
        r"\\.\DISPLAY1"
    );
}

#[test]
fn resolve_display_id_from_empty_when_all_missing() {
    // ④ 三者皆无 → 返回空串且不 panic（真实环境无显示器时的确定性行为）
    assert_eq!(resolve_display_id_from(None, None, None), String::new());
    assert_eq!(
        resolve_display_id_from(Some(String::new()), Some(""), Some("")),
        String::new()
    );
}

#[test]
fn span_video_overlay_created_only_once() {
    assert!(should_create_span_video_overlay(Arrangement::Span, false));
    assert!(!should_create_span_video_overlay(Arrangement::Span, true));
    for arrangement in [Arrangement::PerMonitor, Arrangement::AllSame] {
        assert!(should_create_span_video_overlay(arrangement, false));
        assert!(
            should_create_span_video_overlay(arrangement, true),
            "{arrangement:?} 每屏仍需各自覆盖窗口"
        );
    }
}

// ── 测试辅助 ──────────────────────────────────────────────────────────

/// Mock 渲染器共享状态：记录渲染器接收到的所有调用
struct MockRendererState {
    scaling_mode_calls: Vec<ScalingMode>,
    speed_calls: Vec<f32>,
    interaction_mode_calls: Vec<bool>,
    passthrough_calls: Vec<bool>,
    hdr_passthrough_calls: Vec<bool>,
    quality_calls: Vec<VideoQuality>,
    position_calls: Vec<(i32, i32, i32, i32)>,
    terminated: bool,
    /// SD-45：设为 true 时 `terminate()` 返回错误（测试 close 失败回滚）。
    fail_terminate: bool,
    played: bool,
    paused: bool,
    resumed: bool,
    state: WallpaperState,
    /// 存活探针结果队列：每次 `liveness_probe()` 弹出队首（空则返回 `None`）。
    ///
    /// 用预填队列而非固定返回值，便于测试按调用顺序区分多次采样（如看护/自愈场景
    /// 需要"第一次 Some、第二次 None"这类序列）。
    probe_results: std::collections::VecDeque<Option<LivenessProbe>>,
    /// 存活探针被调用的次数（用于断言采样确实发生）。
    probe_calls: usize,
}

impl MockRendererState {
    fn new() -> Self {
        Self {
            scaling_mode_calls: Vec::new(),
            speed_calls: Vec::new(),
            interaction_mode_calls: Vec::new(),
            passthrough_calls: Vec::new(),
            hdr_passthrough_calls: Vec::new(),
            quality_calls: Vec::new(),
            position_calls: Vec::new(),
            terminated: false,
            fail_terminate: false,
            played: false,
            paused: false,
            resumed: false,
            state: WallpaperState::Initializing,
            probe_results: std::collections::VecDeque::new(),
            probe_calls: 0,
        }
    }
}

/// Mock 渲染器，用于测试 WallpaperEngine 的状态管理与渲染器委托逻辑
///
/// 与 `mode_dispatch::tests::MockRenderer` 类似，`hwnd()` 返回 `None` 以跳过
/// WorkerW 嵌入逻辑，使 `embed_and_register_renderer` 可在无 Win32 桌面环境的
/// 情况下完成状态注册。额外通过 `Arc<Mutex<MockRendererState>>` 记录调用，
/// 供测试断言渲染器是否收到正确的命令。
struct MockRenderer {
    shared: Arc<Mutex<MockRendererState>>,
    pause_sender: Option<PauseSender>,
}

impl MockRenderer {
    /// 创建 MockRenderer，返回渲染器与共享状态句柄
    fn new() -> (Self, Arc<Mutex<MockRendererState>>) {
        let (sender, _rx, _shared) = create_pause_channel();
        let shared = Arc::new(Mutex::new(MockRendererState::new()));
        let renderer = Self {
            shared: shared.clone(),
            pause_sender: Some(sender),
        };
        (renderer, shared)
    }
}

impl WallpaperRenderer for MockRenderer {
    fn play(&mut self) -> Result<(), MirrorStarError> {
        let mut s = self.shared.lock().unwrap();
        s.played = true;
        s.state = WallpaperState::Playing;
        Ok(())
    }
    fn pause(&mut self) -> Result<(), MirrorStarError> {
        let mut s = self.shared.lock().unwrap();
        s.paused = true;
        s.state = WallpaperState::Paused;
        Ok(())
    }
    fn resume(&mut self) -> Result<(), MirrorStarError> {
        let mut s = self.shared.lock().unwrap();
        s.resumed = true;
        s.state = WallpaperState::Playing;
        Ok(())
    }
    fn set_position(&mut self, x: i32, y: i32, w: i32, h: i32) -> Result<(), MirrorStarError> {
        self.shared
            .lock()
            .unwrap()
            .position_calls
            .push((x, y, w, h));
        Ok(())
    }
    fn terminate(&mut self) -> Result<(), MirrorStarError> {
        let mut s = self.shared.lock().unwrap();
        if s.fail_terminate {
            return Err(MirrorStarError::DesktopIntegration(
                "模拟 terminate 失败".to_string(),
            ));
        }
        s.terminated = true;
        s.state = WallpaperState::Terminated;
        Ok(())
    }
    fn hwnd(&self) -> Option<HWND> {
        None // 返回 None 跳过 WorkerW 嵌入
    }
    fn state(&self) -> WallpaperState {
        self.shared.lock().unwrap().state
    }
    fn set_speed(&mut self, speed: f32) {
        self.shared.lock().unwrap().speed_calls.push(speed);
    }
    fn set_scaling_mode(&mut self, mode: ScalingMode) {
        self.shared.lock().unwrap().scaling_mode_calls.push(mode);
    }
    fn set_mouse_passthrough(&mut self, enabled: bool) {
        self.shared.lock().unwrap().passthrough_calls.push(enabled);
    }
    fn set_interaction_mode(&mut self, enabled: bool) {
        self.shared
            .lock()
            .unwrap()
            .interaction_mode_calls
            .push(enabled);
    }
    fn set_hdr_passthrough(&mut self, enabled: bool) {
        self.shared
            .lock()
            .unwrap()
            .hdr_passthrough_calls
            .push(enabled);
    }
    fn set_video_quality(&mut self, quality: VideoQuality) {
        self.shared.lock().unwrap().quality_calls.push(quality);
    }
    fn create_pause_sender(&mut self, _display_id: &str) -> Option<PauseSender> {
        self.pause_sender.take()
    }
    fn liveness_probe(&mut self) -> Option<LivenessProbe> {
        let mut s = self.shared.lock().unwrap();
        s.probe_calls += 1;
        // 弹出队首；队列空即返回 None（模拟"该渲染器不支持/无探针"）。
        s.probe_results.pop_front().unwrap_or(None)
    }
}

/// 创建测试用 WallpaperEngine（不依赖 COM/音频设备）
///
/// 使用 `VolumeControl::new_disabled()` 避免 COM/WASAPI 依赖，使测试可在
/// 任意 Windows 环境（含无音频环境）运行。`DesktopIntegrator::new()` 仅读取
/// 系统壁纸路径（只读 Win32），与 `desktop/mod.rs` 的测试一致，安全。
fn create_test_engine() -> WallpaperEngine {
    let desktop = Arc::new(Mutex::new(DesktopIntegrator::new()));
    let volume_control = Arc::new(Mutex::new(VolumeControl::new_disabled()));
    WallpaperEngine::new(desktop, volume_control)
}

// ========== WallpaperEngine::new 默认状态测试 ==========

#[test]
fn engine_new_default_state() {
    // 验证 new() 设置的默认值
    let engine = create_test_engine();
    assert!(engine.wallpapers.is_empty(), "wallpapers 应为空");
    assert!(engine.wallpaper_mode.is_empty(), "wallpaper_mode 应为空");
    assert!(
        engine.wallpaper_sources.is_empty(),
        "wallpaper_sources 应为空"
    );
    assert!(engine.pause_senders.is_empty(), "pause_senders 应为空");
    assert_eq!(
        engine.arrangement,
        Arrangement::PerMonitor,
        "默认排列方式应为 PerMonitor"
    );
    assert!(
        !engine.interaction_mode,
        "默认 interaction_mode 应为 false（穿透模式）"
    );
    assert_eq!(
        engine.gif_memory_strategy(),
        GifMemoryStrategy::default(),
        "GIF 策略应为默认值"
    );
    assert_eq!(
        engine.gif_balanced_keep_frames(),
        DEFAULT_BALANCED_KEEP_FRAMES,
        "GIF 保留帧数应为默认值"
    );
    assert!(!engine.video_hdr_passthrough, "HDR 直通默认应为关闭");
}

// ========== has_live_wallpaper_window 测试 ==========

#[test]
fn has_live_wallpaper_window_false_when_no_wallpaper() {
    // 无任何渲染器 → 桌面无动态窗口，可安全写系统静态壁纸
    let engine = create_test_engine();
    assert!(
        !engine.has_live_wallpaper_window(),
        "空 wallpapers 时不应存在存活壁纸窗口"
    );
}

#[test]
fn has_live_wallpaper_window_false_when_renderer_hwnd_none() {
    // 渲染器存在但 hwnd 为 None（视频 terminate 后 / 尚未嵌入）→ 无存活窗口
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    engine
        .wallpapers
        .insert("monitor_0".to_string(), Box::new(renderer));
    assert!(
        !engine.has_live_wallpaper_window(),
        "hwnd() 为 None 的渲染器不应被判定为存活窗口"
    );
}

// ========== set_gif_memory_strategy 测试 ==========

#[test]
fn set_gif_memory_strategy_updates_fields() {
    // 验证策略与保留帧数同步更新
    // set_gif_memory_strategy 改为 &self，不再需要 mut
    let engine = create_test_engine();
    engine.set_gif_memory_strategy(GifMemoryStrategy::Aggressive, 5, 60);
    assert_eq!(engine.gif_memory_strategy(), GifMemoryStrategy::Aggressive);
    assert_eq!(engine.gif_balanced_keep_frames(), 5);
}

#[test]
fn set_gif_memory_strategy_zero_keep_frames() {
    // 边界值：0 帧保留（Aggressive 模式典型配置）
    // set_gif_memory_strategy 改为 &self，不再需要 mut
    let engine = create_test_engine();
    engine.set_gif_memory_strategy(GifMemoryStrategy::Aggressive, 0, 40);
    assert_eq!(engine.gif_balanced_keep_frames(), 0);
}

// ========== set_arrangement 测试 ==========

#[test]
fn set_arrangement_updates_field() {
    let mut engine = create_test_engine();
    assert_eq!(engine.arrangement, Arrangement::PerMonitor);
    engine.set_arrangement(Arrangement::Span);
    assert_eq!(engine.arrangement, Arrangement::Span);
}

// ========== is_native_mode 测试 ==========

#[test]
fn is_native_mode_no_entry_returns_false() {
    // 未设置任何模式的显示器应返回 false
    let engine = create_test_engine();
    assert!(!engine.is_native_mode("monitor_0"));
    assert!(!engine.is_native_mode(""));
}

#[test]
fn is_native_mode_native_entry_returns_true() {
    // Native 模式记录应返回 true，其他显示器仍返回 false
    let mut engine = create_test_engine();
    engine
        .wallpaper_mode
        .insert("monitor_0".to_string(), WallpaperMode::Native);
    assert!(engine.is_native_mode("monitor_0"));
    assert!(!engine.is_native_mode("monitor_1"));
    // 清理：避免 Drop 调用 clear_native_wallpaper（Win32 状态变更）
    engine.wallpaper_mode.clear();
}

#[test]
fn is_native_mode_workerw_entry_returns_false() {
    // WorkerW 模式不应被识别为 Native
    let mut engine = create_test_engine();
    engine
        .wallpaper_mode
        .insert("monitor_0".to_string(), WallpaperMode::WorkerW);
    assert!(!engine.is_native_mode("monitor_0"));
}

// ========== has_wallpaper 测试 ==========

#[test]
fn has_wallpaper_empty_returns_false() {
    let engine = create_test_engine();
    assert!(!engine.has_wallpaper("monitor_0"));
}

#[test]
fn has_wallpaper_with_mode_only_returns_true() {
    // Native 模式下 wallpapers 为空但 wallpaper_mode 有记录
    let mut engine = create_test_engine();
    engine
        .wallpaper_mode
        .insert("monitor_0".to_string(), WallpaperMode::Native);
    assert!(engine.has_wallpaper("monitor_0"));
    // 清理：避免 Drop 调用 clear_native_wallpaper
    engine.wallpaper_mode.clear();
}

#[test]
fn has_wallpaper_with_renderer_returns_true() {
    // WorkerW 模式注册渲染器后应返回 true
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();
    assert!(engine.has_wallpaper("monitor_0"));
}

// ========== renderer_config 测试 ==========

#[test]
fn renderer_config_returns_snapshot() {
    // 验证配置快照与引擎当前状态一致（arrangement 不进入渲染器配置快照，渲染器按引擎字段使用）
    let engine = create_test_engine();
    engine.set_gif_memory_strategy(GifMemoryStrategy::Performance, 20, 80);
    let config = engine.renderer_config();
    assert_eq!(config.gif_memory_strategy, GifMemoryStrategy::Performance);
    assert_eq!(config.gif_balanced_keep_frames, 20);
    assert_eq!(config.gif_max_memory_mb, 80);
    // 验证 Arc 引用同一对象（快照应共享底层数据）
    assert!(Arc::ptr_eq(&config.desktop, &engine.desktop));
    assert!(Arc::ptr_eq(&config.volume_control, &engine.volume_control));
}

#[test]
fn renderer_config_default_values() {
    // 未修改任何配置时，快照应反映默认值
    let engine = create_test_engine();
    let config = engine.renderer_config();
    assert_eq!(config.gif_memory_strategy, GifMemoryStrategy::default());
    assert_eq!(
        config.gif_balanced_keep_frames,
        DEFAULT_BALANCED_KEEP_FRAMES
    );
    assert_eq!(
        config.gif_max_memory_mb,
        crate::wallpaper::gif_decode::DEFAULT_MAX_GIF_MEMORY_MB
    );
    assert!(!config.video_hdr_passthrough, "HDR 直通默认应为关闭");
}

// ========== set_video_quality 幂等测试 ==========

#[test]
fn set_video_quality_same_value_skips_renderers() {
    let mut engine = create_test_engine();
    let shared = insert_mock_video(&mut engine, "monitor_video");
    assert_eq!(
        engine.video_quality,
        VideoQuality::Balanced,
        "引擎初始画质为默认均衡档"
    );

    // 同档位重复下发：不触达渲染器。
    engine.set_video_quality(VideoQuality::Balanced);
    assert!(
        shared.lock().unwrap().quality_calls.is_empty(),
        "相同档位不应调用渲染器 set_video_quality"
    );
}

#[test]
fn set_video_quality_change_notifies_each_renderer_once() {
    let mut engine = create_test_engine();
    let first = insert_mock_video(&mut engine, "monitor_video_1");
    let second = insert_mock_video(&mut engine, "monitor_video_2");

    engine.set_video_quality(VideoQuality::Quality);
    assert_eq!(engine.video_quality, VideoQuality::Quality);
    for shared in [&first, &second] {
        assert_eq!(
            shared.lock().unwrap().quality_calls,
            vec![VideoQuality::Quality],
            "档位变化时每个活跃渲染器只应收到一次下发"
        );
    }

    // 再次以同一目标值调用：不重复下发。
    engine.set_video_quality(VideoQuality::Quality);
    for shared in [&first, &second] {
        assert_eq!(
            shared.lock().unwrap().quality_calls,
            vec![VideoQuality::Quality],
            "同值重复调用不应再次下发"
        );
    }
}

// ========== set_playback_settings 测试 ==========

#[test]
fn set_playback_settings_sanitizes_inputs() {
    let mut engine = create_test_engine();

    // NaN 音量回退默认值；超界音量被 clamp；非法速度回退 1.0
    engine.set_playback_settings(f32::NAN, true, 2.0);
    assert!((engine.audio_volume - AudioConfig::default().volume).abs() < 1e-6);
    assert!(engine.audio_muted);
    assert_eq!(engine.video_speed, 2.0);

    engine.set_playback_settings(1.5, false, -1.0);
    assert_eq!(engine.audio_volume, 1.0);
    assert_eq!(engine.video_speed, 1.0);

    // 快照应反映合法输入
    engine.set_playback_settings(0.3, false, 1.5);
    let cfg = engine.renderer_config();
    assert!((cfg.audio_volume - 0.3).abs() < 1e-6);
    assert!(!cfg.audio_muted);
    assert_eq!(cfg.video_speed, 1.5);
}

// ========== set_hdr_passthrough 测试 ==========

/// 插入一个 Mock 视频渲染器并登记 wallpaper_sources，返回共享状态句柄。
fn insert_mock_video(
    engine: &mut WallpaperEngine,
    display_id: &str,
) -> Arc<Mutex<MockRendererState>> {
    let (renderer, shared) = MockRenderer::new();
    engine.wallpaper_sources.insert(
        display_id.to_string(),
        (
            WallpaperSource::File("/test.mp4".to_string()),
            WallpaperType::Video,
        ),
    );
    engine
        .wallpapers
        .insert(display_id.to_string(), Box::new(renderer));
    shared
}

#[test]
fn set_hdr_passthrough_paused_or_terminated_only_updates_flag() {
    let mut engine = create_test_engine();
    let paused = insert_mock_video(&mut engine, "monitor_paused");
    paused.lock().unwrap().state = WallpaperState::Paused;
    let terminated = insert_mock_video(&mut engine, "monitor_terminated");
    terminated.lock().unwrap().state = WallpaperState::Terminated;

    engine.set_hdr_passthrough(true);
    assert!(engine.video_hdr_passthrough, "开关值应更新");

    for shared in [&paused, &terminated] {
        let state = shared.lock().unwrap();
        assert_eq!(
            state.hdr_passthrough_calls,
            vec![true],
            "渲染器应收到新标志"
        );
        assert!(!state.terminated, "Paused/Terminated 不应被终止重建");
        assert!(!state.played, "Paused/Terminated 不应被强行播放");
    }
    // SD-14：暂停态记入待重建；Terminated 由 revive 时 play() 用新标志，无需标记
    assert!(
        engine.pending_hdr_rebuild.contains("monitor_paused"),
        "Paused 视频应标记待恢复时重建"
    );
    assert!(
        !engine.pending_hdr_rebuild.contains("monitor_terminated"),
        "Terminated 视频不应标记待重建"
    );

    // 相同值幂等：不重复下发
    engine.set_hdr_passthrough(true);
    assert_eq!(
        terminated.lock().unwrap().hdr_passthrough_calls,
        vec![true],
        "相同开关值不应重复下发"
    );
}

#[test]
fn set_hdr_passthrough_playing_rebuilds_video() {
    let mut engine = create_test_engine();
    let playing = insert_mock_video(&mut engine, "monitor_playing");
    playing.lock().unwrap().state = WallpaperState::Playing;

    engine.set_hdr_passthrough(true);

    let state = playing.lock().unwrap();
    assert_eq!(state.hdr_passthrough_calls, vec![true]);
    assert!(state.terminated, "播放中视频应先终止后重建");
    assert!(state.played, "播放中视频应按新参数重新 play");
    assert_eq!(state.state, WallpaperState::Playing);
    drop(state);
    assert!(
        !engine.pending_hdr_rebuild.contains("monitor_playing"),
        "播放中即时重建不应留待重建标记"
    );
}

#[test]
fn sd14_hdr_passthrough_on_paused_video_rebuilds_on_resume() {
    // SD-14：暂停态切 HDR 直通不立即重建；恢复时改走重建以应用新 mpv 参数。
    let mut engine = create_test_engine();
    let shared = insert_mock_video(&mut engine, "monitor_0");
    shared.lock().unwrap().state = WallpaperState::Playing;
    // 模拟快路径暂停：PauseSender 共享态为 Paused（base.state 仍 Playing）
    let (sender, _rx, pause_shared) = create_pause_channel();
    pause_shared.write().unwrap().state = WallpaperState::Paused;
    engine.pause_senders.insert("monitor_0".to_string(), sender);

    engine.set_hdr_passthrough(true);
    {
        let state = shared.lock().unwrap();
        assert_eq!(state.hdr_passthrough_calls, vec![true]);
        assert!(!state.terminated, "暂停态切 HDR 不应立即终止重建");
        assert!(!state.played, "暂停态切 HDR 不应启动播放");
    }
    assert!(engine.pending_hdr_rebuild.contains("monitor_0"));

    // 恢复：走重建（terminate → play → reembed），消费待重建标记
    assert!(engine.resume_wallpaper_fast("monitor_0").unwrap());
    let state = shared.lock().unwrap();
    assert!(state.terminated, "恢复时应重建（先终止旧渲染器）");
    assert!(state.played, "恢复时应以新参数重新 play");
    assert_eq!(state.state, WallpaperState::Playing);
    drop(state);
    assert!(!engine.pending_hdr_rebuild.contains("monitor_0"));
}

#[test]
fn sd15_sync_playback_settings_broadcasts_changed_fields_only() {
    // SD-15：热重载 / update_config 改音量、静音、速度时同步运行中渲染器，
    // 无变化字段不下发。
    let mut engine = create_test_engine();
    engine
        .wallpaper_mode
        .insert("monitor_0".to_string(), WallpaperMode::WorkerW);
    let (renderer, shared) = MockRenderer::new();
    engine
        .wallpapers
        .insert("monitor_0".to_string(), Box::new(renderer));
    let (sender, mut rx, sender_shared) = create_pause_channel();
    engine.pause_senders.insert("monitor_0".to_string(), sender);

    // 默认种子 0.8 / false / 1.0 → 0.5 / true / 1.5：三项全部变化
    engine.sync_playback_settings(0.5, true, 1.5);
    assert!((engine.audio_volume - 0.5).abs() < f32::EPSILON);
    assert!(engine.audio_muted);
    assert!((engine.video_speed - 1.5).abs() < f32::EPSILON);
    assert!(
        matches!(rx.try_recv(), Ok(PauseCommand::SetVolume(v)) if (v - 0.5).abs() < 1e-6),
        "音量变化应广播 SetVolume"
    );
    assert!(
        matches!(rx.try_recv(), Ok(PauseCommand::ToggleMute)),
        "静音变化应广播静音切换"
    );
    assert!(
        sender_shared.read().unwrap().pre_mute_volume.is_some(),
        "静音标记应置位"
    );
    assert_eq!(shared.lock().unwrap().speed_calls, vec![1.5]);

    // 相同值再次同步：幂等零下发
    engine.sync_playback_settings(0.5, true, 1.5);
    assert!(rx.try_recv().is_err(), "未变化的配置不应重复广播");
    assert_eq!(
        shared.lock().unwrap().speed_calls,
        vec![1.5],
        "速度不应重复下发"
    );

    // 仅改音量且配置仍静音：先音量后重下静音，避免 SetVolume 清掉静音态
    engine.sync_playback_settings(0.2, true, 1.5);
    assert!(matches!(rx.try_recv(), Ok(PauseCommand::SetVolume(v)) if (v - 0.2).abs() < 1e-6));
    assert!(
        matches!(rx.try_recv(), Ok(PauseCommand::ToggleMute)),
        "仅改音量而配置仍静音时须重下静音目标值"
    );
    assert!(sender_shared.read().unwrap().pre_mute_volume.is_some());
}

#[test]
fn sd25_sync_scaling_modes_applies_changed_display_to_renderer() {
    // SD-25：配置改动 scaling.modes 时对生效模式变化的活跃显示器下发缩放。
    let mut engine = create_test_engine();
    let (r0, s0) = MockRenderer::new();
    let src0 = WallpaperSource::File("/a.gif".to_string());
    engine
        .embed_and_register_renderer(Box::new(r0), "display_a", &src0, WallpaperType::Gif)
        .unwrap();
    let (r1, s1) = MockRenderer::new();
    let src1 = WallpaperSource::File("/b.gif".to_string());
    engine
        .embed_and_register_renderer(Box::new(r1), "display_b", &src1, WallpaperType::Gif)
        .unwrap();

    // 初始 Fill；配置把 display_a 改为 Fit（仅该屏差异下发）
    let mut modes = BTreeMap::new();
    modes.insert("display_a".to_string(), ScalingMode::Fit);
    let pending = engine.sync_scaling_modes(&modes);
    assert!(pending.is_empty(), "非视频屏应同步应用，无待重建项");
    assert_eq!(engine.scaling_mode_for("display_a"), ScalingMode::Fit);
    assert_eq!(engine.scaling_mode_for("display_b"), ScalingMode::Fill);
    assert_eq!(
        s0.lock().unwrap().scaling_mode_calls,
        vec![ScalingMode::Fit]
    );
    assert!(
        s1.lock().unwrap().scaling_mode_calls.is_empty(),
        "生效模式未变化的显示器不应下发"
    );

    // 相同配置再次同步：幂等，不重复下发
    let pending = engine.sync_scaling_modes(&modes);
    assert!(pending.is_empty());
    assert_eq!(
        s0.lock().unwrap().scaling_mode_calls,
        vec![ScalingMode::Fit]
    );

    // 改为 "all" 兜底 Tile：两屏生效模式都变化
    let mut modes_all = BTreeMap::new();
    modes_all.insert("all".to_string(), ScalingMode::Tile);
    let pending = engine.sync_scaling_modes(&modes_all);
    assert!(pending.is_empty());
    assert_eq!(
        s0.lock().unwrap().scaling_mode_calls,
        vec![ScalingMode::Fit, ScalingMode::Tile]
    );
    assert_eq!(
        s1.lock().unwrap().scaling_mode_calls,
        vec![ScalingMode::Tile]
    );
    assert_eq!(engine.scaling_mode_for("display_b"), ScalingMode::Tile);
}

#[test]
fn sync_scaling_modes_returns_pending_video_rebuild_and_keeps_old_mode() {
    // 视频屏缩放变化需由壳层共享编排重建；core 同步不直接改生效值，
    // 返回待重建项并保持旧模式，避免 switch_wallpaper 因 same_target 短路。
    let mut engine = create_test_engine();
    let (r_vid, _s_vid) = MockRenderer::new();
    let src_vid = WallpaperSource::File("/b.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(r_vid),
            "display_vid",
            &src_vid,
            WallpaperType::Video,
        )
        .unwrap();

    let mut modes = BTreeMap::new();
    modes.insert("display_vid".to_string(), ScalingMode::Tile);
    let pending = engine.sync_scaling_modes(&modes);
    assert_eq!(
        pending,
        vec![("display_vid".to_string(), ScalingMode::Tile)],
        "视频屏缩放变化应返回待共享编排重建项"
    );
    assert_eq!(
        engine.scaling_mode_for("display_vid"),
        ScalingMode::Fill,
        "重建前应保持旧生效缩放，成功后由共享编排写回新值"
    );
}

#[test]
fn scaling_mode_snapshot_restore_and_record_all_helpers() {
    // 广播缩放回滚所需的三个记忆辅助方法：快照 / 整体恢复 / "all" 兜底键。
    let mut engine = create_test_engine();
    engine
        .wallpaper_scaling_modes
        .insert("display_a".to_string(), ScalingMode::Fit);
    let snapshot = engine.scaling_modes_snapshot();
    engine.record_all_scaling_mode(ScalingMode::Tile);
    engine
        .wallpaper_scaling_modes
        .insert("display_a".to_string(), ScalingMode::Stretch);
    assert_eq!(engine.scaling_mode_for("display_a"), ScalingMode::Stretch);
    assert_eq!(engine.scaling_mode_for("all"), ScalingMode::Tile);

    engine.restore_scaling_modes_snapshot(&snapshot);
    assert_eq!(
        engine.scaling_mode_for("display_a"),
        ScalingMode::Fit,
        "快照恢复应还原精确键"
    );
    assert!(
        !engine.wallpaper_scaling_modes.contains_key("all"),
        "快照恢复应清掉失败广播写入的 all 键"
    );
}

// ========== set_scaling_mode 测试 ==========

#[test]
fn set_scaling_mode_no_entry_returns_ok() {
    // 未注册任何壁纸时调用应返回 Ok（no-op）
    let mut engine = create_test_engine();
    let result = engine.set_scaling_mode("nonexistent", ScalingMode::Fit);
    assert!(result.is_ok());
}

#[test]
fn set_scaling_mode_native_no_source_returns_ok() {
    // Native 模式但 wallpaper_sources 无记录：跳过 set_native_wallpaper
    // 这测试了 Native 模式重设壁纸路径的边界情况（mode 有记录但 source 丢失）
    let mut engine = create_test_engine();
    engine
        .wallpaper_mode
        .insert("monitor_0".to_string(), WallpaperMode::Native);
    // 不插入 wallpaper_sources，使 if let 不匹配
    let result = engine.set_scaling_mode("monitor_0", ScalingMode::Fit);
    assert!(result.is_ok());
    // 清理：避免 Drop 调用 clear_native_wallpaper
    engine.wallpaper_mode.clear();
}

#[test]
fn set_scaling_mode_workerw_gif_calls_renderer() {
    // WorkerW + Gif 类型：应直接调用 renderer.set_scaling_mode
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.gif".to_string());
    engine
        .embed_and_register_renderer(Box::new(renderer), "monitor_0", &source, WallpaperType::Gif)
        .unwrap();

    let result = engine.set_scaling_mode("monitor_0", ScalingMode::Fit);
    assert!(result.is_ok());

    // 验证渲染器收到了 set_scaling_mode 调用
    let state = shared.lock().unwrap();
    assert_eq!(state.scaling_mode_calls, vec![ScalingMode::Fit]);
}

#[test]
fn set_scaling_mode_workerw_image_calls_renderer() {
    // WorkerW + Image 类型（如 WebP 格式）：同样直接调用 renderer
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.webp".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Image,
        )
        .unwrap();

    let result = engine.set_scaling_mode("monitor_0", ScalingMode::Stretch);
    assert!(result.is_ok());

    let state = shared.lock().unwrap();
    assert_eq!(state.scaling_mode_calls, vec![ScalingMode::Stretch]);
}

#[test]
fn set_scaling_mode_workerw_no_renderer_returns_ok() {
    // WorkerW 模式有 source 记录（非 Video）但 wallpapers 无渲染器
    // 这是一致性边界场景：source 存在但渲染器已丢失
    let mut engine = create_test_engine();
    engine
        .wallpaper_mode
        .insert("monitor_0".to_string(), WallpaperMode::WorkerW);
    engine.wallpaper_sources.insert(
        "monitor_0".to_string(),
        (
            WallpaperSource::File("/test.gif".to_string()),
            WallpaperType::Gif,
        ),
    );
    // 不插入 wallpapers 渲染器

    let result = engine.set_scaling_mode("monitor_0", ScalingMode::Fit);
    assert!(result.is_ok());
}

// ========== seed_scaling_modes / scaling_mode_for 兜底 测试 ==========

#[test]
fn seed_scaling_modes_scaling_mode_for_returns_config_value() {
    // 种子化后 scaling_mode_for 返回配置值（配置为持久化真相源）
    let mut engine = create_test_engine();
    let mut modes = BTreeMap::new();
    modes.insert(r"\\.\DISPLAY1".to_string(), ScalingMode::Tile);
    modes.insert(r"\\.\DISPLAY2".to_string(), ScalingMode::Fit);
    engine.seed_scaling_modes(&modes);

    assert_eq!(engine.scaling_mode_for(r"\\.\DISPLAY1"), ScalingMode::Tile);
    assert_eq!(engine.scaling_mode_for(r"\\.\DISPLAY2"), ScalingMode::Fit);
    // 无精确项且无 "all" 兜底 → 默认 Fill
    assert_eq!(engine.scaling_mode_for(r"\\.\DISPLAY9"), ScalingMode::Fill);
}

#[test]
fn seed_scaling_modes_overwrites_existing_runtime_value() {
    // 同 key 时以配置值覆盖运行时残留值
    let mut engine = create_test_engine();
    engine
        .wallpaper_scaling_modes
        .insert(r"\\.\DISPLAY1".to_string(), ScalingMode::Center);
    let mut modes = BTreeMap::new();
    modes.insert(r"\\.\DISPLAY1".to_string(), ScalingMode::Stretch);
    engine.seed_scaling_modes(&modes);

    assert_eq!(
        engine.scaling_mode_for(r"\\.\DISPLAY1"),
        ScalingMode::Stretch
    );
}

#[test]
fn scaling_mode_for_all_fallback_used_when_no_exact_match() {
    // "all" 兜底：无精确项时对所有显示器生效；精确项优先
    let mut engine = create_test_engine();
    let mut modes = BTreeMap::new();
    modes.insert("all".to_string(), ScalingMode::Tile);
    modes.insert(r"\\.\DISPLAY1".to_string(), ScalingMode::Fit);
    engine.seed_scaling_modes(&modes);

    assert_eq!(engine.scaling_mode_for(r"\\.\DISPLAY1"), ScalingMode::Fit);
    assert_eq!(engine.scaling_mode_for(r"\\.\DISPLAY2"), ScalingMode::Tile);
    assert_eq!(engine.scaling_mode_for("unknown"), ScalingMode::Tile);
}

#[test]
fn scaling_mode_for_defaults_to_fill_when_empty() {
    // 既无精确项也无 "all" → 默认 Fill（与既有默认行为一致）
    let engine = create_test_engine();
    assert_eq!(engine.scaling_mode_for(r"\\.\DISPLAY1"), ScalingMode::Fill);
}

// ========== set_speed 测试 ==========

#[tokio::test]
async fn set_speed_with_renderer_calls_renderer() {
    // 有渲染器时应调用 renderer.set_speed
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    let result = engine.set_speed("monitor_0", 1.5);
    assert!(result.is_ok());

    let state = shared.lock().unwrap();
    assert_eq!(state.speed_calls, vec![1.5]);
}

#[tokio::test]
async fn set_speed_no_renderer_returns_ok() {
    // 无渲染器时应返回 Ok（no-op）
    let mut engine = create_test_engine();
    let result = engine.set_speed("nonexistent", 2.0);
    assert!(result.is_ok());
}

#[tokio::test]
async fn set_speed_for_all_no_active_displays_returns_ok() {
    // 无活跃显示器时为 no-op，但仍同步引擎级速度（供后续新建渲染器继承）
    let mut engine = create_test_engine();
    assert!(engine.set_speed_for_all(2.0).is_ok());
    assert_eq!(engine.video_speed, 2.0);
}

#[tokio::test]
async fn set_speed_for_all_applies_to_every_active_display() {
    // "all" 广播必须覆盖所有活跃显示器，而不是只改第一个/静默 no-op
    let mut engine = create_test_engine();
    let source = WallpaperSource::File("/test.mp4".to_string());
    let (r0, s0) = MockRenderer::new();
    engine
        .embed_and_register_renderer(Box::new(r0), "monitor_0", &source, WallpaperType::Video)
        .unwrap();
    let (r1, s1) = MockRenderer::new();
    engine
        .embed_and_register_renderer(Box::new(r1), "monitor_1", &source, WallpaperType::Video)
        .unwrap();

    engine.set_speed_for_all(1.25).unwrap();

    assert_eq!(s0.lock().unwrap().speed_calls, vec![1.25]);
    assert_eq!(s1.lock().unwrap().speed_calls, vec![1.25]);
    assert_eq!(engine.video_speed, 1.25);
}

// ========== set_interaction_mode 测试 ==========

#[test]
fn set_interaction_mode_true_updates_engine_and_renderer() {
    // 启用交互模式：engine.interaction_mode = true，渲染器仅经 set_interaction_mode 收到 enabled=true
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.gif".to_string());
    engine
        .embed_and_register_renderer(Box::new(renderer), "monitor_0", &source, WallpaperType::Gif)
        .unwrap();

    let result = engine.set_interaction_mode(true);
    assert!(result.is_ok());
    assert!(engine.interaction_mode);

    let state = shared.lock().unwrap();
    assert_eq!(state.interaction_mode_calls, vec![true]);
    // 收敛后不再重复下发穿透：仅通过 set_interaction_mode 单次生效
    assert!(state.passthrough_calls.is_empty());
}

#[test]
fn set_interaction_mode_false_updates_engine_and_renderer() {
    // 禁用交互模式：engine.interaction_mode = false，渲染器仅经 set_interaction_mode 收到 enabled=false
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.gif".to_string());
    engine
        .embed_and_register_renderer(Box::new(renderer), "monitor_0", &source, WallpaperType::Gif)
        .unwrap();

    let result = engine.set_interaction_mode(false);
    assert!(result.is_ok());
    assert!(!engine.interaction_mode);

    let state = shared.lock().unwrap();
    assert_eq!(state.interaction_mode_calls, vec![false]);
    // 收敛后不再重复下发穿透：仅通过 set_interaction_mode 单次生效
    assert!(state.passthrough_calls.is_empty());
}

#[test]
fn set_interaction_mode_no_renderer_returns_ok() {
    // 无渲染器时应返回 Ok，仅更新 engine 状态
    let mut engine = create_test_engine();
    let result = engine.set_interaction_mode(true);
    assert!(result.is_ok());
    assert!(engine.interaction_mode);
}

#[test]
fn set_interaction_mode_skipped_while_pure_mode_active() {
    // B2：纯净模式活跃时，set_interaction_mode 仅更新字段（供退出时还原），
    // 跳过对已置顶窗口的交互/穿透切换（D2：模式内强制关闭穿透，不得重开）。
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.gif".to_string());
    engine
        .embed_and_register_renderer(Box::new(renderer), "monitor_0", &source, WallpaperType::Gif)
        .unwrap();
    // 模拟"已进入纯净模式"的权威状态（此处仅需 Some，不涉及真实窗口）。
    engine.interaction_mode = true;
    engine.pure_mode = Some(PureModeState {
        lifted: Vec::new(),
        arrangement: engine.arrangement(),
        paused_videos: Vec::new(),
    });

    let result = engine.set_interaction_mode(false);
    assert!(result.is_ok());
    assert!(!engine.interaction_mode, "模式内仍应更新字段以供退出时还原");

    let state = shared.lock().unwrap();
    assert!(
        state.interaction_mode_calls.is_empty(),
        "纯净模式内不应切换渲染器交互模式"
    );
    assert!(
        state.passthrough_calls.is_empty(),
        "纯净模式内不应重开鼠标穿透（D2）"
    );
}

#[test]
fn sd55_exit_pure_mode_restores_passthrough_for_non_lifted_renderers() {
    // SD-55：视频显示器原窗口不在 lifted（纯净模式用临时覆盖窗呈现），模式内
    // set_interaction_mode(true) 只记录字段不下发；退出时须对全部渲染器按最新
    // interaction_mode 还原穿透，而不是只遍历 lifted。
    let _guard = lock_pure_mode_flag_tests();
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_video",
            &source,
            WallpaperType::Video,
        )
        .unwrap();
    engine.interaction_mode = false; // 进入前：穿透模式
    engine.pure_mode = Some(PureModeState {
        lifted: Vec::new(), // 视频显示器原窗口不被摘出
        arrangement: engine.arrangement(),
        paused_videos: Vec::new(),
    });

    engine.set_interaction_mode(true).unwrap();
    assert!(
        shared.lock().unwrap().passthrough_calls.is_empty(),
        "纯净模式内不得下发穿透切换"
    );
    engine.exit_pure_mode().unwrap();
    assert_eq!(
        shared.lock().unwrap().passthrough_calls,
        vec![false],
        "退出纯净模式后应按 interaction_mode=true 关闭非 lifted 渲染器的穿透"
    );
}

// ========== toggle_interaction 测试 ==========

#[test]
fn toggle_interaction_false_to_true() {
    // 默认 false → 切换为 true，返回 true
    let mut engine = create_test_engine();
    assert!(!engine.interaction_mode);
    let result = engine.toggle_interaction();
    assert!(result.is_ok());
    assert!(result.unwrap());
    assert!(engine.interaction_mode);
}

#[test]
fn toggle_interaction_true_to_false() {
    // 先启用再切换 → 返回 false
    let mut engine = create_test_engine();
    engine.set_interaction_mode(true).unwrap();
    let result = engine.toggle_interaction();
    assert!(result.is_ok());
    assert!(!result.unwrap());
    assert!(!engine.interaction_mode);
}

#[test]
fn toggle_interaction_twice_returns_to_original() {
    // 两次切换应回到原始状态
    let mut engine = create_test_engine();
    let first = engine.toggle_interaction().unwrap();
    let second = engine.toggle_interaction().unwrap();
    assert!(first);
    assert!(!second);
    assert!(!engine.interaction_mode);
}

// ========== embed_and_register_renderer 测试 ==========

#[test]
fn embed_and_register_renderer_mock_registers_all_state() {
    // MockRenderer (hwnd=None) 跳过 WorkerW 嵌入，注册全部状态
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.mp4".to_string());

    let result = engine.embed_and_register_renderer(
        Box::new(renderer),
        "monitor_0",
        &source,
        WallpaperType::Video,
    );
    assert!(result.is_ok());

    // 验证所有状态已注册
    assert!(engine.wallpapers.contains_key("monitor_0"));
    assert_eq!(
        engine.wallpaper_mode.get("monitor_0"),
        Some(&WallpaperMode::WorkerW)
    );
    assert!(engine.wallpaper_sources.contains_key("monitor_0"));
    assert!(engine.pause_senders.contains_key("monitor_0"));
}

#[test]
fn embed_and_register_renderer_multiple_displays() {
    // 多显示器独立注册：互不影响
    let mut engine = create_test_engine();
    let (r1, _s1) = MockRenderer::new();
    let (r2, _s2) = MockRenderer::new();
    let source1 = WallpaperSource::File("/test1.mp4".to_string());
    let source2 = WallpaperSource::File("/test2.gif".to_string());

    engine
        .embed_and_register_renderer(Box::new(r1), "monitor_0", &source1, WallpaperType::Video)
        .unwrap();
    engine
        .embed_and_register_renderer(Box::new(r2), "monitor_1", &source2, WallpaperType::Gif)
        .unwrap();

    assert_eq!(engine.wallpapers.len(), 2);
    assert_eq!(engine.wallpaper_mode.len(), 2);
    assert_eq!(engine.wallpaper_sources.len(), 2);
    assert_eq!(engine.pause_senders.len(), 2);
}

// ========== close_wallpaper 测试 ==========

#[test]
fn close_wallpaper_no_entry_returns_ok() {
    // 未注册的显示器应返回 Ok（no-op）
    let mut engine = create_test_engine();
    let result = engine.close_wallpaper("nonexistent");
    assert!(result.is_ok());
}

#[test]
fn close_wallpaper_workerw_mock_clears_all_state() {
    // 关闭 WorkerW 壁纸（MockRenderer）：清除全部状态，调用 renderer.terminate
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    let result = engine.close_wallpaper("monitor_0");
    assert!(result.is_ok());

    // 验证所有状态已清除
    assert!(!engine.wallpapers.contains_key("monitor_0"));
    assert!(!engine.wallpaper_mode.contains_key("monitor_0"));
    assert!(!engine.wallpaper_sources.contains_key("monitor_0"));
    assert!(!engine.pause_senders.contains_key("monitor_0"));

    // 验证渲染器被 terminate
    assert!(shared.lock().unwrap().terminated);
}

#[test]
fn sd45_close_wallpaper_failure_rolls_back_registrations() {
    // SD-45：close 部分失败返回 Err 时不得留下半更新（登记已被清空）。
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    shared.lock().unwrap().fail_terminate = true;
    let source = WallpaperSource::File("/test.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();
    engine.pending_hdr_rebuild.insert("monitor_0".to_string());
    assert!(engine.pause_senders.contains_key("monitor_0"));

    let err = engine
        .close_wallpaper("monitor_0")
        .expect_err("terminate 失败时 close 应返回 Err");
    assert!(err.to_string().contains("close_wallpaper 部分失败"));
    assert!(
        engine.wallpapers.contains_key("monitor_0"),
        "失败后应回滚渲染器登记"
    );
    assert!(engine.wallpaper_mode.contains_key("monitor_0"));
    assert!(engine.wallpaper_sources.contains_key("monitor_0"));
    assert!(
        engine.pause_senders.contains_key("monitor_0"),
        "失败后应回滚 pause_senders 登记"
    );
    assert!(
        engine.pending_hdr_rebuild.contains("monitor_0"),
        "失败后应回滚 HDR 待重建标记"
    );
}

// ========== close_wallpaper_by_path 测试 ==========

#[test]
fn close_wallpaper_by_path_match_closes_wallpaper() {
    // 路径匹配时应关闭对应壁纸
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let path = "/test/wallpaper.mp4".to_string();
    let source = WallpaperSource::File(path.clone());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    let result = engine.close_wallpaper_by_path(&path);
    assert!(result.is_ok());

    // 验证状态已清除
    assert!(!engine.has_wallpaper("monitor_0"));
}

#[test]
fn close_wallpaper_by_path_no_match_returns_ok() {
    // 路径不匹配时应返回 Ok 且不修改状态
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let path = "/test/wallpaper.mp4".to_string();
    let source = WallpaperSource::File(path.clone());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    let result = engine.close_wallpaper_by_path("/different/path.mp4");
    assert!(result.is_ok());

    // 验证状态未被修改
    assert!(engine.has_wallpaper("monitor_0"));
}

#[test]
fn close_wallpaper_by_path_url_source_no_match() {
    // URL 来源不应匹配文件路径
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let source = WallpaperSource::Url("https://example.com".to_string());
    engine
        .embed_and_register_renderer(Box::new(renderer), "monitor_0", &source, WallpaperType::Web)
        .unwrap();

    let result = engine.close_wallpaper_by_path("https://example.com");
    assert!(result.is_ok());
    // URL 不匹配 File 路径，状态应保持
    assert!(engine.has_wallpaper("monitor_0"));
}

// ========== shutdown 测试 ==========

#[test]
fn shutdown_clears_all_wallpapers() {
    // shutdown 应关闭所有壁纸并清空状态
    let mut engine = create_test_engine();
    let (r1, _s1) = MockRenderer::new();
    let (r2, _s2) = MockRenderer::new();
    let source1 = WallpaperSource::File("/test1.mp4".to_string());
    let source2 = WallpaperSource::File("/test2.gif".to_string());

    engine
        .embed_and_register_renderer(Box::new(r1), "monitor_0", &source1, WallpaperType::Video)
        .unwrap();
    engine
        .embed_and_register_renderer(Box::new(r2), "monitor_1", &source2, WallpaperType::Gif)
        .unwrap();
    assert_eq!(engine.wallpapers.len(), 2);

    engine.shutdown();

    // 验证所有壁纸已关闭
    assert!(engine.wallpapers.is_empty());
    assert!(engine.wallpaper_mode.is_empty());
    assert!(engine.wallpaper_sources.is_empty());
    assert!(engine.pause_senders.is_empty());
}

#[test]
fn v13_cleanup_internal_clears_scaling_modes() {
    // v13.0: cleanup_internal（shutdown 路径）应清空 wallpaper_scaling_modes，
    // 与 pause_senders.clear() 对称。
    // 场景：设置 2 个壁纸 + 各自 set_scaling_mode 成功 → shutdown →
    // wallpaper_scaling_modes 为空
    let mut engine = create_test_engine();

    // 设置 2 个壁纸到不同 display_id
    for i in 0..2 {
        let (renderer, _shared) = MockRenderer::new();
        let source = WallpaperSource::File(format!("/test_{}.mp4", i));
        engine
            .embed_and_register_renderer(
                Box::new(renderer),
                &format!("monitor_{}", i),
                &source,
                WallpaperType::Video,
            )
            .unwrap();

        // set_scaling_mode（视频屏：核心层仅记录记忆）
        let result = engine.set_scaling_mode(&format!("monitor_{}", i), ScalingMode::Fit);
        assert!(result.is_ok(), "set_scaling_mode for monitor_{} 应成功", i);
    }

    // 验证 wallpaper_scaling_modes 含 2 个条目
    assert_eq!(
        engine.wallpaper_scaling_modes.len(),
        2,
        "shutdown 前应有 2 个 scaling mode 条目"
    );

    // shutdown（内部调用 cleanup_internal）
    engine.shutdown();

    // 验证 wallpaper_scaling_modes 已清空
    assert!(
        engine.wallpaper_scaling_modes.is_empty(),
        "v13.0: cleanup_internal 应清空 wallpaper_scaling_modes"
    );
    // 同时验证 pause_senders 也已清空（回归防护）
    assert!(engine.pause_senders.is_empty());
}

#[test]
fn shutdown_with_no_wallpapers_is_noop() {
    // 无壁纸时 shutdown 应不 panic
    let mut engine = create_test_engine();
    engine.shutdown();
    assert!(engine.wallpapers.is_empty());
}

// ========== set_scaling_mode 视频记忆记录（实际重建由壳层共享编排执行） ==========

#[test]
fn set_scaling_mode_video_only_records_memory_without_direct_renderer_call() {
    // 视频壁纸缩放须重建 mpv（由壳层共享切换编排执行）；
    // 核心同步方法只记录缩放记忆，不直接向渲染器下发（VideoRenderer 不支持原地缩放）。
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    let result = engine.set_scaling_mode("monitor_0", ScalingMode::Fit);
    assert!(result.is_ok(), "核心层记录记忆应返回 Ok");
    assert_eq!(
        engine.wallpaper_scaling_modes.get("monitor_0"),
        Some(&ScalingMode::Fit),
        "视频屏缩放记忆应更新，供共享编排成功后保持"
    );
    assert!(
        shared.lock().unwrap().scaling_mode_calls.is_empty(),
        "核心层不应直接对视频渲染器调用 set_scaling_mode"
    );
    assert!(
        engine.has_wallpaper("monitor_0"),
        "核心层不关闭视频壁纸（重建/占位由共享编排负责）"
    );
}

#[test]
fn v13_close_wallpaper_preserves_scaling_modes() {
    // SD-04：close_wallpaper 不再清除 wallpaper_scaling_modes——缩放记忆是按显示器的
    // 用户偏好而非运行态，保留它避免 legacy / Native 关闭后下次轮换 / 设图退回 Fill。
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let source = WallpaperSource::File("/test_video.mp4".to_string());

    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    // 核心 set_scaling_mode 记录 monitor_0 记忆
    let result = engine.set_scaling_mode("monitor_0", ScalingMode::Fit);
    assert!(result.is_ok(), "set_scaling_mode 应成功");
    assert_eq!(
        engine.wallpaper_scaling_modes.get("monitor_0"),
        Some(&ScalingMode::Fit),
        "set_scaling_mode 成功后应记录新 scaling mode"
    );

    // close_wallpaper 保留缩放记忆（SD-04）
    engine.close_wallpaper("monitor_0").unwrap();
    assert_eq!(
        engine.wallpaper_scaling_modes.get("monitor_0"),
        Some(&ScalingMode::Fit),
        "SD-04: close_wallpaper 应保留缩放记忆，避免下次轮换退回 Fill"
    );
    assert_eq!(
        engine.scaling_mode_for("monitor_0"),
        ScalingMode::Fit,
        "关闭后 scaling_mode_for 仍应返回用户设置"
    );
    // 同时验证 4 个运行态 HashMap 已清理（回归防护）
    assert!(!engine.wallpaper_mode.contains_key("monitor_0"));
    assert!(!engine.wallpaper_sources.contains_key("monitor_0"));
    assert!(!engine.pause_senders.contains_key("monitor_0"));
    assert!(!engine.wallpapers.contains_key("monitor_0"));
}

#[test]
fn sd04_note_applied_scaling_matches_commit_write_back_semantics() {
    // SD-04：仅在目标与当前生效值不同时写回 per-display，避免把 "all"/默认回退物化。
    let mut engine = create_test_engine();
    engine.note_applied_scaling("monitor_0", ScalingMode::Fill);
    assert!(
        !engine.wallpaper_scaling_modes.contains_key("monitor_0"),
        "默认 Fill 不应物化成 per-display 条目"
    );
    engine.note_applied_scaling("monitor_0", ScalingMode::Fit);
    assert_eq!(
        engine.scaling_mode_for("monitor_0"),
        ScalingMode::Fit,
        "非默认缩放应写回"
    );

    engine
        .wallpaper_scaling_modes
        .insert("all".to_string(), ScalingMode::Stretch);
    engine.note_applied_scaling("monitor_1", ScalingMode::Stretch);
    assert!(
        !engine.wallpaper_scaling_modes.contains_key("monitor_1"),
        "与 \"all\" 回退值一致时不应物化 per-display 条目"
    );
}

#[test]
fn sd03_close_wallpaper_by_path_closes_all_matching_displays() {
    // SD-03：多屏运行同一壁纸时删除该壁纸必须关闭全部匹配显示器，而非仅首个。
    let mut engine = create_test_engine();
    let same = WallpaperSource::File("/test/shared.mp4".to_string());
    for display_id in ["monitor_0", "monitor_1"] {
        let (renderer, _shared) = MockRenderer::new();
        engine
            .embed_and_register_renderer(
                Box::new(renderer),
                display_id,
                &same,
                WallpaperType::Video,
            )
            .unwrap();
    }
    let other = WallpaperSource::File("/test/other.gif".to_string());
    let (renderer, _shared) = MockRenderer::new();
    engine
        .embed_and_register_renderer(Box::new(renderer), "monitor_2", &other, WallpaperType::Gif)
        .unwrap();

    engine.close_wallpaper_by_path("/test/shared.mp4").unwrap();

    assert!(!engine.has_wallpaper("monitor_0"), "monitor_0 应已关闭");
    assert!(!engine.has_wallpaper("monitor_1"), "monitor_1 应已关闭");
    assert!(
        !engine.wallpaper_sources.contains_key("monitor_0")
            && !engine.wallpaper_sources.contains_key("monitor_1"),
        "匹配屏的 wallpaper_sources 均应清理"
    );
    assert!(engine.has_wallpaper("monitor_2"), "不匹配的壁纸不应被关闭");
}

#[test]
fn sd05_register_renderer_applies_existing_pause_reasons() {
    // SD-05：全局暂停态位图非空时，legacy / 嵌入路径注册的渲染器必须补发 Pause。
    use crate::wallpaper::{create_pause_channel, PauseCommand};
    struct SenderRenderer {
        sender: Option<PauseSender>,
    }
    impl WallpaperRenderer for SenderRenderer {
        fn play(&mut self) -> Result<(), MirrorStarError> {
            Ok(())
        }
        fn pause(&mut self) -> Result<(), MirrorStarError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), MirrorStarError> {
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
            Ok(())
        }
        fn hwnd(&self) -> Option<HWND> {
            None
        }
        fn state(&self) -> WallpaperState {
            WallpaperState::Playing
        }
        fn create_pause_sender(&mut self, _display_id: &str) -> Option<PauseSender> {
            self.sender.take()
        }
    }

    let mut engine = create_test_engine();
    // 先置全局暂停位（无 sender → 仅置位，不发送）
    engine.pause_all_fast(PauseReason::FULLSCREEN).unwrap();
    let (sender, mut rx, _shared) = create_pause_channel();
    let source = WallpaperSource::File("/test/paused.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(SenderRenderer {
                sender: Some(sender),
            }),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(PauseCommand::Pause)),
        "SD-05: 暂停位图非空时新注册渲染器应收到 Pause 命令"
    );
}

// ========== set_scaling_mode 记忆写入（无活跃壁纸 / "all" 兜底） ==========

#[test]
fn set_scaling_mode_records_mode_without_active_wallpaper() {
    // 无活跃壁纸时调用 set_scaling_mode，也应记录用户选择的缩放模式。
    // 此前仅在视频重启成功分支写入，导致"无活跃壁纸改缩放"后记忆停留在旧值，
    // 后续 set_wallpaper 缺省回退取到错误值。
    let mut engine = create_test_engine();
    let result = engine.set_scaling_mode("monitor_0", ScalingMode::Tile);
    assert!(result.is_ok(), "无活跃壁纸时应为 no-op 返回 Ok");
    assert_eq!(
        engine.scaling_mode_for("monitor_0"),
        ScalingMode::Tile,
        "无活跃壁纸时也应记录用户选择的缩放模式"
    );
}

#[test]
fn record_all_scaling_mode_records_all_fallback_key() {
    // 广播全部成功后写入 "all" 兜底键，使无精确项的显示器（含无任何活跃显示器
    // 的场景）也能取到用户选择。
    let mut engine = create_test_engine();
    engine.record_all_scaling_mode(ScalingMode::Center);
    assert_eq!(engine.scaling_mode_for("all"), ScalingMode::Center);
    assert_eq!(
        engine.scaling_mode_for(r"\\.\DISPLAY9"),
        ScalingMode::Center,
        "无精确项显示器应经 'all' 兜底取到该模式"
    );
}

// ========== W13 修复测试：路径规范化匹配 ==========

#[test]
fn close_wallpaper_by_path_case_insensitive_match() {
    // W13: 路径比较应大小写不敏感（to_lowercase 规范化）
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let source = WallpaperSource::File("C:\\Users\\Test\\Wallpaper.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    // 用全小写路径关闭，应匹配
    let result = engine.close_wallpaper_by_path("c:\\users\\test\\wallpaper.mp4");
    assert!(result.is_ok());
    assert!(
        !engine.has_wallpaper("monitor_0"),
        "大小写不敏感的路径应匹配并关闭壁纸"
    );
}

#[test]
fn close_wallpaper_by_path_forward_slash_match() {
    // W13: 正斜杠路径应匹配反斜杠路径（/ → \\ 规范化）
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let source = WallpaperSource::File("C:\\Users\\Test\\Wallpaper.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    // 用正斜杠路径关闭，应匹配
    let result = engine.close_wallpaper_by_path("C:/Users/Test/Wallpaper.mp4");
    assert!(result.is_ok());
    assert!(
        !engine.has_wallpaper("monitor_0"),
        "正斜杠路径应匹配反斜杠路径并关闭壁纸"
    );
}

#[test]
fn close_wallpaper_by_path_combined_case_and_slash_normalization() {
    // W13: 同时存在大小写差异 + 正斜杠差异应匹配
    let mut engine = create_test_engine();
    let (renderer, _shared) = MockRenderer::new();
    let source = WallpaperSource::File("C:\\Users\\Test\\Wallpaper.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "monitor_0",
            &source,
            WallpaperType::Video,
        )
        .unwrap();

    let result = engine.close_wallpaper_by_path("c:/users/test/wallpaper.mp4");
    assert!(result.is_ok());
    assert!(
        !engine.has_wallpaper("monitor_0"),
        "大小写+分隔符混合差异应通过规范化匹配"
    );
}

// ========== 原子交换三段式（B1 / DR-33 / P1-5）==========

#[test]
fn atomic_swap_three_phase_keeps_old_until_commit_and_terminates_it() {
    // 纯净模式是进程级全局标志，与并行的纯模式测试串行，避免 commit 复核误判。
    let _pure_mode_lock = PURE_MODE_FLAG_TEST_MUTEX.lock().unwrap();
    // B1 三段式 + P1-5：旧壁纸在 A 阶段全程留在 map，仅到 C 换槽临界区才移除并 terminate。
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/scene.mp4".to_string());

    // 阶段 1：先有旧 WorkerW 壁纸 → prepare 应返回 Swap（可原子交换）。
    let (old, old_shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);
    assert!(eng.wallpapers.contains_key("d1"), "旧壁纸应在 map");

    // 阶段 1（锁内快照）
    match eng.prepare_atomic_swap("d1") {
        AtomicSwapPrepare::Swap(_) => {}
        _ => panic!("WorkerW 旧壁纸 + 非 Native 应返回 Swap"),
    }

    // 阶段 A（锁内 embed + after_embed）：新窗未登记、旧窗仍在 map。
    let (new, new_shared) = MockRenderer::new();
    let new = eng.embed_atomic_into(Box::new(new), "d1").unwrap();
    assert!(
        eng.wallpapers.contains_key("d1"),
        "A 阶段后旧壁纸仍应在 map 占位（P1-5）"
    );
    assert!(
        !old_shared.lock().unwrap().terminated,
        "A 阶段不应 terminate 旧窗"
    );

    // 阶段 C（锁内换槽）：一次换槽 → 新登记、旧 terminate。
    eng.commit_atomic_swap(
        new,
        "d1",
        &src,
        WallpaperType::Video,
        ScalingMode::default(),
    )
    .unwrap();
    assert!(eng.wallpapers.contains_key("d1"), "换槽后新窗应在 map");
    assert!(
        old_shared.lock().unwrap().terminated,
        "C 阶段应 terminate 旧窗"
    );
    assert!(
        !new_shared.lock().unwrap().terminated,
        "新窗不应被 terminate"
    );
    // 换槽后 wallpaper_sources 已更新为新来源/类型。
    assert_eq!(
        eng.wallpaper_sources.get("d1").map(|(_, t)| *t),
        Some(WallpaperType::Video)
    );
}

#[test]
fn atomic_swap_prepare_fallback_when_no_existing_wallpaper() {
    // 无现有壁纸 → prepare 返回 Fallback，调用方回退三阶段流程（先关后设）。
    let mut eng = create_test_engine();
    match eng.prepare_atomic_swap("d0") {
        AtomicSwapPrepare::Fallback { old_renderer_id } => {
            assert_eq!(old_renderer_id, None, "无旧壁纸无 old_renderer_id");
        }
        _ => panic!("无现有壁纸应返回 Fallback"),
    }
}

#[test]
fn same_target_true_for_same_source_and_scaling() {
    // 同图 + 同缩放模式 → 短路为 true（不重建）。
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/scene.mp4".to_string());
    let (old, _shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);
    eng.wallpaper_scaling_modes
        .insert("d1".to_string(), ScalingMode::Fit);

    assert!(eng.same_target("d1", &src, WallpaperType::Video, ScalingMode::Fit));
}

#[test]
fn same_target_false_when_scaling_mode_differs() {
    // 同图但缩放模式不同 → false（必须重建让新缩放生效）。
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/scene.mp4".to_string());
    let (old, _shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);
    eng.wallpaper_scaling_modes
        .insert("d1".to_string(), ScalingMode::Fit);

    assert!(!eng.same_target("d1", &src, WallpaperType::Video, ScalingMode::Fill));
}

#[test]
fn same_target_false_for_different_source() {
    // 异图 → false；无记录显示器亦为 false。
    let mut eng = create_test_engine();
    let old_src = WallpaperSource::File("C:/w/scene.mp4".to_string());
    let (old, _shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &old_src, WallpaperType::Video);

    let new_src = WallpaperSource::File("C:/w/other.mp4".to_string());
    assert!(!eng.same_target("d1", &new_src, WallpaperType::Video, ScalingMode::default()));
    assert!(!eng.same_target("d2", &old_src, WallpaperType::Video, ScalingMode::default()));
}

#[test]
fn same_target_false_when_renderer_terminated() {
    // SD-07：同图同缩放但渲染器已 Terminated（异常退出 / 被终止）→ 不得短路，
    // 必须重建，否则重设同一壁纸返回 Skipped、画面保持冻结。
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/scene.mp4".to_string());
    let (old, shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);
    eng.wallpaper_scaling_modes
        .insert("d1".to_string(), ScalingMode::Fit);
    shared.lock().unwrap().state = WallpaperState::Terminated;

    assert!(!eng.same_target("d1", &src, WallpaperType::Video, ScalingMode::Fit));
}

#[test]
fn terminated_renderer_ids_lists_only_terminated_sorted() {
    // SD-07：存活看护据 terminated_renderer_ids 识别异常退出渲染器（升序、仅 Terminated）。
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/scene.mp4".to_string());
    let (r_b, shared_b) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(r_b), "d2", &src, WallpaperType::Video);
    let (r_a, _shared_a) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(r_a), "d1", &src, WallpaperType::Video);
    shared_b.lock().unwrap().state = WallpaperState::Terminated;

    assert_eq!(eng.terminated_renderer_ids(), vec!["d2".to_string()]);

    shared_b.lock().unwrap().state = WallpaperState::Playing;
    assert!(eng.terminated_renderer_ids().is_empty());
}

#[test]
fn atomic_swap_commit_succeeds_under_global_pause() {
    // B1 × B3 兼容：全局暂停位图非空时 commit 换槽仍须成功（补发暂停不破坏换槽），
    // 旧窗照常 terminate、新窗入槽。暂停补发经 `pause_senders` 通道下发。
    let _pure_mode_lock = PURE_MODE_FLAG_TEST_MUTEX.lock().unwrap();
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/b.mp4".to_string());

    let (old, old_shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Gif);
    *eng.pause_reasons.lock().unwrap() |= PauseReason::FULLSCREEN; // PauseReason 支持位掩码（BitOrAssign）

    let (new, new_shared) = MockRenderer::new();
    let new = eng.embed_atomic_into(Box::new(new), "d1").unwrap();
    eng.commit_atomic_swap(new, "d1", &src, WallpaperType::Gif, ScalingMode::default())
        .unwrap();
    assert!(eng.wallpapers.contains_key("d1"));
    assert!(old_shared.lock().unwrap().terminated, "旧窗应 terminate");
    assert!(
        !new_shared.lock().unwrap().terminated,
        "新窗不应被 terminate"
    );
}

#[test]
fn commit_atomic_swap_does_not_materialize_inherited_scaling_mode() {
    // 目标缩放模式与该屏当前生效值一致（来自 "all" 回退）时不得写入 per-display
    // 条目，否则后续修改 "all" 缩放会被该条目遮蔽。
    let _pure_mode_lock = PURE_MODE_FLAG_TEST_MUTEX.lock().unwrap();
    let mut eng = create_test_engine();
    eng.wallpaper_scaling_modes
        .insert("all".to_string(), ScalingMode::Fit);
    let src = WallpaperSource::File("C:/w/fit.mp4".to_string());
    let (old, _old_shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);

    let (new, _new_shared) = MockRenderer::new();
    let new = eng.embed_atomic_into(Box::new(new), "d1").unwrap();
    eng.commit_atomic_swap(new, "d1", &src, WallpaperType::Video, ScalingMode::Fit)
        .unwrap();
    assert!(
        !eng.wallpaper_scaling_modes.contains_key("d1"),
        "继承 'all' 时不应物化 per-display 缩放条目"
    );
    assert_eq!(
        eng.wallpaper_scaling_modes.get("all"),
        Some(&ScalingMode::Fit),
        "'all' 条目应保持不变"
    );
}

#[test]
fn commit_atomic_swap_writes_explicit_scaling_mode_override() {
    // 显式传入与当前生效值不同的缩放模式时，必须写回该屏记忆。
    let _pure_mode_lock = PURE_MODE_FLAG_TEST_MUTEX.lock().unwrap();
    let mut eng = create_test_engine();
    eng.wallpaper_scaling_modes
        .insert("all".to_string(), ScalingMode::Fit);
    let src = WallpaperSource::File("C:/w/fill.mp4".to_string());
    let (old, _old_shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);

    let (new, _new_shared) = MockRenderer::new();
    let new = eng.embed_atomic_into(Box::new(new), "d1").unwrap();
    eng.commit_atomic_swap(new, "d1", &src, WallpaperType::Video, ScalingMode::Fill)
        .unwrap();
    assert_eq!(
        eng.wallpaper_scaling_modes.get("d1"),
        Some(&ScalingMode::Fill),
        "显式覆盖应写入 per-display 条目"
    );
}

#[test]
fn commit_atomic_swap_aborts_when_pure_mode_activated_during_wait() {
    // 阶段 B 期间进入纯净模式：commit 必须弃置新窗、保留旧窗与 map 原状。
    let _pure_mode_lock = PURE_MODE_FLAG_TEST_MUTEX.lock().unwrap();
    crate::pure_mode::set_active(false);
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/pure.mp4".to_string());
    let (old, old_shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);

    let (new, new_shared) = MockRenderer::new();
    let new = eng.embed_atomic_into(Box::new(new), "d1").unwrap();
    crate::pure_mode::set_active(true);
    let result = eng.commit_atomic_swap(
        new,
        "d1",
        &src,
        WallpaperType::Video,
        ScalingMode::default(),
    );
    crate::pure_mode::set_active(false);

    assert!(result.is_err(), "纯净模式激活后 commit 应取消换槽");
    assert!(
        !old_shared.lock().unwrap().terminated,
        "旧窗不应被 terminate"
    );
    assert!(
        new_shared.lock().unwrap().terminated,
        "新窗应被终止（弃置）"
    );
    assert!(eng.wallpapers.contains_key("d1"), "旧壁纸应仍在 map");
}

// ========== 原子交换同目标短路：含缩放模式（纯函数）==========

#[test]
fn should_skip_atomic_swap_matrix() {
    // 同 id 同模式 → 可跳过（无任何变化）
    assert!(should_skip_atomic_swap(
        Some("file:a.mp4"),
        ScalingMode::Fill,
        "file:a.mp4",
        ScalingMode::Fill
    ));
    // 同 id 异模式 → 不可跳过（需重建以应用新缩放模式）
    assert!(!should_skip_atomic_swap(
        Some("file:a.mp4"),
        ScalingMode::Fill,
        "file:a.mp4",
        ScalingMode::Fit
    ));
    // 异 id 同模式 → 不可跳过（要换图）
    assert!(!should_skip_atomic_swap(
        Some("file:a.mp4"),
        ScalingMode::Fill,
        "file:b.mp4",
        ScalingMode::Fill
    ));
    // 异 id 异模式 → 不可跳过
    assert!(!should_skip_atomic_swap(
        Some("file:a.mp4"),
        ScalingMode::Fill,
        "file:b.mp4",
        ScalingMode::Fit
    ));
    // 无旧渲染器 → 不可跳过
    assert!(!should_skip_atomic_swap(
        None,
        ScalingMode::Fill,
        "file:a.mp4",
        ScalingMode::Fill
    ));
}

#[test]
fn atomic_swap_pending_records_old_scaling_mode() {
    // 登记旧渲染器并写入缩放模式记忆 → prepare 快照应反映该模式，
    // 短路判定须同时比较 id 与模式（不真正创建渲染器，避免启动 mpv）。
    let mut eng = create_test_engine();
    let src = WallpaperSource::File("C:/w/scene.mp4".to_string());
    let (old, _old_shared) = MockRenderer::new();
    eng.register_renderer_maps(Box::new(old), "d1", &src, WallpaperType::Video);
    eng.wallpaper_scaling_modes
        .insert("d1".to_string(), ScalingMode::Fill);

    let pending = match eng.prepare_atomic_swap("d1") {
        AtomicSwapPrepare::Swap(pending) => pending,
        _ => panic!("WorkerW 旧壁纸 + 非 Native 应返回 Swap"),
    };
    assert_eq!(
        pending.old_scaling_mode,
        ScalingMode::Fill,
        "pending 应记录该显示器当前缩放模式"
    );

    let same_id = renderer_id(&src, WallpaperType::Video);
    assert!(
        should_skip_atomic_swap(
            pending.old_renderer_id.as_deref(),
            pending.old_scaling_mode,
            &same_id,
            ScalingMode::Fill
        ),
        "同图同模式应短路"
    );
    assert!(
        !should_skip_atomic_swap(
            pending.old_renderer_id.as_deref(),
            pending.old_scaling_mode,
            &same_id,
            ScalingMode::Fit
        ),
        "同图不同模式不应短路（需重建以应用新模式）"
    );
}

// ── 源码契约：原子交换 pending 窗不提前污染桌面登记表 ─────────────────

#[test]
fn atomic_swap_embeds_pending_and_registers_only_on_commit() {
    let source = include_str!("../manager.rs");
    // 阶段 A 段落：只允许 pending 嵌入，不得直接调用普通 embed_wallpaper
    let embed = source_segment(
        source,
        "pub fn embed_atomic_into(",
        "pub fn commit_atomic_swap(",
    );
    // 运行期拼接搜索串，避免 include_str! 把测试自身的字面量计入匹配。
    let pending_call = ["embed_wallpaper", "_pending("].join("");
    assert!(
        embed.contains(&pending_call),
        "阶段 A 应调用 {pending_call}（嵌入但不登记）"
    );
    let plain_call = ["embed_wallpaper", "("].join("");
    assert!(
        !embed.contains(&plain_call),
        "阶段 A 不应直接调用 {plain_call}（会提前覆盖旧窗登记）"
    );

    // 阶段 C 段落：校验通过后必须把 pending 窗转为正式登记
    let commit = source_segment(
        source,
        "pub fn commit_atomic_swap(",
        "fn apply_pause_reasons_to(",
    );
    let register_call = ["commit_active", "_wallpaper"].join("");
    assert!(
        commit.contains(&register_call),
        "commit 应按 {register_call} 登记 pending 窗"
    );
}

// ========== 纯净壁纸模式：进入/退出/中止/查询（D7 / D8）==========

// `crate::pure_mode::is_active()` 是进程级全局静态量，而 libtest 默认并行运行测试：
// 任一"置位该标志"的用例（enter 路径 / abort 路径）都会让并行运行的"断言标志为假"
// 的用例偶发失败。所有读写该标志的用例共用同一把互斥锁即可彻底消除该竞态
// （与 `wallpaper::SCREEN_SIZE_TEST_MUTEX` 的既有稳定性修复同构）。
static PURE_MODE_FLAG_TEST_MUTEX: Mutex<()> = Mutex::new(());

/// 获取纯净壁纸模式标志测试的串行锁（容忍中毒，避免一个用例 panic 后连锁失败）。
fn lock_pure_mode_flag_tests() -> std::sync::MutexGuard<'static, ()> {
    PURE_MODE_FLAG_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// D8：`wallpaper_mode` 为空（无任何壁纸）时 `enter_pure_mode` 返回
/// `InvalidArgument`，且**不置位**进程级标志（不进入"半进入"状态）。
#[test]
fn pure_mode_enter_rejects_when_no_wallpaper_and_leaves_flag_unset() {
    let _guard = lock_pure_mode_flag_tests();
    // 进程级标志是单源静态量，先归零，避免其它测试的遗留值干扰断言
    crate::pure_mode::set_active(false);
    let mut engine = create_test_engine();
    assert!(
        engine.wallpaper_mode.is_empty(),
        "新构造的测试引擎应无任何壁纸记录"
    );

    let err = engine
        .enter_pure_mode()
        .expect_err("无任何壁纸时 enter_pure_mode 应拒绝进入");
    let is_invalid_arg = matches!(err, MirrorStarError::InvalidArgument { .. });
    assert!(
        is_invalid_arg,
        "无任何壁纸时应返回 InvalidArgument，实际: {err:?}"
    );
    assert!(
        !crate::pure_mode::is_active(),
        "拒绝进入时不得置位进程级标志 pure_mode::is_active()"
    );
    assert!(
        !engine.is_pure_mode_active(),
        "拒绝进入时引擎权威状态应保持未进入"
    );
}

/// D7：未进入模式时 `exit_pure_mode` 是 no-op（`Ok(())`，无任何副作用）。
#[test]
fn pure_mode_exit_when_not_active_is_noop() {
    let _guard = lock_pure_mode_flag_tests();
    crate::pure_mode::set_active(false);
    let mut engine = create_test_engine();

    let result = engine.exit_pure_mode();
    assert!(
        result.is_ok(),
        "未进入模式时 exit_pure_mode 应为 no-op 返回 Ok，实际: {:?}",
        result.err()
    );
    assert!(engine.pure_mode.is_none(), "no-op 不应产生引擎权威状态");
    assert!(
        engine.pure_mode_temp.is_empty(),
        "no-op 不应产生临时呈现渲染器"
    );
    assert!(!crate::pure_mode::is_active(), "no-op 不应置位进程级标志");
    assert!(!engine.is_pure_mode_active(), "查询应保持未进入");
}

/// D7：未进入模式时 `abort_pure_mode` 安全（无 panic、清空临时渲染器），
/// 且在"已置位标志"的构造下能复位进程级标志。
#[test]
fn pure_mode_abort_when_not_active_is_safe_and_resets_flag() {
    let _guard = lock_pure_mode_flag_tests();
    let mut engine = create_test_engine();
    // 构造"标志已置位"场景（模拟运行中/上一轮异常遗留）
    crate::pure_mode::set_active(true);

    engine.abort_pure_mode();
    assert!(
        !crate::pure_mode::is_active(),
        "abort_pure_mode 应复位进程级标志"
    );
    assert!(engine.pure_mode.is_none(), "中止后不应残留引擎权威状态");
    assert!(
        engine.pure_mode_temp.is_empty(),
        "中止后不应残留临时呈现渲染器"
    );

    // 幂等：再次调用不 panic，且标志仍为 false（测试结束不留污染）
    engine.abort_pure_mode();
    assert!(
        !crate::pure_mode::is_active(),
        "重复中止后进程级标志应仍为 false"
    );
}

/// D7：`is_pure_mode_active` 初值为 false（新引擎未进入模式）。
#[test]
fn pure_mode_is_pure_mode_active_initially_false() {
    let engine = create_test_engine();
    assert!(
        !engine.is_pure_mode_active(),
        "新引擎 is_pure_mode_active 初值应为 false"
    );
    assert!(engine.pure_mode.is_none(), "新引擎 pure_mode 应为 None");
}

/// F5：引擎状态不一致（`wallpaper_mode` 有 Native 记录但无可显示资源）时，
/// `enter_pure_mode` 应拒绝进入"空模式"：返回 `Err`、回滚复位进程级标志、
/// 不残留临时呈现渲染器、不写入引擎权威状态。
#[test]
fn pure_mode_enter_rejects_empty_mode_when_no_window_covered() {
    let _guard = lock_pure_mode_flag_tests();
    // 进程级标志是单源静态量，先归零，避免其它测试的遗留值干扰断言
    crate::pure_mode::set_active(false);
    let mut engine = create_test_engine();
    // 模拟"有记录但无可显示资源"的不一致状态：Native 记录存在，但
    // `wallpaper_sources` 为空 → 既无活跃窗口、也无临时呈现窗口。
    engine
        .wallpaper_mode
        .insert("d1".to_string(), WallpaperMode::Native);
    assert!(engine.wallpapers.is_empty(), "构造场景下应无活跃壁纸窗口");

    let err = engine
        .enter_pure_mode()
        .expect_err("无可覆盖窗口时 enter_pure_mode 应拒绝进入（F5 空模式）");
    assert!(
        matches!(err, MirrorStarError::InvalidArgument { .. }),
        "空模式应返回 InvalidArgument，实际: {err:?}"
    );
    assert!(
        !crate::pure_mode::is_active(),
        "拒绝进入时应回滚并复位进程级标志 pure_mode::is_active()"
    );
    assert!(
        engine.pure_mode_temp.is_empty(),
        "拒绝进入后不应残留临时呈现渲染器"
    );
    assert!(
        engine.pure_mode.is_none(),
        "拒绝进入后引擎权威状态应保持未进入"
    );

    // 复位进程级标志（幂等，避免污染其它测试）
    crate::pure_mode::set_active(false);
}

/// F1：`exit_pure_mode` 在嵌回失败时进入降级兜底（best-effort 隐藏 + error 日志），
/// 以无效句柄构造"嵌回必失败"场景：断言不 panic、状态被清理、进程级标志复位。
#[test]
fn pure_mode_exit_hides_window_on_reattach_failure_without_panic() {
    let _guard = lock_pure_mode_flag_tests();
    crate::pure_mode::set_active(false);
    let mut engine = create_test_engine();
    // 直接写入"已进入模式"的权威状态，携带无效句柄（HWND(1)）使嵌回必然失败；
    // 此时 IsWindow 为假 → 隐藏兜底分支可能被跳过（允许），重点是不 panic 且状态被清理。
    engine.pure_mode = Some(PureModeState {
        lifted: vec![("D1".to_string(), HWND(std::ptr::dangling_mut()))],
        arrangement: engine.arrangement(),
        paused_videos: Vec::new(),
    });

    let result = engine.exit_pure_mode();
    assert!(
        result.is_ok(),
        "嵌回失败应走降级兜底（不向上抛错），实际: {:?}",
        result.err()
    );
    assert!(engine.pure_mode.is_none(), "退出后引擎权威状态应被清空");
    assert!(!crate::pure_mode::is_active(), "退出后进程级标志应复位");

    // 复位进程级标志（幂等，避免污染其它测试）
    crate::pure_mode::set_active(false);
}

/// SD-30：暂停位图非空时进入纯净模式不得复活已终止渲染器（也不得为其启动
/// 临时视频覆盖进程）；位图清空后同一路径才允许重建。
#[test]
fn sd30_pure_mode_enter_skips_revive_when_pause_reasons_present() {
    let _guard = lock_pure_mode_flag_tests();
    crate::pure_mode::set_active(false);
    let mut engine = create_test_engine();
    let (renderer, shared) = MockRenderer::new();
    shared.lock().unwrap().state = WallpaperState::Terminated;
    let source = WallpaperSource::File("/sd30_video.mp4".to_string());
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            "sd30_display",
            &source,
            WallpaperType::Video,
        )
        .unwrap();
    // 进入前置位暂停原因（如全屏终止 / 电池暂停）
    *engine.pause_reasons.lock().unwrap() |= PauseReason::FULLSCREEN;

    let err = engine
        .enter_pure_mode()
        .expect_err("暂停中无可用覆盖窗应拒绝进入（F5）");
    assert!(
        matches!(err, MirrorStarError::InvalidArgument { .. }),
        "空模式应返回 InvalidArgument，实际: {err:?}"
    );
    assert!(
        !shared.lock().unwrap().played,
        "SD-30：暂停位图非空时不得复活已终止渲染器"
    );
    assert!(!crate::pure_mode::is_active(), "拒绝进入后标志应复位");
    assert!(engine.pure_mode.is_none(), "拒绝进入后不应残留模式权威状态");

    // 位图清空后同一路径应恢复原有行为（D3：先 revive 再覆盖）。
    // 测试显示器 id 无真实矩形 → 覆盖放弃 → F5 拒绝；只断言 revive 确实发生。
    *engine.pause_reasons.lock().unwrap() = PauseReason(0);
    let _ = engine.enter_pure_mode();
    assert!(
        shared.lock().unwrap().played,
        "暂停位图清空后应允许 revive_terminated 重建（D3）"
    );
    assert!(!crate::pure_mode::is_active());
    crate::pure_mode::set_active(false);
}

/// 纯净模式原视频暂停/恢复辅助语义（双实例解码优化 + SD-30 恢复门控）。
#[test]
fn pure_mode_pause_and_resume_original_video_helper_semantics() {
    use crate::wallpaper::{create_pause_channel, PauseCommand};

    struct SenderRenderer(Option<PauseSender>);
    impl WallpaperRenderer for SenderRenderer {
        fn play(&mut self) -> Result<(), MirrorStarError> {
            Ok(())
        }
        fn pause(&mut self) -> Result<(), MirrorStarError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), MirrorStarError> {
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
            Ok(())
        }
        fn hwnd(&self) -> Option<HWND> {
            None
        }
        fn state(&self) -> WallpaperState {
            WallpaperState::Playing
        }
        fn create_pause_sender(&mut self, _display_id: &str) -> Option<PauseSender> {
            self.0.take()
        }
    }

    let mut engine = create_test_engine();
    let (sender, mut rx, shared) = create_pause_channel();
    shared.write().unwrap().state = WallpaperState::Playing;
    let source = WallpaperSource::File("/pure_video.mp4".to_string());
    engine.register_renderer_maps(
        Box::new(SenderRenderer(Some(sender))),
        "pv",
        &source,
        WallpaperType::Video,
    );

    // 1) Playing → 暂停成功并计入恢复列表
    assert!(engine.pause_original_video_for_pure_mode("pv"));
    assert!(matches!(rx.try_recv(), Ok(PauseCommand::Pause)));

    // 2) 模拟 pause 线程把共享态置 Paused
    shared.write().unwrap().state = WallpaperState::Paused;

    // 3) 暂停位图非空：退出/回滚不得恢复
    *engine.pause_reasons.lock().unwrap() |= PauseReason::FULLSCREEN;
    engine.resume_pure_mode_paused_videos(vec!["pv".to_string()]);
    assert!(rx.try_recv().is_err(), "存在暂停原因时不得恢复原视频");

    // 4) 位图为空：补发 Resume
    *engine.pause_reasons.lock().unwrap() = PauseReason(0);
    engine.resume_pure_mode_paused_videos(vec!["pv".to_string()]);
    assert!(matches!(rx.try_recv(), Ok(PauseCommand::Resume)));

    // 5) 非 Playing 共享态不暂停（已暂停的不计入恢复列表）
    assert!(!engine.pause_original_video_for_pure_mode("pv"));
    assert!(rx.try_recv().is_err());

    // 6) 已终止的渲染器不恢复（交由存活看护重建）
    shared.write().unwrap().state = WallpaperState::Terminated;
    engine.resume_pure_mode_paused_videos(vec!["pv".to_string()]);
    assert!(rx.try_recv().is_err(), "Terminated 渲染器不应被 Resume");

    // 7) Pause 尚在通道中（共享态仍 Playing）时退出也应补发 Resume（幂等）
    shared.write().unwrap().state = WallpaperState::Playing;
    engine.resume_pure_mode_paused_videos(vec!["pv".to_string()]);
    assert!(matches!(rx.try_recv(), Ok(PauseCommand::Resume)));
}

/// SD-30 + 双实例解码优化契约（源码级）：
/// 1) enter 视频分支有暂停位图守卫；已终止渲染器在暂停位图非空时跳过复活；
/// 2) 覆盖窗成功 `after_embed` 之后暂停原视频；
/// 3) exit 在终止临时覆盖窗之后恢复被暂停的原视频。
#[test]
fn sd30_pure_mode_pause_resume_contract_markers() {
    let source = include_str!("../manager.rs");
    let enter_body = source_segment(
        source,
        "pub fn enter_pure_mode(&mut self)",
        "fn enter_pure_mode_temp_windows(",
    );
    let pause_call = ["pause_original_video_", "for_pure_mode(display_id)"].join("");
    // 覆盖窗成功路径的暂停调用位于 after_embed 之后；Span 跳过分支也有一处暂停调用
    // （位于更早的源码位置），故取最后一次出现定位覆盖窗成功路径。
    let pause_at = enter_body
        .rfind(&pause_call)
        .expect("enter 视频分支应在覆盖窗成功后暂停原视频");
    let after_embed_at = enter_body
        .find("renderer.after_embed()")
        .expect("enter 视频分支应调用 after_embed");
    assert!(
        after_embed_at < pause_at,
        "暂停原视频须在覆盖窗 loadfile（after_embed）成功之后"
    );
    // Span 由首个全虚拟屏覆盖窗接管的其余视频屏同样暂停原窗口（否则仍有
    // N 路原实例 + 1 路覆盖实例在同时解码）。
    let span_skip = ["Span 视频已由首个全虚拟屏覆盖窗口承接，", "跳过重复创建"].join("");
    let span_at = enter_body
        .find(&span_skip)
        .expect("enter 视频分支应保留 Span 重复覆盖跳过分支");
    let span_segment = &enter_body[span_at..after_embed_at];
    assert!(
        span_segment.contains(&pause_call),
        "Span 跳过分支应同样暂停原视频窗口（消除 N+1 双实例解码）"
    );

    let exit_body = source_segment(
        source,
        "pub fn exit_pure_mode(&mut self)",
        "/// 中止纯净壁纸模式",
    );
    let resume_call = ["resume_pure_mode_", "paused_videos(paused_videos)"].join("");
    let resume_at = exit_body
        .find(&resume_call)
        .expect("exit 应恢复被暂停的原视频");
    let terminate_at = exit_body
        .find("renderer.terminate()")
        .expect("exit 应终止临时覆盖窗");
    assert!(
        terminate_at < resume_at,
        "恢复原视频须晚于终止临时覆盖窗（避免再次双实例解码/双路音频）"
    );

    let paused_guard = ["存在暂停原因（位图非空），跳过", "视频临时覆盖窗"].join("");
    assert!(
        enter_body.contains(&paused_guard),
        "enter 视频分支应存在暂停位图守卫（SD-30）"
    );
    let revive_guard = ["存在暂停原因（位图非空），跳过", "已终止渲染器的复活"].join("");
    assert!(
        enter_body.contains(&revive_guard),
        "enter 应存在暂停位图下跳过复活的守卫（SD-30）"
    );
}

// ========== 纯净壁纸模式：文档标记测试（沿用仓库 include_str! 惯例）==========

/// 提取源码中 `start..end` 之间的片段。
///
/// `start` / `end` 取首次出现处：目标函数的定义位于测试模块之前，`find` 返回的
/// 首个匹配即真实定义（与 `pure_mode/mod.rs::get_window_rect_precedes_set_parent`
/// 的既有做法一致）。
fn source_segment<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let s = source.find(start).expect("源码应包含起始标记");
    let e = s + source[s..].find(end).expect("源码应包含结束标记");
    &source[s..e]
}

/// 关键契约存在性：标志时序（置位早于置顶 / 清除晚于回嵌）、shutdown 先中止模式、
/// 模式内关闭鼠标穿透、置顶窗口注册、`PureModeState` 的 `Send` 说明。
#[test]
fn pure_mode_source_contract_markers() {
    let source = include_str!("../manager.rs");

    // D7：enter_pure_mode 段落必须先置位标志（早于任何置顶动作）
    let enter = source_segment(
        source,
        "pub fn enter_pure_mode(&mut self)",
        "fn enter_pure_mode_temp_windows(",
    );
    let set_true = ["set_active(", "true)"].join("");
    assert!(
        enter.contains(&set_true),
        "enter_pure_mode 段落应包含 {set_true}（标志置位早于置顶，D7）"
    );

    // D7：exit_pure_mode 段落应清除标志并清空置顶窗口注册表
    let exit = source_segment(
        source,
        "pub fn exit_pure_mode(&mut self)",
        "pub fn abort_pure_mode(&mut self)",
    );
    let set_false = ["set_active(", "false)"].join("");
    let clear = ["clear_", "lifted()"].join("");
    assert!(
        exit.contains(&set_false),
        "exit_pure_mode 段落应包含 {set_false}（标志清除晚于回嵌，D7）"
    );
    assert!(
        exit.contains(&clear),
        "exit_pure_mode 段落应包含 {clear}（清空置顶窗口注册表）"
    );

    // F1：exit_pure_mode 函数段（切至 abort_pure_mode 文档注释前）必须在嵌回失败时执行
    // 隐藏兜底。R3 后该兜底已抽为共享 helper `desktop::hide_window_on_reattach_failure`
    // （实现 `IsWindow` + `ShowWindow(SW_HIDE)`，位于 desktop 模块），故此处断言
    // exit_pure_mode 调用该 helper 并传入 `*hwnd`；helper 的隐藏实现断言见
    // `desktop::tests::pure_mode_half_detach_recovery_markers`（标记随实现一同移动）。
    let exit_body = {
        let start = source
            .find("pub fn exit_pure_mode(&mut self)")
            .expect("源码应包含 exit_pure_mode 定义");
        let end = start
            + source[start..]
                .find("/// 中止纯净壁纸模式")
                .expect("源码应包含 abort_pure_mode 文档注释");
        &source[start..end]
    };
    let hide_helper = ["hide_window_on_reattach_", "failure("].join("");
    let helper_at = exit_body
        .find(&hide_helper)
        .expect("exit_pure_mode 段落应调用共享隐藏兜底 helper（F1：嵌回失败隐藏兜底）");
    assert!(
        exit_body[helper_at..].contains(&["*hwnd", ","].join("")),
        "exit_pure_mode 的隐藏兜底调用应传入 *hwnd（F1：对嵌回失败窗口执行隐藏兜底）"
    );

    // F5：enter_pure_mode 段落必须包含"空模式拒绝"文案
    let reject = ["拒绝进入", "纯净壁纸模式"].join("");
    assert!(
        enter.contains(&reject),
        "enter_pure_mode 段落应包含 {reject} 文案（F5：空模式拒绝）"
    );

    // shutdown 首部应先中止模式（abort_pure_mode）再走既有清理（cleanup_internal）
    let shutdown = source_segment(
        source,
        "pub fn shutdown(&mut self)",
        "pub fn construct_renderer",
    );
    let abort = ["self.", "abort_pure_mode();"].join("");
    let cleanup = ["self.", "cleanup_internal();"].join("");
    let abort_at = shutdown
        .find(&abort)
        .expect("shutdown 应调用 abort_pure_mode()");
    let cleanup_at = shutdown
        .find(&cleanup)
        .expect("shutdown 应调用 cleanup_internal()");
    assert!(
        abort_at < cleanup_at,
        "shutdown 首部必须先 abort_pure_mode() 再 cleanup_internal()"
    );

    // D2：进入时对每个置顶窗关闭鼠标穿透
    let passthrough = ["set_mouse_passthrough(", "false)"].join("");
    assert!(
        source.contains(&passthrough),
        "源码应包含 {passthrough}（D2：模式内关闭鼠标穿透）"
    );

    // B2：set_interaction_mode 在纯净模式活跃时须提前返回（仅记录字段，跳过穿透切换），
    // 否则外部 enabled=false 会重开已置顶窗口的穿透，破坏 D2 契约。
    let sim = source_segment(
        source,
        "pub fn set_interaction_mode(&mut self,",
        "pub fn toggle_interaction",
    );
    assert!(
        sim.contains(&["self.pure_mode", ".is_some()"].join("")),
        "set_interaction_mode 应含纯净模式守卫（self.pure_mode.is_some()）"
    );
    assert!(
        sim.contains(&["return ", "Ok(())"].join("")),
        "set_interaction_mode 纯净模式守卫应提前 return Ok(())"
    );

    // B1：静态图片/GIF 的临时呈现窗（enter_pure_mode_temp_windows）同样须在置顶前
    // 去边框 + 去任务栏，与 embed_wallpaper Step 1 同源。
    let temp_fn = source_segment(
        source,
        "fn enter_pure_mode_temp_windows(",
        "/// 进入失败的统一回滚",
    );
    let temp_lift = ["lift_window_to_rect(", "hwnd, x, y, w, h)"].join("");
    let temp_lift_at = temp_fn
        .find(&temp_lift)
        .expect("临时呈现窗应调用 lift_window_to_rect(hwnd, x, y, w, h)");
    let temp_borderless = ["make_borderless(", "hwnd)"].join("");
    let temp_taskbar = ["remove_from_taskbar(", "hwnd)"].join("");
    let temp_borderless_at = temp_fn
        .find(&temp_borderless)
        .expect("临时呈现窗应在置顶前调用 make_borderless(hwnd)");
    let temp_taskbar_at = temp_fn
        .find(&temp_taskbar)
        .expect("临时呈现窗应在置顶前调用 remove_from_taskbar(hwnd)");
    assert!(
        temp_borderless_at < temp_lift_at,
        "临时呈现窗 {temp_borderless} 须位于 {temp_lift} 之前（B1：与 embed_wallpaper Step 1 同源）"
    );
    assert!(
        temp_taskbar_at < temp_lift_at,
        "临时呈现窗 {temp_taskbar} 须位于 {temp_lift} 之前（B1：与 embed_wallpaper Step 1 同源）"
    );

    // 置顶窗口注册（供 TaskbarCreated 广播后重断言 Z 序）
    let register = ["register_", "lifted"].join("");
    assert!(
        source.contains(&register),
        "源码应包含 {register}（登记置顶窗口以便重断言）"
    );

    // PureModeState 含 HWND（非 Send），须有 unsafe impl Send + SAFETY 论证
    let send_impl = ["unsafe impl Send for ", "PureModeState"].join("");
    assert!(
        source.contains(&send_impl),
        "源码应包含 {send_impl}（HWND 破坏 Send，需显式论证）"
    );
}

/// 架构 D1 契约：进入侧视频显示器**不摘出**，改用临时顶层渲染器覆盖；退出侧
/// "退出重建 / 视频跳过回嵌"死代码已清除。
///
/// 实验结论：进入侧"把视频窗口摘出 WorkerW 并置顶"会毒化本会话 WorkerW 子层
/// （之后该层不再产出可呈现帧），而退出侧的窗口级唤醒/重建/回嵌手段全部被证伪。
/// D1 让原视频窗口全程留在 WorkerW，纯净模式呈现改由临时顶层覆盖渲染器承担。
/// 本测试以 `include_str!` + 运行期拼接搜索串（避免自匹配），断言：
/// 1) `enter_pure_mode` 含"视频改用临时渲染器覆盖"标记与 `WallpaperType::Video` 判定；
/// 2) 视频分支不调用 `detach_for_pure_mode`（原窗口不搬动）；
/// 3) `exit_pure_mode` 不再包含"已重建视频渲染器"与"视频跳过回嵌"（死代码防回归）。
#[test]
fn pure_mode_enter_video_overlay_contract() {
    let source = include_str!("../manager.rs");

    // enter 段：从函数定义到下一个 helper 定义前，仅取 enter_pure_mode 函数体
    // （视频分支已内联其中）。
    let enter_body = source_segment(
        source,
        "pub fn enter_pure_mode(&mut self)",
        "fn enter_pure_mode_temp_windows(",
    );

    // 运行期拼接，避免与本测试内的字面量自匹配。
    let overlay_marker = ["视频改用临时", "渲染器覆盖"].join("");
    let video_guard = ["Some((_, WallpaperType::", "Video))"].join("");
    let detach = ["detach_for_", "pure_mode(display_id)"].join("");

    assert!(
        enter_body.contains(&overlay_marker),
        "enter_pure_mode 应包含 {overlay_marker} 标记（D1：视频改用临时渲染器覆盖）"
    );
    assert!(
        enter_body.contains(&video_guard),
        "enter_pure_mode 应包含 {video_guard} 判定（识别视频显示器）"
    );

    // 视频分支区域：从视频类型判定 `if matches!(...)` 到其后非视频的"摘出 + 置顶"
    // 分支之前（该区域内含视频分支的全部内层 `continue;`），不得出现 detach 调用。
    let guard_at = enter_body
        .find(&video_guard)
        .expect("enter_pure_mode 应包含视频类型判定");
    let branch_rel_end = enter_body[guard_at..]
        .find("// 摘出 + 置顶")
        .expect("视频分支之后应有非视频摘出分支");
    let video_branch = &enter_body[guard_at..guard_at + branch_rel_end];
    assert!(
        video_branch.contains(&overlay_marker),
        "视频分支应包含 {overlay_marker}（使用临时渲染器覆盖）"
    );
    assert!(
        !video_branch.contains(&detach),
        "视频分支不得调用 {detach}（D1：原视频窗口全程留在 WorkerW，不摘出）"
    );

    // SubTask 2.10：覆盖窗须先无边框化（去边框 + 去任务栏）再置顶，与
    // embed_wallpaper Step 1 同源。运行期拼接，避免匹配文档注释中的函数名提及。
    let borderless = ["make_borderless(", "hwnd)"].join("");
    let taskbar = ["remove_from_taskbar(", "hwnd)"].join("");
    let lift = ["lift_window_to_rect(", "hwnd, x, y, w, h)"].join("");
    let borderless_at = video_branch
        .find(&borderless)
        .expect("视频覆盖分支应在置顶前调用 make_borderless(hwnd)");
    let taskbar_at = video_branch
        .find(&taskbar)
        .expect("视频覆盖分支应在置顶前调用 remove_from_taskbar(hwnd)");
    let lift_at = video_branch
        .find(&lift)
        .expect("视频覆盖分支应调用 lift_window_to_rect(hwnd, x, y, w, h)");
    assert!(
        borderless_at < lift_at,
        "{borderless} 须位于 {lift} 之前（与 embed_wallpaper Step 1 同源，先无边框再置顶）"
    );
    assert!(
        taskbar_at < lift_at,
        "{taskbar} 须位于 {lift} 之前（与 embed_wallpaper Step 1 同源，先前去边框再去任务栏再置顶）"
    );

    // SubTask 2.12：置顶前须先禁用 mpv 自动窗口适配（auto-window-resize），否则
    // mpv 会在 loadfile 时覆写应用设定的几何。须位于 lift_window_to_rect 之前。
    let disable_resize = ["disable_auto_window_", "resize()"].join("");
    let disable_at = video_branch
        .find(&disable_resize)
        .expect("视频覆盖分支应在置顶前调用 disable_auto_window_resize()");
    assert!(
        disable_at < lift_at,
        "{disable_resize} 须位于 {lift} 之前（载入前关闭 auto-window-resize，严格保持显示器矩形）"
    );

    // 死代码防回归：exit_pure_mode 不得再含"已重建视频渲染器"与"视频跳过回嵌"。
    let exit_body = source_segment(
        source,
        "pub fn exit_pure_mode(&mut self)",
        "/// 中止纯净壁纸模式",
    );
    let dead_rebuild = ["已重建视频", "渲染器"].join("");
    let dead_skip = ["视频跳过回嵌", "，直接重建"].join("");
    assert!(
        !exit_body.contains(&dead_rebuild),
        "exit_pure_mode 不应再包含 {dead_rebuild}（退出重建死代码应已删除）"
    );
    assert!(
        !exit_body.contains(&dead_skip),
        "exit_pure_mode 不应再包含 {dead_skip}（视频跳过回嵌死代码应已删除）"
    );

    // 退出链路防回归：临时覆盖窗必须先隐藏再 terminate，桌面可见性不得依赖 mpv 退出。
    let hide_temp_at = exit_body
        .find("hide_window_for_pure_mode_exit(")
        .expect("exit_pure_mode 应在 terminate 前隐藏临时覆盖窗");
    let terminate_at = exit_body
        .find("renderer.terminate()")
        .expect("exit_pure_mode 应调用 renderer.terminate()");
    assert!(
        hide_temp_at < terminate_at,
        "hide_window_for_pure_mode_exit 须位于 renderer.terminate() 之前（覆盖窗隐藏不依赖 mpv 退出）"
    );
}

// ========== 渲染器存活探针 / 停滞自愈测试 ==========

/// 构造一个 Playing 状态的 MockRenderer 并注册到 engine，返回共享状态句柄。
fn register_playing_mock(
    engine: &mut WallpaperEngine,
    display_id: &str,
    probe: Option<LivenessProbe>,
) -> Arc<Mutex<MockRendererState>> {
    let (renderer, shared) = MockRenderer::new();
    let source = WallpaperSource::File(format!("/{display_id}.mp4"));
    engine
        .embed_and_register_renderer(
            Box::new(renderer),
            display_id,
            &source,
            WallpaperType::Video,
        )
        .unwrap();
    {
        let mut st = shared.lock().unwrap();
        st.state = WallpaperState::Playing;
        if let Some(probe) = probe {
            st.probe_results.push_back(Some(probe));
        }
    }
    shared
}

fn test_probe(time_pos: f64) -> LivenessProbe {
    LivenessProbe {
        time_pos,
        paused: false,
        idle_active: false,
        eof_reached: false,
    }
}

/// 测试 A：`probe_playing_videos` 只返回 `Playing` 且探针为 `Some` 的显示器。
#[test]
fn probe_playing_videos_filters_non_playing_and_none_probe() {
    let mut engine = create_test_engine();

    // Playing + 探针 Some → 应入集
    let _s0 = register_playing_mock(&mut engine, "monitor_0", Some(test_probe(3.0)));

    // Playing + 探针 None（该类型不支持探针）→ 不入集
    let s1 = {
        let (renderer, shared) = MockRenderer::new();
        let source = WallpaperSource::File("/m1.mp4".to_string());
        engine
            .embed_and_register_renderer(
                Box::new(renderer),
                "monitor_1",
                &source,
                WallpaperType::Video,
            )
            .unwrap();
        // 空队列 → liveness_probe() 返回 None
        shared.lock().unwrap().state = WallpaperState::Playing;
        shared
    };

    // Paused + 探针 Some → 不入集（且不应被查询）
    let s2 = {
        let (renderer, shared) = MockRenderer::new();
        let source = WallpaperSource::File("/m2.mp4".to_string());
        engine
            .embed_and_register_renderer(
                Box::new(renderer),
                "monitor_2",
                &source,
                WallpaperType::Video,
            )
            .unwrap();
        let mut st = shared.lock().unwrap();
        st.state = WallpaperState::Paused;
        st.probe_results.push_back(Some(test_probe(9.0)));
        drop(st);
        shared
    };

    let probes = engine.probe_playing_videos();
    assert_eq!(
        probes,
        vec![("monitor_0".to_string(), test_probe(3.0))],
        "仅 Playing 且探针为 Some 的显示器应入集"
    );
    // Playing+None 的显示器被查询了一次（返回 None 故不入集）
    assert_eq!(s1.lock().unwrap().probe_calls, 1);
    // Paused 的显示器因不满足 state 过滤，根本不应被查询
    assert_eq!(s2.lock().unwrap().probe_calls, 0);
}

/// 测试 B：`heal_stalled_renderer` 先 terminate 再 play（复用 revive 链路），终态 Playing。
#[test]
fn heal_stalled_renderer_terminates_then_plays() {
    let mut engine = create_test_engine();
    let shared = register_playing_mock(&mut engine, "monitor_0", None);

    engine
        .heal_stalled_renderer("monitor_0", 1.0, 1.0, "pure-mode-exit")
        .unwrap();

    let st = shared.lock().unwrap();
    assert!(st.terminated, "自愈应先 terminate 渲染器（避免残留旧 mpv）");
    assert!(st.played, "自愈应再 play() 重建渲染器");
    assert_eq!(st.state, WallpaperState::Playing, "自愈后终态应为 Playing");
}

/// 测试 C：`heal_stalled_renderer` 不触碰 `pause_reasons` 位图。
///
/// 直接手动设置非空位图（而非 `pause_all_fast`，后者会把 state 置为 Paused 干扰断言）。
#[test]
fn heal_stalled_renderer_preserves_pause_reasons() {
    let mut engine = create_test_engine();
    let _shared = register_playing_mock(&mut engine, "monitor_0", None);

    // 手动设置非空位图：全屏 + 电池
    *engine.pause_reasons.lock().unwrap() = PauseReason::FULLSCREEN | PauseReason::BATTERY;
    let before = engine.pause_reasons_snapshot();

    engine
        .heal_stalled_renderer("monitor_0", 2.0, 2.0, "watchdog")
        .unwrap();

    let after = engine.pause_reasons_snapshot();
    assert_eq!(before, after, "自愈不应改动 pause_reasons 位图");
    assert!(!after.is_empty(), "位图应保持非空（暂停语义由调用方保证）");
}
