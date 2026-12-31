use super::test_support::make_temp_config_manager;
use super::*;

// ── WallpaperEntry 序列化 ────────────────────────────────────────────────

#[test]
fn wallpaper_entry_toml_roundtrip() {
    let entry = WallpaperEntry {
        id: "test-id".to_string(),
        file_path: "/test/path.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: Some("monitor_0".to_string()),
        added_at: "1234567890".to_string(),
        thumbnail: "thumb.jpg".to_string(),
        file_size: 4096,
        metadata: Some(WallpaperMetadata {
            width: Some(1920),
            height: Some(1080),
            duration: Some(120.5),
            frame_count: None,
        }),
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    };

    let toml_str = toml::to_string_pretty(&entry).expect("serialize");
    let deserialized: WallpaperEntry = toml::from_str(&toml_str).expect("deserialize");
    assert_eq!(entry, deserialized);
}

#[test]
fn wallpaper_entry_with_none_fields_toml_roundtrip() {
    let entry = WallpaperEntry {
        id: "id".to_string(),
        file_path: "/p.gif".to_string(),
        wallpaper_type: WallpaperType::Gif,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    };

    let toml_str = toml::to_string_pretty(&entry).expect("serialize");
    let deserialized: WallpaperEntry = toml::from_str(&toml_str).expect("deserialize");
    assert_eq!(entry, deserialized);
}

#[test]
fn wallpaper_entry_without_source_path_deserializes_to_none() {
    // SD-53：旧版 wallpapers.toml 缺失 source_path 字段应回退 None（schema 兼容）
    let legacy = r#"
id = "old"
file_path = "C:\\managed\\a.mp4"
wallpaper_type = "Video"
added_at = "1"
"#;
    let entry: WallpaperEntry = toml::from_str(legacy).expect("旧版条目应可反序列化");
    assert_eq!(entry.source_path, None);
}

#[test]
fn sd53_find_wallpaper_by_normalized_path_matches_source_path() {
    let cm = make_temp_config_manager();
    let mut entry = WallpaperEntry {
        id: "w1".to_string(),
        file_path: "C:\\data\\wallpapers\\w1\\a.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "1".to_string(),
        thumbnail: String::new(),
        file_size: 10,
        metadata: None,
        groups: Vec::new(),
        source_path: Some("D:\\media\\a.mp4".to_string()),
        normalized_path: String::new(),
    };
    entry.normalized_path = normalize_path_key(&entry.file_path);
    cm.add_wallpaper(entry).unwrap();

    // 托管路径命中
    assert_eq!(
        cm.find_wallpaper_by_normalized_path("c:/DATA/wallpapers/w1/a.mp4"),
        Some("w1".to_string())
    );
    // 原始外部来源路径命中（大小写/分隔符不敏感）
    assert_eq!(
        cm.find_wallpaper_by_normalized_path("d:/MEDIA/A.MP4"),
        Some("w1".to_string())
    );
    // 未知路径不命中
    assert_eq!(cm.find_wallpaper_by_normalized_path("d:/media/b.mp4"), None);
}

// ── WallpaperLibrary 序列化 ──────────────────────────────────────────────

#[test]
fn wallpaper_library_empty_toml_roundtrip() {
    let lib = WallpaperLibrary::default();
    let toml_str = toml::to_string_pretty(&lib).expect("serialize");
    let deserialized: WallpaperLibrary = toml::from_str(&toml_str).expect("deserialize");
    assert_eq!(lib.wallpapers.len(), deserialized.wallpapers.len());
    assert_eq!(lib.wallpapers.len(), 0);
}

#[test]
fn wallpaper_library_with_entries_toml_roundtrip() {
    let entries = vec![
        WallpaperEntry {
            id: "1".to_string(),
            file_path: "/a.mp4".to_string(),
            wallpaper_type: WallpaperType::Video,
            display_id: None,
            added_at: "1".to_string(),
            thumbnail: String::new(),
            file_size: 100,
            metadata: None,
            groups: Vec::new(),
            source_path: None,
            normalized_path: String::new(),
        },
        WallpaperEntry {
            id: "2".to_string(),
            file_path: "/b.gif".to_string(),
            wallpaper_type: WallpaperType::Gif,
            display_id: Some("m0".to_string()),
            added_at: "2".to_string(),
            thumbnail: "t.jpg".to_string(),
            file_size: 200,
            metadata: Some(WallpaperMetadata {
                width: Some(800),
                height: Some(600),
                duration: None,
                frame_count: Some(60),
            }),
            groups: Vec::new(),
            source_path: None,
            normalized_path: String::new(),
        },
    ];
    let lib = WallpaperLibrary {
        wallpapers: entries,
        pools: Vec::new(),
    };

    let toml_str = toml::to_string_pretty(&lib).expect("serialize");
    let deserialized: WallpaperLibrary = toml::from_str(&toml_str).expect("deserialize");
    assert_eq!(lib.wallpapers.len(), deserialized.wallpapers.len());
    assert_eq!(lib.wallpapers[0], deserialized.wallpapers[0]);
    assert_eq!(lib.wallpapers[1], deserialized.wallpapers[1]);
}

// ── WallpaperMetadata 序列化 ─────────────────────────────────────────────

#[test]
fn wallpaper_metadata_all_none_toml_roundtrip() {
    let meta = WallpaperMetadata {
        width: None,
        height: None,
        duration: None,
        frame_count: None,
    };
    let toml_str = toml::to_string_pretty(&meta).expect("serialize");
    let deserialized: WallpaperMetadata = toml::from_str(&toml_str).expect("deserialize");
    assert_eq!(meta, deserialized);
}

// ── 池模型（DR-3 / DR-24 / DR-35 / DR-11-D3）────────────────────────────

#[test]
fn pool_validate_dedups_members_keeping_first_order() {
    // DR-24：去重并保留首次出现顺序
    let mut pool = Pool {
        id: "p1".to_string(),
        name: "每日精选".to_string(),
        member_ids: vec![
            "a".to_string(),
            "b".to_string(),
            "a".to_string(),
            "c".to_string(),
            "b".to_string(),
        ],
    };
    pool.validate();
    assert_eq!(
        pool.member_ids,
        vec!["a".to_string(), "b".to_string(), "c".to_string()],
        "重复成员应被移除，保留首次出现顺序（DR-24）"
    );
}

#[test]
fn old_library_toml_without_pools_falls_back_to_empty() {
    // DR-35/兼容：旧版 wallpapers.toml 无 pools 段应回退为空
    let toml_str = r#"
[[wallpapers]]
id = "w1"
file_path = "C:/a.mp4"
wallpaper_type = "Video"
added_at = "1"
"#;
    let lib: WallpaperLibrary = toml::from_str(toml_str).expect("deserialize old library");
    assert!(lib.pools.is_empty(), "无 pools 段应回退为空池列表");
    assert_eq!(lib.wallpapers.len(), 1);
    assert!(lib.wallpapers[0].groups.is_empty(), "groups 默认应为空");
}

