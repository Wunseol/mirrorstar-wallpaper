use super::*;
use serde_json::json;

fn event(name: &str, data: Value) -> UiEvent {
    UiEvent {
        event: name.to_string(),
        data,
    }
}

fn sample_entry(id: &str, file_path: &str) -> Value {
    json!({
        "id": id,
        "file_path": file_path,
        "wallpaper_type": "Video",
        "added_at": "1700000000",
    })
}

#[test]
fn hello_populates_server_info_and_connection() {
    let mut store = AppStore::default();
    assert_eq!(store.view().server_info, "（未握手）");

    store.apply_hello(&Hello {
        protocol_version: 1,
        capabilities: 0b0011,
        client: "mirrorstar-wallpaper".to_string(),
    });
    let view = store.view();
    assert!(view.connected);
    assert!(view.server_info.contains("mirrorstar-wallpaper"));
    assert!(view.server_info.contains("协议 v1"));
}

#[test]
fn snapshot_applies_counts_and_summaries() {
    let mut store = AppStore::default();
    let config: AppConfig = serde_json::from_value(json!({
        "arrangement": "span",
        "audio": { "volume": 0.5, "muted": true },
        "video": { "hwdec": false, "speed": 1.5 },
    }))
    .expect("config deserializes");
    store.apply_config(config);
    store.apply_wallpapers(vec![serde_json::from_value(sample_entry(
        "a",
        "C:/x/one.mp4",
    ))
    .unwrap()]);
    store.apply_auto_start(true);

    let view = store.view();
    assert_eq!(view.item_count, 1);
    assert!(!view.loading, "已应用快照后不应仍处于 loading");
    assert_eq!(store.wallpapers()[0].file_path, "C:/x/one.mp4");
    assert!(view.config_summary.contains("跨屏合并"));
    assert!(view.config_summary.contains("静音"));
    assert!(view.config_summary.contains("自启=开"));
}

#[test]
fn view_is_loading_until_wallpapers_snapshot_arrives() {
    let mut store = AppStore::default();
    assert!(
        store.view().loading,
        "未拉取壁纸库前应处于 loading（骨架屏）"
    );
    store.apply_wallpapers(Vec::new());
    assert!(!store.view().loading, "空库快照到达后仍是已加载");
}

#[test]
fn wallpaper_added_upserts_then_updated_overwrites() {
    let mut store = AppStore::default();
    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/one.mp4")));
    assert_eq!(store.view().item_count, 1);
    assert_eq!(store.view().event_count, 1);

    // 同 id 更新：覆盖而非追加
    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/two.mp4")));
    assert_eq!(store.view().item_count, 1, "同 id 不应产生重复条目");
    assert_eq!(store.wallpapers()[0].file_path, "C:/x/two.mp4");

    // 新增不同 id：追加
    store.apply_event(&event(
        "wallpaper-added",
        sample_entry("b", "C:/x/three.mp4"),
    ));
    assert_eq!(store.view().item_count, 2);
    assert_eq!(store.view().event_count, 3);
}

#[test]
fn wallpaper_updated_with_null_payload_keeps_library() {
    let mut store = AppStore::default();
    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/one.mp4")));
    // 缩略图失败的 fallback：payload 为 null，不应清空或 panic
    store.apply_event(&event("wallpaper-updated", Value::Null));
    assert_eq!(store.view().item_count, 1);
    assert_eq!(store.view().last_event, "wallpaper-updated");
}

#[test]
fn wallpaper_removed_accepts_string_and_object_payloads() {
    let mut store = AppStore::default();
    store.apply_event(&event(
        "wallpaper-added",
        json!([
            sample_entry("a", "C:/x/a.mp4"),
            sample_entry("b", "C:/x/b.mp4")
        ]),
    ));
    // 数组 payload 无法解析为单条，库保持空（不 panic）
    assert_eq!(store.view().item_count, 0);

    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/a.mp4")));
    store.apply_event(&event("wallpaper-added", sample_entry("b", "C:/x/b.mp4")));
    assert_eq!(store.view().item_count, 2);

    // 壳侧现状：裸字符串 id
    store.apply_event(&event("wallpaper-removed", json!("a")));
    assert_eq!(store.view().item_count, 1);
    assert_eq!(store.wallpapers()[0].file_path, "C:/x/b.mp4");

    // 兼容对象形态
    store.apply_event(&event("wallpaper-removed", json!({ "id": "b" })));
    assert_eq!(store.view().item_count, 0);
}

#[test]
fn source_missing_and_thumbnail_failed_marks_are_tracked() {
    let mut store = AppStore::default();
    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/a.png")));
    store.apply_event(&event("wallpaper-added", sample_entry("b", "C:/x/b.mp4")));

    assert!(!store.is_source_missing("a"));
    store.apply_event(&event(
        "wallpaper-source-missing",
        json!({ "id": "a", "file_path": "C:/x/a.png" }),
    ));
    assert!(store.is_source_missing("a"), "应标记源文件缺失");
    assert!(!store.is_source_missing("b"));

    assert!(!store.is_thumb_failed("C:/x/b.mp4"));
    store.apply_event(&event(
        "wallpaper-thumbnail-failed",
        json!({ "file_path": "C:/x/b.mp4", "error": "ffmpeg 抽帧失败" }),
    ));
    assert!(store.is_thumb_failed("C:/x/b.mp4"), "应标记缩略图失败");

    // 删除条目后缺失标记随之清理
    store.apply_event(&event("wallpaper-removed", json!("a")));
    assert!(!store.is_source_missing("a"), "条目删除后不应残留缺失标记");
}

#[test]
fn clear_thumb_failed_removes_mark_idempotently() {
    let mut store = AppStore::default();
    store.apply_event(&event(
        "wallpaper-thumbnail-failed",
        json!({ "file_path": "C:/x/a.png" }),
    ));
    assert!(store.is_thumb_failed("C:/x/a.png"), "应已标记缩略图失败");

    // 首次清理：确实移除了标记。
    assert!(
        store.clear_thumb_failed("C:/x/a.png"),
        "存在标记时首次清理应返回 true"
    );
    assert!(
        !store.is_thumb_failed("C:/x/a.png"),
        "清理后不应再命中失败标记"
    );

    // 再次清理：标记已不存在，返回 false（幂等）。
    assert!(
        !store.clear_thumb_failed("C:/x/a.png"),
        "标记已清除时再次清理应返回 false"
    );
}

