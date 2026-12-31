use crate::state::{try_pause_all_fast, try_resume_all_fast, POWER_WAS_ON_BATTERY, SHARED_CONFIG};
use mirrorstar_core::PauseReason;
use std::sync::atomic::Ordering;

// 电源事件处理与恢复策略文档化
//
// # 电源事件处理总览
//
// 电源事件通过 `WM_POWERBROADCAST` 窗口消息分发，由 `explorer.rs` 的
// `explorer_monitor_wndproc` 接收并转发到本模块的 `handle_power_status_change`。
//
// ## 已处理事件
//
// ### PBT_APMPOWERSTATUSCHANGE（电源类型变化）
//
// - **触发场景**：交流供电 ↔ 电池供电切换（拔插电源适配器）
// - **处理逻辑**（`handle_power_status_change`）：
//   - 从 AC 切换到电池 → 暂停所有壁纸（`pause_all_fast(BATTERY)`）
//   - 从电池切换到 AC → 恢复所有壁纸（`resume_all_fast(BATTERY)`）
//   - 通过 `POWER_WAS_ON_BATTERY` AtomicBool 跟踪上一状态，避免重复暂停/恢复
// - **配置开关**：`pause.pause_on_battery`（默认启用）
//   - 禁用时若此前因电池暂停过，恢复壁纸并重置状态
// - **未知状态处理**（T-015）：`ACLineStatus=255`（未知）显式跳过，
//   不触发暂停/恢复，避免在电源状态不确定时误切换壁纸状态
//
// ## 未处理事件（已知限制）
//
// ### PBT_APMRESUMESUSPEND / PBT_APMRESUMEAUTOMATIC（从睡眠/休眠恢复）与会话解锁
//
// - **当前状态**：**已由 Explorer 监控窗口统一转 `try_heal_desktop_layer`**
//   （见 `explorer.rs` 的 `handle_explorer_message`）：`WM_POWERBROADCAST` 收到
//   `PBT_APMRESUMESUSPEND` / `PBT_APMRESUMEAUTOMATIC`、`WM_WTSSESSION_CHANGE` 收到
//   `WTS_SESSION_UNLOCK` 时，经 1s 去抖后调用 `state::try_heal_desktop_layer()`
//   （重初始化桌面句柄 + 重嵌存活窗口 + 重建被销毁的渲染器），不再依赖 300s 兜底，
//   本模块不再重复处理上述事件。
// - **历史影响**（保留供追溯）：睡眠期间 mpv 子进程可能被系统挂起（SuspendThread），
//   恢复后音频/视频可能不同步或卡顿；WorkerW 窗口可能因 DWM 重置失效。
//   现由上述自愈入口覆盖句柄失效场景，mpv 进程本身的卡顿仍依赖用户重新设置壁纸。
//
// ### PBT_APMSUSPEND（系统即将进入睡眠/休眠）
//
// - **当前状态**：未处理。系统进入睡眠前不会主动暂停壁纸
// - **潜在影响**：睡眠期间壁纸渲染器持续运行（短暂，系统很快进入睡眠），
//   唤醒后可能因 mpv 子进程状态异常导致播放卡顿
// - **当前缓解**：系统进入睡眠时所有进程被挂起，壁纸暂停与否无实际差异
//   （用户看不到壁纸）。唤醒后的恢复才是关键（见上）
// - **未来改进方向**：可追加 `PBT_APMSUSPEND` 分支调用 `pause_all_fast(SUSPEND)`，
//   提前暂停壁纸以减少睡眠期间的资源占用（收益有限，优先级低）
//
// # 恢复策略
//
// ## 电池 → AC 恢复
//
// - **触发**：`PBT_APMPOWERSTATUSCHANGE` + `ACLineStatus=1`（AC 供电）
// - **动作**：`try_resume_all_fast(PauseReason::BATTERY)`
// - **失败处理**（C-008）：仅当 `resume_all_fast` 全部成功时才更新
//   `POWER_WAS_ON_BATTERY=false`，部分失败时保持原状态以让后续事件重试恢复
// - **锁忙处理**（T-001）：`try_lock` 失败时跳过本次事件，不更新状态
//   （`WM_POWERBROADCAST` 会重复触发，可容忍偶发跳过）
//
// ## 配置禁用时的恢复
//
// - **触发**：用户在配置中关闭 `pause.pause_on_battery` 时，
//   下次 `PBT_APMPOWERSTATUSCHANGE` 事件检测到配置已禁用
// - **动作**：若 `POWER_WAS_ON_BATTERY=true`（此前因电池暂停过），
//   调用 `try_resume_all_fast(BATTERY)` 恢复壁纸并重置状态
// - **设计意图**：用户禁用配置后立即恢复此前因电池暂停的壁纸，
//   而非等待下次 AC 切换事件

