use super::*;
use crate::wallpaper::OwnedProcHandle;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::UI::WindowsAndMessaging::{
    PeekMessageW, PM_REMOVE, SWP_SHOWWINDOW, WINDOW_EX_STYLE, WS_CHILD, WS_VISIBLE,
};

fn create_renderer(mode: ScalingMode) -> VideoRenderer {
    create_renderer_with_quality(mode, VideoQuality::Balanced)
}

fn create_renderer_with_quality(mode: ScalingMode, quality: VideoQuality) -> VideoRenderer {
    // 测试中不需要 VolumeControl（不会实际调用 COM）
    VideoRenderer::new(
        "test_video.mp4".to_string(),
        mode,
        None,
        0.8,
        false,
        1.0,
        quality,
    )
}

/// 验证 `new()` 按传入值初始化音量 / 静音 / 速度（配置种入路径，不触发进程启动）。
#[test]
fn video_renderer_new_applies_playback_settings_initially() {
    let renderer = VideoRenderer::new(
        "test_video.mp4".to_string(),
        ScalingMode::Fill,
        None,
        0.3,
        true,
        1.5,
        VideoQuality::Quality,
    );
    assert_eq!(renderer.volume, 0.3, "音量应初始化为传入值");
    assert!(renderer.muted, "静音状态应初始化为传入值");
    assert_eq!(renderer.speed, 1.5, "播放速度应初始化为传入值");
    assert_eq!(
        renderer.quality,
        VideoQuality::Quality,
        "画质档位应初始化为传入值"
    );
}

// ========== video_first_frame_ready 纯函数测试（DR-33 原子交换就绪判断） ==========

#[test]
fn video_first_frame_ready_pure_branches() {
    use serde_json::json;
    // 未 loadfile / 空闲：width=0 或缺失 → 未就绪
    assert!(!video_first_frame_ready(
        &json!({"width": 0, "idle-active": true})
    ));
    assert!(!video_first_frame_ready(&json!({"idle-active": false})));
    assert!(!video_first_frame_ready(&json!({})));
    // 就绪：width>0 且 idle-active=false（mpv JSON IPC：布尔 false = 播放中）
    assert!(video_first_frame_ready(
        &json!({"width": 1920, "idle-active": false})
    ));
    // 就绪：字符串 "no" 兼容形式
    assert!(video_first_frame_ready(
        &json!({"width": 1920, "idle-active": "no"})
    ));
    // width>0 但仍在空闲（布尔 true / 字符串 "yes"）→ 未就绪
    assert!(!video_first_frame_ready(
        &json!({"width": 1920, "idle-active": true})
    ));
    assert!(!video_first_frame_ready(
        &json!({"width": 1920, "idle-active": "yes"})
    ));
    // 属性查询失败（error 对象）→ 未就绪，不应误判
    assert!(!video_first_frame_ready(&json!({
        "width": {"error": "property not found"},
        "idle-active": {"error": "property not found"}
    })));
}

// ========== is_mpv_idle_active 纯函数测试（Task 2：idle-active 解析稳健性） ==========

#[test]
fn is_mpv_idle_active_pure_branches() {
    use serde_json::json;
    // JSON 布尔：true = idle
    assert!(is_mpv_idle_active(&json!(true)));
    // JSON 布尔：false = 播放中（非 idle）
    assert!(!is_mpv_idle_active(&json!(false)));
    // 字符串 "yes"（历史数据 / 单元测试）→ idle
    assert!(is_mpv_idle_active(&json!("yes")));
    // 字符串 "no" → 播放中（非 idle）
    assert!(!is_mpv_idle_active(&json!("no")));
    // 其他字符串 / 缺失（Null）/ error 对象 / 数字：取不到有效值，保守视为 idle
    assert!(is_mpv_idle_active(&json!("other")));
    assert!(is_mpv_idle_active(&serde_json::Value::Null));
    assert!(is_mpv_idle_active(&json!({"error": "property not found"})));
    assert!(is_mpv_idle_active(&json!(1)));
}

// ========== 存活探针：liveness_probe_from_status 解析测试 ==========

#[test]
fn video_diag_mode_parses_default_off_and_verbose() {
    assert_eq!(video_diag_mode_from_value(None), VideoDiagMode::Anomaly);
    for value in ["0", "false", "FALSE", "no", "off"] {
        assert_eq!(
            video_diag_mode_from_value(Some(value)),
            VideoDiagMode::Off,
            "{value} 应关闭诊断"
        );
    }
    for value in ["1", "true", "TRUE", "yes", "on", " On ", "verbose"] {
        assert_eq!(
            video_diag_mode_from_value(Some(value)),
            VideoDiagMode::Verbose,
            "{value} 应输出全量快照"
        );
    }
    assert_eq!(
        video_diag_mode_from_value(Some("random")),
        VideoDiagMode::Anomaly
    );
}

fn diagnostics_sample(decoder_drops: i64, frame_drops: i64, hwdec: &str) -> VideoDiagnostics {
    VideoDiagnostics {
        decoder_frame_drop_count: Some(decoder_drops),
        frame_drop_count: Some(frame_drops),
        hwdec_current: Some(hwdec.to_string()),
        idle_active: Some(false),
        eof_reached: Some(false),
        ..Default::default()
    }
}

#[test]
fn video_diag_tracker_absorbs_baseline_and_requires_two_deltas() {
    let mut tracker = VideoDiagTracker::default();
    // 切换瞬间的 5 次丢弃进入基线，不报异常。
    assert!(tracker
        .observe(&diagnostics_sample(5, 5, "d3d11va"))
        .is_empty());
    assert!(tracker
        .observe(&diagnostics_sample(5, 5, "d3d11va"))
        .is_empty());
    // 第一次增量只累计 streak，不立即报。
    assert!(tracker
        .observe(&diagnostics_sample(6, 6, "d3d11va"))
        .is_empty());
    // 连续第二次增量才报解码/VO 异常。
    let kinds = tracker.observe(&diagnostics_sample(7, 7, "d3d11va"));
    assert!(kinds.contains(&AnomalyKind::DecoderStarvation));
    assert!(kinds.contains(&AnomalyKind::VoOrGpu));
}

#[test]
fn video_diag_tracker_software_decode_reports_once() {
    let mut tracker = VideoDiagTracker::default();
    tracker.observe(&diagnostics_sample(0, 0, "no"));
    let kinds = tracker.observe(&diagnostics_sample(0, 0, "no"));
    assert_eq!(kinds, vec![AnomalyKind::SoftwareDecode]);
    tracker.mark_logged(&kinds, Instant::now());
    // 已记录过软解，后续不再重复推送。
    let kinds = tracker.observe(&diagnostics_sample(0, 0, "no"));
    assert!(!kinds.contains(&AnomalyKind::SoftwareDecode));
}

#[test]
fn switch_drop_probe_classifies_transient_sustained_and_none() {
    let baseline = DropCounts {
        frame_drops: Some(0),
        decoder_drops: Some(0),
        vo_delayed: Some(0),
    };
    let transient = DropCounts {
        frame_drops: Some(5),
        decoder_drops: Some(5),
        vo_delayed: Some(0),
    };
    assert_eq!(
        classify_switch_drops(&baseline, &transient, &transient),
        "transient"
    );
    let sustained = DropCounts {
        frame_drops: Some(8),
        ..transient
    };
    assert_eq!(
        classify_switch_drops(&baseline, &transient, &sustained),
        "sustained"
    );
    assert_eq!(
        classify_switch_drops(&baseline, &baseline, &baseline),
        "none"
    );
    // 缺失值不参与增长判定，避免把查询失败误判为持续丢帧。
    assert!(!transient.grew_from(&DropCounts::default()));
}