#[test]
fn revision_increases_on_library_mutations() {
    let mut store = AppStore::default();
    let r0 = store.revision();
    store.apply_wallpapers(vec![]);
    let r1 = store.revision();
    assert!(r1 > r0, "全量快照应推进版本号");
    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/a.png")));
    let r2 = store.revision();
    assert!(r2 > r1, "新增应推进版本号");
    store.apply_event(&event("wallpaper-removed", json!("a")));
    assert!(store.revision() > r2, "删除应推进版本号");
}

#[test]
fn unknown_event_only_bumps_counter_and_summary() {
    let mut store = AppStore::default();
    store.apply_event(&event("desktop-status-changed", json!(true)));
    let view = store.view();
    assert_eq!(view.event_count, 1);
    assert_eq!(view.last_event, "desktop-status-changed");
    assert_eq!(view.item_count, 0);
}

#[test]
fn desktop_status_event_updates_desktop_ok() {
    let mut store = AppStore::default();
    // 初始视为正常。
    assert!(store.view().desktop_ok);
    // ok=false → 记为失效。
    store.apply_event(&event(
        "desktop-status-changed",
        json!({ "ok": false, "error": "WorkerW 失效" }),
    ));
    assert!(!store.view().desktop_ok);
    // ok=true → 恢复。
    store.apply_event(&event("desktop-status-changed", json!({ "ok": true })));
    assert!(store.view().desktop_ok);
    // 负载缺 `ok` → 保守判定为失效（与旧前端 `payload.ok` 语义一致）。
    store.apply_event(&event("desktop-status-changed", json!({})));
    assert!(!store.view().desktop_ok);
}

#[test]
fn record_error_is_exposed_no_ui_side_effect() {
    let mut store = AppStore::default();
    store.record_error("get_config: 超时");
    assert_eq!(store.last_error.as_deref(), Some("get_config: 超时"));
}

#[test]
fn search_keyword_filters_and_advances_revision_once() {
    let mut store = AppStore::default();
    for i in 0..6 {
        let name = if i % 2 == 0 { "beach" } else { "city" };
        store.apply_event(&event(
            "wallpaper-added",
            sample_entry(&format!("id-{i}"), &format!("C:/w/{name}{i}.png")),
        ));
    }
    let r0 = store.revision();
    assert_eq!(store.filtered_count(), 6);
    assert!(!store.search_active());

    store.set_search_keyword("beach".to_string());
    let r1 = store.revision();
    assert!(r1 > r0, "关键字变化应推进版本号");
    assert!(store.search_active());
    assert_eq!(store.filtered_count(), 3);
    assert_eq!(store.filtered_indices(), vec![0, 2, 4]);
    assert!(store.view().search_active);

    // 相同关键字不重复推进版本号
    store.set_search_keyword("beach".to_string());
    assert_eq!(store.revision(), r1, "未变化不应推进版本号");

    store.set_search_keyword(String::new());
    assert_eq!(store.filtered_count(), 6);
}

#[test]
fn selection_and_active_are_ui_state_without_revision_bump() {
    let mut store = AppStore::default();
    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/a.png")));
    let r0 = store.revision();

    store.select(Some("a".to_string()));
    store.set_active("a".to_string());
    assert_eq!(store.revision(), r0, "选中/激活属 UI 态，不应触发网格重建");
    let view = store.view();
    assert_eq!(view.selected_id, "a");
    assert_eq!(view.active_id, "a");

    store.select(None);
    assert_eq!(store.view().selected_id, "");
}

#[test]
fn removed_entry_clears_selection_and_active_marks() {
    let mut store = AppStore::default();
    store.apply_event(&event("wallpaper-added", sample_entry("a", "C:/x/a.png")));
    store.select(Some("a".to_string()));
    store.set_active("a".to_string());

    store.apply_event(&event("wallpaper-removed", json!("a")));
    assert_eq!(store.view().selected_id, "");
    assert_eq!(store.view().active_id, "");
}

#[test]
fn reorder_local_accepts_permutation_and_rejects_mismatch() {
    let mut store = AppStore::default();
    for id in ["a", "b", "c"] {
        store.apply_event(&event(
            "wallpaper-added",
            sample_entry(id, &format!("C:/x/{id}.png")),
        ));
    }
    let r0 = store.revision();

    assert!(store.reorder_local(&["c".into(), "a".into(), "b".into()]));
    assert!(store.revision() > r0, "重排应推进版本号");
    assert_eq!(store.all_ids(), vec!["c", "a", "b"]);
    assert_eq!(store.index_of("a"), Some(1));

    // id 集合不一致 → 拒绝且不改动本地库
    assert!(!store.reorder_local(&["a".into(), "b".into()]));
    assert!(!store.reorder_local(&["c".into(), "a".into(), "z".into()]));
    assert_eq!(store.all_ids(), vec!["c", "a", "b"]);
}

#[test]
fn store_keeps_full_library_for_windowing() {
    let mut store = AppStore::default();
    for i in 0..250 {
        store.apply_event(&event(
            "wallpaper-added",
            sample_entry(&format!("id-{i}"), &format!("C:/x/{i}.mp4")),
        ));
    }
    // 状态仓保留全量（虚拟化发生在投影/实例化层，不是在这里截断）。
    assert_eq!(store.wallpapers().len(), 250);
    assert_eq!(store.view().item_count, 250);
}

// ── Task 6 / 7：设置面板与轮换池 ─────────────────────────────────────────

fn display(id: &str, name: &str, primary: bool) -> DisplayInfo {
    DisplayInfo {
        id: id.to_string(),
        name: name.to_string(),
        width: 1920,
        height: 1080,
        x: 0,
        y: 0,
        is_primary: primary,
        dpi: 96,
    }
}

fn pool(id: &str, name: &str, members: &[&str]) -> Pool {
    Pool {
        id: id.to_string(),
        name: name.to_string(),
        member_ids: members.iter().map(|m| m.to_string()).collect(),
    }
}

fn entry(id: &str, path: &str, kind: &str) -> WallpaperEntry {
    serde_json::from_value(json!({
        "id": id,
        "file_path": path,
        "wallpaper_type": kind,
        "added_at": "1700000000",
    }))
    .expect("entry deserializes")
}

fn config_with_audio(volume: f32, muted: bool, speed: f32) -> AppConfig {
    serde_json::from_value(json!({
        "audio": { "volume": volume, "muted": muted },
        "video": { "hwdec": true, "speed": speed },
    }))
    .expect("config deserializes")
}