/// 处理电源状态变化（由 WM_POWERBROADCAST / PBT_APMPOWERSTATUSCHANGE 触发）
///
/// 检测交流供电与电池供电之间的切换：
/// - 从交流切换到电池时暂停所有壁纸
/// - 从电池切换到交流时恢复所有壁纸
///
/// 仅在配置 `pause.pause_on_battery` 启用时生效。
///
/// 回调上下文（explorer 消息循环）入口：执行一次评估；因引擎锁忙 / 原子交换守卫 /
/// 纯模式守卫被跳过时不阻塞消息循环，等待下一次电源事件重试。
pub(crate) fn handle_power_status_change() {
    let _ = evaluate_power_status();
}

/// 单次电源状态评估。
///
/// 返回 `true` 表示本次因**瞬时原因**（`try_pause_all_fast` / `try_resume_all_fast`
/// 返回 `None`：引擎锁忙 / 原子交换守卫 / 纯模式守卫）被跳过，状态机未推进，调用方
/// 可稍后重试；`false` 表示已完成（含无需处置 / 部分失败已记录）。
fn evaluate_power_status() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    // 检查配置是否启用电池供电暂停
    let config = match SHARED_CONFIG.get() {
        Some(c) => c,
        None => return false,
    };
    let config = config.get_config();
    if !config.pause.pause_on_battery {
        // 已禁用：若此前因电池暂停过，恢复壁纸并重置状态
        if POWER_WAS_ON_BATTERY.load(Ordering::SeqCst) {
            tracing::info!("电池供电暂停已禁用，恢复壁纸");
            // C-008 修复：仅当 resume_all_fast 全部成功时才更新 POWER_WAS_ON_BATTERY
            // ST-001 + ST-004：try_resume_all_fast 统一处理 SHARED_ENGINE 未设置 /
            // 守卫命中 / try_lock 失败（均返回 None）——返回 true 交由调用方重试。
            let failed = match try_resume_all_fast(PauseReason::BATTERY) {
                Some(f) => f,
                None => return true,
            };
            if failed.is_empty() {
                POWER_WAS_ON_BATTERY.store(false, Ordering::SeqCst);
            } else {
                tracing::warn!(
                    failed_count = failed.len(),
                    failed = ?failed,
                    "resume_all_fast 部分失败，不更新 POWER_WAS_ON_BATTERY"
                );
            }
        }
        return false;
    }

    // 获取系统电源状态
    let mut status = SYSTEM_POWER_STATUS::default();
    let ok = unsafe { GetSystemPowerStatus(&mut status) };
    if let Err(e) = ok {
        // T13：原实现 `if ok.is_err() { return; }` 静默退出，无任何日志输出，
        // 导致 GetSystemPowerStatus 失败（罕见，通常仅出现在驱动异常或极端系统状态）
        // 时排查困难。WM_POWERBROADCAST 会重复触发，此处记 warn 后跳过本次处理。
        tracing::warn!(error = ?e, "GetSystemPowerStatus 失败，跳过本次电源事件");
        return false;
    }

    // ACLineStatus: 0 = 电池供电, 1 = 交流供电, 255 = 未知
    // T-015: ACLineStatus=255（未知）显式处理，保持当前电源策略。
    // 未知状态既不触发电池暂停也不触发交流恢复，避免在电源状态不确定时
    // 误切换壁纸状态。WM_POWERBROADCAST 会重复触发，待状态明确后再处理。
    let on_battery = match interpret_ac_line_status(status.ACLineStatus) {
        Some(b) => b,
        None => {
            tracing::warn!(
                ac_line_status = status.ACLineStatus,
                "未知电源状态，保持当前电源策略"
            );
            return false; // 跳过本次处理，不触发暂停/恢复
        }
    };
    let was_on_battery = POWER_WAS_ON_BATTERY.load(Ordering::SeqCst);

    if on_battery && !was_on_battery {
        // 从交流切换到电池 → 暂停
        tracing::info!("检测到电池供电，暂停壁纸");
        // C-008 修复：仅当 pause_all_fast 全部成功时才更新 POWER_WAS_ON_BATTERY
        let failed = match try_pause_all_fast(PauseReason::BATTERY) {
            Some(f) => f,
            None => return true,
        };
        if failed.is_empty() {
            POWER_WAS_ON_BATTERY.store(true, Ordering::SeqCst);
        } else {
            tracing::warn!(
                failed_count = failed.len(),
                failed = ?failed,
                "pause_all_fast 部分失败，不更新 POWER_WAS_ON_BATTERY"
            );
        }
    } else if !on_battery && was_on_battery {
        // 从电池切换到交流 → 恢复
        tracing::info!("恢复交流供电，恢复壁纸");
        // C-008 修复：仅当 resume_all_fast 全部成功时才更新 POWER_WAS_ON_BATTERY
        let failed = match try_resume_all_fast(PauseReason::BATTERY) {
            Some(f) => f,
            None => return true,
        };
        if failed.is_empty() {
            POWER_WAS_ON_BATTERY.store(false, Ordering::SeqCst);
        } else {
            tracing::warn!(
                failed_count = failed.len(),
                failed = ?failed,
                "resume_all_fast 部分失败，不更新 POWER_WAS_ON_BATTERY"
            );
        }
    }
    false
}