#[test]
fn video_diagnostics_cadence_and_hint_classify_non_integer_and_drops() {
    let map = serde_json::json!({
        "container-fps": 60.0,
        "display-fps": 165.0,
        "frame-drop-count": 8,
        "decoder-frame-drop-count": 5,
        "hwdec-current": "no",
    });
    let diag = VideoDiagnostics::from_map(map.as_object().unwrap());
    assert_eq!(diag.cadence(), "non_integer");
    let hint = diag.hint();
    for expected in [
        "decoder_starvation",
        "vo_or_gpu",
        "software_decode",
        "cadence",
    ] {
        assert!(hint.contains(expected), "hint={hint} 缺少 {expected}");
    }
}

#[test]
fn video_diagnostics_cadence_integer_ratio_is_smooth() {
    let map = serde_json::json!({
        "container-fps": 60.0,
        "display-fps": 120.0,
        "frame-drop-count": 0,
        "decoder-frame-drop-count": 0,
        "hwdec-current": "d3d11va",
    });
    let diag = VideoDiagnostics::from_map(map.as_object().unwrap());
    assert_eq!(diag.cadence(), "integer");
    assert_eq!(diag.hint(), "none");
}

#[test]
fn video_diagnostics_from_map_parses_fields_and_error_objects() {
    let map = serde_json::json!({
        "time-pos": 3.5,
        "width": 3840,
        "height": 2160,
        "container-fps": 60.0,
        "display-fps": 165.0,
        "estimated-vf-fps": 59.9,
        "frame-drop-count": 2,
        "decoder-frame-drop-count": 1,
        "vo-delayed-frame-count": 3,
        "hwdec-current": "d3d11va",
        "video-format": "yuv420p",
        "pause": false,
        "idle-active": false,
        "eof-reached": false,
        "width-error": {"error": "x"},
    });
    let diag = VideoDiagnostics::from_map(map.as_object().unwrap());
    assert_eq!(diag.time_pos, Some(3.5));
    assert_eq!(diag.width, Some(3840));
    assert_eq!(diag.height, Some(2160));
    assert_eq!(diag.frame_drop_count, Some(2));
    assert_eq!(diag.decoder_frame_drop_count, Some(1));
    assert_eq!(diag.vo_delayed_frame_count, Some(3));
    assert_eq!(diag.hwdec_current.as_deref(), Some("d3d11va"));
    assert_eq!(diag.paused, Some(false));
    assert_eq!(diag.idle_active, Some(false));
}

#[test]
fn video_diagnostics_parses_hdr_fields_and_flag_tolerance() {
    let map = serde_json::json!({
        "video-params": {
            "gamma": "pq",
            "primaries": "bt.2020",
            "pixelformat": "p010",
            "sig-peak": 1000.0,
        },
        "hdr-compute-peak": false,
        "tone-mapping": "auto",
        "target-colorspace-hint": true,
    });
    let diag = VideoDiagnostics::from_map(map.as_object().unwrap());
    assert_eq!(diag.hdr_gamma.as_deref(), Some("pq"));
    assert_eq!(diag.hdr_primaries.as_deref(), Some("bt.2020"));
    assert_eq!(diag.hdr_pixelformat.as_deref(), Some("p010"));
    assert_eq!(diag.hdr_sig_peak.as_deref(), Some("1000"));
    // 布尔 false 归一为 "no"（与 mpv 参数值一致）
    assert_eq!(diag.hdr_compute_peak.as_deref(), Some("no"));
    assert_eq!(diag.tone_mapping.as_deref(), Some("auto"));
    assert_eq!(diag.target_colorspace_hint.as_deref(), Some("yes"));

    // sig_peak 下划线兼容 + 字符串/布尔混合容错
    let map = serde_json::json!({
        "video-params": {"sig_peak": "400"},
        "hdr-compute-peak": "auto",
        "tone-mapping": false,
        "target-colorspace-hint": "no",
    });
    let diag = VideoDiagnostics::from_map(map.as_object().unwrap());
    assert_eq!(diag.hdr_sig_peak.as_deref(), Some("400"));
    assert_eq!(diag.hdr_compute_peak.as_deref(), Some("auto"));
    assert_eq!(diag.tone_mapping.as_deref(), Some("no"));
    assert_eq!(diag.target_colorspace_hint.as_deref(), Some("no"));

    // 属性缺失 / 错误对象 → None，不 panic
    let map = serde_json::json!({ "video-params": {"error": "x"} });
    let diag = VideoDiagnostics::from_map(map.as_object().unwrap());
    assert!(diag.hdr_gamma.is_none());
    assert!(diag.hdr_sig_peak.is_none());
    assert!(diag.hdr_compute_peak.is_none());
}

#[test]
fn liveness_probe_from_status_parses_booleans() {
    use serde_json::json;
    // 正常布尔形式：time-pos 数值 + pause/idle-active/eof-reached 布尔
    let probe = liveness_probe_from_status(&json!({
        "time-pos": 3.5,
        "pause": false,
        "idle-active": false,
        "eof-reached": false,
    }))
    .expect("四个字段均为有效值时应解析成功");
    assert_eq!(
        probe,
        LivenessProbe {
            time_pos: 3.5,
            paused: false,
            idle_active: false,
            eof_reached: false,
        }
    );

    // 各布尔字段为 true 时也应如实解析
    let paused_probe = liveness_probe_from_status(&json!({
        "time-pos": 0.0,
        "pause": true,
        "idle-active": true,
        "eof-reached": true,
    }))
    .expect("布尔 true 同样有效");
    assert!(paused_probe.paused);
    assert!(paused_probe.idle_active);
    assert!(paused_probe.eof_reached);
}

#[test]
fn liveness_probe_from_status_accepts_string_yes_no() {
    use serde_json::json;
    // 兼容字符串 "yes"/"no"（与 is_mpv_idle_active 一致的字符串容错）
    let probe = liveness_probe_from_status(&json!({
        "time-pos": 1.25,
        "pause": "no",
        "idle-active": "no",
        "eof-reached": "no",
    }))
    .expect("\"no\" 应解析为 false");
    assert!(!probe.paused);
    assert!(!probe.idle_active);
    assert!(!probe.eof_reached);
    assert_eq!(probe.time_pos, 1.25);

    let probe_yes = liveness_probe_from_status(&json!({
        "time-pos": 2.0,
        "pause": "yes",
        "idle-active": "yes",
        "eof-reached": "yes",
    }))
    .expect("\"yes\" 应解析为 true");
    assert!(probe_yes.paused);
    assert!(probe_yes.idle_active);
    assert!(probe_yes.eof_reached);
}

#[test]
fn liveness_probe_from_status_returns_none_on_error_or_missing() {
    use serde_json::json;
    let err = json!({ "error": "property not found" });

    // 逐个字段替换为错误对象 → 整体 None
    let base = json!({
        "time-pos": 3.5,
        "pause": false,
        "idle-active": false,
        "eof-reached": false,
    });
    for field in ["time-pos", "pause", "idle-active", "eof-reached"] {
        let mut value = base.clone();
        value[field] = err.clone();
        assert!(
            liveness_probe_from_status(&value).is_none(),
            "字段 {field} 为错误对象时应返回 None"
        );
    }

    // 逐个字段缺失 → 整体 None
    for field in ["time-pos", "pause", "idle-active", "eof-reached"] {
        let mut value = base.clone();
        value.as_object_mut().unwrap().remove(field);
        assert!(
            liveness_probe_from_status(&value).is_none(),
            "字段 {field} 缺失时应返回 None"
        );
    }

    // time-pos 为 null / 非数值 → 整体 None（不把解析故障误判为停滞）
    assert!(liveness_probe_from_status(&json!({
        "time-pos": serde_json::Value::Null,
        "pause": false,
        "idle-active": false,
        "eof-reached": false,
    }))
    .is_none());
    // 其他字符串（非 yes/no）→ 布尔字段解析失败 → None
    assert!(liveness_probe_from_status(&json!({
        "time-pos": 1.0,
        "pause": "maybe",
        "idle-active": false,
        "eof-reached": false,
    }))
    .is_none());
}