#[test]
fn displays_default_to_primary_and_selection_persists() {
    let mut store = AppStore::default();
    store.apply_displays(vec![
        display("d1", "显示器 1", false),
        display("d2", "显示器 2", true),
    ]);
    assert_eq!(store.selected_display(), Some("d2"), "默认选中主显示器");
    assert_eq!(
        store.view().display_index,
        1,
        "per_monitor 下列表仅含具体显示器，主显示器索引为 1"
    );

    store.select_display(Some("d1".to_string()));
    assert_eq!(store.selected_display(), Some("d1"));
    // 重新拉取显示器时保留仍存在的选择
    store.apply_displays(vec![
        display("d1", "显示器 1", false),
        display("d2", "显示器 2", true),
    ]);
    assert_eq!(store.selected_display(), Some("d1"));

    // 选择消失 → 回退主显示器
    store.apply_displays(vec![display("d2", "显示器 2", true)]);
    assert_eq!(store.selected_display(), Some("d2"));

    // 未知 id 视为无选择；per_monitor 下下拉索引回退首个位置（0）。
    store.select_display(Some("nope".to_string()));
    assert_eq!(store.selected_display(), None);
    assert_eq!(store.view().display_index, 0);
}

#[test]
fn display_options_follow_arrangement() {
    let mut store = AppStore::default();
    // 排列尚未加载（None）→ 按 per_monitor 处理。
    store.apply_displays(vec![
        display("d1", "显示器 1", false),
        display("d2", "显示器 2", true),
    ]);
    let options = store.display_options();
    let values: Vec<&str> = options.iter().map(|o| o.value.as_str()).collect();
    assert_eq!(values, vec!["d1", "d2"], "per_monitor 仅列具体显示器");
    assert_eq!(store.selected_display(), Some("d2"), "默认为主显示器");
    let view = store.view();
    assert!(view.display_dropdown_enabled, "per_monitor 下可选");

    // all_same → 仅「全部显示器」，选择固定为 "all"。
    store.apply_arrangement(Arrangement::AllSame);
    let options = store.display_options();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].value, "all");
    assert_eq!(options[0].label, "全部显示器");
    assert_eq!(store.selected_display(), Some("all"));
    let view = store.view();
    assert_eq!(view.display_index, 0);
    assert!(!view.display_dropdown_enabled, "非 per_monitor 下置灰");
    assert!(view.pause_enabled && view.prev_enabled && view.next_enabled);

    // span → 同上。
    store.apply_arrangement(Arrangement::Span);
    assert_eq!(store.display_options()[0].value, "all");
    assert_eq!(store.selected_display(), Some("all"));

    // 切回 per_monitor → 收敛到主显示器（选择 "all" 失效）。
    store.apply_arrangement(Arrangement::PerMonitor);
    assert_eq!(store.selected_display(), Some("d2"));
    assert!(store.view().display_dropdown_enabled);
}

#[test]
fn playback_buttons_enabled_when_target_exists() {
    // 默认进入（有显示器、per_monitor、已选主屏）播放控制应可用。
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    let view = store.view();
    assert!(view.pause_enabled && view.prev_enabled && view.next_enabled);

    // all_same 下（选择固定为 "all"）同样可用。
    store.apply_arrangement(Arrangement::AllSame);
    let view = store.view();
    assert!(view.pause_enabled && view.prev_enabled && view.next_enabled);

    // 无任何显示器 → 无可用目标，三键禁用。
    let mut empty = AppStore::default();
    empty.apply_displays(vec![]);
    empty.apply_arrangement(Arrangement::AllSame);
    let view = empty.view();
    assert!(!view.pause_enabled && !view.prev_enabled && !view.next_enabled);
}

#[test]
fn audio_runtime_values_seed_once_from_config() {
    let mut store = AppStore::default();
    assert_eq!(store.volume(), 0.8, "未加载配置前使用默认音量");
    assert_eq!(store.speed(), 1.0);

    store.apply_config(config_with_audio(0.3, true, 1.5));
    assert_eq!(store.volume(), 0.3);
    assert!(store.muted());
    assert_eq!(store.speed(), 1.5);

    // 用户运行时改动（不落配置）
    store.set_volume(0.9);
    store.set_muted(false);
    store.set_speed(2.0);

    // `config-changed` 重拉不应覆盖运行时值
    store.apply_config(config_with_audio(0.3, true, 1.5));
    assert_eq!(store.volume(), 0.9);
    assert!(!store.muted());
    assert_eq!(store.speed(), 2.0);
}

#[test]
fn sd39_config_snapshot_merge_preserves_optimistic_edits() {
    let mut store = AppStore::default();
    let base = AppConfig::default();
    let base_json = serde_json::to_value(&base).expect("序列化默认配置");
    store.apply_config_snapshot(base_json.clone()).unwrap();

    // 点击 1：乐观改 pause.pause_on_battery
    store
        .merge_config_patch(&json!({ "pause": { "pause_on_battery": true } }))
        .expect("配置已加载");
    // 陈旧回包（与 base 相同）到达：不得覆盖本地乐观改动
    store.apply_config_snapshot(base_json.clone()).unwrap();
    assert_eq!(
        store.config_json().unwrap()["pause"]["pause_on_battery"],
        true,
        "陈旧快照不得回退未确认的乐观配置"
    );

    // 点击 2：再乐观改 video.hdr_passthrough；随后到达只含点击 1 的中间态回包
    store
        .merge_config_patch(&json!({ "video": { "hdr_passthrough": true } }))
        .expect("配置已加载");
    let mut mid = base_json.clone();
    mid["pause"]["pause_on_battery"] = json!(true);
    store.apply_config_snapshot(mid.clone()).unwrap();
    let local = store.config_json().unwrap();
    assert_eq!(local["pause"]["pause_on_battery"], true);
    assert_eq!(
        local["video"]["hdr_passthrough"], true,
        "中间态回包不得覆盖尚未确认的第二项乐观改动"
    );

    // 权威回包中其他字段变化（外部热重载）仍应被接受
    let mut external = mid;
    external["audio"]["volume"] = json!(0.25);
    store.apply_config_snapshot(external).unwrap();
    assert_eq!(store.volume(), 0.25, "外部变更字段应跟随权威快照");
    assert_eq!(
        store.config_json().unwrap()["pause"]["pause_on_battery"],
        true
    );
}

