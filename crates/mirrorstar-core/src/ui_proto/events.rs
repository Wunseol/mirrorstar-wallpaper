//! 壳侧 → UI 进程推送事件名的唯一定义源。
//!
//! 事件名在三处被消费：壳侧 `emit` 发射点、`src-tauri/src/ui_process/bridge.rs`
//! 的转发集合（[`ALL`]）、UI 侧事件分支 / 状态仓 / Toast 映射。此前这些位置各自
//! 手写字符串字面量，新增事件（如 `get_startup_notices` / `units-changed`）容易
//! 漏接某一段链路。本模块集中声明常量与 [`ALL`] 注册表，并配契约测试锁定
//! 「桥接转发集合 == 注册表」「UI 各处理点引用全部常量」。
//!
//! 新增壳侧事件时：在此添加常量并追加到 [`ALL`]，同步壳侧全部 `emit` 点与 UI
//! 处理分支（缺一处会被测试或编译拦住）。

/// 壁纸库新增条目。
pub const WALLPAPER_ADDED: &str = "wallpaper-added";
/// 壁纸条目更新（含缩略图回填）。
pub const WALLPAPER_UPDATED: &str = "wallpaper-updated";
/// 壁纸条目移除。
pub const WALLPAPER_REMOVED: &str = "wallpaper-removed";
/// 缩略图生成失败（不可恢复，前端展示降级占位图）。
pub const WALLPAPER_THUMBNAIL_FAILED: &str = "wallpaper-thumbnail-failed";
/// 源文件缺失（孤儿条目，前端展示源文件缺失占位）。
pub const WALLPAPER_SOURCE_MISSING: &str = "wallpaper-source-missing";
/// 播放状态变更（负载为 display_id）。
pub const WALLPAPER_STATE_CHANGED: &str = "wallpaper-state-changed";
/// 轮换 / 手动切换 / 开机恢复成功换图（负载含 key / wallpaper_id / source）。
pub const WALLPAPER_ROTATED: &str = "wallpaper-rotated";
/// Web 壁纸初始化加载提示。
pub const WALLPAPER_LOADING: &str = "wallpaper-loading";
/// GIF 首帧超 8MB 阈值提示。
pub const WALLPAPER_GIF_OVERSIZED: &str = "wallpaper-gif-oversized";
/// 配置变更（含外部热重载）。
pub const CONFIG_CHANGED: &str = "config-changed";
/// 配置加载 / 解析失败告警。
pub const CONFIG_LOAD_ERROR: &str = "config-load-error";
/// 桌面（WorkerW）状态变更（负载 `{ ok, error? }`）。
pub const DESKTOP_STATUS_CHANGED: &str = "desktop-status-changed";
/// 音频设备不可用（禁用音量 / 静音控件）。
pub const AUDIO_DISABLED: &str = "audio-disabled";
/// 显示器热插拔（负载为显示器列表）。
pub const DISPLAYS_CHANGED: &str = "displays-changed";
/// 排列迁移 / 布局重建完成（UI 重拉单元状态）。
pub const UNITS_CHANGED: &str = "units-changed";

/// 壳侧 → UI 全部推送事件注册表。
///
/// `src-tauri/src/ui_process/bridge.rs` 的 `FORWARDED_EVENTS` 直接引用本表；
/// 测试锁定二者相等且无重复。
pub const ALL: &[&str] = &[
    WALLPAPER_ADDED,
    WALLPAPER_UPDATED,
    WALLPAPER_REMOVED,
    WALLPAPER_THUMBNAIL_FAILED,
    WALLPAPER_SOURCE_MISSING,
    WALLPAPER_STATE_CHANGED,
    WALLPAPER_ROTATED,
    WALLPAPER_LOADING,
    WALLPAPER_GIF_OVERSIZED,
    CONFIG_CHANGED,
    CONFIG_LOAD_ERROR,
    DESKTOP_STATUS_CHANGED,
    AUDIO_DISABLED,
    DISPLAYS_CHANGED,
    UNITS_CHANGED,
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn event_registry_is_unique_and_complete() {
        assert_eq!(ALL.len(), 15, "当前壳侧推送事件共 15 个");
        let unique: HashSet<&str> = ALL.iter().copied().collect();
        assert_eq!(unique.len(), ALL.len(), "事件注册表不得包含重复项");
        // 每个常量都必须进入 ALL（防止新增常量忘记登记导致桥接不转发）。
        let declared = [
            WALLPAPER_ADDED,
            WALLPAPER_UPDATED,
            WALLPAPER_REMOVED,
            WALLPAPER_THUMBNAIL_FAILED,
            WALLPAPER_SOURCE_MISSING,
            WALLPAPER_STATE_CHANGED,
            WALLPAPER_ROTATED,
            WALLPAPER_LOADING,
            WALLPAPER_GIF_OVERSIZED,
            CONFIG_CHANGED,
            CONFIG_LOAD_ERROR,
            DESKTOP_STATUS_CHANGED,
            AUDIO_DISABLED,
            DISPLAYS_CHANGED,
            UNITS_CHANGED,
        ];
        for name in declared {
            assert!(
                ALL.contains(&name),
                "常量 {name} 未登记到 events::ALL 注册表"
            );
        }
    }
}