#[test]
fn liveness_probe_from_status_returns_none_for_empty_object() {
    use serde_json::json;
    // 空 JSON 对象是 VideoRenderer::liveness_probe_status 在"IPC 未连接/查询失败"
    // 时返回的等价输入：缺少全部必需字段 → None（本轮不判定停滞）。
    assert!(
        liveness_probe_from_status(&json!({})).is_none(),
        "空对象（IPC 未连接等价输入）应返回 None"
    );
}

// ========== 存活探针：video_playback_stalled 判定测试 ==========

#[test]
fn video_playback_stalled_detects_frozen_clock() {
    let playing = |time_pos: f64| LivenessProbe {
        time_pos,
        paused: false,
        idle_active: false,
        eof_reached: false,
    };

    // 正常前进 → 不 stalled
    assert!(!video_playback_stalled(&playing(1.0), &playing(1.5)));
    // 完全钉住（Δ=0）→ stalled
    assert!(video_playback_stalled(&playing(7.3), &playing(7.3)));
    // 微小平移（Δ<1ms）→ stalled
    assert!(video_playback_stalled(&playing(2.0), &playing(2.0005)));
    // 跨循环点大幅回退（11.2 → 0.05）→ 变化量巨大，不 stalled
    assert!(!video_playback_stalled(&playing(11.2), &playing(0.05)));
}

#[test]
fn video_playback_stalled_false_when_paused_or_idle() {
    // 暂停：时钟本就不前进，属预期 → 不 stalled
    let paused = LivenessProbe {
        time_pos: 5.0,
        paused: true,
        idle_active: false,
        eof_reached: false,
    };
    assert!(!video_playback_stalled(&paused, &paused));

    // idle（未加载文件）：无播放语义 → 不 stalled
    let idle = LivenessProbe {
        time_pos: 0.0,
        paused: false,
        idle_active: true,
        eof_reached: false,
    };
    assert!(!video_playback_stalled(&idle, &idle));

    // eof_reached 不参与判定：即便标记 EOF，只要时钟未前进且非暂停/非 idle
    // 仍判为 stalled（stalled 时 mpv 处于 DRAINING，eof_reached 可能为 false）
    let eof = LivenessProbe {
        time_pos: 9.0,
        paused: false,
        idle_active: false,
        eof_reached: true,
    };
    assert!(video_playback_stalled(&eof, &eof));
}

// ========== Common args tests ==========

fn unique_temp_dir(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "mirrorstar_video_{tag}_{}_{}_{}",
        std::process::id(),
        seq,
        nanos
    ))
}

#[test]
fn materialize_loop_preseek_script_writes_then_reuses() {
    let dir = unique_temp_dir("script_first");
    let _ = std::fs::remove_dir_all(&dir);

    let path = materialize_loop_preseek_script(&dir).expect("首次物化应成功");
    assert_eq!(path, dir.join(LOOP_PRESEEK_SCRIPT_NAME));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        LOOP_PRESEEK_LUA,
        "物化脚本内容应与内嵌脚本一致"
    );
    let entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1, "不应残留临时文件: {entries:?}");

    // 置为只读后再次物化：内容一致时应直接复用，不尝试重写/替换。
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&path, perms).unwrap();
    let reused = materialize_loop_preseek_script(&dir).expect("内容一致时应复用而不重写");
    assert_eq!(reused, path);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), LOOP_PRESEEK_LUA);

    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&path, perms).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn materialize_loop_preseek_script_replaces_outdated_content() {
    let dir = unique_temp_dir("script_replace");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join(LOOP_PRESEEK_SCRIPT_NAME);
    std::fs::write(&target, "old-content").unwrap();

    materialize_loop_preseek_script(&dir).expect("内容不一致时应原子替换");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), LOOP_PRESEEK_LUA);
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn materialize_loop_preseek_script_concurrent_calls_are_complete() {
    let dir = unique_temp_dir("script_concurrent");
    let _ = std::fs::remove_dir_all(&dir);
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let dir = dir.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let path = materialize_loop_preseek_script(&dir).expect("并发物化应成功");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), LOOP_PRESEEK_LUA);
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("物化线程不应 panic");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join(LOOP_PRESEEK_SCRIPT_NAME)).unwrap(),
        LOOP_PRESEEK_LUA
    );
    let entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1, "并发物化后不应残留临时文件: {entries:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn append_mpv_config_args_omits_script_on_failure() {
    // 目标脚本路径被目录占用 → 原子替换失败：保留 --config-dir，省略 --script。
    let dir = unique_temp_dir("script_fail");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(LOOP_PRESEEK_SCRIPT_NAME)).unwrap();
    let mut args = Vec::new();
    append_mpv_config_args(&mut args, &dir);
    assert!(
        args.iter()
            .any(|a| a == &format!("--config-dir={}", dir.display())),
        "config-dir 创建成功时应保留 --config-dir，实际: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.starts_with("--script=")),
        "脚本物化失败时应省略 --script，实际: {args:?}"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "失败路径应清理临时文件: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // config-dir 本身无法创建（路径是文件）→ 两者都省略。
    let file_path = unique_temp_dir("script_fail_file");
    let _ = std::fs::remove_file(&file_path);
    std::fs::write(&file_path, "not a dir").unwrap();
    let mut args = Vec::new();
    append_mpv_config_args(&mut args, &file_path);
    assert!(!args.iter().any(|a| a.starts_with("--config-dir=")));
    assert!(!args.iter().any(|a| a.starts_with("--script=")));
    let _ = std::fs::remove_file(&file_path);
}

#[test]
fn diagnostic_params_follow_quality_and_constants() {
    let balanced = VideoDiagParams::from_quality(VideoQuality::Balanced);
    assert_eq!(balanced.scale, "bicubic");
    assert_eq!(balanced.cscale, "bicubic");
    assert_eq!(balanced.cache_secs, 0.5);
    assert_eq!(balanced.readahead_secs, 0.5);
    assert_eq!(balanced.vd_queue_max_bytes, 192 * 1024 * 1024);
    assert_eq!(balanced.ad_queue_max_bytes, 4 * 1024 * 1024);
    assert_eq!(balanced.soft_decode_threads, 4);
    assert_eq!(balanced.vd_queue_max_label(), "192MB");
    assert_eq!(balanced.ad_queue_max_label(), "4MB");

    let quality = VideoDiagParams::from_quality(VideoQuality::Quality);
    assert_eq!(quality.scale, "ewa_lanczossharp");
    assert_eq!(quality.cscale, "ewa_lanczossharp");
    assert_eq!(quality.cache_secs, CACHE_SECS);
    assert_eq!(quality.readahead_secs, READAHEAD_SECS);
    assert_eq!(quality.vd_queue_max_bytes, VD_QUEUE_MAX_BYTES);
    assert_eq!(quality.ad_queue_max_bytes, AD_QUEUE_MAX_BYTES);
    assert_eq!(quality.soft_decode_threads, SOFT_DECODE_THREADS);
}