#[test]
fn sd39_config_snapshot_covers_scaling_and_force_replace() {
    let mut store = AppStore::default();
    let base_json = serde_json::to_value(AppConfig::default()).expect("序列化默认配置");
    store.apply_config_snapshot(base_json.clone()).unwrap();

    // 缩放乐观修改写入本地 config（供三方合并保护）
    store.set_scaling_mode_for_key("all".to_string(), ScalingMode::Fit);
    store.apply_config_snapshot(base_json.clone()).unwrap();
    assert_eq!(
        store.current_scaling_mode(),
        ScalingMode::Fit,
        "陈旧快照不得回退本地乐观缩放修改"
    );

    // 写回失败：强制整表替换，丢弃全部本地乐观改动
    store.force_config_snapshot_replace();
    store.apply_config_snapshot(base_json.clone()).unwrap();
    assert_eq!(
        store.current_scaling_mode(),
        ScalingMode::Fill,
        "强制替换应回到权威快照"
    );
}

#[test]
fn sd39_rotation_snapshot_merge_preserves_optimistic_edits_and_config() {
    let mut store = AppStore::default();
    let base_rot = RotationConfig::default();
    let base_json = serde_json::to_value(&base_rot).expect("序列化默认轮换配置");
    store.apply_rotation_snapshot(base_json.clone()).unwrap();
    store
        .apply_config_snapshot(serde_json::to_value(AppConfig::default()).unwrap())
        .unwrap();

    // 乐观切换 rotation.enabled（设置面板开关）；apply_rotation 同步本地 config.rotation
    let mut next = base_rot.clone();
    next.enabled = !base_rot.enabled;
    store.apply_rotation(next.clone());
    // 陈旧轮换快照（与 base 相同）到达：不得回退乐观改动
    store.apply_rotation_snapshot(base_json.clone()).unwrap();
    assert_eq!(
        store.rotation().map(|r| r.enabled),
        Some(next.enabled),
        "陈旧 get_rotation_config 回包不得覆盖本地乐观修改"
    );
    // 随后修改其他配置项提交全量 config 时，携带的 rotation 必须是最新乐观值
    let payload = store
        .merge_config_patch(&json!({ "pause": { "pause_on_battery": true } }))
        .expect("配置已加载");
    assert_eq!(
        payload["rotation"]["enabled"],
        json!(next.enabled),
        "update_config 全量载荷应携带最新 rotation，避免旧值覆盖后端"
    );

    // 写回失败强制整表替换：轮换配置回到权威快照
    store.force_config_snapshot_replace();
    store.apply_rotation_snapshot(base_json.clone()).unwrap();
    assert_eq!(
        store.rotation().map(|r| r.enabled),
        Some(base_rot.enabled),
        "强制替换应回到权威轮换快照"
    );
}

#[test]
fn task22_auto_start_snapshot_preserves_local_and_force_replaces() {
    let mut store = AppStore::default();
    // 首次权威快照建立基线 true
    store.apply_auto_start_snapshot(json!(true)).unwrap();
    assert!(store.auto_start);
    // 本地乐观改为 false（提交在途），陈旧回包（仍 true == base）到达 → 保留本地
    store.apply_auto_start(false);
    store.apply_auto_start_snapshot(json!(true)).unwrap();
    assert!(!store.auto_start, "陈旧自启快照不得回退本地在途乐观修改");
    // 权威变化（外部关闭）→ 跟随权威
    store.apply_auto_start_snapshot(json!(false)).unwrap();
    assert!(!store.auto_start);
    store.apply_auto_start_snapshot(json!(true)).unwrap();
    assert!(store.auto_start, "权威变化字段应跟随");
    // 写回失败标记 → 下一次快照强制整表替换
    store.apply_auto_start(false);
    store.force_config_snapshot_replace();
    store.apply_auto_start_snapshot(json!(true)).unwrap();
    assert!(store.auto_start, "写回失败后下一次快照必须整表替换");
}

#[test]
fn task22_unit_states_snapshot_preserves_local_and_force_replaces() {
    let mut store = AppStore::default();
    let base_units = vec![
        UnitStateView {
            key: "d1".into(),
            active_pool: None,
            enabled: true,
        },
        UnitStateView {
            key: "d2".into(),
            active_pool: None,
            enabled: true,
        },
    ];
    let base_json = serde_json::to_value(&base_units).unwrap();
    store.apply_unit_states_snapshot(base_json.clone()).unwrap();
    assert_eq!(store.units, base_units);

    // 本地乐观停用 d1；陈旧回包（== base）到达 → 保留本地乐观修改
    store.set_unit_enabled("d1", false);
    store.apply_unit_states_snapshot(base_json.clone()).unwrap();
    assert!(
        !store.units.iter().find(|u| u.key == "d1").unwrap().enabled,
        "陈旧单元快照不得回退本地乐观停用"
    );

    // 权威变化（d2 停用）→ 整表跟随权威
    let changed = vec![
        UnitStateView {
            key: "d1".into(),
            active_pool: None,
            enabled: true,
        },
        UnitStateView {
            key: "d2".into(),
            active_pool: None,
            enabled: false,
        },
    ];
    let changed_json = serde_json::to_value(&changed).unwrap();
    store
        .apply_unit_states_snapshot(changed_json.clone())
        .unwrap();
    assert_eq!(store.units, changed);

    // 写回失败标记 → 丢弃本地乐观值，整表替换为权威快照
    store.set_unit_enabled("d2", true);
    store.force_config_snapshot_replace();
    store.apply_unit_states_snapshot(changed_json).unwrap();
    assert_eq!(store.units, changed, "写回失败后单元快照必须整表替换");
}

#[test]
fn task22_pools_snapshot_preserves_local_and_force_replaces() {
    let mut store = AppStore::default();
    let base = vec![pool("p1", "池一", &[])];
    let base_json = serde_json::to_value(&base).unwrap();
    store.apply_pools_snapshot(base_json.clone()).unwrap();
    assert_eq!(store.pools, base);

    // 本地乐观改名；陈旧回包（== base）到达 → 保留本地乐观改名
    assert!(store.rename_pool("p1", "本地池名".to_string()));
    store.apply_pools_snapshot(base_json.clone()).unwrap();
    assert_eq!(
        store.pools[0].name, "本地池名",
        "陈旧池快照不得回退本地改名"
    );

    // 权威变化（新增池 + 改名）→ 整表跟随权威
    let changed = vec![pool("p1", "权威池名", &["w1"]), pool("p2", "池二", &[])];
    let changed_json = serde_json::to_value(&changed).unwrap();
    store.apply_pools_snapshot(changed_json.clone()).unwrap();
    assert_eq!(store.pools, changed);

    // 写回失败标记 → 丢弃本地乐观值，整表替换为权威快照
    assert!(store.rename_pool("p1", "未保存名".to_string()));
    store.force_config_snapshot_replace();
    store.apply_pools_snapshot(changed_json).unwrap();
    assert_eq!(store.pools, changed, "写回失败后池快照必须整表替换");
}