/// 非回调上下文（应用启动 / 纯净模式退出 / 配置开关变更）主动补评估电源状态。
///
/// 模式运行期间 / 原子交换 / 引擎锁忙时 `try_pause_all_fast` / `try_resume_all_fast`
/// 返回 `None` 跳过；这些入口没有周期 watchdog，若只调用一次，电池暂停或恢复可能
/// 永久错过。故做有限次重试（间隔 400ms），覆盖启动期 `apply_boot` 与原子交换的短暂
/// 锁占用；耗尽后仅记 warn，由后续电源事件 / 模式退出 / 配置变更兜底。
pub(crate) fn reevaluate_now() {
    use std::time::Duration;
    const MAX_ATTEMPTS: u32 = 8;
    const RETRY_INTERVAL: Duration = Duration::from_millis(400);

    if mirrorstar_core::pure_mode::is_active() {
        tracing::info!("纯净壁纸模式运行中，跳过电源状态补评估（模式退出后会再次触发）");
        return;
    }
    tracing::info!("补跑一次电源状态判定（启动 / 纯模式退出 / 配置开关变更）");
    for attempt in 1..=MAX_ATTEMPTS {
        if !evaluate_power_status() {
            return;
        }
        if attempt < MAX_ATTEMPTS {
            tracing::info!(attempt, "电源状态判定因引擎锁忙/原子交换跳过，稍后重试");
            std::thread::sleep(RETRY_INTERVAL);
        }
    }
    tracing::warn!(
        attempts = MAX_ATTEMPTS,
        "电源状态补评估连续被跳过，等待下次电源事件或纯模式退出重试"
    );
}

/// 解析 Win32 SYSTEM_POWER_STATUS.ACLineStatus 字段（T-015 修复）
///
/// 提取为独立纯函数以便单元测试覆盖状态映射逻辑（无需 Win32 环境）。
///
/// # 返回值
/// - `Some(true)`：电池供电（ACLineStatus == 0）
/// - `Some(false)`：交流供电（ACLineStatus == 1）
/// - `None`：未知电源状态（ACLineStatus == 255 或其他值），调用方应跳过本次处理，
///   不触发暂停/恢复，避免在电源状态不确定时误切换壁纸状态。
///
/// Win32 文档：ACLineStatus 为 1 字节字段，0=offline(battery), 1=online(AC),
/// 255=unknown。其他值未定义，按未知处理。
fn interpret_ac_line_status(ac_line_status: u8) -> Option<bool> {
    match ac_line_status {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── interpret_ac_line_status: ACLineStatus 映射（T-015） ─────────────────────

    #[test]
    fn test_interpret_ac_line_status_battery() {
        // ACLineStatus=0：电池供电
        assert_eq!(interpret_ac_line_status(0), Some(true));
    }

    #[test]
    fn test_interpret_ac_line_status_ac() {
        // ACLineStatus=1：交流供电
        assert_eq!(interpret_ac_line_status(1), Some(false));
    }

    #[test]
    fn test_interpret_ac_line_status_unknown_255() {
        // T-015: ACLineStatus=255（未知）应返回 None，不触发暂停/恢复
        assert_eq!(interpret_ac_line_status(255), None);
    }

    #[test]
    fn test_interpret_ac_line_status_other_undefined_values() {
        // 其他未定义值（2~254）按未知处理，返回 None
        assert_eq!(interpret_ac_line_status(2), None);
        assert_eq!(interpret_ac_line_status(128), None);
        assert_eq!(interpret_ac_line_status(254), None);
    }
}