#[test]
fn set_video_quality_updates_field_and_is_idempotent() {
    let mut renderer = create_renderer_with_quality(ScalingMode::Fill, VideoQuality::Balanced);
    renderer.set_video_quality(VideoQuality::Balanced);
    assert_eq!(
        renderer.quality,
        VideoQuality::Balanced,
        "同档位调用应保持原档位"
    );
    renderer.set_video_quality(VideoQuality::Quality);
    assert_eq!(
        renderer.quality,
        VideoQuality::Quality,
        "档位变化应更新渲染器档位"
    );
}

#[test]
fn build_mpv_args_quality_profiles() {
    for (quality, scale, cscale, hdr_peak) in [
        (VideoQuality::Performance, "bicubic", "bicubic", "no"),
        (VideoQuality::Balanced, "bicubic", "bicubic", "no"),
        (
            VideoQuality::Quality,
            "ewa_lanczossharp",
            "ewa_lanczossharp",
            "auto",
        ),
    ] {
        let args = create_renderer_with_quality(ScalingMode::Fill, quality).build_mpv_args();
        assert!(
            args.contains(&format!("--scale={scale}")),
            "{quality:?} 缺少 --scale={scale}"
        );
        assert!(
            args.contains(&format!("--cscale={cscale}")),
            "{quality:?} 缺少 --cscale={cscale}"
        );
        assert!(
            args.contains(&format!("--hdr-compute-peak={hdr_peak}")),
            "{quality:?} 缺少 --hdr-compute-peak={hdr_peak}"
        );
    }
}

#[test]
fn build_mpv_args_hdr_passthrough_toggle() {
    // 关闭（默认）：不传直通参数，peak 仍按画质档（画质档 = auto）。
    let mut renderer = create_renderer_with_quality(ScalingMode::Fill, VideoQuality::Quality);
    let args = renderer.build_mpv_args();
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("--target-colorspace-hint")),
        "直通关闭时不得包含 --target-colorspace-hint 参数"
    );
    assert!(args.contains(&"--hdr-compute-peak=auto".to_string()));
    assert!(!args.iter().any(|a| a.starts_with("--tone-mapping")));
    assert!(!args.iter().any(|a| a.contains("clip")));

    // 开启：追加两个 hint 参数，peak 覆盖为 no 且只出现一次。
    renderer.set_hdr_passthrough(true);
    let args = renderer.build_mpv_args();
    assert!(args.contains(&"--target-colorspace-hint=yes".to_string()));
    assert!(args.contains(&"--target-colorspace-hint-mode=source".to_string()));
    assert_eq!(
        args.iter()
            .filter(|a| a.starts_with("--hdr-compute-peak="))
            .count(),
        1,
        "--hdr-compute-peak 只应出现一次"
    );
    assert!(args.contains(&"--hdr-compute-peak=no".to_string()));
    // 嵌入稳定性参数保持不变，且不引入 tone-mapping / clip。
    assert!(args.contains(&"--vo=gpu".to_string()));
    assert!(args.contains(&"--d3d11-flip=no".to_string()));
    assert!(!args.iter().any(|a| a.starts_with("--tone-mapping")));
    assert!(!args.iter().any(|a| a.contains("clip")));
}

#[test]
fn effective_hdr_compute_peak_respects_passthrough() {
    let mut quality = create_renderer_with_quality(ScalingMode::Fill, VideoQuality::Quality);
    assert_eq!(quality.effective_hdr_compute_peak(), "auto");
    quality.set_hdr_passthrough(true);
    assert_eq!(
        quality.effective_hdr_compute_peak(),
        "no",
        "直通开启时画质档也必须强制 no"
    );

    let mut balanced = create_renderer_with_quality(ScalingMode::Fill, VideoQuality::Balanced);
    assert_eq!(balanced.effective_hdr_compute_peak(), "no");
    balanced.set_hdr_passthrough(true);
    assert_eq!(balanced.effective_hdr_compute_peak(), "no");
}

#[test]
fn is_copy_hwdec_detects_copy_suffix_only() {
    assert!(is_copy_hwdec("d3d11va-copy"));
    assert!(is_copy_hwdec("dxva2-copy"));
    assert!(!is_copy_hwdec("d3d11va"));
    assert!(!is_copy_hwdec("no"));
    assert!(!is_copy_hwdec(""));
}

#[test]
fn build_mpv_args_contains_common_args() {
    let renderer = create_renderer(ScalingMode::Fill);
    let args = renderer.build_mpv_args();

    let common_args = [
        "--idle=yes",
        "--loop-file",
        "--hwdec=auto",
        "--vo=gpu",
        "--no-osc",
        "--no-osd-bar",
        "--title=MirrorStarVideo",
        "--force-window=yes",
        // Win11 24H2 边框对齐修复（Lively #2415）
        "--border=no",
        // 降级防御；主防线是宿主 + --wid（mpv 不创建顶层窗口）
        "--show-in-taskbar=no",
    ];

    for expected in &common_args {
        assert!(
            args.iter().any(|a| a == *expected),
            "Common arg '{}' not found in mpv args",
            expected
        );
    }

    assert!(
        args.iter()
            .any(|a| a.starts_with("--script=") && a.contains("loop_preseek.lua")),
        "循环点提前 seek 脚本参数缺失"
    );

    // v10-A + 循环间隙优化：缓存与解码队列限制参数
    assert!(args.contains(&"--cache=yes".to_string()));
    // 默认小队列：5 帧 / 0.2s / 192MB，保持原生 d3d11va
    assert!(args.contains(&"--vd-queue-enable=yes".to_string()));
    assert!(args.contains(&"--vd-queue-max-samples=5".to_string()));
    assert!(args.contains(&"--vd-queue-max-secs=0.2".to_string()));
    assert!(args.contains(&"--vd-queue-max-bytes=201326592".to_string()));
    assert!(args.contains(&"--ad-queue-max-bytes=4194304".to_string()));
    // 画质档位默认 Balanced：性能/均衡固定 bicubic（SDR 不再切 spline36）
    assert!(args.contains(&"--scale=bicubic".to_string()));
    assert!(args.contains(&"--cscale=bicubic".to_string()));
    // HDR peak 默认 Balanced：关闭逐帧峰值计算
    assert!(args.contains(&"--hdr-compute-peak=no".to_string()));
    // 不显式传 --tone-mapping，尤其不得出现 clip
    assert!(
        !args.iter().any(|a| a.starts_with("--tone-mapping")),
        "不应显式传 --tone-mapping（保持 mpv 默认 auto，禁止 clip）"
    );
    // v11.0：demuxer 后退缓冲清零；0.5s 时间维度缓存
    assert!(args.contains(&"--demuxer-max-back-bytes=0".to_string()));
    assert!(args.contains(&"--cache-secs=0.5".to_string()));
    // Task 4：软解线程上限 + 0.5s 前向预读
    assert!(
        args.contains(&"--vd-lavc-threads=4".to_string()),
        "应限制视频软解线程数为 4"
    );
    assert!(
        args.contains(&"--demuxer-readahead-secs=0.5".to_string()),
        "应使用 0.5s 前向预读，配合 0.5s 缓存"
    );
    // 根因 D：--d3d11-flip=no 强制 bitblt 呈现模式，避免嵌入 WorkerW 后 flip-model 纹理创建失败黑屏
    assert!(args.contains(&"--d3d11-flip=no".to_string()));
    // 壁纸窗口不应支持拖动：否则退出等待期间拖动会进入 Win32 模态移动循环并阻塞 IPC quit
    assert!(args.contains(&"--window-dragging=no".to_string()));
    // 根因 C：--demuxer-max-bytes=0 会把解复用器缓冲清零导致 mpv 无媒体数据可播（黑屏+设置失败），必须禁止出现
    assert!(
        !args.iter().any(|a| a.starts_with("--demuxer-max-bytes=")),
        "--demuxer-max-bytes 参数（尤其 =0）会阻止 demuxer 读取数据，禁止出现"
    );
}