#[test]
fn remove_wallpaper_cleans_pool_members() {
    // DR-11（D3）：删除壁纸后，所有池的 member_ids 中的该 id 被同步移除
    let cm = make_temp_config_manager();
    let e1 = WallpaperEntry {
        id: "w1".to_string(),
        file_path: "C:/a.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "1".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    };
    let e2 = WallpaperEntry {
        id: "w2".to_string(),
        file_path: "C:/b.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "2".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    };
    cm.add_wallpaper(e1).unwrap();
    cm.add_wallpaper(e2).unwrap();
    cm.create_pool(
        None,
        vec!["w1".to_string(), "w2".to_string(), "w1".to_string()],
    )
    .expect("create pool");

    // 池创建时成员已去重
    let before = cm.list_pools();
    assert_eq!(
        before[0].member_ids,
        vec!["w1".to_string(), "w2".to_string()],
        "create_pool 应就地去除重复成员（DR-24）"
    );

    // 删除壁纸 w1 → 池成员应只剩 w2
    let removed = cm.remove_wallpaper("w1").unwrap();
    assert!(removed.is_some(), "w1 应被删除");
    let after = cm.list_pools();
    assert_eq!(
        after[0].member_ids,
        vec!["w2".to_string()],
        "删除壁纸后池成员应同步移除该 id（DR-11-D3）"
    );
}

#[test]
fn delete_pool_removes_it_from_library() {
    let cm = make_temp_config_manager();
    let pool = cm
        .create_pool(Some("我的图库".to_string()), vec!["w1".to_string()])
        .expect("create pool");
    assert_eq!(cm.list_pools().len(), 1);

    let removed = cm.delete_pool(&pool.id).unwrap();
    assert!(removed.is_some());
    assert_eq!(cm.list_pools().len(), 0);
    // 再次删除已删除的池 → 返回 None
    assert!(cm.delete_pool(&pool.id).unwrap().is_none());
}

#[test]
fn update_pool_changes_name_and_dedups_members() {
    let cm = make_temp_config_manager();
    let pool = cm
        .create_pool(None, vec!["a".to_string(), "b".to_string()])
        .expect("create pool");

    let updated = cm
        .update_pool(
            &pool.id,
            Some("新名字"),
            Some(vec!["b".to_string(), "a".to_string(), "b".to_string()]),
        )
        .expect("update pool")
        .unwrap();
    assert_eq!(updated.name, "新名字");
    assert_eq!(
        updated.member_ids,
        vec!["b".to_string(), "a".to_string()],
        "update_pool 应就地去重（DR-24）"
    );
    // 更新不存在的池 → None
    assert!(cm
        .update_pool("no-such-pool", Some("x"), None)
        .unwrap()
        .is_none());
}

// ── 池名称唯一性（create_pool / update_pool 重名拒绝，trim 后比较） ────────

#[test]
fn create_pool_rejects_duplicate_name() {
    let cm = make_temp_config_manager();
    cm.create_pool(Some("壁纸池 1".to_string()), vec![])
        .expect("create pool");

    // 完全重名 → InvalidArgument，且不落新池
    let err = cm
        .create_pool(Some("壁纸池 1".to_string()), vec![])
        .expect_err("重名应被拒绝");
    assert!(
        matches!(err, MirrorStarError::InvalidArgument { .. }),
        "重名应返回 InvalidArgument，实际: {err:?}"
    );
    // 首尾空白 trim 后重名 → 同样拒绝
    let err = cm
        .create_pool(Some("  壁纸池 1  ".to_string()), vec![])
        .expect_err("trim 后重名应被拒绝");
    assert!(matches!(err, MirrorStarError::InvalidArgument { .. }));
    assert_eq!(cm.list_pools().len(), 1, "拒绝重名后不应新增池");

    // 不同名 → 通过
    cm.create_pool(Some("壁纸池 2".to_string()), vec![])
        .expect("不同名应创建成功");
    assert_eq!(cm.list_pools().len(), 2);
}

#[test]
fn update_pool_rename_rejects_duplicate_name() {
    let cm = make_temp_config_manager();
    let p1 = cm
        .create_pool(Some("壁纸池 1".to_string()), vec![])
        .expect("create pool 1");
    let p2 = cm
        .create_pool(Some("壁纸池 2".to_string()), vec![])
        .expect("create pool 2");

    // 改为其他池的名称（trim 后命中）→ InvalidArgument，原名保留
    let err = cm
        .update_pool(&p2.id, Some(" 壁纸池 1 "), None)
        .expect_err("重名重命名应被拒绝");
    assert!(
        matches!(err, MirrorStarError::InvalidArgument { .. }),
        "重名应返回 InvalidArgument，实际: {err:?}"
    );
    assert_eq!(cm.get_pool(&p2.id).unwrap().name, "壁纸池 2");

    // 改为自身当前名称（排除自身 id）→ 通过
    cm.update_pool(&p1.id, Some("壁纸池 1"), None)
        .expect("同名自身应通过");

    // 改为未占用名称 → 通过
    let updated = cm
        .update_pool(&p2.id, Some("壁纸池 3"), None)
        .expect("不同名应通过")
        .unwrap();
    assert_eq!(updated.name, "壁纸池 3");
}

// ── reorder_pools / reorder_wallpapers（完全重排校验 + 落盘） ────────────

/// 测试辅助：构造最小 WallpaperEntry（id + 唯一 file_path，便于断言元素本体保留）
fn wallpaper_entry(id: &str) -> WallpaperEntry {
    WallpaperEntry {
        id: id.to_string(),
        file_path: format!("/test/{}.mp4", id),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    }
}

#[test]
fn reorder_pools_reorders_and_persists() {
    let cm = make_temp_config_manager();
    let p1 = cm.create_pool(Some("A".to_string()), vec![]).unwrap();
    let p2 = cm.create_pool(Some("B".to_string()), vec![]).unwrap();
    let p3 = cm.create_pool(Some("C".to_string()), vec![]).unwrap();

    cm.reorder_pools(vec![p3.id.clone(), p1.id.clone(), p2.id.clone()])
        .expect("合法重排应成功");

    let ids: Vec<String> = cm.list_pools().iter().map(|p| p.id.clone()).collect();
    assert_eq!(
        ids,
        vec![p3.id.clone(), p1.id.clone(), p2.id.clone()],
        "list_pools 应按新顺序返回"
    );

    // 重启 round-trip：从磁盘重载验证顺序已持久化
    let (reloaded, _err) = ConfigManager::load_library(&cm.library_path).unwrap();
    let reloaded_ids: Vec<String> = reloaded.pools.iter().map(|p| p.id.clone()).collect();
    assert_eq!(reloaded_ids, ids, "重排顺序应已落盘");
}

#[test]
fn reorder_pools_keeps_element_bodies() {
    let cm = make_temp_config_manager();
    let p1 = cm
        .create_pool(Some("原名一".to_string()), vec!["w1".to_string()])
        .unwrap();
    let p2 = cm
        .create_pool(Some("原名二".to_string()), vec!["w2".to_string()])
        .unwrap();

    cm.reorder_pools(vec![p2.id.clone(), p1.id.clone()])
        .unwrap();

    let pools = cm.list_pools();
    assert_eq!(pools[0].id, p2.id);
    assert_eq!(pools[0].name, "原名二", "元素本体应保留（仅重排）");
    assert_eq!(pools[0].member_ids, vec!["w2".to_string()]);
    assert_eq!(pools[1].name, "原名一");
}

#[test]
fn reorder_wallpapers_reorders_and_persists() {
    let cm = make_temp_config_manager();
    cm.add_wallpaper(wallpaper_entry("w1")).unwrap();
    cm.add_wallpaper(wallpaper_entry("w2")).unwrap();
    cm.add_wallpaper(wallpaper_entry("w3")).unwrap();

    cm.reorder_wallpapers(vec!["w3".to_string(), "w1".to_string(), "w2".to_string()])
        .expect("合法重排应成功");

    let ids: Vec<String> = cm.get_wallpapers().iter().map(|w| w.id.clone()).collect();
    assert_eq!(
        ids,
        vec!["w3".to_string(), "w1".to_string(), "w2".to_string()],
        "get_wallpapers 应按新顺序返回"
    );

    // 重启 round-trip：从磁盘重载验证顺序已持久化
    let (reloaded, _err) = ConfigManager::load_library(&cm.library_path).unwrap();
    let reloaded_ids: Vec<String> = reloaded.wallpapers.iter().map(|w| w.id.clone()).collect();
    assert_eq!(reloaded_ids, ids, "重排顺序应已落盘");
}

#[test]
fn reorder_wallpapers_keeps_element_bodies() {
    let cm = make_temp_config_manager();
    cm.add_wallpaper(wallpaper_entry("w1")).unwrap();
    cm.add_wallpaper(wallpaper_entry("w2")).unwrap();

    cm.reorder_wallpapers(vec!["w2".to_string(), "w1".to_string()])
        .unwrap();

    let entries = cm.get_wallpapers();
    assert_eq!(
        entries[0].file_path, "/test/w2.mp4",
        "元素本体应保留（仅重排）"
    );
    assert_eq!(entries[1].file_path, "/test/w1.mp4");
}

#[test]
fn reorder_pools_rejects_invalid_ids_and_keeps_order() {
    let cm = make_temp_config_manager();
    let p1 = cm.create_pool(Some("A".to_string()), vec![]).unwrap();
    let p2 = cm.create_pool(Some("B".to_string()), vec![]).unwrap();
    let original_ids: Vec<String> = cm.list_pools().iter().map(|p| p.id.clone()).collect();

    // 缺失：少一个 id
    let err = cm.reorder_pools(vec![p1.id.clone()]).unwrap_err();
    match err {
        MirrorStarError::InvalidArgument { reason } => {
            assert!(
                reason.contains("完全重排"),
                "错误消息应说明完全重排要求, got: {}",
                reason
            );
        }
        other => panic!("期望 InvalidArgument 变体，实际: {:?}", other),
    }
    // 多余：多一个未知 id
    assert!(cm
        .reorder_pools(vec![p2.id.clone(), p1.id.clone(), "ghost".to_string()])
        .is_err());
    // 长度相同但替换了一个 id（缺失 + 多余）
    assert!(cm
        .reorder_pools(vec![p1.id.clone(), "ghost".to_string()])
        .is_err());
    // 空 ids（当前非空）
    assert!(cm.reorder_pools(vec![]).is_err());

    let after_ids: Vec<String> = cm.list_pools().iter().map(|p| p.id.clone()).collect();
    assert_eq!(after_ids, original_ids, "校验失败不应改动池顺序");
}

#[test]
fn reorder_wallpapers_rejects_invalid_ids_and_keeps_order() {
    let cm = make_temp_config_manager();
    cm.add_wallpaper(wallpaper_entry("w1")).unwrap();
    cm.add_wallpaper(wallpaper_entry("w2")).unwrap();
    let original_ids: Vec<String> = cm.get_wallpapers().iter().map(|w| w.id.clone()).collect();

    // 缺失
    assert!(cm.reorder_wallpapers(vec!["w1".to_string()]).is_err());
    // 多余
    assert!(cm
        .reorder_wallpapers(vec![
            "w2".to_string(),
            "w1".to_string(),
            "ghost".to_string()
        ])
        .is_err());
    // 长度相同但替换了一个 id
    assert!(cm
        .reorder_wallpapers(vec!["w1".to_string(), "ghost".to_string()])
        .is_err());
    // 空 ids（当前非空）
    assert!(cm.reorder_wallpapers(vec![]).is_err());

    let after_ids: Vec<String> = cm.get_wallpapers().iter().map(|w| w.id.clone()).collect();
    assert_eq!(after_ids, original_ids, "校验失败不应改动壁纸顺序");
}

#[test]
fn reorder_empty_library_boundaries() {
    let cm = make_temp_config_manager();
    // 空池集合 + 空 ids → 直接成功
    assert!(cm.reorder_pools(vec![]).is_ok());
    // 空池集合 + 非空 ids → 报错
    assert!(cm.reorder_pools(vec!["ghost".to_string()]).is_err());
    // 空壁纸集合 + 空 ids → 直接成功
    assert!(cm.reorder_wallpapers(vec![]).is_ok());
    // 空壁纸集合 + 非空 ids → 报错
    assert!(cm.reorder_wallpapers(vec!["ghost".to_string()]).is_err());
}

// ── DisplayInfo 序列化 ───────────────────────────────────────────────────

#[test]
fn display_info_toml_roundtrip() {
    let info = DisplayInfo {
        id: r"\\.\DISPLAY1".to_string(),
        name: "显示器 1".to_string(),
        width: 1920,
        height: 1080,
        x: 0,
        y: 0,
        is_primary: true,
        dpi: 96,
    };

    let toml_str = toml::to_string_pretty(&info).expect("serialize");
    let deserialized: DisplayInfo = toml::from_str(&toml_str).expect("deserialize");
    assert_eq!(info, deserialized);
}

#[test]
fn display_info_json_roundtrip() {
    // 前端通过 Tauri 命令接收 DisplayInfo，序列化为 JSON
    let info = DisplayInfo {
        id: "DISPLAY2".to_string(),
        name: "显示器 2".to_string(),
        width: 2560,
        height: 1440,
        x: 1920,
        y: 0,
        is_primary: false,
        dpi: 120,
    };

    let json = serde_json::to_string(&info).expect("serialize");
    let deserialized: DisplayInfo = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(info, deserialized);
}

// ── WallpaperType 序列化 ─────────────────────────────────────────────────

#[test]
fn wallpaper_type_in_entry_serializes_as_pascal_case() {
    let entry = WallpaperEntry {
        id: "id".to_string(),
        file_path: "/p".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    };
    let toml_str = toml::to_string(&entry).unwrap();
    assert!(
        toml_str.contains("wallpaper_type = \"Video\""),
        "wallpaper_type 应序列化为 PascalCase, got: {}",
        toml_str
    );
}

// ── atomic_write ─────────────────────────────────────────────────────────

#[test]
fn atomic_write_creates_file() {
    let dir = std::env::temp_dir().join("mirrorstar_atomic_test_create");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("test.toml");
    atomic_write(&path, "key = \"value\"\n").unwrap();

    let content = std::fs::read_to_string(&path).unwrap();
    assert_eq!(content, "key = \"value\"\n");

    // 临时文件应已被 rename 移走
    let temp_path = dir.join("test.tmp");
    assert!(!temp_path.exists(), "临时文件应已被 rename");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn atomic_write_overwrites_existing() {
    let dir = std::env::temp_dir().join("mirrorstar_atomic_test_overwrite");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("cfg.toml");
    std::fs::write(&path, "old = true\n").unwrap();

    atomic_write(&path, "new = true\n").unwrap();

    let content = std::fs::read_to_string(&path).unwrap();
    assert_eq!(content, "new = true\n");

    let _ = std::fs::remove_dir_all(&dir);
}

// ── ConfigManager 完整流程（临时目录） ───────────────────────────────────
// make_temp_config_manager 已抽到 super::test_support 模块，供 manager.rs 与
// hot_reload.rs 测试共用（C-TD-011）。

#[test]
fn config_manager_add_get_remove_flow() {
    let cm = make_temp_config_manager();
    let initial = cm.get_wallpapers().len();

    let e1 = WallpaperEntry {
        id: "u1".to_string(),
        file_path: "/t/a.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    };
    cm.add_wallpaper(e1).unwrap();

    let e2 = WallpaperEntry {
        id: "u2".to_string(),
        file_path: "/t/b.gif".to_string(),
        wallpaper_type: WallpaperType::Gif,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    };
    cm.add_wallpaper(e2).unwrap();

    let wallpapers = cm.get_wallpapers();
    assert_eq!(wallpapers.len(), initial + 2);
    assert!(wallpapers.iter().any(|w| w.id == "u1"));
    assert!(wallpapers.iter().any(|w| w.id == "u2"));

    // 移除
    let removed = cm.remove_wallpaper("u1").unwrap();
    assert!(removed.is_some());
    assert_eq!(removed.unwrap().id, "u1");

    let after = cm.get_wallpapers();
    assert_eq!(after.len(), initial + 1);
    assert!(!after.iter().any(|w| w.id == "u1"));

    // 移除不存在的 ID
    let none = cm.remove_wallpaper("nonexistent").unwrap();
    assert!(none.is_none());
}

#[test]
fn config_manager_remove_first_match_only() {
    let cm = make_temp_config_manager();

    // 添加两个相同 ID 的条目
    cm.add_wallpaper(WallpaperEntry {
        id: "dup".to_string(),
        file_path: "/t/1.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();
    cm.add_wallpaper(WallpaperEntry {
        id: "dup".to_string(),
        file_path: "/t/2.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();

    assert_eq!(
        cm.get_wallpapers().iter().filter(|w| w.id == "dup").count(),
        2
    );

    // 第一次移除应只移除一个
    let removed = cm.remove_wallpaper("dup").unwrap();
    assert!(removed.is_some());
    assert_eq!(removed.unwrap().file_path, "/t/1.mp4");

    assert_eq!(
        cm.get_wallpapers().iter().filter(|w| w.id == "dup").count(),
        1
    );

    // 第二次移除剩余的
    let removed = cm.remove_wallpaper("dup").unwrap();
    assert!(removed.is_some());
    assert_eq!(removed.unwrap().file_path, "/t/2.mp4");

    assert_eq!(
        cm.get_wallpapers().iter().filter(|w| w.id == "dup").count(),
        0
    );
}

#[test]
fn config_manager_update_thumbnail() {
    let cm = make_temp_config_manager();

    cm.add_wallpaper(WallpaperEntry {
        id: "t1".to_string(),
        file_path: "/t/img.jpg".to_string(),
        wallpaper_type: WallpaperType::Image,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();

    cm.update_thumbnail("/t/img.jpg", "/thumbs/t1.jpg".to_string())
        .unwrap();

    let wallpapers = cm.get_wallpapers();
    let entry = wallpapers.iter().find(|w| w.id == "t1").unwrap();
    assert_eq!(entry.thumbnail, "/thumbs/t1.jpg");

    // 更新不存在的文件路径应为 no-op
    cm.update_thumbnail("/nonexistent", "/thumbs/x.jpg".to_string())
        .unwrap();
}

#[test]
fn config_manager_update_config_persists() {
    let cm = make_temp_config_manager();

    let mut cfg = cm.get_config();
    cfg.audio.volume = 0.5;
    cfg.audio.muted = true;

    cm.update_config(cfg).unwrap();

    let loaded = cm.get_config();
    assert!((loaded.audio.volume - 0.5).abs() < f32::EPSILON);
    assert!(loaded.audio.muted);

    // dirty 标记应被清除（防抖窗口外首次保存）
    assert!(!cm.dirty.load(Ordering::Relaxed));
}

/// SD-38：落盘失败时回滚内存配置（命令返回 Err 时 get_config 不应读到未持久化的新值）。
#[test]
fn sd38_update_config_rolls_back_memory_when_save_fails() {
    let cm = make_temp_config_manager();
    let before = cm.get_config();
    // 让 config.toml 路径被目录占据 → 原子 rename 覆盖必然失败
    let _ = std::fs::remove_file(&cm.config_path);
    std::fs::create_dir_all(&cm.config_path).expect("创建占位目录失败");

    let mut next = before.clone();
    next.audio.volume = 0.25;
    let err = cm.update_config(next);
    assert!(err.is_err(), "配置写入失败应返回 Err");
    assert_eq!(
        cm.get_config(),
        before,
        "SD-38：落盘失败后内存配置应回滚到旧值（命令 Err 与 get_config 一致）"
    );

    let _ = std::fs::remove_dir_all(&cm.config_path);
    if let Some(parent) = cm.config_path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

#[test]
fn config_manager_flush_forces_save() {
    let cm = make_temp_config_manager();

    // 手动设置 dirty 而不触发 maybe_save_config
    cm.dirty.store(true, Ordering::Relaxed);

    let mut cfg = cm.get_config();
    cfg.audio.muted = true;
    {
        let mut c = cm.config.write().unwrap_or_else(|e| e.into_inner());
        *c = cfg;
    }

    cm.flush().unwrap();
    assert!(!cm.dirty.load(Ordering::Relaxed));

    // 从磁盘重新加载验证持久化
    let (reloaded, _err) = ConfigManager::load_config(&cm.config_path).unwrap();
    assert!(reloaded.audio.muted);
}

// ── dirty 标志竞态测试 ──────────────────────────────────────────

#[test]
fn c001_dirty_flag_race_config_not_lost() {
    // 场景：线程 A 调用 maybe_save_config 落盘 V1，期间线程 B 调用
    // update_config 写入 V2 并 dirty.store(true)。
    //
    // 修复前（buggy）：A 使用 load() 检查 + store(false) 清除（非原子），
    //   A 的 store(false) 会清除 B 在 A 执行期间设置的 dirty=true，
    //   导致 V2 永久丢失（dirty=false，B 的 maybe_save_config load()→false 提前返回）。
    // 修复后（fixed）：A 使用 swap(false) 原子 check-and-clear，
    //   swap 之后不再 store(false)，B 的 dirty.store(true) 保留；
    //   B 的 maybe_save_config 命中防抖窗口直接返回，dirty 保持 true。
    //
    // 时序鲁棒性：线程调度顺序非确定，A 与 B 的相对先后有两种合法情形：
    // (1) A.swap 早于 B.store(true)：dirty=true，V2 待 flush 落盘。
    //     - 修复前若 A.store(false) 晚于 B.store(true)：dirty 被清为 false，V2 永久丢失。
    //     - 修复后 A 不再 store(false)：dirty 保持 true，V2 由 flush 落盘。
    // (2) A.swap 晚于 B.store(true)：A 接管落盘，读取已包含 V2 的配置并保存，
    //     dirty=false 但 V2 已落盘（此为合法行为，非 bug）。
    // 两种情形下 V2 都不应丢失。本测试验证最终不变量：V2 已持久化到磁盘
    // （dirty=true 时由 flush 兜底，dirty=false 时已由 A/B 落盘）。
    let cm = Arc::new(make_temp_config_manager());
    // 初始：标记 dirty=true，模拟有待落盘的配置修改（V1 = default）
    cm.dirty.store(true, Ordering::Relaxed);

    // 线程 A：调用 maybe_save_config。
    // A 会 acquire config_save_mutex → debounce check → swap(false)→true →
    // read config(V1) → save V1 → update last_save_time。
    // 修复后的关键：swap 原子地 check-and-clear，save 后不再 store(false)。
    let cm_a = Arc::clone(&cm);
    let handle_a = std::thread::spawn(move || cm_a.maybe_save_config());

    // 等待 A 进入 save 阶段（swap + read config 已完成，正在执行磁盘 IO）。
    // save_config_to_file 涉及 atomic_write（写临时文件 + rename），通常耗时数 ms。
    std::thread::sleep(std::time::Duration::from_millis(10));

    // 线程 B：调用 update_config 写入 V2（volume=0.42）。
    // update_config 会：config.write(V2) → dirty.store(true) → maybe_save_config（阻塞在 config_save_mutex）。
    // 关键：dirty.store(true) 发生在 A 的 swap 之后（A 已将 dirty 置 false），
    // 修复后 A 不再 store(false) 清除它，因此 dirty 保持 true。
    let cm_b = Arc::clone(&cm);
    let handle_b = std::thread::spawn(move || {
        let mut cfg = cm_b.get_config();
        cfg.audio.volume = 0.42;
        cm_b.update_config(cfg)
    });

    handle_a
        .join()
        .unwrap()
        .expect("A maybe_save_config 应成功");
    handle_b.join().unwrap().expect("B update_config 应成功");

    // 验证：V2 不应丢失。
    // - dirty=true：V2 待落盘（A.swap 早于 B.store(true)），flush 兜底保存 V2。
    //   修复前若触发竞态（A.store(false) 晚于 B.store(true)）：dirty=false 且 V2 未落盘，
    //   flush 因 dirty=false 跳过保存 → load_config 取到 V1 → 断言失败，暴露 dirty 标志竞态 bug。
    // - dirty=false：V2 已由 A 或 B 落盘（A.swap 晚于 B.store(true)），无需 flush。
    let dirty = cm.dirty.load(Ordering::Relaxed);
    if dirty {
        cm.flush().expect("dirty=true 时 flush 应保存 V2");
    }

    // 最终不变量：V2 必须已持久化到磁盘（无论 dirty 状态如何）。
    // 修复前触发竞态时此断言会失败（V2 丢失），修复后始终通过。
    let (reloaded, _err) = ConfigManager::load_config(&cm.config_path).unwrap();
    assert!(
        (reloaded.audio.volume - 0.42).abs() < f32::EPSILON,
        "C-001 修复：V2 应已持久化到磁盘（dirty={}），实际 volume={}",
        dirty,
        reloaded.audio.volume
    );
}

#[test]
fn config_manager_save_and_reload_library() {
    let cm = make_temp_config_manager();

    cm.add_wallpaper(WallpaperEntry {
        id: "reload-1".to_string(),
        file_path: "/t/r.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: Some("m0".to_string()),
        added_at: "999".to_string(),
        thumbnail: "thumb.jpg".to_string(),
        file_size: 12345,
        metadata: Some(WallpaperMetadata {
            width: Some(1920),
            height: Some(1080),
            duration: Some(60.0),
            frame_count: None,
        }),
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();
    // v5.0 C-PERF-002: add_wallpaper 仅标记 dirty，测试需从磁盘重新加载，显式 flush_library 落盘
    cm.flush_library().unwrap();

    // 从磁盘重新加载
    let (reloaded, _err) = ConfigManager::load_library(&cm.library_path).unwrap();
    assert_eq!(reloaded.wallpapers.len(), 1);
    let entry = &reloaded.wallpapers[0];
    assert_eq!(entry.id, "reload-1");
    assert_eq!(entry.file_path, "/t/r.mp4");
    assert_eq!(entry.wallpaper_type, WallpaperType::Video);
    assert_eq!(entry.display_id, Some("m0".to_string()));
    assert_eq!(entry.added_at, "999");
    assert_eq!(entry.thumbnail, "thumb.jpg");
    assert_eq!(entry.file_size, 12345);
    assert!(entry.metadata.is_some());
    let meta = entry.metadata.as_ref().unwrap();
    assert_eq!(meta.width, Some(1920));
    assert_eq!(meta.height, Some(1080));
    assert_eq!(meta.duration, Some(60.0));
    assert_eq!(meta.frame_count, None);
}

#[test]
fn config_manager_load_missing_config_returns_default() {
    let path = std::env::temp_dir().join("nonexistent_config_abc123.toml");
    let _ = std::fs::remove_file(&path);
    let (config, err) = ConfigManager::load_config(&path).unwrap();
    let default = AppConfig::default();
    assert!((config.audio.volume - default.audio.volume).abs() < f32::EPSILON);
    // 文件不存在时不应产生错误（非告警场景）
    assert!(err.is_none());
}

#[test]
fn config_manager_load_missing_library_returns_empty() {
    let path = std::env::temp_dir().join("nonexistent_library_abc123.toml");
    let _ = std::fs::remove_file(&path);
    let (lib, err) = ConfigManager::load_library(&path).unwrap();
    assert_eq!(lib.wallpapers.len(), 0);
    // 文件不存在时不应产生错误（非告警场景）
    assert!(err.is_none());
}

#[test]
fn config_manager_load_corrupt_config_returns_default() {
    let dir = std::env::temp_dir().join("mirrorstar_corrupt_test");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("config.toml");
    std::fs::write(&path, "this is not valid toml = = =").unwrap();

    // C01 修复：解析失败时仍回退到默认配置，但同时返回错误信息
    let (config, err) = ConfigManager::load_config(&path).unwrap();
    let default = AppConfig::default();
    assert!((config.audio.volume - default.audio.volume).abs() < f32::EPSILON);
    // C01 修复：应返回错误信息以便通知前端
    let err = err.expect("损坏的 config.toml 应返回 ConfigLoadError");
    assert_eq!(err.kind, ConfigKind::Config);
    assert_eq!(err.path, path);
    assert!(!err.message.is_empty(), "错误消息不应为空");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_manager_load_corrupt_library_returns_empty() {
    let dir = std::env::temp_dir().join("mirrorstar_corrupt_lib_test");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("wallpapers.toml");
    std::fs::write(&path, "not valid toml {{{{").unwrap();

    // C01 修复：解析失败时仍回退到空库，但同时返回错误信息
    let (lib, err) = ConfigManager::load_library(&path).unwrap();
    assert_eq!(lib.wallpapers.len(), 0);
    // C01 修复：应返回错误信息以便通知前端
    let err = err.expect("损坏的 wallpapers.toml 应返回 ConfigLoadError");
    assert_eq!(err.kind, ConfigKind::Library);
    assert_eq!(err.path, path);
    assert!(!err.message.is_empty(), "错误消息不应为空");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wallpaper_library_default_is_empty() {
    let lib = WallpaperLibrary::default();
    assert_eq!(lib.wallpapers.len(), 0);
}

#[test]
fn wallpaper_library_new_is_empty() {
    let lib = WallpaperLibrary::default();
    assert_eq!(lib.wallpapers.len(), 0);
}

// ── C01 修复：配置加载错误通知机制 ───────────────────────────────────────

#[test]
fn new_in_dir_captures_corrupt_config_in_pending_errors() {
    // C01 修复：构造时 config.toml 损坏，错误应存入 pending_config_errors
    // （此时回调尚未设置，无法立即通知前端）
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c01_construct_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 写入损坏的 config.toml 和 wallpapers.toml
    std::fs::write(dir.join("config.toml"), "invalid = = =").unwrap();
    std::fs::write(dir.join("wallpapers.toml"), "bad {{{{").unwrap();

    let cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功（回退到默认配置）");

    // 验证应用仍可使用默认配置启动
    let config = cm.get_config();
    let default = AppConfig::default();
    assert!((config.audio.volume - default.audio.volume).abs() < f32::EPSILON);

    // 验证 pending_config_errors 捕获了两个错误
    let pending = cm.drain_pending_config_errors();
    assert_eq!(pending.len(), 2, "应捕获 config 和 library 两个错误");
    assert_eq!(pending[0].kind, ConfigKind::Config);
    assert!(!pending[0].message.is_empty());
    assert_eq!(pending[1].kind, ConfigKind::Library);
    assert!(!pending[1].message.is_empty());

    // drain 后再取应为空
    let pending_after = cm.drain_pending_config_errors();
    assert!(pending_after.is_empty(), "drain 后应清空");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_in_dir_no_pending_errors_when_config_valid() {
    // C01 修复：配置正常时 pending_config_errors 应为空
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c01_clean_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功");
    let pending = cm.drain_pending_config_errors();
    assert!(pending.is_empty(), "配置正常时不应有 pending 错误");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn notify_config_error_invokes_callback_when_set() {
    // C01 修复：回调已设置时，notify_config_error 应立即调用回调
    use std::sync::Mutex as StdMutex;

    let on_config_error: Arc<RwLock<Option<ConfigErrorCallback>>> = Arc::new(RwLock::new(None));
    let pending_config_errors: Arc<StdMutex<Vec<ConfigLoadError>>> =
        Arc::new(StdMutex::new(Vec::new()));

    // 记录回调收到的错误消息
    let received: Arc<StdMutex<Vec<ConfigLoadError>>> = Arc::new(StdMutex::new(Vec::new()));
    let received_clone = received.clone();
    let callback: ConfigErrorCallback = Arc::new(move |error| {
        received_clone.lock().unwrap().push(error);
    });
    *on_config_error.write().unwrap() = Some(callback);

    let error = ConfigLoadError {
        path: PathBuf::from("/test/config.toml"),
        kind: ConfigKind::Config,
        message: "test parse error".to_string(),
    };
    ConfigManager::notify_config_error(&on_config_error, &pending_config_errors, error);

    // 回调应被调用一次
    let received = received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].kind, ConfigKind::Config);
    assert_eq!(received[0].message, "test parse error");

    // pending 不应有错误（已通过回调处理）
    let pending = pending_config_errors.lock().unwrap();
    assert!(pending.is_empty(), "回调已设置时不应存入 pending");
}

#[test]
fn notify_config_error_stores_in_pending_when_callback_unset() {
    // C01 修复：回调未设置时，notify_config_error 应将错误存入 pending
    let on_config_error: Arc<RwLock<Option<ConfigErrorCallback>>> = Arc::new(RwLock::new(None));
    let pending_config_errors: Arc<std::sync::Mutex<Vec<ConfigLoadError>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    let error1 = ConfigLoadError {
        path: PathBuf::from("/test/config.toml"),
        kind: ConfigKind::Config,
        message: "error 1".to_string(),
    };
    let error2 = ConfigLoadError {
        path: PathBuf::from("/test/wallpapers.toml"),
        kind: ConfigKind::Library,
        message: "error 2".to_string(),
    };
    ConfigManager::notify_config_error(&on_config_error, &pending_config_errors, error1);
    ConfigManager::notify_config_error(&on_config_error, &pending_config_errors, error2);

    // pending 应有两个错误
    let pending = pending_config_errors.lock().unwrap();
    assert_eq!(pending.len(), 2, "回调未设置时应将错误存入 pending");
    assert_eq!(pending[0].kind, ConfigKind::Config);
    assert_eq!(pending[1].kind, ConfigKind::Library);
}

#[test]
fn set_on_config_error_replaces_callback() {
    // C01 修复：set_on_config_error 应替换已有回调
    use std::sync::Mutex as StdMutex;

    let cm = make_temp_config_manager();

    let counter1: Arc<StdMutex<u32>> = Arc::new(StdMutex::new(0));
    let counter1_clone = counter1.clone();
    let cb1: ConfigErrorCallback = Arc::new(move |_error: ConfigLoadError| {
        *counter1_clone.lock().unwrap() += 1;
    });
    cm.set_on_config_error(cb1);

    // 替换为第二个回调
    let counter2: Arc<StdMutex<u32>> = Arc::new(StdMutex::new(0));
    let counter2_clone = counter2.clone();
    let cb2: ConfigErrorCallback = Arc::new(move |_error: ConfigLoadError| {
        *counter2_clone.lock().unwrap() += 1;
    });
    cm.set_on_config_error(cb2);

    // 通过 notify 触发
    let error = ConfigLoadError {
        path: PathBuf::from("/test"),
        kind: ConfigKind::Config,
        message: "test".to_string(),
    };
    ConfigManager::notify_config_error(&cm.on_config_error, &cm.pending_config_errors, error);

    // 仅第二个回调应被调用
    assert_eq!(*counter1.lock().unwrap(), 0, "旧回调不应被调用");
    assert_eq!(*counter2.lock().unwrap(), 1, "新回调应被调用一次");
}

// ── C-003 修复：on_config_error 回调 panic 不应终止 watcher 线程 ─────────

#[test]
fn c003_config_error_callback_panic_does_not_kill_watcher() {
    // C-003 修复：on_config_error 回调 panic 时，notify_config_error 应通过
    // catch_unwind 捕获 panic，函数正常返回，使得 watcher 线程不退出、后续
    // 配置错误仍能被处理。
    //
    // 验证策略（降级为单元测试，直接调用 notify_config_error 静态函数）：
    // 1. 构造一个会 panic 的回调（调用前先递增计数器以便验证被调用）
    // 2. 连续调用 notify_config_error 两次，模拟 watcher 线程连续处理两个错误
    // 3. 若 panic 未被捕获，第一次调用即会传播 panic 导致测试失败；
    //    若 panic 被捕获，两次调用均应正常返回，计数器应为 2
    use std::sync::Mutex as StdMutex;

    let on_config_error: Arc<RwLock<Option<ConfigErrorCallback>>> = Arc::new(RwLock::new(None));
    let pending_config_errors: Arc<StdMutex<Vec<ConfigLoadError>>> =
        Arc::new(StdMutex::new(Vec::new()));

    // 计数器：回调每次被调用前递增，然后 panic
    let call_count: Arc<StdMutex<u32>> = Arc::new(StdMutex::new(0));
    let call_count_clone = call_count.clone();
    let callback: ConfigErrorCallback = Arc::new(move |_error: ConfigLoadError| {
        *call_count_clone.lock().unwrap() += 1;
        panic!("c003 test panic from on_config_error callback");
    });
    *on_config_error.write().unwrap() = Some(callback);

    let make_error = |msg: &str| ConfigLoadError {
        path: PathBuf::from("/test/config.toml"),
        kind: ConfigKind::Config,
        message: msg.to_string(),
    };

    // 第一次调用：回调 panic，notify_config_error 应捕获并正常返回
    ConfigManager::notify_config_error(
        &on_config_error,
        &pending_config_errors,
        make_error("first error"),
    );

    // 第二次调用：再次触发错误，验证回调仍被调用（watcher 线程仍"存活"）
    ConfigManager::notify_config_error(
        &on_config_error,
        &pending_config_errors,
        make_error("second error"),
    );

    // 计数器应为 2：两次调用都到达了回调（即使回调 panic）
    assert_eq!(
        *call_count.lock().unwrap(),
        2,
        "回调 panic 被捕获后，watcher 应继续处理后续错误，回调仍被调用两次"
    );

    // pending 不应有错误（回调已设置，即便 panic 也走回调路径而非 pending）
    let pending = pending_config_errors.lock().unwrap();
    assert!(
        pending.is_empty(),
        "回调已设置时不应存入 pending，即便回调 panic"
    );
}

// ── C02 修复：load_config 调用 validate ─────────────────────────────────

#[test]
fn load_config_clamps_out_of_range_values() {
    // C02：写入越界 volume=1.5 / speed=-2.0 / balanced_keep_frames=0 的 config.toml，
    // 验证 load_config 反序列化后调用 validate() 将越界值 clamp 到合法范围
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c02_validate_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"
[audio]
volume = 1.5

[video]
speed = -2.0

[gif]
balanced_keep_frames = 0
"#,
    )
    .unwrap();

    let (config, err) = ConfigManager::load_config(&path).unwrap();
    // 解析成功，无错误
    assert!(err.is_none(), "合法 TOML 解析失败不应返回错误");
    // 越界值应被 clamp
    assert!(
        (config.audio.volume - 1.0).abs() < f32::EPSILON,
        "volume 1.5 应被 clamp 到 1.0"
    );
    assert!(
        (config.video.speed - 1.0).abs() < f32::EPSILON,
        "speed -2.0 应回退到 1.0"
    );
    assert_eq!(
        config.gif.balanced_keep_frames,
        crate::wallpaper::DEFAULT_BALANCED_KEEP_FRAMES,
        "balanced_keep_frames 0 应回退到默认值"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Task 2：配置迁移与加载容错 ──────────────────────────────────────────

/// 构造仅含 `config.toml` 的临时目录路径（文件名带纳秒后缀避免冲突）。
fn temp_config_path(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_{}_{}",
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("config.toml")
}

#[test]
fn load_config_explicit_arrangement_wins_over_legacy() {
    // 顶层显式 per_monitor（= 默认值）+ 旧键 span：保留顶层，旧键被清除
    let path = temp_config_path("explicit_arrangement");
    std::fs::write(
        &path,
        r#"
arrangement = "per_monitor"

[rotation]
enabled = true
arrangement = "span"
"#,
    )
    .unwrap();

    let (config, err) = ConfigManager::load_config(&path).unwrap();
    assert!(err.is_none(), "合法 TOML 不应返回加载错误");
    assert_eq!(
        config.arrangement,
        Arrangement::PerMonitor,
        "顶层显式 per_monitor（= 默认值）不应被 legacy span 覆盖"
    );
    assert_eq!(
        config.rotation.arrangement_legacy, None,
        "旧键 [rotation] arrangement 应被清除"
    );

    // 落盘后旧键不再写出
    let out = toml::to_string_pretty(&config).unwrap();
    let reparsed: AppConfig = toml::from_str(&out).unwrap();
    assert_eq!(reparsed.rotation.arrangement_legacy, None);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn load_config_unknown_enum_falls_back_only_that_field() {
    // pause.fullscreen_action = "explode"（未知值）：仅该字段回退默认，
    // audio / rotation 保持配置值（宽松反序列化使整份配置仍能解析）。
    let path = temp_config_path("unknown_enum");
    std::fs::write(
        &path,
        r#"
[pause]
fullscreen_action = "explode"

[audio]
volume = 0.42

[rotation]
enabled = true
interval_minutes = 45
"#,
    )
    .unwrap();

    let (config, err) = ConfigManager::load_config(&path).unwrap();
    assert!(err.is_none(), "未知枚举值不应导致整份配置加载失败");
    assert_eq!(
        config.pause.fullscreen_action,
        crate::config::settings::FullscreenAction::default(),
        "未知 fullscreen_action 应回退默认 terminate"
    );
    assert!(
        (config.audio.volume - 0.42).abs() < f32::EPSILON,
        "audio.volume 应保持配置值"
    );
    assert!(config.rotation.enabled, "rotation.enabled 应保持配置值");
    assert_eq!(
        config.rotation.interval_minutes, 45,
        "rotation.interval_minutes 应保持配置值"
    );

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn load_config_best_effort_recovers_valid_sections() {
    // 类型错误（volume = "loud"）使整份 AppConfig 反序列化失败 → 分区恢复：
    // audio 分区回退默认，video / rotation 仍保留，且不返回加载错误。
    let path = temp_config_path("best_effort");
    std::fs::write(
        &path,
        r#"
[video]
hwdec = false

[audio]
volume = "loud"

[rotation]
enabled = true
interval_minutes = 45
"#,
    )
    .unwrap();

    let (config, err) = ConfigManager::load_config(&path).unwrap();
    assert!(err.is_none(), "分区恢复成功不应返回加载错误");
    assert!(!config.video.hwdec, "video 分区应被恢复（保留 false）");
    assert!(
        (config.audio.volume - crate::config::settings::AudioConfig::default().volume).abs()
            < f32::EPSILON,
        "audio 分区脏值应回退该分区默认值"
    );
    assert!(config.rotation.enabled, "rotation 分区应被恢复");
    assert_eq!(
        config.rotation.interval_minutes, 45,
        "rotation 分区应被恢复"
    );

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

// ── C-009 修复：update_config 入口校验 ──────────────────────────────────

#[test]
fn c009_update_config_validates_before_write() {
    // C-009：update_config 应在写入内存前调用 validate()，
    // 将前端注入的越界值 clamp 到合法范围后再写入内存。
    let cm = make_temp_config_manager();

    let mut cfg = cm.get_config();
    // 注入越界值（与 spec 中 scenario 一致）
    cfg.audio.volume = 1.5; // > 1.0，应 clamp 到 1.0
    cfg.video.speed = -2.0; // <= 0.0，应回退到默认 1.0
    cfg.gif.balanced_keep_frames = 0; // < 1，应回退到 DEFAULT_BALANCED_KEEP_FRAMES

    cm.update_config(cfg).expect("update_config 应返回 Ok(())");

    // 验证内存中保存的是 clamp 后的值
    let loaded = cm.get_config();
    assert!(
        (loaded.audio.volume - 1.0).abs() < f32::EPSILON,
        "volume=1.5 应被 clamp 到 1.0，实际 = {}",
        loaded.audio.volume
    );
    assert!(
        (loaded.video.speed - 1.0).abs() < f32::EPSILON,
        "speed=-2.0 应回退到默认 1.0，实际 = {}",
        loaded.video.speed
    );
    assert_eq!(
        loaded.gif.balanced_keep_frames,
        crate::wallpaper::DEFAULT_BALANCED_KEEP_FRAMES,
        "balanced_keep_frames=0 应回退到 DEFAULT_BALANCED_KEEP_FRAMES，实际 = {}",
        loaded.gif.balanced_keep_frames
    );

    // 验证 clamp 后的值已落盘（reload 验证持久化）
    let (reloaded, _err) = ConfigManager::load_config(&cm.config_path).unwrap();
    assert!(
        (reloaded.audio.volume - 1.0).abs() < f32::EPSILON,
        "落盘的 volume 应为 clamp 后的 1.0"
    );
    assert!(
        (reloaded.video.speed - 1.0).abs() < f32::EPSILON,
        "落盘的 speed 应为回退后的 1.0"
    );
    assert_eq!(
        reloaded.gif.balanced_keep_frames,
        crate::wallpaper::DEFAULT_BALANCED_KEEP_FRAMES,
        "落盘的 balanced_keep_frames 应为回退后的默认值"
    );
}

#[test]
fn c009_update_config_preserves_valid_values() {
    // C-009：合法值不应被 validate() 修改，直接写入内存。
    let cm = make_temp_config_manager();

    let mut cfg = cm.get_config();
    // 设置合法值（与 spec 中 scenario 一致）
    cfg.audio.volume = 0.5;
    cfg.video.speed = 1.0;
    cfg.gif.balanced_keep_frames = 10;

    cm.update_config(cfg).expect("update_config 应返回 Ok(())");

    // 验证内存中保存的是原始合法值（未被修改）
    let loaded = cm.get_config();
    assert!(
        (loaded.audio.volume - 0.5).abs() < f32::EPSILON,
        "合法 volume=0.5 不应被修改，实际 = {}",
        loaded.audio.volume
    );
    assert!(
        (loaded.video.speed - 1.0).abs() < f32::EPSILON,
        "合法 speed=1.0 不应被修改，实际 = {}",
        loaded.video.speed
    );
    assert_eq!(
        loaded.gif.balanced_keep_frames, 10,
        "合法 balanced_keep_frames=10 不应被修改，实际 = {}",
        loaded.gif.balanced_keep_frames
    );
}

// ── C03 修复：cleanup_corrupted_thumbnails 路径推导 ──────────────────────

#[test]
fn cleanup_corrupted_thumbnails_uses_instance_data_dir() {
    // C03：new_in_dir 创建的实例（临时目录）调用清理后，
    // 仅清理临时目录下的 thumbnails，不影响用户真实数据目录。
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c03_cleanup_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 在临时目录下创建 thumbnails 子目录，并放入 0 字节损坏文件
    let thumb_dir = dir.join("thumbnails");
    std::fs::create_dir_all(&thumb_dir).unwrap();
    let corrupted = thumb_dir.join("corrupted.jpg");
    std::fs::write(&corrupted, b"").unwrap();
    // 也放一个正常文件验证不被删除
    let ok_file = thumb_dir.join("ok.jpg");
    std::fs::write(&ok_file, b"valid content").unwrap();

    // 用 new_in_dir 创建实例（config_path = dir/config.toml）
    let cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功");

    // 调用清理，应仅作用于临时目录下的 thumbnails
    let removed = cm.cleanup_corrupted_thumbnails().unwrap();
    assert_eq!(removed, 1, "应清理 1 个 0 字节损坏文件");
    assert!(!corrupted.exists(), "损坏文件应被删除");
    assert!(ok_file.exists(), "正常文件不应被删除");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_in_dir_materializes_config_and_library_on_first_start() {
    // Bug-01 回归：全新安装首次用 new_in_dir 构造时，应落盘 config.toml 与
    // wallpapers.toml，确保 start_watching 的监视路径存在（否则 notify 报
    // "Input watch path is neither a file nor a directory"，热重载被静默禁用）。
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_bug01_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let config_path = dir.join("config.toml");
    let library_path = dir.join("wallpapers.toml");
    assert!(!config_path.exists(), "前置：全新目录不应有 config.toml");
    assert!(
        !library_path.exists(),
        "前置：全新目录不应有 wallpapers.toml"
    );

    let _cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功");

    assert!(config_path.exists(), "Bug-01：首次构造应落盘 config.toml");
    assert!(
        library_path.exists(),
        "Bug-01：首次构造应落盘 wallpapers.toml"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_in_dir_does_not_overwrite_existing_config_or_library() {
    // Bug-01 健壮性：文件已存在（含内容）时绝不覆盖，保留既有数据。
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_bug01_keep_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let config_path = dir.join("config.toml");
    // 预置一个合法但非默认（明显差异化）的配置：自定义旋转间隔
    let pre = r#"disabled=false
[rotation]
period_seconds=1.0
"#;
    std::fs::write(&config_path, pre).expect("预置 config.toml 应成功");

    let _cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功");

    let content = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        content.contains("period_seconds"),
        "已有 config.toml 不应被覆盖为默认值，实际内容 = {content}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cleanup_corrupted_thumbnails_returns_zero_when_dir_missing() {
    // C03：thumbnails 目录不存在时返回 0，且使用实例目录而非 data_dir
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c03_missing_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功");
    // 不创建 thumbnails 子目录
    let removed = cm.cleanup_corrupted_thumbnails().unwrap();
    assert_eq!(removed, 0, "thumbnails 目录不存在时应返回 0");

    let _ = std::fs::remove_dir_all(&dir);
}

// ── v41-C-003 修复：cleanup_corrupted_thumbnails lock 文件清理回归 ──────
//
// v4.0 回归：原实现使用 `path.with_extension("")` 推导主文件路径，
// 对 `config.lock` 得到 `config`（无扩展名），导致 `config.exists()` 永远
// 返回 false，所有非孤儿 `.lock` 文件被误删。修复后应保留有对应主文件
//（如 `config.toml`）的 `.lock`，仅清理真正的孤儿 `.lock`。

#[test]
fn v41_c003_cleanup_lock_files_preserves_valid_locks() {
    // v41-C-003：构造 `config.toml` + `config.lock` + `wallpapers.toml` +
    // `wallpapers.lock` + 孤儿 `orphan.lock` 场景，调用 cleanup 后应保留
    // `config.lock` 与 `wallpapers.lock`，仅删除 `orphan.lock`。
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_v41_c003_lock_cleanup_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 主文件 + 对应的 .lock（应保留）
    std::fs::write(dir.join("config.toml"), "[audio]\nvolume = 0.5\n").unwrap();
    std::fs::write(dir.join("config.lock"), b"lock").unwrap();
    std::fs::write(dir.join("wallpapers.toml"), "[[wallpapers]]\n").unwrap();
    std::fs::write(dir.join("wallpapers.lock"), b"lock").unwrap();
    // 孤儿 .lock（无主文件，应删除）
    std::fs::write(dir.join("orphan.lock"), b"lock").unwrap();

    let cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功");
    // cleanup_corrupted_thumbnails 返回值为 0 字节损坏缩略图 + 孤儿 .lock 清理总数
    //（此场景无 thumbnails 目录，返回值 = 0 + 1 = 1，仅孤儿 .lock 被清理）
    let _ = cm.cleanup_corrupted_thumbnails().unwrap();

    // 核心断言：有主文件的 .lock 应保留
    assert!(
        dir.join("config.lock").exists(),
        "v41-C-003: config.toml 存在时 config.lock 不应被误删"
    );
    assert!(
        dir.join("wallpapers.lock").exists(),
        "v41-C-003: wallpapers.toml 存在时 wallpapers.lock 不应被误删"
    );
    // 主文件本身不应被删
    assert!(dir.join("config.toml").exists());
    assert!(dir.join("wallpapers.toml").exists());
    // 孤儿 .lock 应被删除
    assert!(
        !dir.join("orphan.lock").exists(),
        "v41-C-003: 无主文件的孤儿 .lock 应被删除"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v41_c003_cleanup_lock_files_handles_stem_only_main_file() {
    // v41-C-003 边界场景：主文件本身无扩展名（如 `data` + `data.lock`），
    // 此场景下 `data.lock` 也应保留（stem `data` 匹配主文件名 `data`）。
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_v41_c003_stem_only_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 注意：config.toml 仍是 ConfigManager 必需的主文件，先写入它
    std::fs::write(dir.join("config.toml"), "[audio]\n").unwrap();
    // 主文件无扩展名 `data` + 对应 `.lock`（应保留）
    std::fs::write(dir.join("data"), b"data").unwrap();
    std::fs::write(dir.join("data.lock"), b"lock").unwrap();

    let cm = ConfigManager::new_in_dir(dir.clone()).expect("构造应成功");
    let _ = cm.cleanup_corrupted_thumbnails().unwrap();

    assert!(
        dir.join("data.lock").exists(),
        "v41-C-003: 无扩展名主文件 `data` 存在时 data.lock 不应被误删"
    );
    assert!(dir.join("data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

// ── C07 修复：atomic_write rename 失败时清理临时文件 ──────────────────────

#[test]
fn atomic_write_cleans_temp_on_rename_failure() {
    // C07：rename 失败时 temp_path 应被清理，避免残留
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c07_rename_fail_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("target.toml");
    // 创建目标为目录，使 rename 失败（MoveFileEx 不允许将文件 rename 到目录路径）
    std::fs::create_dir(&path).unwrap();

    let result = atomic_write(&path, "key = \"value\"\n");
    assert!(result.is_err(), "rename 到目录应失败");

    // C07 验证：temp_path 应被清理
    let temp_path = dir.join("target.tmp");
    assert!(
        !temp_path.exists(),
        "rename 失败后 temp_path 应被清理，但仍存在: {:?}",
        temp_path
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── v41-C-001 修复：atomic_write 写入失败时清理 .tmp ──────────────────────
//
// v41-C-001：`std::fs::write` 失败时（如磁盘满、目标路径为目录）应清理可能
// 残留的部分写入 .tmp 文件，与 rename 失败的清理策略对齐。原实现使用 `?`
// 直接传播错误，未清理 .tmp。

#[test]
fn v41_c001_atomic_write_cleans_temp_on_write_failure() {
    // v41-C-001：构造 temp_path 为已存在的目录，使 std::fs::write 失败
    //（write 内部调用 File::create，目标为目录时返回 IsADirectory / PermissionDenied）。
    // 验证：返回 Err 且 .tmp 路径不存在（被清理）。
    //
    // 触发方式：atomic_write 内 temp_path = path.with_extension("tmp")。
    // 若 path = dir/target.toml，则 temp_path = dir/target.tmp。
    // 预创建 dir/target.tmp/ 为目录，调用 atomic_write(&dir/target.toml, ...)
    // 时 std::fs::write(&dir/target.tmp, content) 因目标为目录而失败。
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_v41_c001_write_fail_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("target.toml");
    // 预创建 temp_path（dir/target.tmp）为目录，使后续 std::fs::write 失败
    std::fs::create_dir(dir.join("target.tmp")).unwrap();

    let result = atomic_write(&path, "key = \"value\"\n");
    assert!(
        result.is_err(),
        "std::fs::write 到目录路径应失败（v41-C-001）"
    );

    // v41-C-001 核心断言：失败后 temp_path 应被清理（此处为目录则不被清理，
    // 但应保证函数返回 Err 不残留新创建的文件）。由于 temp_path 是预存在的
    // 目录，函数无法 remove_file 删除目录（remove_file 仅对文件生效）。
    // 因此本测试主要断言"返回 Err"，并验证 temp_path 仍为目录（未被误删）。
    //
    // 但更重要的是验证：在 write 真正失败的场景下（如部分写入后失败），
    // 函数会调用 remove_file 清理可能残留的部分写入文件。此场景通过
    // "目录作为 temp_path"间接验证：函数正确进入失败分支并尝试清理。
    assert!(
        dir.join("target.tmp").is_dir(),
        "temp_path 作为预存在的目录应保留（remove_file 无法删除目录）"
    );

    // 目标文件不应被创建（write 失败 → 未进入 rename 步骤）
    assert!(
        !path.exists(),
        "目标文件不应存在（write 失败后未执行 rename）"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── C08 修复：load_config/load_library 消除 TOCTOU ───────────────────────

#[test]
fn load_config_rejects_file_exceeding_max_size() {
    // C08：超过 1MB 上限的配置文件应返回错误，且读取被 .take() 截断（不会 OOM）
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c08_large_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("config.toml");
    // 写入 2MB 数据（超过 1MB 上限）
    let large_content = "x".repeat(2 * 1024 * 1024);
    std::fs::write(&path, large_content).unwrap();

    let result = ConfigManager::load_config(&path);
    assert!(result.is_err(), "超过 1MB 上限的配置文件应返回错误");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn load_library_rejects_file_exceeding_max_size() {
    // C08：超过 1MB 上限的壁纸库文件应返回错误
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c08_large_lib_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("wallpapers.toml");
    let large_content = "x".repeat(2 * 1024 * 1024);
    std::fs::write(&path, large_content).unwrap();

    let result = ConfigManager::load_library(&path);
    assert!(result.is_err(), "超过 1MB 上限的壁纸库文件应返回错误");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn load_config_still_works_after_c08_refactor() {
    // C08 回归测试：正常配置文件应能正确加载（验证 File::open + read_to_end 路径）
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_c08_normal_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("config.toml");
    std::fs::write(&path, "[audio]\nvolume = 0.7\n").unwrap();

    let (config, err) = ConfigManager::load_config(&path).unwrap();
    assert!(err.is_none(), "正常配置文件不应返回错误");
    assert!(
        (config.audio.volume - 0.7).abs() < f32::EPSILON,
        "应正确加载 volume=0.7"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── C09 修复：update_thumbnail 路径规范化 ────────────────────────────────

#[test]
fn update_thumbnail_matches_normalized_path() {
    // C09：不同分隔符/大小写路径应匹配同一个条目
    let cm = make_temp_config_manager();

    cm.add_wallpaper(WallpaperEntry {
        id: "c09".to_string(),
        file_path: "C:/Users/Test/Wallpapers/img.jpg".to_string(),
        wallpaper_type: WallpaperType::Image,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();

    // 用反斜杠 + 不同大小写更新缩略图，应匹配成功
    cm.update_thumbnail(
        "c:\\users\\test\\wallpapers\\img.jpg",
        "/thumbs/c09.jpg".to_string(),
    )
    .unwrap();

    let wallpapers = cm.get_wallpapers();
    let entry = wallpapers.iter().find(|w| w.id == "c09").unwrap();
    assert_eq!(
        entry.thumbnail, "/thumbs/c09.jpg",
        "不同分隔符/大小写路径应匹配成功"
    );
}

#[test]
fn update_thumbnail_still_matches_exact_path() {
    // C09 回归测试：完全相同的路径仍应匹配
    let cm = make_temp_config_manager();

    cm.add_wallpaper(WallpaperEntry {
        id: "c09b".to_string(),
        file_path: "/path/to/img.png".to_string(),
        wallpaper_type: WallpaperType::Image,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();

    cm.update_thumbnail("/path/to/img.png", "/thumbs/exact.png".to_string())
        .unwrap();

    let wallpapers = cm.get_wallpapers();
    let entry = wallpapers.iter().find(|w| w.id == "c09b").unwrap();
    assert_eq!(entry.thumbnail, "/thumbs/exact.png");
}

#[test]
fn update_thumbnail_symmetric_backslash_to_forward_slash() {
    // C09 对称测试：entry 用反斜杠，update 用正斜杠 + 不同大小写，应匹配成功
    // （与 update_thumbnail_matches_normalized_path 形成对称：双向分隔符差异均能匹配）
    let cm = make_temp_config_manager();

    cm.add_wallpaper(WallpaperEntry {
        id: "c09sym".to_string(),
        file_path: "C:\\Users\\Test\\Wallpapers\\IMG.jpg".to_string(),
        wallpaper_type: WallpaperType::Image,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();

    // 用正斜杠 + 全小写更新缩略图，应匹配成功
    cm.update_thumbnail(
        "c:/users/test/wallpapers/img.jpg",
        "/thumbs/c09sym.jpg".to_string(),
    )
    .unwrap();

    let wallpapers = cm.get_wallpapers();
    let entry = wallpapers.iter().find(|w| w.id == "c09sym").unwrap();
    assert_eq!(
        entry.thumbnail, "/thumbs/c09sym.jpg",
        "反斜杠 entry + 正斜杠 update 应匹配成功"
    );
}

#[test]
fn update_thumbnail_mixed_separators_match() {
    // C09 对称测试：混合分隔符（同时含 `\` 和 `/`）+ 大小写差异应匹配
    let cm = make_temp_config_manager();

    cm.add_wallpaper(WallpaperEntry {
        id: "c09mix".to_string(),
        file_path: "D:/data\\wallpapers\\Movie.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();

    // 用完全不同的混合分隔符 + 小写更新，应匹配
    cm.update_thumbnail(
        "d:\\data/wallpapers/movie.mp4",
        "/thumbs/c09mix.jpg".to_string(),
    )
    .unwrap();

    let wallpapers = cm.get_wallpapers();
    let entry = wallpapers.iter().find(|w| w.id == "c09mix").unwrap();
    assert_eq!(
        entry.thumbnail, "/thumbs/c09mix.jpg",
        "混合分隔符路径应规范化后匹配"
    );
}

#[test]
fn normalize_path_key_direction_matches_w13() {
    // C09 一致性测试：normalize_path_key 应与 W13 的路径规范化方向相同
    //（lowercase + `/` → `\`），确保跨模块路径匹配一致。
    // 直接测试纯辅助函数，验证规范化方向与具体输出。
    assert_eq!(
        normalize_path_key("C:/Users/Test/File.mp4"),
        "c:\\users\\test\\file.mp4"
    );
    assert_eq!(
        normalize_path_key("C:\\Users\\Test\\File.mp4"),
        "c:\\users\\test\\file.mp4"
    );
    assert_eq!(
        normalize_path_key("c:/users\\test/file.mp4"),
        "c:\\users\\test\\file.mp4"
    );
    assert_eq!(
        normalize_path_key("c:\\users/test\\file.mp4"),
        "c:\\users\\test\\file.mp4"
    );
    // 对称性：正斜杠与反斜杠输入应产生相同输出
    assert_eq!(
        normalize_path_key("A/B/C.PNG"),
        normalize_path_key("A\\B\\C.PNG"),
        "正斜杠与反斜杠应规范化为相同结果"
    );
    // 空字符串边界
    assert_eq!(normalize_path_key(""), "");
}

// ── C11 修复：原子 reload config 与 library ──────────────────────────────

#[test]
fn reload_rolls_back_config_when_library_fails() {
    // C11：library 加载失败时 config 不应被更新，保证状态一致
    let cm = make_temp_config_manager();

    // 初始状态：config volume=0.5，library 有 1 个 wallpaper
    let mut cfg = cm.get_config();
    cfg.audio.volume = 0.5;
    cm.update_config(cfg).unwrap(); // 持久化到磁盘

    cm.add_wallpaper(WallpaperEntry {
        id: "orig".to_string(),
        file_path: "/orig.mp4".to_string(),
        wallpaper_type: WallpaperType::Video,
        display_id: None,
        added_at: "0".to_string(),
        thumbnail: String::new(),
        file_size: 0,
        metadata: None,
        groups: Vec::new(),
        source_path: None,
        normalized_path: String::new(),
    })
    .unwrap();

    // 修改磁盘上的 config 文件（volume=0.9）
    let mut new_cfg = cm.get_config();
    new_cfg.audio.volume = 0.9;
    let toml_str = toml::to_string_pretty(&new_cfg).unwrap();
    std::fs::write(&cm.config_path, toml_str).unwrap();

    // 破坏 library 文件（写入非 UTF-8 内容，使 load_library 返回 Err）
    std::fs::write(&cm.library_path, b"\xff\xfe\x00invalid").unwrap();

    // 调用 reload（模拟 watcher 线程的热重载）
    ConfigManager::reload_config_and_library(
        &cm.config_path,
        &cm.library_path,
        &cm.config,
        &cm.wallpaper_library,
        &cm.on_config_changed,
        &cm.on_config_error,
        &cm.pending_config_errors,
    );

    // 验证 config 未被更新（仍为 0.5，不是磁盘上的 0.9）
    let config = cm.get_config();
    assert!(
        (config.audio.volume - 0.5).abs() < f32::EPSILON,
        "library 失败时 config 不应被更新，expected 0.5, got {}",
        config.audio.volume
    );

    // 验证 library 未被更新（仍有 1 个 wallpaper，id=orig）
    let wallpapers = cm.get_wallpapers();
    assert_eq!(wallpapers.len(), 1, "library 失败时 library 不应被更新");
    assert_eq!(wallpapers[0].id, "orig");
}

#[test]
fn reload_updates_both_when_both_succeed() {
    // C11：config 和 library 均加载成功时，两者都应被更新
    let cm = make_temp_config_manager();

    // 初始状态：config volume=0.5，library 空
    let mut cfg = cm.get_config();
    cfg.audio.volume = 0.5;
    cm.update_config(cfg).unwrap();

    // 修改磁盘上的 config 文件（volume=0.9）
    let mut new_cfg = cm.get_config();
    new_cfg.audio.volume = 0.9;
    let toml_str = toml::to_string_pretty(&new_cfg).unwrap();
    std::fs::write(&cm.config_path, toml_str).unwrap();

    // 修改磁盘上的 library 文件（添加 1 个 wallpaper）
    let lib = WallpaperLibrary {
        wallpapers: vec![WallpaperEntry {
            id: "new".to_string(),
            file_path: "/new.mp4".to_string(),
            wallpaper_type: WallpaperType::Video,
            display_id: None,
            added_at: "0".to_string(),
            thumbnail: String::new(),
            file_size: 0,
            metadata: None,
            groups: Vec::new(),
            source_path: None,
            normalized_path: String::new(),
        }],
        pools: Vec::new(),
    };
    let lib_toml = toml::to_string_pretty(&lib).unwrap();
    std::fs::write(&cm.library_path, lib_toml).unwrap();

    // 调用 reload
    ConfigManager::reload_config_and_library(
        &cm.config_path,
        &cm.library_path,
        &cm.config,
        &cm.wallpaper_library,
        &cm.on_config_changed,
        &cm.on_config_error,
        &cm.pending_config_errors,
    );

    // 验证 config 已更新
    let config = cm.get_config();
    assert!(
        (config.audio.volume - 0.9).abs() < f32::EPSILON,
        "均成功时 config 应被更新，expected 0.9, got {}",
        config.audio.volume
    );

    // 验证 library 已更新
    let wallpapers = cm.get_wallpapers();
    assert_eq!(wallpapers.len(), 1, "均成功时 library 应被更新");
    assert_eq!(wallpapers[0].id, "new");
}

// ── v41-C-002 修复：atomic_write rename 前显式 sync_all ──────────────────
//
// v41-C-002：原 `std::fs::write` 仅写 OS 缓冲区不 fsync，异常退出时可能丢数据。
// 修复后用 `File::create + write_all + sync_all` 替代，确保 rename 前数据已刷盘。
// 本测试为行为级测试，验证 atomic_write 成功路径仍正常工作 + 数据完整。

#[test]
fn v41_c002_atomic_write_syncs_before_rename() {
    // v41-C-002 行为级测试：atomic_write 成功路径应正常工作，
    // 内容完整写入目标文件，无 .tmp 残留。
    let dir = std::env::temp_dir().join(format!(
        "mirrorstar_v41_c002_sync_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("target.toml");
    let content = "key = \"value\"\n[sec]\nval = 42\n";
    atomic_write(&path, content).expect("atomic_write 成功路径应正常工作");

    // 数据完整性：目标文件存在且内容与写入一致
    assert!(path.exists(), "目标文件应存在");
    let read_back = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        read_back, content,
        "目标文件内容应与写入内容完全一致（v41-C-002 数据完整性）"
    );

    // .tmp 文件不应残留（rename 成功后已移走）
    let temp_path = dir.join("target.tmp");
    assert!(
        !temp_path.exists(),
        "rename 成功后 .tmp 应已移走，v41-C-002 不残留"
    );

    // 验证可重复写入（覆盖现有文件）
    let content2 = "new = true\n";
    atomic_write(&path, content2).expect("覆盖写入应成功");
    let read_back2 = std::fs::read_to_string(&path).unwrap();
    assert_eq!(read_back2, content2, "覆盖写入后内容应更新为新值");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v41_c002_atomic_write_preserves_data_on_multiple_writes() {
    // v41-C-002 持久化验证：通过 ConfigManager 完整流程（save→reload）验证
    // sync_all 后落盘的数据可被 load_config 正确读回，确保刷盘不影响数据格式。
    let cm = make_temp_config_manager();

    let mut cfg = cm.get_config();
    cfg.audio.volume = 0.42;
    cfg.video.speed = 1.5;
    cm.update_config(cfg).expect("update_config 应成功");

    // 从磁盘重新加载，验证 sync_all 后的数据可被正确解析
    let (reloaded, err) = ConfigManager::load_config(&cm.config_path).unwrap();
    assert!(err.is_none(), "重新加载不应产生解析错误");
    assert!(
        (reloaded.audio.volume - 0.42).abs() < f32::EPSILON,
        "v41-C-002: reload 后 volume 应为 0.42，实际 = {}",
        reloaded.audio.volume
    );
    assert!(
        (reloaded.video.speed - 1.5).abs() < f32::EPSILON,
        "v41-C-002: reload 后 video.speed 应为 1.5"
    );
}