#[test]
fn external_config_audio_change_syncs_runtime_values() {
    // SD-15：外部热重载改变配置中的音量 / 静音 / 速度时，UI 运行时值须跟随更新。
    let mut store = AppStore::default();
    store.apply_config(config_with_audio(0.3, false, 1.0));
    assert_eq!(store.volume(), 0.3);
    assert!(!store.muted());
    assert_eq!(store.speed(), 1.0);

    // 配置文件被外部修改 → 新快照值相对旧快照变化 → 覆盖运行时值
    store.apply_config(config_with_audio(0.6, true, 1.5));
    assert_eq!(store.volume(), 0.6);
    assert!(store.muted());
    assert_eq!(store.speed(), 1.5);

    // 本地乐观改动后，相同配置回显（值未变）仍不覆盖本地改动
    store.set_volume(0.95);
    store.apply_config(config_with_audio(0.6, true, 1.5));
    assert_eq!(store.volume(), 0.95);
    assert!(store.muted());
    assert_eq!(store.speed(), 1.5);
}

#[test]
fn unit_rows_merge_arrangement_displays_and_state() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    store.apply_arrangement(Arrangement::PerMonitor);
    store.apply_pools(vec![pool("p1", "风景", &[])]);
    store.apply_unit_states(vec![UnitStateView {
        key: "d1".into(),
        active_pool: Some("p1".into()),
        enabled: true,
    }]);

    let rows = store.unit_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "d1");
    assert_eq!(rows[0].label, "[主] 显示器 1");
    assert_eq!(rows[0].pool_index, 1, "池选项首项为'全部壁纸池'");
    assert!(rows[0].enabled);

    // 切到 AllSame → 单元变为全局 "all"；无对应状态时回填为启用（SD-43，与后端默认一致）/全部池
    store.apply_arrangement(Arrangement::AllSame);
    let rows = store.unit_rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "all");
    assert_eq!(rows[0].pool_index, 0, "无状态时回填'全部壁纸池'");
    assert!(
        rows[0].enabled,
        "SD-43：未命中 units 时默认启用，与后端 ensure_unit 一致"
    );
}

#[test]
fn rotation_summary_counts_only_live_units() {
    let mut store = AppStore::default();
    store.apply_displays(vec![
        display("d1", "显示器 1", true),
        display("d2", "显示器 2", false),
    ]);
    store.apply_arrangement(Arrangement::PerMonitor);
    let rotation: RotationConfig =
        serde_json::from_value(json!({ "enabled": true, "interval_minutes": 10 }))
            .expect("rotation config deserializes");
    store.apply_rotation(rotation);
    // 含历史孤儿单元 "all"；PerMonitor 下只应统计 d1/d2 两个 live 单元
    store.apply_unit_states(vec![
        UnitStateView {
            key: "d1".into(),
            active_pool: None,
            enabled: true,
        },
        UnitStateView {
            key: "d2".into(),
            active_pool: None,
            enabled: true,
        },
        UnitStateView {
            key: "all".into(),
            active_pool: None,
            enabled: true,
        },
    ]);
    let summary = store.view().rotation_summary;
    assert!(
        summary.contains("单元=2"),
        "PerMonitor 应只计两个 live 单元: {summary}"
    );

    store.apply_arrangement(Arrangement::Span);
    let summary = store.view().rotation_summary;
    assert!(summary.contains("单元=1"), "Span 应只计全局单元: {summary}");
}

#[test]
fn pool_rows_and_member_rows_reflect_order_and_membership() {
    let mut store = AppStore::default();
    store.apply_wallpapers(vec![
        entry("w1", "C:/w/a.png", "Image"),
        entry("w2", "C:/w/b.png", "Video"),
    ]);
    store.apply_pools(vec![
        pool("p1", "池一", &["w2", "w1"]),
        pool("p2", "池二", &[]),
    ]);

    let rows = store.pool_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].members, 2);
    assert!(!rows[0].up && rows[0].down);
    assert!(rows[1].up && !rows[1].down);

    let members = store.member_rows("p1");
    assert_eq!(
        members.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["w2", "w1"]
    );
    assert_eq!(members[0].name, "b.png");
    assert!(!members[0].up && members[0].down);

    // 编辑目标随池删除而失效
    store.set_editing_pool(Some("p1".to_string()));
    assert_eq!(store.editing_pool(), Some("p1"));
    store.apply_pools(vec![pool("p2", "池二", &[])]);
    assert_eq!(store.editing_pool(), None);
}

#[test]
fn available_rows_skip_members_web_and_duplicates() {
    let mut store = AppStore::default();
    store.apply_wallpapers(vec![
        entry("w1", "C:/w/a.png", "Image"),
        entry("w2", "C:/w/a.png", "Image"), // 与 w1 路径重复
        entry("w3", "C:/w/c.web", "Web"),   // 网页类型
        entry("w4", "C:/w/d.mp4", "Video"),
    ]);
    store.apply_pools(vec![pool("p1", "池一", &["w1"])]);
    let rows = store.available_rows("p1");
    // w1 已在池内、w2 路径重复、w3 为 Web → 仅剩 w4
    assert_eq!(
        rows.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["w4"]
    );
}

#[test]
fn view_projects_playback_buttons_and_settings_indices() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    store.apply_playback(Some(WallpaperState::Paused));
    let view = store.view();
    assert!(view.pause_enabled);
    assert_eq!(view.pause_label, "恢复");
    assert!(view.prev_enabled && view.next_enabled);
    assert_eq!(view.display_index, 0);
    assert!(
        view.display_dropdown_enabled,
        "per_monitor 下目标显示器可选"
    );
    assert_eq!(view.scaling_index, 0, "默认缩放模式 fill");
    assert_eq!(view.arrangement_index, 0);
    assert_eq!(view.fullscreen_index, 0, "默认全屏处置 terminate");
    assert_eq!(view.volume_percent, 80);
    assert!(view.audio_controls_enabled);
    assert_eq!(view.rotation_interval, 30);
    assert!(view.about_version.contains("MirrorStar Wallpaper v"));
}