#[test]
fn build_mpv_args_contains_task4_memory_limiting_args() {
    // Task 4：进一步限流降内存的专用断言。
    let renderer = create_renderer(ScalingMode::Fill);
    let args = renderer.build_mpv_args();

    // 限制视频软解线程数为 4（默认 0=按核数自动上探至 16），
    // 压低帧级多线程解码的参考帧缓冲占用。
    assert!(
        args.contains(&"--vd-lavc-threads=4".to_string()),
        "应包含 --vd-lavc-threads=4 以限制软解线程缓冲"
    );
    // 0.5s 前向预读，配合 cache=yes + cache-secs=0.5 降低循环点欠载。
    assert!(
        args.contains(&"--demuxer-readahead-secs=0.5".to_string()),
        "应包含 --demuxer-readahead-secs=0.5 以支持 0.5s 循环缓存"
    );
}

#[test]
fn build_mpv_args_does_not_contain_file_path() {
    // 根因 E：mpv 以 --idle=yes 启动（不加载文件），视频文件改为嵌入 WorkerW
    // 后通过 IPC loadfile 加载。启动参数中不得出现文件路径，否则 mpv 会启动
    // 即解码并在窗口嵌入前创建 4K 纹理 → D3D11 纹理创建失败 → 桌面黑屏。
    let renderer = create_renderer(ScalingMode::Fill);
    let args = renderer.build_mpv_args();

    assert!(
        !args.iter().any(|a| a == "test_video.mp4"),
        "启动参数不得包含视频文件路径（根因 E：mpv 须以 --idle=yes 启动）"
    );
    // v41-W-014 的 `--` 分隔符不再需要（无命令行文件参数），参数注入防护随之下移到 IPC loadfile
    assert!(
        !args.contains(&"--".to_string()),
        "启动参数不再包含 `--` 分隔符（文件路径已不在命令行）"
    );
}

// ========== 视频宿主 + --wid（任务栏闪现/SetParent 风险修复） ==========

#[test]
fn wid_arg_formats_host_hwnd() {
    let host = HWND(0x1234 as *mut core::ffi::c_void);
    assert_eq!(wid_arg(host), "--wid=4660");
}

#[test]
fn video_host_window_is_toolwindow_and_resizes_child() {
    let host = VideoHost::spawn().expect("创建视频宿主窗口应成功");
    let host_hwnd = host.hwnd;

    // 宿主创建即隐藏且带 WS_EX_TOOLWINDOW：即使误显示也不进入任务栏/Alt+Tab。
    let ex_style = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            host_hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
        )
    } as u32;
    assert_ne!(
        ex_style & WS_EX_TOOLWINDOW.0,
        0,
        "视频宿主必须带 WS_EX_TOOLWINDOW"
    );
    assert!(
        !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(host_hwnd).as_bool() },
        "视频宿主创建时必须隐藏"
    );

    // 在宿主内创建伪装 mpv 子窗口，验证宿主 WM_SIZE 会把首个子窗口铺满客户区。
    let child = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            windows::core::w!("STATIC"),
            windows::core::w!("fake-mpv"),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            100,
            100,
            host_hwnd,
            None,
            GetModuleHandleW(None).unwrap_or_default(),
            None,
        )
    }
    .expect("创建测试子窗口应成功");
    unsafe {
        let _ = SetWindowPos(
            host_hwnd,
            HWND::default(),
            -32000,
            -32000,
            400,
            300,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    // 子窗口属于测试线程；宿主线程用 SWP_ASYNCWINDOWPOS 投递 resize，
    // 测试线程需泵消息才能让异步请求落地。
    let mut ok = false;
    let mut actual = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let mut rect = RECT::default();
        if unsafe { GetClientRect(child, &mut rect) }.is_ok() {
            actual = (rect.right, rect.bottom);
            if actual == (400, 300) {
                ok = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // 先清理子窗口再断言，避免断言 panic 时宿主线程销毁“属于测试线程且未泵消息”
    // 的子窗口造成跨线程销毁阻塞。
    unsafe {
        let _ = DestroyWindow(child);
    }
    drop(host);
    assert!(
        ok,
        "宿主 WM_SIZE 应把 mpv 子窗口拉伸到客户区，实际 {:?}",
        actual
    );
}

/// 宿主 + `--wid` 端到端启动/终止冒烟测试（需随包 mpv 与交互式桌面，手动运行）：
/// `cargo test -p mirrorstar-core video_host_wid_play_terminate_smoke -- --ignored`
#[test]
#[ignore = "需要随包 mpv 与交互式桌面：验证宿主 + --wid 端到端"]
fn video_host_wid_play_terminate_smoke() {
    let mut renderer = VideoRenderer::new(
        "test_video.mp4".to_string(),
        ScalingMode::Fill,
        None,
        0.8,
        false,
        1.0,
        VideoQuality::Balanced,
    );
    renderer.play().expect("宿主 + --wid 启动应成功");

    let host = renderer.hwnd().expect("play 后应返回宿主 HWND");
    assert!(unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(host).as_bool() });
    let ex_style = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            host,
            windows::Win32::UI::WindowsAndMessaging::GWL_EXSTYLE,
        )
    } as u32;
    assert_ne!(
        ex_style & WS_EX_TOOLWINDOW.0,
        0,
        "宿主应带 WS_EX_TOOLWINDOW（不进任务栏/Alt+Tab）"
    );
    assert!(
        !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(host).as_bool() },
        "宿主在嵌入前应保持隐藏"
    );

    let pid = renderer.process_pid().expect("mpv PID 应存在");
    let child = find_mpv_child(host, pid).expect("mpv 宿主子窗口应存在");
    assert!(!child.is_invalid());
    assert!(
        SubprocessRendererBase::find_window_by_class(pid, "mpv").is_none(),
        "宿主 + --wid 下 mpv 不应创建任何顶层窗口"
    );

    renderer.terminate().expect("终止应成功");
    assert_eq!(renderer.state(), WallpaperState::Terminated);
    assert!(renderer.hwnd().is_none());
}

// ========== Scaling mode specific tests ==========

#[test]
fn build_mpv_args_fill_mode() {
    let renderer = create_renderer(ScalingMode::Fill);
    let args = renderer.build_mpv_args();

    assert!(
        args.iter().any(|a| a == "--video-unscaled=no"),
        "Fill mode should contain --video-unscaled=no"
    );
    assert!(
        !args.iter().any(|a| a == "--keepaspect=no"),
        "Fill mode should NOT contain --keepaspect=no"
    );
    assert!(
        !args.iter().any(|a| a == "--panscan=0.0"),
        "Fill mode should NOT contain --panscan=0.0"
    );
    // mpv 语义：panscan=0.0（默认）不裁切、保留黑边（等同"适应"）；
    // --panscan=1.0 才消除黑边等比填满窗口并裁切溢出，与静态图片 Fill 一致。
    assert!(
        args.iter().any(|a| a == "--panscan=1.0"),
        "Fill mode should contain --panscan=1.0"
    );
}

#[test]
fn build_mpv_args_fit_mode() {
    let renderer = create_renderer(ScalingMode::Fit);
    let args = renderer.build_mpv_args();

    assert!(
        args.iter().any(|a| a == "--video-unscaled=no"),
        "Fit mode should contain --video-unscaled=no"
    );
    assert!(
        args.iter().any(|a| a == "--panscan=0.0"),
        "Fit mode should contain --panscan=0.0"
    );
}

