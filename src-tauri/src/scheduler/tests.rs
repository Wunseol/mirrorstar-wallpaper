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
            &keys(&[layout::ALL_UNIT_KEY]),
            false
        ),
        vec![("m2".to_string(), layout::ALL_UNIT_KEY.to_string())]
    );
}

#[test]
fn migration_primary_change_within_per_monitor_does_not_overwrite() {
    // SD-11 根治：PerMonitor 单元按显示器 id 独立持有状态；主屏切换不做迁移，
    // 避免旧主屏状态覆盖新主屏单元（其渲染器仍显示自己的壁纸）。
    assert!(resolve_migrations(
        Arrangement::PerMonitor,
        Arrangement::PerMonitor,
        Some("m1"),
        &keys(&["m1", "m2"]),
        false
    )
    .is_empty());
}

#[test]
fn should_refill_after_current_deleted_matches_dr21_gates() {
    // SD-02：仅轮换启用 + 单元启用时自动补位；轮换关闭时保持手动控制。
    assert!(should_refill_after_current_deleted(true, true));
    assert!(!should_refill_after_current_deleted(false, true));
    assert!(!should_refill_after_current_deleted(true, false));
    assert!(!should_refill_after_current_deleted(false, false));
}

#[test]
fn reconcile_reports_only_scrubbed_live_units() {
    let (handle, _dir) = handle_with_two_wallpapers();
    let arrangement = Arrangement::PerMonitor;
    let displays = {
        let desktop = handle.desktop.lock().unwrap();
        desktop.enumerate_displays()
    };
    let Some(display) = displays.first() else {
        return; // 无显示器环境（极端 headless）跳过
    };
    let key = display.id.clone();
    {
        let mut play = handle.playback.lock().unwrap();
        play.units.clear();
        let unit = play.ensure_unit(key.clone());
        unit.current_wallpaper_id = Some("deleted-wallpaper".to_string());
        // 预置另一个从未设过壁纸的 live 单元（若存在第二屏）——不应进入补位列表。
    }
    let mut layout = LayoutPlane::default();
    let outcome = reconcile_and_align(&handle, arrangement, &mut layout);
    assert!(
        outcome.cleared_current_keys.contains(&key),
        "被删 current 的 live 单元应进入 cleared_current_keys"
    );
    assert!(outcome.changed);
    let play = handle.playback.lock().unwrap();
    assert_eq!(play.units[&key].current_wallpaper_id, None);
    if let Some(second) = displays.get(1) {
        assert!(
            !outcome.cleared_current_keys.contains(&second.id),
            "从未设置过壁纸的空单元不应被当作待补位单元"
        );
    }
}

