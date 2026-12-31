//! 协议桥：把 `ui_proto` 的请求映射到**现有** `commands::*` 实现（业务逻辑零复制），
//! 并把壳侧 15 个既有事件转发为协议推送。
//!
//! # 命令桥
//!
//! - 命令名与 Tauri 命令名逐字一致（`snake_case`），见 `commands::*` 与 [`alignment.md`]。
//! - 参数键名统一为 **`snake_case`**（如 `file_path` / `display_id`），与原生 UI 请求
//!   负载一致。当前原生 UI 是唯一客户端。
//! - 在非命令上下文复用命令实现：`State<'_, AppState>` 由 `app.state::<AppState>()` 取到，
//!   `AppHandle` 直接 `app.clone()`；异步命令在本模块的异步分发函数内 `.await`。
//!   返回的 `Result<T, MirrorStarError>` 序列化为响应 `data`，错误经
//!   `error_code::code_of` 转成结构化 `UiError`。
//!
//! [`alignment.md`]: ../../../.trae/specs/rewrite-main-window-native-ui/alignment.md
//!
//! # 事件桥
//!
//! 壳侧在各处直接 `app.emit(...)`（共 15 个事件名）。本模块**不逐个改动发射点**，而是
//! 在 setup 中通过 [`install_event_forwarding`] 用 `app.listen(...)` 订阅这 15 个事件名，
//! 再转发为协议推送 [`UiMessage::Event`]。转发为**惰性**：UI 进程未运行时直接返回，
//! 不产生序列化与 IO 开销。

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, Manager};

use mirrorstar_core::ui_proto::{code_of, UiError, UiEvent, UiMessage, UiRequest, UiResponse};
use mirrorstar_core::MirrorStarError;

use super::UiProcessManager;

/// 需要转发到 UI 进程的壳侧事件全集。
///
/// 直接引用共享事件注册表 `mirrorstar_core::ui_proto::events::ALL`（唯一定义源）：
/// 新增壳侧事件时在 core `events.rs` 添加常量并登记到 `ALL`，本常量与 UI 处理点
/// 一并跟随；测试 [`tests::forwarded_events_cover_alignment_table`] 锁定集合一致。
pub const FORWARDED_EVENTS: &[&str] = mirrorstar_core::ui_proto::events::ALL;

/// 订阅全部 [`FORWARDED_EVENTS`] 并转发为协议推送（setup 中调用一次）。
pub fn install_event_forwarding(app: &AppHandle, manager: std::sync::Arc<UiProcessManager>) {
    use tauri::Listener;
    for &event_name in FORWARDED_EVENTS {
        let manager = manager.clone();
        app.listen(event_name, move |event| {
            // 惰性转发：无 UI 进程时零开销、零报错。
            if !manager.is_running() {
                return;
            }
            // 事件负载对齐：Tauri 事件 payload 为 JSON 字符串（`()` 事件为 "null"）；
            // 解析失败按 null 处理，保证转发不因单个事件格式异常而中断。
            let data = serde_json::from_str(event.payload()).unwrap_or(Value::Null);
            let message = UiMessage::Event(UiEvent {
                event: event_name.to_string(),
                data,
            });
            if let Err(e) = manager.send(&message) {
                tracing::warn!(event = event_name, error = %e, "转发事件到 UI 进程失败");
            }
        });
    }
}

/// 处理一条来自 UI 进程的请求，产出响应信封。
pub async fn handle_request(app: &AppHandle, request: &UiRequest) -> UiResponse {
    match dispatch(app, &request.command, &request.params).await {
        Ok(data) => UiResponse::ok(request.request_id, data),
        Err(error) => {
            tracing::warn!(
                command = %request.command,
                code = code_of(&error),
                error = %error,
                "UI 协议命令执行失败"
            );
            // 错误经 `error_code::code_of` 映射为稳定错误码，避免手写漂移。
            UiResponse::error(request.request_id, UiError::from(&error))
        }
    }
}

/// 把命令返回值序列化为响应 `data`（`()` → `null`）。
fn to_json<T: Serialize>(value: T) -> Result<Value, MirrorStarError> {
    serde_json::to_value(value)
        .map_err(|e| MirrorStarError::IpcError(format!("命令响应序列化失败: {}", e)))
}