#[test]
fn hdr_passthrough_projects_from_config_and_defaults_false() {
    let mut store = AppStore::default();
    assert!(
        !store.view().hdr_passthrough,
        "未加载配置（或旧配置缺省）时 HDR 直通应默认关闭"
    );

    let config: AppConfig = serde_json::from_value(json!({
        "video": { "hdr_passthrough": true },
    }))
    .expect("config deserializes");
    store.apply_config(config);
    assert!(store.view().hdr_passthrough, "配置开启后视图应投影为 true");
}

#[test]
fn scaling_key_resolution_follows_arrangement() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    // 默认 per_monitor + 已选中主显示器 → 用具体显示器 id。
    assert_eq!(store.scaling_key(), "d1");
    store.apply_arrangement(Arrangement::AllSame);
    assert_eq!(store.scaling_key(), "all", "all_same 恒用全局 key");
    store.apply_arrangement(Arrangement::Span);
    assert_eq!(store.scaling_key(), "all", "span 恒用全局 key");
    // per_monitor 下无选择 → 回退 "all"。
    store.apply_arrangement(Arrangement::PerMonitor);
    store.select_display(None);
    assert_eq!(store.scaling_key(), "all", "无选择时回退全局 key");
}

#[test]
fn scaling_index_follows_target_display() {
    let mut store = AppStore::default();
    store.apply_displays(vec![
        display("d1", "显示器 1", true),
        display("d2", "显示器 2", false),
    ]);
    store.apply_arrangement(Arrangement::PerMonitor);
    // d1 记忆「适应」(index 1)、d2 记忆「填充」(index 0)。
    store.set_scaling_mode_for_key("d1".to_string(), ScalingMode::Fit);
    store.set_scaling_mode_for_key("d2".to_string(), ScalingMode::Fill);

    store.select_display(Some("d1".to_string()));
    assert_eq!(
        store.view().scaling_index,
        1,
        "选中 d1 显示其记忆的「适应」"
    );
    store.select_display(Some("d2".to_string()));
    assert_eq!(store.view().scaling_index, 0, "切到 d2 应刷新为「填充」");
}

#[test]
fn scaling_falls_back_to_all_then_default() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    store.apply_arrangement(Arrangement::PerMonitor);
    // 未命中任何项 → 默认 Fill（index 0）。
    assert_eq!(store.scaling_mode_for_key("d1"), ScalingMode::Fill);
    // 仅配置了 "all" 兜底 → 精确未命中时取其值。
    store.set_scaling_mode_for_key("all".to_string(), ScalingMode::Tile);
    assert_eq!(store.scaling_mode_for_key("d1"), ScalingMode::Tile);
    assert_eq!(store.view().scaling_index, 3, "兜底后下拉显示「平铺」");
    // 精确命中优先于 "all"。
    store.set_scaling_mode_for_key("d1".to_string(), ScalingMode::Center);
    assert_eq!(store.scaling_mode_for_key("d1"), ScalingMode::Center);
    assert_eq!(store.view().scaling_index, 4);
}

#[test]
fn scaling_mapping_backfilled_from_config_snapshot() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    // 配置快照携带 per-display 记忆：d1 → tile、all → fit。
    let config: AppConfig = serde_json::from_value(json!({
        "arrangement": "per_monitor",
        "scaling": { "modes": { "d1": "tile", "all": "fit" } },
    }))
    .expect("config deserializes");
    store.apply_config(config);
    assert_eq!(store.scaling_mode_for_key("d1"), ScalingMode::Tile);
    // 回填后下拉索引与配置一致（tile → 3），未被"全部"兜底覆盖。
    assert_eq!(store.view().scaling_index, 3, "回填后下拉应显示「平铺」");
}

#[test]
fn audio_disabled_event_disables_audio_controls() {
    let mut store = AppStore::default();
    store.apply_event(&event("audio-disabled", Value::Null));
    assert!(!store.view().audio_controls_enabled);
}

// ── Task 7：显示器热插拔后的缩放残留清理与选择收敛 ─────────────────────

#[test]
fn apply_displays_prunes_stale_scaling_modes_and_reconciles_selection() {
    let mut store = AppStore::default();
    store.apply_displays(vec![
        display("d1", "显示器 1", true),
        display("d2", "显示器 2", false),
    ]);
    store.apply_arrangement(Arrangement::PerMonitor);
    store.set_scaling_mode_for_key("d1".to_string(), ScalingMode::Fit);
    store.set_scaling_mode_for_key("d2".to_string(), ScalingMode::Tile);
    store.set_scaling_mode_for_key("all".to_string(), ScalingMode::Center);
    store.select_display(Some("d2".to_string()));
    assert_eq!(store.scaling_key(), "d2");

    // 拔出 d2（仍在的 d1 为主显示器）。
    store.apply_displays(vec![display("d1", "显示器 1", true)]);

    // 已消失显示器的缩放记忆被清除，"all" 广播键保留，仍在的 d1 记忆保留。
    let modes = store.scaling_modes_map();
    assert!(!modes.contains_key("d2"), "已拔出 d2 的缩放记忆应被清除");
    assert!(modes.contains_key("d1"), "仍在的 d1 记忆应保留");
    assert_eq!(
        modes.get("all"),
        Some(&ScalingMode::Center),
        "\"all\" 广播键必须保留"
    );
    // 选择收敛到仍存在的主显示器，且 scaling_key 不再指向已拔出的 id。
    assert_eq!(store.selected_display(), Some("d1"));
    assert_eq!(store.scaling_key(), "d1");
}

#[test]
fn apply_displays_converges_selection_to_first_when_primary_removed() {
    let mut store = AppStore::default();
    store.apply_displays(vec![
        display("d1", "显示器 1", false),
        display("d2", "显示器 2", true),
    ]);
    store.apply_arrangement(Arrangement::PerMonitor);
    store.select_display(Some("d2".to_string()));
    assert_eq!(store.scaling_key(), "d2");

    // 拔出主显示器 d2 → 无主显示器标记时收敛到首个仍存在的显示器 d1。
    store.apply_displays(vec![display("d1", "显示器 1", false)]);
    assert_eq!(store.selected_display(), Some("d1"));
    assert_eq!(store.scaling_key(), "d1", "不再指向已拔出的 d2");
}