#[test]
fn migration_same_primary_no_move() {
    assert!(resolve_migrations(
        Arrangement::PerMonitor,
        Arrangement::PerMonitor,
        Some("m1"),
        &keys(&["m1", "m2"]),
        false
    )
    .is_empty());
    assert!(resolve_migrations(
        Arrangement::PerMonitor,
        Arrangement::PerMonitor,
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

// ── SD-19：迁移同步 history + 采样器失效、scrub 清理 history ─────────────────

#[test]
fn sd19_migrate_unit_state_copies_history_and_invalidates_sampler() {
    let mut src = Unit {
        key: "m1".to_string(),
        current_wallpaper_id: Some("w2".to_string()),
        active_pool: Some("p1".to_string()),
        order_cursor: Some("w2".to_string()),
        bag_remaining: vec!["w3".to_string()],
        history: vec!["w0".to_string(), "w1".to_string()],
        enabled: false,
    };
    src.order_cursor = Some("w9".to_string());
    let mut dst = Unit {
        key: layout::ALL_UNIT_KEY.to_string(),
        current_wallpaper_id: None,
        active_pool: None,
        order_cursor: Some("stale".to_string()),
        bag_remaining: vec!["stale".to_string()],
        history: Vec::new(),
        enabled: true,
    };
    migrate_unit_state(&src, &mut dst);
    assert_eq!(dst.current_wallpaper_id.as_deref(), Some("w2"));
    assert_eq!(dst.active_pool.as_deref(), Some("p1"));
    assert!(!dst.enabled, "enabled 随单元迁移");
    assert_eq!(
        dst.history,
        vec!["w0".to_string(), "w1".to_string()],
        "SD-19：history 必须随单元迁移（排列切换后「上一张」仍可用）"
    );
    assert_eq!(
        dst.order_cursor.as_deref(),
        Some("w2"),
        "迁移后游标锚定到迁移后的 current"
    );
    assert!(
        dst.bag_remaining.is_empty(),
        "迁移后采样器应失效（洗牌袋清空，不沿用旧单元残留）"
    );
}

#[test]
fn sd19_scrub_filters_deleted_ids_from_history() {
    let mut unit = Unit {
        key: "all".to_string(),
        current_wallpaper_id: Some("alive".to_string()),
        active_pool: None,
        order_cursor: None,
        bag_remaining: Vec::new(),
        history: vec![
            "alive".to_string(),
            "gone".to_string(),
            "alive2".to_string(),
        ],
        enabled: true,
    };
    let live = |id: &str| id == "alive" || id == "alive2";
    assert!(scrub_unit_refs(&mut unit, live, |_| true));
    assert_eq!(
        unit.history,
        vec!["alive".to_string(), "alive2".to_string()],
        "SD-19：scrub 应过滤 history 中已删壁纸的悬空引用"
    );
    // 再跑一次无变化 → 返回 false（不产生无谓落盘）
    assert!(!scrub_unit_refs(&mut unit, live, |_| true));
}

// ── SD-21：prev 成功后重锚（上一张回 B 后下一张应回到 C）──────────────────

#[test]
fn sd21_prev_anchor_restarts_sequence_from_prev_target() {
    use mirrorstar_core::config::settings::Order;
    let mut state = PlaybackState::default();
    {
        let unit = state.ensure_unit("m0".to_string());
        unit.current_wallpaper_id = Some("C".to_string());
        unit.order_cursor = Some("C".to_string());
        unit.history = vec!["A".to_string(), "B".to_string()];
    }
    // prev 成功回到 B 后执行重锚（与 prev_wallpaper 成功后的调用一致）
    apply_manual_anchor(&mut state, "m0", "B", true);
    let unit = state.units["m0"].clone();
    assert_eq!(unit.order_cursor.as_deref(), Some("B"));
    assert!(unit.bag_remaining.is_empty());
    assert_eq!(
        unit.history,
        vec!["A".to_string(), "B".to_string()],
        "重锚不改动历史栈"
    );

    let candidates: Vec<PoolEntry> = ["A", "B", "C"]
        .iter()
        .map(|id| PoolEntry {
            id: (*id).to_string(),
            ty: WallpaperType::Image,
            path: format!("/{id}.jpg"),
        })
        .collect();
    let mut sampler = SamplerState {
        order_cursor: unit.order_cursor,
        bag_remaining: unit.bag_remaining,
    };
    let next = sample_next(Order::Sequential, &candidates, &mut sampler, Some("B"));
    assert_eq!(
        next.as_deref(),
        Some("C"),
        "SD-21：上一张回 B 后下一张应为 C（重锚前会错得 A）"
    );
}

// ── SD-20：唤醒通道缓冲不丢失 ──────────────────────────────────────────────

#[test]
fn sd20_wake_channel_buffers_notifications() {
    let (wake, mut rx) = SchedulerWake::new();
    // 主循环未消费前连续两次唤醒：均被缓冲保留（原 Notify::notify_waiters 会丢失）
    wake.notify_waiters();
    wake.notify_waiters();
    assert!(rx.try_recv().is_ok(), "第一条唤醒应保留在通道中");
    assert!(rx.try_recv().is_ok(), "第二条唤醒应保留在通道中");
    assert!(rx.try_recv().is_err(), "通道已空");
}

// ── SD-17：纯净模式内布局冻结（源码契约）─────────────────────────────────

#[test]
fn sd17_pure_mode_freezes_layout_rebuild_and_resumes_after_exit() {
    let source = include_str!("../scheduler.rs");
    let run_loop = source
        .find("async fn run_loop(")
        .expect("源码应含 run_loop 定义");
    let body = &source[run_loop..];
    // 循环顶部：布局同步（reconcile_and_align）被纯净模式门控包裹
    let top_gate = ["if !mirrorstar_core::pure_mode::", "is_active() {"].join("");
    assert!(
        body.contains(&top_gate),
        "run_loop 应含 {top_gate} 布局冻结门控（SD-17）"
    );
    // DisplayCheck 拓扑变化分支：纯净模式内只置 pending 并跳过 reconcile / rebuild
    let freeze_comment = ["SD-17：纯净模式内", "布局冻结"].join("");
    assert!(
        source.contains(&freeze_comment),
        "DisplayCheck 应含 {freeze_comment} 标记（SD-17）"
    );
    let pending_marker = ["pending_layout_rebuild", " = true;"].join("");
    let pending_consume = ["|| pending_layout_rebuild"].join("");
    assert!(
        source.contains(&pending_marker),
        "DisplayCheck 应置 {pending_marker}（SD-17）"
    );
    assert!(
        source.contains(&pending_consume),
        "layout_changed 判定应含 {pending_consume}（退出模式后强制补重建）"
    );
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
    let _ = reconcile_and_align(&handle, Arrangement::PerMonitor, &mut layout);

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
    let cm =
        Arc::new(ConfigManager::new_in_dir(dir.path().to_path_buf()).expect("配置管理器创建失败"));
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
            source_path: None,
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
    apply_manual_anchor(&mut state, "m0", "w5", true);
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
    apply_manual_anchor(&mut state, "m0", "w9", true);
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
fn sd40_manual_anchor_out_of_pool_keeps_cursor_and_clears_bag() {
    // 手动设池外壁纸：当前壁纸更新、洗牌袋清空，但顺序游标保持不动（DR-23）。
    let mut state = PlaybackState::default();
    {
        let unit = state.ensure_unit("m0".to_string());
        unit.current_wallpaper_id = Some("in_pool_cur".to_string());
        unit.order_cursor = Some("in_pool_cur".to_string());
        unit.bag_remaining = vec!["w1".to_string(), "w2".to_string()];
    }
    apply_manual_anchor(&mut state, "m0", "outside", false);
    let unit = &state.units["m0"];
    assert_eq!(unit.current_wallpaper_id.as_deref(), Some("outside"));
    assert_eq!(
        unit.order_cursor.as_deref(),
        Some("in_pool_cur"),
        "池外壁纸不得把游标锚到池外 id"
    );
    assert!(unit.bag_remaining.is_empty(), "洗牌袋仍应清空");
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
    let src = include_str!("../scheduler.rs");
    // rustfmt 会把长调用换行；先压缩空白再匹配参数序列，避免格式漂移误报。
    let flat: String = src.split_whitespace().collect::<Vec<_>>().join(" ");
    // prev 路径传 false
    assert!(
        flat.contains("self, plane, key, &t, /* record_history = */ false, app"),
        "prev 回退必须用 record_history=false（不把离开的壁纸再入栈，否则连续 prev 震荡）"
    );
    // 旋转类调用方传 true
    assert!(
        flat.contains("handle, layout, &key, &id, /* record_history = */ true, app"),
        "boot Restore 路径应记录历史（true）"
    );
    assert!(
        flat.contains("handle, layout, key, &target, /* record_history = */ true, app"),
        "轮换/手动 next 的 sample 路径应记录历史（true）"
    );
    // 入栈被 record_history 门控
    assert!(
        flat.contains("if record_history && u.current_wallpaper_id"),
        "入栈必须以 record_history 门控（否则 prev 也会入栈）"
    );
}

// ── 纯净壁纸模式轮换抑制契约（DR-9 Layer 2）────────────────────────────

/// DR-9 Layer 2：轮换排期处、到点前复核处、手动"下一张"分支、活跃池切换立即
/// 换图分支、手动"上一张"分支与空 current 补位（SD-02）六处门控均须含纯模式判断，
/// 使模式运行期间既不安排、也不触达任何会关闭 / 重建已置顶渲染器的换图路径。
#[test]
fn rotation_gates_check_pure_mode() {
    let source = include_str!("../scheduler.rs");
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

    // 数量契约：恰好八处纯模式判断（六处换图 / 补位门控：排期 / 到点复核 / 手动
    // 下一张 / 切池立即换图 / 手动上一张 SD-09 / 空 current 补位 SD-02；加 SD-17
    // 布局冻结：循环顶部冻结 + DisplayCheck 拓扑变化分支冻结）。
    let count = source.matches(&needle).count();
    assert_eq!(
        count, 8,
        "六处换图 / 补位门控 + 两处 SD-17 布局冻结均应含 {needle}，实际出现 {count} 次"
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

fn display_info(id: &str, w: u32, h: u32, x: i32, y: i32, primary: bool) -> DisplayInfo {
    DisplayInfo {
        id: id.to_string(),
        name: id.to_string(),
        width: w,
        height: h,
        x,
        y,
        is_primary: primary,
        dpi: 96,
    }
}

#[test]
fn sd26_prune_orphan_scaling_modes_keeps_live_and_all() {
    let mut modes = BTreeMap::new();
    modes.insert("all".to_string(), ScalingMode::Fill);
    modes.insert("d1".to_string(), ScalingMode::Fit);
    modes.insert("d_removed".to_string(), ScalingMode::Tile);
    let live = vec!["d1".to_string(), "d2".to_string()];
    assert!(
        prune_orphan_scaling_modes(&mut modes, &live),
        "存在孤儿键应返回发生变更"
    );
    assert!(modes.contains_key("all"), "all 兜底键应保留");
    assert!(modes.contains_key("d1"), "存活显示器键应保留");
    assert!(!modes.contains_key("d_removed"), "已消失显示器键应移除");
    // 无孤儿键时幂等返回 false
    assert!(!prune_orphan_scaling_modes(&mut modes, &live));
}

#[test]
fn display_topology_ignores_order_but_detects_id_and_geometry_changes() {
    // SD-10：拓扑快照纳入 id / 分辨率 / 位置 / DPI / 主屏标记，顺序无关。
    let base = display_topology_snapshot(&[
        display_info("d1", 1920, 1080, 0, 0, true),
        display_info("d2", 1920, 1080, 1920, 0, false),
    ]);
    let reordered = display_topology_snapshot(&[
        display_info("d2", 1920, 1080, 1920, 0, false),
        display_info("d1", 1920, 1080, 0, 0, true),
    ]);
    assert!(!display_topology_changed(&base, &reordered));

    // 仅分辨率变化（id 集合不变）→ 变化。
    let resized = display_topology_snapshot(&[
        display_info("d1", 2560, 1440, 0, 0, true),
        display_info("d2", 1920, 1080, 2560, 0, false),
    ]);
    assert!(display_topology_changed(&base, &resized));

    // 仅主屏标记 / 相对位置变化 → 变化。
    let moved = display_topology_snapshot(&[
        display_info("d1", 1920, 1080, 1920, 0, false),
        display_info("d2", 1920, 1080, 0, 0, true),
    ]);
    assert!(display_topology_changed(&base, &moved));

    // 仅 DPI 变化 → 变化。
    let mut dpi_changed = display_info("d1", 1920, 1080, 0, 0, true);
    dpi_changed.dpi = 144;
    assert!(display_topology_changed(
        &base,
        &display_topology_snapshot(&[dpi_changed, display_info("d2", 1920, 1080, 1920, 0, false)])
    ));

    // 新增 / 删除 / 换屏 → 变化。
    let extra = display_topology_snapshot(&[
        display_info("d1", 1920, 1080, 0, 0, true),
        display_info("d2", 1920, 1080, 1920, 0, false),
        display_info("d3", 1920, 1080, 3840, 0, false),
    ]);
    assert!(display_topology_changed(&base, &extra));
    let swapped = display_topology_snapshot(&[
        display_info("d1", 1920, 1080, 0, 0, true),
        display_info("d9", 1920, 1080, 1920, 0, false),
    ]);
    assert!(display_topology_changed(&base, &swapped));
    assert!(!display_topology_changed(&[], &[]));
}

#[test]
fn sd28_empty_display_snapshot_is_not_usable() {
    // SD-28：空枚举（EnumDisplayMonitors 瞬时失败）不得当作有效拓扑快照，
    // 检测分支据此跳过本轮（不进入"全部拔出"的关闭重建路径）。
    assert!(!display_snapshot_usable(&[]));
    assert!(display_snapshot_usable(&[display_info(
        "d1", 1920, 1080, 0, 0, true
    )]));
}

#[test]
fn layout_shape_signature_detects_primary_and_units_not_order() {
    // SD-11：主屏变化 / 单元分配变化必须被布局形状签名捕获。
    let mut layout = layout_with(Arrangement::PerMonitor, &["a", "b"], Some("a"));
    let sig = layout_shape_signature(&layout);
    assert_eq!(sig, layout_shape_signature(&layout.clone()));
    layout.primary = Some("b".to_string());
    assert_ne!(sig, layout_shape_signature(&layout));

    // 全局编排下 unit_displays 的显示器列表顺序变化不算布局变化。
    let mut span1 = layout_with(Arrangement::Span, &[], None);
    span1.unit_displays.insert(
        layout::ALL_UNIT_KEY.to_string(),
        vec!["a".into(), "b".into()],
    );
    let mut span2 = span1.clone();
    span2.unit_displays.insert(
        layout::ALL_UNIT_KEY.to_string(),
        vec!["b".into(), "a".into()],
    );
    assert_eq!(
        layout_shape_signature(&span1),
        layout_shape_signature(&span2)
    );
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
    fn set_position(&mut self, _x: i32, _y: i32, _w: i32, _h: i32) -> Result<(), MirrorStarError> {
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