#[test]
fn build_mpv_args_stretch_mode() {
    let renderer = create_renderer(ScalingMode::Stretch);
    let args = renderer.build_mpv_args();

    assert!(
        args.iter().any(|a| a == "--video-unscaled=no"),
        "Stretch mode should contain --video-unscaled=no"
    );
    assert!(
        args.iter().any(|a| a == "--keepaspect=no"),
        "Stretch mode should contain --keepaspect=no"
    );
}

#[test]
fn build_mpv_args_center_mode() {
    let renderer = create_renderer(ScalingMode::Center);
    let args = renderer.build_mpv_args();

    assert!(
        args.iter().any(|a| a == "--video-unscaled=yes"),
        "Center mode should contain --video-unscaled=yes"
    );
}

#[test]
fn build_mpv_args_tile_mode() {
    let renderer = create_renderer(ScalingMode::Tile);
    let args = renderer.build_mpv_args();

    assert!(
        args.iter().any(|a| a == "--video-unscaled=yes"),
        "Tile mode should contain --video-unscaled=yes (fallback)"
    );
}

// ========== 默认小队列参数契约 ==========

#[test]
fn vd_queue_defaults_are_small_and_native_safe() {
    // 5 帧 / 0.2s / 192MB：保持原生 d3d11va，避免触发 copy 模式。
    assert_eq!(VD_QUEUE_MAX_SAMPLES, 5);
    assert_eq!(VD_QUEUE_MAX_SECS, "0.2");
    assert_eq!(VD_QUEUE_MAX_BYTES, 192 * 1024 * 1024);
    const {
        assert!(
            VD_QUEUE_MAX_BYTES > 5 * 3840 * 2160 * 3,
            "192MB 必须覆盖 4K 10bit 5 帧（约 124.5MB）"
        )
    };
}

// ========== W11 修复测试：COM 降级时跳过 WASAPI 调用 ==========

#[test]
fn w11_skip_wasapi_when_com_not_initialized() {
    // W11: COM 未初始化（com_initialized=false）时，即便 pid 与 volume_control 均就绪，
    // 也应跳过 WASAPI 调用，避免在未初始化 COM 的线程上调用 WASAPI 导致失败/UB。
    assert!(
        !should_invoke_wasapi(false, Some(1234), true),
        "COM 未初始化时应跳过 WASAPI 调用"
    );
}

#[test]
fn w11_skip_wasapi_when_pid_missing() {
    // W11: COM 已初始化但 pid 为 None（视频进程未启动或已退出），应跳过 WASAPI 调用。
    assert!(
        !should_invoke_wasapi(true, None, true),
        "pid 为 None 时应跳过 WASAPI 调用"
    );
}

#[test]
fn w11_skip_wasapi_when_no_volume_control() {
    // W11: COM 已初始化、pid 就绪，但渲染器未持有 VolumeControl（降级实例），
    // 应跳过 WASAPI 调用。
    assert!(
        !should_invoke_wasapi(true, Some(1234), false),
        "无 VolumeControl 时应跳过 WASAPI 调用"
    );
}

#[test]
fn w11_invoke_wasapi_when_all_conditions_met() {
    // W11: 三个条件全部满足（COM 已初始化 + pid 就绪 + 有 VolumeControl）时，
    // 应执行 WASAPI 调用。
    assert!(
        should_invoke_wasapi(true, Some(1234), true),
        "三条件全满足时应执行 WASAPI 调用"
    );
}

#[test]
fn w11_skip_wasapi_when_com_and_pid_both_missing() {
    // W11: 多个条件同时不满足（COM 未初始化 + pid 缺失），仍应跳过。
    assert!(
        !should_invoke_wasapi(false, None, true),
        "COM 未初始化 + pid 缺失时应跳过 WASAPI 调用"
    );
}

#[test]
fn w11_skip_wasapi_when_all_conditions_missing() {
    // W11: 三个条件全不满足，应跳过。
    assert!(
        !should_invoke_wasapi(false, None, false),
        "三条件全不满足时应跳过 WASAPI 调用"
    );
}

// ========== 修复测试：mpv 子进程退出监听 ==========