#[test]
fn apply_event_displays_changed_updates_list_prunes_scaling_and_converges() {
    let mut store = AppStore::default();
    store.apply_displays(vec![
        display("d1", "显示器 1", true),
        display("d2", "显示器 2", false),
    ]);
    store.apply_arrangement(Arrangement::PerMonitor);
    store.set_scaling_mode_for_key("d2".to_string(), ScalingMode::Tile);
    store.select_display(Some("d2".to_string()));
    assert_eq!(store.scaling_key(), "d2");
    assert_eq!(store.display_options().len(), 2);
    let revision_before = store.settings_revision();

    // 拔出 d2（d1 仍在且为主显示器）——经通用 `apply_event` 单次投影更新状态仓。
    let payload =
        serde_json::to_value(vec![display("d1", "显示器 1", true)]).expect("显示器列表应可序列化");
    store.apply_event(&event("displays-changed", payload));

    assert_eq!(store.display_options().len(), 1, "显示器列表应随事件更新");
    assert!(
        !store.scaling_modes_map().contains_key("d2"),
        "已拔出 d2 的缩放记忆应被清理"
    );
    assert_eq!(
        store.selected_display(),
        Some("d1"),
        "选择应收敛到仍在的主显示器"
    );
    assert_eq!(store.scaling_key(), "d1");
    assert!(
        store.settings_revision() > revision_before,
        "显示器变化应推进设置版本号（单次投影）"
    );
}

#[test]
fn apply_event_displays_changed_ignores_malformed_payload() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    // 负载非显示器数组（解析失败）→ 静默忽略，既有状态不变、不 panic。
    store.apply_event(&event("displays-changed", json!({ "unexpected": true })));
    assert_eq!(store.display_options().len(), 1);
    assert_eq!(store.selected_display(), Some("d1"));
}

#[test]
fn apply_event_rotated_updates_active_when_key_matches() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    store.apply_arrangement(Arrangement::PerMonitor);
    assert_eq!(store.selected_display(), Some("d1"));

    store.apply_event(&event(
        "wallpaper-rotated",
        json!({ "key": "d1", "wallpaper_id": "w1" }),
    ));
    assert_eq!(
        store.view().active_id,
        "w1",
        "命中目标单元应更新「当前」角标"
    );
}

#[test]
fn apply_event_rotated_ignores_other_unit_key() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    store.apply_arrangement(Arrangement::PerMonitor);
    store.set_active("old".to_string());

    // 非选中/不存在的单元 key：角标不得跳到用户未在操作的显示器。
    store.apply_event(&event(
        "wallpaper-rotated",
        json!({ "key": "nope", "wallpaper_id": "w1" }),
    ));
    assert_eq!(store.view().active_id, "old");
}

#[test]
fn apply_event_rotated_ignores_malformed_payload() {
    let mut store = AppStore::default();
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    store.apply_arrangement(Arrangement::PerMonitor);
    store.set_active("old".to_string());

    // 缺 wallpaper_id / 非字符串：静默忽略、不 panic、角标保持原值。
    store.apply_event(&event("wallpaper-rotated", json!({ "key": "d1" })));
    assert_eq!(store.view().active_id, "old");
    store.apply_event(&event(
        "wallpaper-rotated",
        json!({ "key": "d1", "wallpaper_id": 42 }),
    ));
    assert_eq!(store.view().active_id, "old");
}

#[test]
fn current_unit_key_matches_arrangement() {
    // per_monitor 且无选择 → 回退 "all"。
    let mut store = AppStore::default();
    store.apply_arrangement(Arrangement::PerMonitor);
    assert_eq!(store.current_unit_key(), "all");

    // per_monitor 有选择 → 等于选中显示器。
    store.apply_displays(vec![
        display("d1", "显示器 1", false),
        display("d2", "显示器 2", true),
    ]);
    store.select_display(Some("d1".to_string()));
    assert_eq!(store.current_unit_key(), "d1");

    // all_same / span → 恒为 "all"。
    store.apply_arrangement(Arrangement::AllSame);
    assert_eq!(store.current_unit_key(), "all");
    store.apply_arrangement(Arrangement::Span);
    assert_eq!(store.current_unit_key(), "all");
}

#[test]
fn settings_revision_bumps_on_settings_mutations() {
    let mut store = AppStore::default();
    let r0 = store.settings_revision();
    store.set_volume(0.5);
    let r1 = store.settings_revision();
    assert!(r1 > r0, "音量改动需重投影滑块位置");
    store.apply_displays(vec![display("d1", "显示器 1", true)]);
    let r2 = store.settings_revision();
    assert!(r2 > r1, "显示器变化应推进设置版本号");
    store.apply_pools(vec![pool("p1", "池一", &[])]);
    assert!(store.settings_revision() > r2, "池变化应推进设置版本号");
}

// ── 维度③：全量快照 / 删除后的引用收敛与内存有界 ──────────────────────────

#[test]
fn full_snapshot_prunes_dangling_ui_state_and_marks() {
    let mut store = AppStore::default();
    store.apply_wallpapers(vec![entry("a", "C:/x/a.mp4", "Video")]);
    store.select(Some("a".to_string()));
    store.set_active("a".to_string());
    store.apply_event(&event(
        "wallpaper-source-missing",
        json!({ "id": "a", "file_path": "C:/x/a.mp4" }),
    ));
    store.apply_event(&event(
        "wallpaper-thumbnail-failed",
        json!({ "file_path": "C:/x/a.mp4" }),
    ));
    assert!(store.is_source_missing("a"));
    assert!(store.is_thumb_failed("C:/x/a.mp4"));

    // 快照中已不含 a（例如壳侧在无事件的情况下刷新了库）
    store.apply_wallpapers(vec![entry("b", "C:/x/b.mp4", "Video")]);
    let view = store.view();
    assert_eq!(view.selected_id, "", "快照后悬挂选中 id 应被清除");
    assert_eq!(view.active_id, "", "快照后悬挂激活 id 应被清除");
    assert!(!store.is_source_missing("a"), "已删除条目的缺失标记应清除");
    assert!(
        !store.is_thumb_failed("C:/x/a.mp4"),
        "已删除条目的缩略图失败标记应清除"
    );
}