/// 命令分发：协议命令名 → 现有 `commands::*` 实现。
///
/// 命令名与 `lib.rs::generate_handler!` 中注册的名字逐字一致。
async fn dispatch(
    app: &AppHandle,
    command: &str,
    params: &Value,
) -> Result<Value, MirrorStarError> {
    let p = Params::new(params);
    // `State<'_, AppState>` 在非命令上下文的取法：`app.state::<AppState>()`。
    macro_rules! state {
        () => {
            app.state::<crate::state::AppState>()
        };
    }
    match command {
        // ── config ────────────────────────────────────────────────────────────
        "get_config" => crate::commands::get_config(state!()).and_then(to_json),
        "get_arrangement" => crate::commands::get_arrangement(state!()).and_then(to_json),
        "update_arrangement" => {
            crate::commands::update_arrangement(state!(), p.require("arrangement")?)
                .await
                .and_then(to_json)
        }
        "update_config" => crate::commands::update_config(state!(), p.require("config")?)
            .await
            .and_then(to_json),
        "patch_config" => crate::commands::patch_config(state!(), p.require("patch")?)
            .await
            .and_then(to_json),

        // ── system ────────────────────────────────────────────────────────────
        "get_displays" => crate::commands::get_displays(state!()).and_then(to_json),
        // 诊断命令：新 UI 可不消费，但保持可调用（与命令面 1:1，避免"漏一条"）。
        "get_memory_report" => crate::commands::get_memory_report().and_then(to_json),
        // 启动期一次性通知补拉（SD-13）：UI 启动快照经此命令获取音频降级 / 配置加载失败。
        "get_startup_notices" => crate::commands::get_startup_notices(state!()).and_then(to_json),
        "report_lifecycle_mark" => {
            crate::commands::report_lifecycle_mark(p.require("label")?).and_then(to_json)
        }
        "check_desktop_status" => crate::commands::check_desktop_status(state!())
            .await
            .and_then(to_json),
        "get_interaction_mode" => crate::commands::get_interaction_mode(state!())
            .await
            .and_then(to_json),
        "set_interaction_mode" => {
            crate::commands::set_interaction_mode(state!(), p.require("enabled")?)
                .await
                .and_then(to_json)
        }
        // open_file_dialog 依赖 rfd 原生对话框：**不复制到 UI 进程**，经协议复用壳侧实现。
        "open_file_dialog" => crate::commands::open_file_dialog(app.clone())
            .await
            .and_then(to_json),
        "toggle_auto_start" => {
            crate::commands::toggle_auto_start(app.clone(), p.require("enabled")?)
                .await
                .and_then(to_json)
        }
        "get_auto_start_status" => crate::commands::get_auto_start_status(app.clone())
            .await
            .and_then(to_json),

        // ── wallpaper ─────────────────────────────────────────────────────────
        "get_wallpapers" => crate::commands::get_wallpapers(state!()).and_then(to_json),
        "reorder_wallpapers" => {
            crate::commands::reorder_wallpapers(state!(), p.require("ids")?).and_then(to_json)
        }
        "add_wallpaper" => crate::commands::add_wallpaper(
            app.clone(),
            state!(),
            p.require("file_path")?,
            p.get("display_id")?,
        )
        .await
        .and_then(to_json),
        "remove_wallpaper" => crate::commands::remove_wallpaper(
            app.clone(),
            state!(),
            p.require("wallpaper_id")?,
            p.require("delete_file")?,
        )
        .await
        .and_then(to_json),
        "set_wallpaper" => crate::commands::set_wallpaper(
            app.clone(),
            state!(),
            p.require("wallpaper_id")?,
            p.get("display_id")?,
            p.get("scaling_mode")?,
        )
        .await
        .and_then(to_json),
        "pause_wallpaper" => {
            crate::commands::pause_wallpaper(app.clone(), state!(), p.get("display_id")?)
                .await
                .and_then(to_json)
        }
        "resume_wallpaper" => {
            crate::commands::resume_wallpaper(app.clone(), state!(), p.get("display_id")?)
                .await
                .and_then(to_json)
        }
        // 旧分项命令 set_volume / set_mute / set_speed 已下线（只改运行态、不落盘，
        // 与原子写入口双口径）；播放设置统一走 apply_playback_setting。
        // N1 原子命令：音量/静音/速度「落盘 + 广播运行态」单命令完成。
        // 三个参数均可选（缺省即 None），但至少一个有效值（由命令层校验）。
        "apply_playback_setting" => crate::commands::apply_playback_setting(
            state!(),
            p.get("volume")?,
            p.get("muted")?,
            p.get("speed")?,
        )
        .await
        .and_then(to_json),
        // N2 原子命令：缩放模式「落盘完整 modes 映射 + 应用运行态」单命令完成。
        "apply_scaling_mode" => crate::commands::apply_scaling_mode(
            state!(),
            p.get("display_id")?,
            p.require("mode")?,
            p.require("modes")?,
        )
        .await
        .and_then(to_json),
        "get_wallpaper_state" => {
            crate::commands::get_wallpaper_state(state!(), p.get("display_id")?)
                .await
                .and_then(to_json)
        }

        // ── rotation ──────────────────────────────────────────────────────────
        "get_rotation_config" => crate::commands::get_rotation_config(state!()).and_then(to_json),
        "update_rotation_config" => {
            crate::commands::update_rotation_config(state!(), p.require("config")?)
                .and_then(to_json)
        }
        "list_pools" => crate::commands::list_pools(state!()).and_then(to_json),
        "create_pool" => crate::commands::create_pool(
            state!(),
            p.get("name")?,
            p.get("member_ids")?.unwrap_or_default(),
        )
        .and_then(to_json),
        "update_pool" => crate::commands::update_pool(
            state!(),
            p.require("id")?,
            p.get("name")?,
            p.get("member_ids")?,
        )
        .and_then(to_json),
        "delete_pool" => crate::commands::delete_pool(state!(), p.require("id")?).and_then(to_json),
        "reorder_pools" => {
            crate::commands::reorder_pools(state!(), p.require("ids")?).and_then(to_json)
        }
        "set_active_pool" => {
            crate::commands::set_active_pool(state!(), p.get("key")?, p.get("pool_id")?)
                .and_then(to_json)
        }
        "set_rotation_enabled" => {
            crate::commands::set_rotation_enabled(state!(), p.get("key")?, p.require("enabled")?)
                .and_then(to_json)
        }
        "get_unit_states" => crate::commands::get_unit_states(state!()).and_then(to_json),
        "next_wallpaper" => {
            crate::commands::next_wallpaper(state!(), p.get("key")?).and_then(to_json)
        }
        "prev_wallpaper" => crate::commands::prev_wallpaper(state!(), app.clone(), p.get("key")?)
            .await
            .and_then(to_json),

        other => Err(MirrorStarError::InvalidArgument {
            reason: format!("未知协议命令: {}", other),
        }),
    }
}