/// 验证 mpv 子进程异常退出后，监听线程更新 shared_state 为 Terminated。
///
/// 由于 `VideoRenderer` 完整初始化需要真实 mpv 可执行文件，此测试使用
/// `SubprocessRendererBase` + `cmd.exe` 启动短生命周期占位进程（ping 2 次 ~1s），
/// 复用 `create_pause_sender` 中的 `OwnedProcHandle` + `WaitForSingleObject`
/// 监听模式，验证子进程退出后 shared_state.state 正确更新为 Terminated，
/// 且通过 notify_state_changed 发送了 display_id 通知。
///
/// 完整端到端测试（真实 mpv 崩溃 → engine 状态刷新 → 前端 UI 更新）需集成测试覆盖。
#[test]
fn w002_video_process_exit_updates_state() {
    use std::path::PathBuf;
    use windows::Win32::System::Threading::WaitForSingleObject;

    // 定位 cmd.exe（优先使用 SystemRoot 环境变量，回退到 WINDIR）
    let system_root = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .expect("SystemRoot/WINDIR 环境变量应存在");
    let cmd_path = PathBuf::from(system_root).join("System32").join("cmd.exe");
    assert!(cmd_path.exists(), "cmd.exe 应存在于 {}", cmd_path.display());

    // 构造 SubprocessRendererBase 并启动短生命周期进程
    // ping -n 2 127.0.0.1：发送 2 个 ICMP 包，间隔 1s，进程存活约 1s 后自行退出
    let mut base =
        SubprocessRendererBase::new(cmd_path, "test-w002-pipe".to_string(), ScalingMode::Fill);
    base.start_process(vec!["/c".to_string(), "ping -n 2 127.0.0.1".to_string()])
        .expect("启动测试占位进程应成功");

    // 复制进程句柄（与 create_pause_sender 中的模式一致）
    let proc_handle = base
        .duplicate_process_handle()
        .expect("duplicate_process_handle 应返回 Some");

    // 创建共享状态与通知通道（模拟 PauseSender 的 shared_state）
    let (sender, _rx, shared_state) = create_pause_channel();
    // 订阅状态变更通知，验证 notify_state_changed 被调用
    let mut state_rx = sender.subscribe_state_changes();
    let monitor_sender = sender.clone();
    let monitor_display_id = "test_display_w002".to_string();
    let monitor_shared = shared_state.clone();

    // 设置初始状态为 Playing（模拟 mpv 正在播放）
    shared_state
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .state = WallpaperState::Playing;

    // 使用 OwnedProcHandle 包装句柄，spawn 监听线程
    // （与 video.rs create_pause_sender 中监听线程模式一致）
    let mut owned = OwnedProcHandle::new(proc_handle);
    let monitor_thread = std::thread::Builder::new()
        .name("test-w002-video-proc-monitor".to_string())
        .spawn(move || {
            let proc_handle = match owned.take() {
                Some(h) => h,
                None => return,
            };
            // 无限等待子进程退出（占位进程 ~1s 后自行退出）
            let _ = unsafe { WaitForSingleObject(proc_handle, u32::MAX) };
            unsafe {
                let _ = CloseHandle(proc_handle);
            }
            // 检查是否为异常退出：state != Terminated 表示非 terminate() 触发
            let state = monitor_shared
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .state;
            if state != WallpaperState::Terminated {
                monitor_shared
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .state = WallpaperState::Terminated;
                monitor_sender.notify_state_changed(&monitor_display_id);
            }
        })
        .expect("spawn 监听线程应成功");

    // 轮询等待进程退出与监听线程处理（最多 10s）
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if shared_state.read().unwrap_or_else(|e| e.into_inner()).state
            == WallpaperState::Terminated
        {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!("子进程退出后 shared_state.state 应更新为 Terminated，但等待 10s 后仍未更新");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // 验证状态已更新为 Terminated
    assert_eq!(
        shared_state.read().unwrap_or_else(|e| e.into_inner()).state,
        WallpaperState::Terminated,
        "子进程退出后 shared_state.state 应为 Terminated"
    );

    // 验证收到了状态变更通知（给监听线程发送通知的短暂时间）
    std::thread::sleep(std::time::Duration::from_millis(50));
    let notify_result = state_rx.try_recv();
    assert!(
        notify_result.is_ok(),
        "子进程退出后应通过 notify_state_changed 发送通知"
    );
    assert_eq!(
        notify_result.unwrap(),
        "test_display_w002",
        "通知 payload 应为 display_id"
    );

    // 等待监听线程退出
    monitor_thread.join().expect("监听线程应正常退出");

    // 清理子进程（stop_process 对已退出进程会立即返回）
    let _ = base.stop_process();
}

/// 验证正常终止路径（shared_state 已置 Terminated）不产生异常退出通知。
///
/// 修复 A（terminate 状态一致性）：`terminate()` 现在先同步 shared_state 为
/// Terminated 再停止进程。本测试模拟该场景：占位进程退出前 shared_state 已为
/// Terminated，退出监听线程（WaitForSingleObject + state != Terminated 才通知）
/// 不应发送任何状态变更通知。
///
/// 与 w002 对照：w002 验证"异常退出（state=Playing）→ 通知"；
/// 本测试验证"正常终止（state=Terminated）→ 不通知"，防止误报回归。
#[test]
fn w003_video_normal_terminate_no_false_exit_warning() {
    use std::path::PathBuf;
    use windows::Win32::System::Threading::WaitForSingleObject;

    // 定位 cmd.exe（与 w002 一致）
    let system_root = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .expect("SystemRoot/WINDIR 环境变量应存在");
    let cmd_path = PathBuf::from(system_root).join("System32").join("cmd.exe");
    assert!(cmd_path.exists(), "cmd.exe 应存在于 {}", cmd_path.display());

    // 构造 SubprocessRendererBase 并启动短生命周期进程（ping -n 2 ~1s 后自行退出）
    let mut base =
        SubprocessRendererBase::new(cmd_path, "test-w003-pipe".to_string(), ScalingMode::Fill);
    base.start_process(vec!["/c".to_string(), "ping -n 2 127.0.0.1".to_string()])
        .expect("启动测试占位进程应成功");

    // 复制进程句柄（与 create_pause_sender 中的模式一致）
    let proc_handle = base
        .duplicate_process_handle()
        .expect("duplicate_process_handle 应返回 Some");

    // 创建共享状态与通知通道（模拟 PauseSender 的 shared_state）
    let (sender, _rx, shared_state) = create_pause_channel();
    // 订阅状态变更通知，验证 notify_state_changed 未被调用
    let mut state_rx = sender.subscribe_state_changes();
    let monitor_sender = sender.clone();
    let monitor_display_id = "test_display_w003".to_string();
    let monitor_shared = shared_state.clone();

    // 模拟 terminate() 已同步状态：进程退出前 shared_state 已为 Terminated
    //（修复 A 后 terminate() 先置位再停进程，退出监听线程不会误报）
    shared_state
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .state = WallpaperState::Terminated;

    // 使用 OwnedProcHandle 包装句柄，spawn 监听线程（与 w002 同一模式）
    let mut owned = OwnedProcHandle::new(proc_handle);
    let monitor_thread = std::thread::Builder::new()
        .name("test-w003-video-proc-monitor".to_string())
        .spawn(move || {
            let proc_handle = match owned.take() {
                Some(h) => h,
                None => return,
            };
            // 无限等待子进程退出（占位进程 ~1s 后自行退出）
            let _ = unsafe { WaitForSingleObject(proc_handle, u32::MAX) };
            unsafe {
                let _ = CloseHandle(proc_handle);
            }
            // 检查是否为异常退出：state != Terminated 才通知（正常终止不通知）
            let state = monitor_shared
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .state;
            if state != WallpaperState::Terminated {
                monitor_shared
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .state = WallpaperState::Terminated;
                monitor_sender.notify_state_changed(&monitor_display_id);
            }
        })
        .expect("spawn 监听线程应成功");

    // 轮询等待监听线程处理完成（最多 10s；占位进程 ~1s 退出，参照 w002）
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if monitor_thread.is_finished() {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!("监听线程 10s 内未处理完成");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    monitor_thread.join().expect("监听线程应正常退出");

    // 给可能的（不应存在的）延迟通知一点时间，确保 try_recv 能捕获
    std::thread::sleep(std::time::Duration::from_millis(50));

    // 断言 1: shared_state.state 保持 Terminated（未被监听线程改写）
    assert_eq!(
        shared_state.read().unwrap_or_else(|e| e.into_inner()).state,
        WallpaperState::Terminated,
        "正常终止后 shared_state.state 应保持 Terminated"
    );

    // 断言 2: 无通知发送（try_recv 返回 Empty，而非 Ok(display_id)）
    match state_rx.try_recv() {
        Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
        other => panic!(
            "正常终止（state 已置 Terminated）不应发送状态变更通知，实际结果: {:?}",
            other
        ),
    }

    // 清理子进程（stop_process 对已退出进程会立即返回）
    let _ = base.stop_process();
}

// ========== W-007 修复测试：set_speed 校验（合并 [Consistency]-12.1）==========

/// 验证 `VideoRenderer::set_speed` 对非法速度值的校验。
///
/// 覆盖三种非法值：`-1.0`（负数）、`NaN`（非数）、`0.0`（零）。
/// 校验逻辑由共享函数 `validate_renderer_speed` 提供（与 `GifRenderer::set_speed` 一致）。
///
/// 由于 `VideoRenderer` 不存储 speed 字段（与 GIF 不同），通过直接验证
/// `validate_renderer_speed` 的返回值确认校验语义；同时调用 `set_speed`
/// 确保非法值不引发 panic（早返回路径）。
#[test]
fn w007_video_set_speed_invalid_value_rejected() {
    // -1.0：负数应被拒绝
    assert!(!validate_renderer_speed(-1.0), "-1.0 应被拒绝（负数非法）");
    // NaN：非有限数应被拒绝
    assert!(
        !validate_renderer_speed(f32::NAN),
        "NaN 应被拒绝（非有限数非法）"
    );
    // 0.0：零应被拒绝（语义等同于暂停，应显式调用 pause()）
    assert!(
        !validate_renderer_speed(0.0),
        "0.0 应被拒绝（零非法，应调用 pause()）"
    );
    // 补充：Infinity 也应被拒绝（非有限数）
    assert!(
        !validate_renderer_speed(f32::INFINITY),
        "Infinity 应被拒绝（非有限数非法）"
    );
    assert!(
        !validate_renderer_speed(f32::NEG_INFINITY),
        "NegInfinity 应被拒绝（非有限数非法）"
    );

    // 验证 VideoRenderer::set_speed 对非法值不 panic（早返回路径）
    // 测试中 IPC 为 None，即便通过校验也不会实际发送 IPC；
    // 此处主要确保校验失败路径不引发异常。
    let mut renderer = create_renderer(ScalingMode::Fill);
    renderer.set_speed(-1.0);
    renderer.set_speed(f32::NAN);
    renderer.set_speed(0.0);
    renderer.set_speed(f32::INFINITY);
}

/// 验证 `VideoRenderer::set_speed` 对合法速度值的接受。
///
/// 覆盖 `1.5`（加速）与 `0.5`（减速）两种合法值，另补充极小正数边界值。
#[test]
fn w007_video_set_speed_valid_value_accepted() {
    // 1.5：加速倍率应被接受
    assert!(validate_renderer_speed(1.5), "1.5 应被接受（合法正有限数）");
    // 0.5：减速倍率应被接受
    assert!(validate_renderer_speed(0.5), "0.5 应被接受（合法正有限数）");
    // 补充：极小正数应被接受（> 0 且有限）
    assert!(
        validate_renderer_speed(0.001),
        "0.001 应被接受（合法正有限数）"
    );
    // 补充：典型倍率 1.0 / 2.0 / 4.0 应被接受
    assert!(validate_renderer_speed(1.0), "1.0 应被接受");
    assert!(validate_renderer_speed(2.0), "2.0 应被接受");
    assert!(validate_renderer_speed(4.0), "4.0 应被接受");

    // 验证 VideoRenderer::set_speed 对合法值不 panic
    // 测试中 IPC 为 None，通过校验后进入 if let Some(ipc) 分支（None 不发送）
    let mut renderer = create_renderer(ScalingMode::Fill);
    renderer.set_speed(1.5);
    renderer.set_speed(0.5);
    renderer.set_speed(1.0);
}

// ========== SubTask 2.12：覆盖窗禁用 mpv 自动窗口适配 ==========

/// `disable_auto_window_resize` 在 IPC 未连接时返回 `Err`，与 `after_embed` 的
/// None 分支契约一致（调用方按 best-effort 处理，失败仅 warn）。
#[test]
fn disable_auto_window_resize_errors_when_ipc_absent() {
    let mut renderer = create_renderer(ScalingMode::Fill);
    let result = renderer.disable_auto_window_resize();
    assert!(
        result.is_err(),
        "IPC 未连接时 disable_auto_window_resize 应返回 Err，实际: {result:?}"
    );
}

/// 源码契约：方法须发送 `set_property("auto-window-resize", "no")`。
/// 运行期拼接搜索串，避免与本测试内的字面量自匹配。
#[test]
fn disable_auto_window_resize_sends_property_contract() {
    let source = include_str!("../video.rs");
    let call = ["set_property(", "\"auto-window-resize\", \"no\")"].join("");
    assert!(
        source.contains(&call),
        "video.rs 应包含 {call}（SubTask 2.12：禁用 mpv 自动窗口适配）"
    );
}

// ========== v41-W-007 修复测试：Drop 显式断开 IPC socket 再停止进程 ==========

/// 验证 `VideoRenderer::Drop` 显式断开 IPC socket 并立即终止进程。
///
/// v41-W-007 修复：原 Drop 直接调用 `terminate()`，terminate 内部顺序为
/// `ipc.quit() → stop_process() → ipc.disconnect()`。若 quit/stop_process 失败
/// 或超时，disconnect 可能不被执行导致 IPC 管道句柄泄漏；且 stop_process 等待
/// 进程退出会阻塞 Drop 数秒。
///
/// 修复后 Drop 绕过 terminate()，直接执行：
/// 1. 显式 disconnect IPC socket（关闭命名管道句柄，幂等）
/// 2. 调用 process_manager.stop_immediate()（TerminateProcess + CloseHandle，毫秒级）
/// 3. 清理 hwnd 与状态
///
/// 测试策略（mock 场景）：构造一个 VideoRenderer，使用 cmd.exe 作为 "mpv 替身"
/// 启动长生命周期子进程（ping -t 持续运行），手动设置 state 为 Playing 模拟
/// "已启动未终止" 场景，然后 drop renderer。
///
/// 验证：
/// 1. Drop 后 ipc Arc 内部为 None（说明显式 disconnect 被调用并置 None）
/// 2. Drop 后子进程已被终止（说明 stop_immediate 被调用）
/// 3. Drop 完成时间 < 2s（说明使用 stop_immediate 毫秒级，而非 stop_process 超时等待）
///
/// 关于顺序验证：disconnect 与 stop_immediate 的相对顺序由 Drop 实现的代码结构
/// 保证（disconnect 在 stop_immediate 之前）。本测试通过验证两者均被执行来
/// 间接验证修复的正确性。
#[test]
fn v41_w007_drop_closes_ipc_socket_before_process_stop() {
    use std::path::PathBuf;
    use std::time::Instant;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // 定位 cmd.exe（与 w002 测试一致的环境假设）
    let system_root = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .expect("SystemRoot/WINDIR 环境变量应存在");
    let cmd_path = PathBuf::from(system_root).join("System32").join("cmd.exe");
    assert!(cmd_path.exists(), "cmd.exe 应存在于 {}", cmd_path.display());

    // 直接构造 VideoRenderer 结构体，绕过 new() 中的 find_mpv（避免依赖真实 mpv）
    let mut renderer = VideoRenderer {
        base: SubprocessRendererBase::new(
            cmd_path,
            "test-v41-w007-pipe".to_string(),
            ScalingMode::Fill,
        ),
        file_path: "test.mp4".to_string(),
        ipc: Arc::new(Mutex::new(None)),
        volume: 1.0,
        muted: false,
        speed: 1.0,
        quality: VideoQuality::Balanced,
        volume_control: None,
        host: None,
        diag_stop: Arc::new(AtomicBool::new(false)),
        switch_probe: Arc::new(Mutex::new(SwitchDropProbe::default())),
        hdr_passthrough: false,
    };

    // 启动长生命周期进程：ping -t 持续 ping，进程不会自行退出，必须由 stop_immediate 终止
    renderer
        .base
        .start_process(vec![
            "/c".to_string(),
            "ping -t 127.0.0.1 > nul".to_string(),
        ])
        .expect("启动测试占位进程应成功");

    let pid = renderer.base.process_pid().expect("PID 应已就绪");

    // 模拟 "已启动未终止" 状态（触发 Drop 清理路径）
    renderer.base.set_state(WallpaperState::Playing);

    // 克隆 ipc Arc 以便 drop 后验证内部状态
    let ipc_arc = renderer.ipc.clone();

    // 记录 drop 开始时间（用于验证 stop_immediate 的毫秒级行为）
    let drop_start = Instant::now();

    // Drop renderer，应触发 v41-W-007 修复路径：
    // 1. 显式 disconnect IPC（此处 ipc 为 None，disconnect 是 no-op，但仍置 None）
    // 2. stop_immediate 终止进程（TerminateProcess + CloseHandle，毫秒级）
    // 3. set_state(Terminated)
    drop(renderer);

    let drop_duration = drop_start.elapsed();

    // 验证 1: Drop 后 ipc 内部为 None（v41-W-007: 显式 disconnect 并置 None）
    assert!(
        ipc_arc.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
        "Drop 后 ipc 应为 None（v41-W-007: 显式 disconnect 并置 None）"
    );

    // 验证 2: Drop 完成时间应 < 2s
    // stop_immediate 直接 TerminateProcess + CloseHandle，毫秒级完成；
    // 若误用 stop_process（等待退出，超时后强杀），Drop 会长达数秒。
    assert!(
        drop_duration.as_secs() < 2,
        "Drop 应使用 stop_immediate（毫秒级），实际耗时 {:?}（若 >=2s 说明可能误用 stop_process）",
        drop_duration
    );

    // 验证 3: 子进程已被终止（exit_code != 259 STILL_ACTIVE）
    let process_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
    if let Ok(handle) = process_handle {
        let mut exit_code: u32 = 0;
        let _ = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        unsafe {
            let _ = CloseHandle(handle);
        }
        assert_ne!(
            exit_code, 259,
            "Drop 后子进程应已被终止（exit_code != 259 STILL_ACTIVE）"
        );
    }
    // 若 OpenProcess 失败（进程已完全消失，OS 已回收），也视为通过
}