#[test]
fn full_snapshot_keeps_marks_for_remaining_entries() {
    let mut store = AppStore::default();
    store.apply_wallpapers(vec![
        entry("a", "C:/x/a.mp4", "Video"),
        entry("b", "C:/x/b.mp4", "Video"),
    ]);
    store.select(Some("a".to_string()));
    store.apply_event(&event("wallpaper-source-missing", json!({ "id": "a" })));
    store.apply_event(&event(
        "wallpaper-thumbnail-failed",
        json!({ "file_path": "C:/x/b.mp4" }),
    ));

    // 快照仍含 a、b：选中与标记应保留
    store.apply_wallpapers(vec![
        entry("a", "C:/x/a.mp4", "Video"),
        entry("b", "C:/x/b.mp4", "Video"),
    ]);
    assert_eq!(store.view().selected_id, "a");
    assert!(store.is_source_missing("a"));
    assert!(store.is_thumb_failed("C:/x/b.mp4"));
}

#[test]
fn wallpaper_removed_clears_thumb_failed_path_mark() {
    let mut store = AppStore::default();
    store.apply_wallpapers(vec![entry("a", "C:/x/a.mp4", "Video")]);
    store.apply_event(&event(
        "wallpaper-thumbnail-failed",
        json!({ "file_path": "C:/x/a.mp4" }),
    ));
    assert!(store.is_thumb_failed("C:/x/a.mp4"));
    store.apply_event(&event("wallpaper-removed", json!("a")));
    assert!(
        !store.is_thumb_failed("C:/x/a.mp4"),
        "条目删除后其缩略图失败标记不应残留"
    );
}

#[test]
fn wallpaper_updated_with_thumbnail_clears_thumb_failed_mark() {
    let mut store = AppStore::default();
    store.apply_wallpapers(vec![entry("a", "C:/x/a.mp4", "Video")]);
    store.apply_event(&event(
        "wallpaper-thumbnail-failed",
        json!({ "file_path": "C:/x/a.mp4" }),
    ));
    assert!(store.is_thumb_failed("C:/x/a.mp4"));

    // 缩略图回填成功（wallpaper-updated 携带非空 thumbnail）→ 应清除失败标记。
    // 否则 card_state 会在 thumbs::plan 之前命中 is_thumb_failed，把新缩略图遮蔽回类型图标。
    store.apply_event(&event(
        "wallpaper-updated",
        json!({
            "id": "a",
            "file_path": "C:/x/a.mp4",
            "wallpaper_type": "Video",
            "added_at": "1700000000",
            "thumbnail": "C:/t/thumb_a.jpg",
        }),
    ));
    assert_eq!(store.wallpapers()[0].thumbnail, "C:/t/thumb_a.jpg");
    assert!(
        !store.is_thumb_failed("C:/x/a.mp4"),
        "缩略图回填成功后应清除失败标记，避免遮蔽新缩略图"
    );

    // 空 thumbnail 的更新（如 fallback null/空回填）不应误清标记。
    store.apply_event(&event(
        "wallpaper-thumbnail-failed",
        json!({ "file_path": "C:/x/a.mp4" }),
    ));
    store.apply_event(&event(
        "wallpaper-updated",
        json!({
            "id": "a",
            "file_path": "C:/x/a.mp4",
            "wallpaper_type": "Video",
            "added_at": "1700000000",
        }),
    ));
    assert!(
        store.is_thumb_failed("C:/x/a.mp4"),
        "空 thumbnail 的更新不应清除失败标记"
    );
}

#[test]
fn wallpaper_updated_with_thumbnail_clears_source_missing_mark() {
    let mut store = AppStore::default();
    store.apply_wallpapers(vec![entry("a", "C:/x/a.mp4", "Video")]);
    store.apply_event(&event("wallpaper-source-missing", json!({ "id": "a" })));
    assert!(store.is_source_missing("a"), "应标记源文件缺失");

    // 源文件恢复并回填缩略图成功 → 缺失标记应清除。否则 `card_state` 会先命中
    // `is_source_missing`，把已恢复的卡片永久显示为"缺失"。
    store.apply_event(&event(
        "wallpaper-updated",
        json!({
            "id": "a",
            "file_path": "C:/x/a.mp4",
            "wallpaper_type": "Video",
            "added_at": "1700000000",
            "thumbnail": "C:/t/thumb_a.jpg",
        }),
    ));
    assert_eq!(store.wallpapers()[0].thumbnail, "C:/t/thumb_a.jpg");
    assert!(
        !store.is_source_missing("a"),
        "缩略图回填成功后应清除源文件缺失标记"
    );
}

// ── 维度④ 4.4：过滤 + 删除 + 重排 + 键盘焦点的交叉一致性 ─────────────────

#[test]
fn filter_remove_and_reorder_keep_filtered_sequence_consistent() {
    let mut store = AppStore::default();
    for (i, name) in ["beach", "city", "beach", "city", "beach"]
        .iter()
        .enumerate()
    {
        store.apply_event(&event(
            "wallpaper-added",
            sample_entry(&format!("id-{i}"), &format!("C:/w/{name}{i}.png")),
        ));
    }
    store.set_search_keyword("beach".to_string());
    assert_eq!(store.filtered_count(), 3);
    assert_eq!(store.filtered_indices(), vec![0, 2, 4]);

    // 删除一个命中项后，过滤序列随之收敛（不残留悬挂引用）
    store.apply_event(&event("wallpaper-removed", json!("id-2")));
    assert_eq!(store.filtered_count(), 2);
    assert_eq!(store.filtered_indices(), vec![0, 3]);
    assert_eq!(store.filtered_id_at(1).as_deref(), Some("id-4"));
    assert!(store.filtered_id_at(2).is_none(), "越界应返回 None");

    // 清除过滤后按全量重排，过滤序列仍与库一致
    store.set_search_keyword(String::new());
    assert!(store.reorder_local(&[
        "id-4".to_string(),
        "id-0".to_string(),
        "id-3".to_string(),
        "id-1".to_string(),
    ]));
    assert_eq!(store.all_ids(), vec!["id-4", "id-0", "id-3", "id-1"]);
    store.set_search_keyword("beach".to_string());
    assert_eq!(store.filtered_indices(), vec![0, 1]);

    // 键盘焦点索引在删除后失效：越界应被当作"无焦点"并可重新进入
    assert_eq!(
        keynav_move(Some(9), store.filtered_count()),
        Some(0),
        "越界焦点应回落到首项"
    );
}

/// 测试用薄封装：镜像 `keynav::move_focus` 的"越界即无焦点、正向落首项"语义。
fn keynav_move(current: Option<usize>, count: usize) -> Option<usize> {
    crate::keynav::move_focus(current, crate::keynav::FocusMove::Next, count, 5)
}