/// 协议参数读取器：仅接受 snake_case 键（与原生 UI 请求负载一致）。
struct Params<'a> {
    value: &'a Value,
}

impl<'a> Params<'a> {
    fn new(value: &'a Value) -> Self {
        Self { value }
    }

    /// 按 snake_case 名取原始值。
    fn raw(&self, name: &str) -> Option<&'a Value> {
        if !self.value.is_object() {
            return None;
        }
        self.value.get(name)
    }

    /// 取可选参数：字段缺失或为 `null` → `Ok(None)`。
    fn get<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, MirrorStarError> {
        match self.raw(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|e| MirrorStarError::InvalidArgument {
                    reason: format!("参数 `{}` 反序列化失败: {}", name, e),
                }),
        }
    }

    /// 取必需参数：缺失或为 `null` → `InvalidArgument`。
    fn require<T: DeserializeOwned>(&self, name: &str) -> Result<T, MirrorStarError> {
        self.get(name)?
            .ok_or_else(|| MirrorStarError::InvalidArgument {
                reason: format!("缺少必需参数 `{}`", name),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    /// 提取 `lib.rs::generate_handler![...]` 中注册的命令名（按出现顺序）。
    fn tauri_handler_command_names() -> Vec<String> {
        let src = include_str!("../lib.rs");
        let marker = "generate_handler![";
        let start = src.find(marker).expect("lib.rs 应包含 generate_handler!") + marker.len();
        let end = src[start..]
            .find("])")
            .expect("generate_handler! 应以 ]) 结束")
            + start;
        src[start..end]
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("//"))
            .map(|line| line.trim_end_matches(',').to_string())
            .filter(|line| !line.is_empty())
            .collect()
    }

    /// 提取 `bridge.rs::dispatch` 中 `match command` 的字符串分支命令名。
    fn bridge_dispatch_command_names() -> Vec<String> {
        let src = include_str!("bridge.rs");
        let start = src
            .find("async fn dispatch(")
            .expect("bridge.rs 应包含 dispatch 函数");
        let end = src[start..]
            .find("\n}\n")
            .expect("dispatch 函数应有顶层结束花括号")
            + start;
        let body = &src[start..=end];
        body.lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix('"')?;
                let quote = rest.find('"')?;
                let after = rest[quote + 1..].trim_start();
                if after.starts_with("=>") {
                    Some(rest[..quote].to_string())
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn dispatch_commands_match_tauri_generate_handler() {
        // 命令表双维护保障：bridge 协议分发必须与 lib.rs 的 Tauri 注册表 1:1。
        let mut registered = tauri_handler_command_names();
        let mut bridged = bridge_dispatch_command_names();
        assert!(!registered.is_empty(), "应能解析到 generate_handler! 命令");
        assert!(!bridged.is_empty(), "应能解析到 bridge dispatch 命令");

        for (label, list) in [
            ("generate_handler! ", &registered),
            ("bridge dispatch ", &bridged),
        ] {
            let mut sorted = list.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), list.len(), "{label}不得有重复命令名");
        }

        registered.sort();
        bridged.sort();
        assert_eq!(
            bridged, registered,
            "bridge dispatch 命令集合必须与 lib.rs generate_handler! 完全一致"
        );
        assert!(
            bridged.iter().any(|cmd| cmd == "get_startup_notices"),
            "启动通知补拉命令必须经 bridge 可达"
        );
    }

    #[test]
    fn forwarded_events_cover_alignment_table() {
        // 转发集合必须与共享事件注册表完全一致（防止新事件漏接桥接转发）。
        assert_eq!(
            FORWARDED_EVENTS,
            mirrorstar_core::ui_proto::events::ALL,
            "事件桥转发集合必须等于共享事件注册表"
        );
        assert_eq!(FORWARDED_EVENTS.len(), 15, "事件桥应覆盖 15 个壳侧事件");
        let mut sorted = FORWARDED_EVENTS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 15, "事件名不得重复");

        for expected in [
            "wallpaper-added",
            "wallpaper-removed",
            "wallpaper-updated",
            "wallpaper-thumbnail-failed",
            "wallpaper-source-missing",
            "wallpaper-state-changed",
            "wallpaper-rotated",
            "wallpaper-loading",
            "wallpaper-gif-oversized",
            "config-changed",
            "config-load-error",
            "desktop-status-changed",
            "audio-disabled",
            "displays-changed",
            "units-changed",
        ] {
            assert!(
                FORWARDED_EVENTS.contains(&expected),
                "事件桥缺少 {}",
                expected
            );
        }
    }

    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct Sample {
        value: u32,
    }

    #[test]
    fn params_reject_camel_case_keys() {
        // camelCase 键不再被别名解析：仅 snake_case 有效。
        let params = serde_json::json!({ "filePath": "a.mp4", "displayId": "d1" });
        let p = Params::new(&params);
        assert!(p.require::<String>("file_path").is_err());
        assert!(p.get::<String>("display_id").unwrap().is_none());
    }

    #[test]
    fn params_accept_snake_case_keys() {
        let params = serde_json::json!({ "file_path": "a.mp4" });
        let p = Params::new(&params);
        assert_eq!(p.require::<String>("file_path").unwrap(), "a.mp4");
    }

    #[test]
    fn params_treat_missing_and_null_as_none() {
        let params = serde_json::json!({ "display_id": null });
        let p = Params::new(&params);
        assert_eq!(p.get::<String>("display_id").unwrap(), None);
        assert_eq!(p.get::<String>("wallpaper_id").unwrap(), None);
    }

    #[test]
    fn params_require_missing_yields_invalid_argument() {
        let params = serde_json::json!({});
        let p = Params::new(&params);
        let err = p.require::<String>("file_path").unwrap_err();
        assert!(matches!(err, MirrorStarError::InvalidArgument { .. }));
    }

    #[test]
    fn params_reject_wrong_type() {
        let params = serde_json::json!({ "volume": "loud" });
        let p = Params::new(&params);
        let err = p.require::<f32>("volume").unwrap_err();
        assert!(matches!(err, MirrorStarError::InvalidArgument { .. }));
    }

    #[test]
    fn params_non_object_is_empty() {
        // params 为 null / 数组时不应 panic，读到 None。
        let p = Params::new(&Value::Null);
        assert_eq!(p.get::<String>("any").unwrap(), None);
    }

    #[test]
    fn to_json_serializes_unit_as_null() {
        assert_eq!(to_json(()).unwrap(), Value::Null);
    }

    #[test]
    fn to_json_serializes_struct() {
        let value = to_json(Sample { value: 7 }).unwrap();
        assert_eq!(value["value"], 7);
    }
}
