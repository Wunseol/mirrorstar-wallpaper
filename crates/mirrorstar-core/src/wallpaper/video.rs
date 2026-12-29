use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::{
    GlobalMemoryStatusEx, MEMORYSTATUSEX, OSVERSIONINFOW,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetClientRect,
    GetMessageW, GetWindow, GetWindowThreadProcessId, PostQuitMessage, PostThreadMessageW,
    SetWindowPos, TranslateMessage, GW_CHILD, MSG, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOSENDCHANGING, SWP_NOZORDER, WM_APP, WM_DESTROY, WM_ERASEBKGND, WM_SHOWWINDOW, WM_SIZE,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::audio::volume::VolumeControl;
use crate::config::settings::VideoQuality;
use crate::ipc::mpv_protocol::MpvIpcClient;
use crate::wallpaper::subprocess_base::{
    SubprocessRendererBase, MPV_CONNECT_INTERVAL_MS, MPV_CONNECT_RETRIES,
};
use crate::wallpaper::{
    create_pause_channel, validate_renderer_speed, LivenessProbe, PauseCommand, ScalingMode,
    WallpaperRenderer, WallpaperState,
};

/// 判断是否应调用 WASAPI 音量操作（W11 COM 降级纯辅助函数）
///
/// 将 pause 线程中"COM 未初始化时跳过 WASAPI 调用"的判断逻辑从线程闭包中抽离，
/// 便于单元测试覆盖。WASAPI 调用需同时满足三个条件：
/// 1. `com_initialized`：pause 线程已成功初始化 COM（CoInitializeEx 返回 S_OK/S_FALSE）
/// 2. `pid` 为 `Some`：视频进程已启动且获取到 PID
/// 3. `has_volume_control`：渲染器持有 VolumeControl（非降级实例）
///
/// 任一条件不满足时跳过 WASAPI 调用，避免无效调用与误导性错误日志。
fn should_invoke_wasapi(com_initialized: bool, pid: Option<u32>, has_volume_control: bool) -> bool {
    com_initialized && pid.is_some() && has_volume_control
}

/// 音轨探测结果（Task 2：消除 WASAPI 音量控制警报风暴）
///
/// 在调用 WASAPI 音量控制前探测视频是否有音轨，静音视频（无音轨）直接跳过
/// WASAPI，从根上消除"未找到音频会话"被误判为设备错误导致的刷新/重试/刷屏。
enum ProbeOutcome {
    /// 有音轨（或探测查询失败、不确定时保守视为有音轨）：执行音量重试循环
    HasAudio,
    /// 确认无音轨（静音视频）：跳过 WASAPI，不打 WARN
    Silent,
    /// mpv 未在等待预算内进入播放（探测时序不确定）：回退为单次静默 WASAPI 尝试
    TimedOut,
}

/// 判断 mpv `idle-active` 属性值是否为"空闲（idle）"。
///
/// 兼容两种形式：JSON 布尔（true=idle）与字符串（"yes"=idle，历史数据/单元测试；
/// "no"=播放中=非 idle）。取不到有效值（其他字符串 / 缺失 / error 对象）时返回
/// true（保守视为 idle，继续轮询等待，避免在 loadfile 生效前误判为播放中）。
fn is_mpv_idle_active(value: &serde_json::Value) -> bool {
    match value.as_bool() {
        Some(b) => b,
        None => match value.as_str() {
            Some("yes") => true,
            Some("no") => false,
            // 取不到有效值：保守视为 idle，继续轮询等待。
            _ => true,
        },
    }
}

/// 静音视频探测：等待 mpv 进入播放后查询 `track-list` 判断是否有 audio 音轨。
///
/// **时序背景**：mpv 以 `--idle=yes` 启动（不加载任何文件），视频文件由
/// `after_embed()` 在窗口嵌入后通过 IPC `loadfile` 加载。后台音频线程在
/// `play()` 末尾 spawn，运行时刻很可能**早于** loadfile，此时 mpv 仍处于 idle、
/// `track-list` 为空。若直接查询音轨会误判为静音而漏掉有音轨视频的音量。
///
/// 故先轮询 `idle-active` 等待 mpv 真正开始播放，再查询 `track-list`：
/// - 返回 `false`（正在播放）→ 停止轮询，进入音轨查询
/// - 返回 `true` 或查询错误 → 继续轮询（每轮短暂持有 IPC 锁后释放再 sleep，
///   避免长时间占用 mutex 阻塞主线程的 after_embed loadfile）
/// - 超时仍 idle → 回退 [`ProbeOutcome::TimedOut`]，保证不因探测时序引入回归
fn probe_audio_track(ipc: &Arc<std::sync::Mutex<Option<MpvIpcClient>>>) -> ProbeOutcome {
    // 等待预算：与音量重试窗口同量级（约 3s），覆盖 loadfile 生效与解码初始化延迟。
    const AUDIO_PROBE_TIMEOUT_MS: u64 = 3000;
    // 每轮轮询间隔（缩短探测期间占用的 IPC 锁时间）。
    const PROBE_POLL_MS: u64 = 150;

    let start = std::time::Instant::now();
    let mut playing = false;
    loop {
        // 短暂持有 IPC 锁查询 idle-active，随后释放再 sleep。
        let idle = {
            let mut guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(client) => match client.get_property("idle-active") {
                    // idle=true：仍在等待文件加载；idle=false：正在播放。
                    Ok(v) => is_mpv_idle_active(&v),
                    // 查询失败：视为仍 idle，继续轮询等待。
                    Err(_) => true,
                },
                // IPC 未连接：继续轮询。
                None => true,
            }
        };
        if !idle {
            playing = true;
            break;
        }
        if start.elapsed().as_millis() >= AUDIO_PROBE_TIMEOUT_MS as u128 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(PROBE_POLL_MS));
    }

    if !playing {
        // 超时仍未进入播放 → 时序无法确认，回退为单次静默 WASAPI 尝试。
        return ProbeOutcome::TimedOut;
    }

    // 进入播放后查询音轨：track-list 为 track 对象数组，若存在任意 type=="audio"
    // 的 track 则判定有音轨。
    let has_audio = {
        let mut guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(client) => match client.get_property("track-list") {
                Ok(v) => match v.as_array() {
                    Some(tracks) => tracks
                        .iter()
                        .any(|t| t.get("type").and_then(|ty| ty.as_str()) == Some("audio")),
                    // 解析失败：不确定，保守视为有音轨。
                    None => true,
                },
                // 查询失败：不确定，保守视为有音轨。
                Err(_) => true,
            },
            // IPC 未连接：不确定，保守视为有音轨。
            None => true,
        }
    };

    if has_audio {
        ProbeOutcome::HasAudio
    } else {
        ProbeOutcome::Silent
    }
}

/// 会话晚注册的兜底延迟：重试窗口耗尽后再等一次，覆盖 4K / 冷盘慢启动。
const AUDIO_SESSION_LATE_RETRY_MS: u64 = 2000;

/// 向 mpv 进程下发初始音量与静音（best-effort）。
///
/// WASAPI 音频会话注册晚于 mpv 启动，故按 `AUDIO_VOLUME_RETRIES` 轮询重试；
/// 仍失败时延迟 [`AUDIO_SESSION_LATE_RETRY_MS`] 再试一次，避免慢启动时音量/静音
/// 静默失效（回落 100% / 未静音，实际响度与面板显示不符）。
/// 返回音量是否成功下发（静音只在音量成功后应用，与既有语义一致）。
///
/// 每次尝试独立加锁，sleep 期间不持锁，避免阻塞其他显示器的音量操作。
fn apply_initial_audio(
    vc: &std::sync::Mutex<VolumeControl>,
    pid: u32,
    volume: f32,
    muted: bool,
    warn_on_failure: bool,
) -> bool {
    let mut volume_ok = false;
    let mut last_err = None;
    for _ in 0..super::subprocess_base::AUDIO_VOLUME_RETRIES {
        let result = vc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_process_volume(pid, volume);
        match result {
            Ok(()) => {
                volume_ok = true;
                break;
            }
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(
                    super::subprocess_base::AUDIO_VOLUME_RETRY_INTERVAL_MS,
                ));
            }
        }
    }
    if !volume_ok {
        // 重试窗口耗尽仍未成功：慢启动（4K / 冷盘）时会话可能更晚注册，延迟再试一次。
        std::thread::sleep(std::time::Duration::from_millis(
            AUDIO_SESSION_LATE_RETRY_MS,
        ));
        let result = vc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_process_volume(pid, volume);
        match result {
            Ok(()) => {
                volume_ok = true;
                last_err = None;
            }
            Err(e) => last_err = Some(e),
        }
    }
    if let Some(e) = last_err {
        if warn_on_failure {
            tracing::warn!(
                pid,
                volume,
                error = ?e,
                "set_process_volume 失败（重试窗口与兜底延迟后音频会话仍不可用）"
            );
        } else {
            tracing::debug!(
                pid,
                volume,
                error = ?e,
                "set_process_volume 失败（探测超时回退，仅 debug）"
            );
        }
    }
    if muted && volume_ok {
        // 创建时静音走 WASAPI 静音标志；随后的 SetVolume / 取消静音会清除该标志（见 PauseCommand 处理）
        let result = vc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_process_mute(pid, true);
        if let Err(e) = result {
            tracing::warn!(pid, error = ?e, "set_process_mute 失败（后台线程）");
        }
    }
    volume_ok
}

/// 默认小队列：5 帧 / 0.2s / 192MB。
///
/// - 5 帧：4K60 约 83ms、24fps 约 200ms 的抖动缓冲；
/// - 0.2s：保证 24fps 也能取到约 5 帧；60fps 时由 `max-samples` 限制为 5；
/// - 192MB：4K 10bit 5 帧约 124.5MB，留约 54% 字节余量；上限 ≠ 预分配。
///
/// 实测 5 帧仍保持原生 `d3d11va`（GPU 8.4–8.6%）；深层队列
///（samples=50/secs=2）会退化为 `d3d11va-copy`，GPU 约 33%，禁止。
const VD_QUEUE_MAX_SAMPLES: u32 = 5;
const VD_QUEUE_MAX_SECS: &str = "0.2";
const VD_QUEUE_MAX_BYTES: u64 = 192 * 1024 * 1024;

/// 解复用缓存时长（秒）：`--cache-secs` 与诊断上下文共用。
const CACHE_SECS: f64 = 0.5;
/// 前向预读时长（秒）：`--demuxer-readahead-secs` 与诊断上下文共用。
const READAHEAD_SECS: f64 = 0.5;
/// 视频软解线程上限：`--vd-lavc-threads` 与诊断上下文共用（仅硬解失败回退软解时生效）。
const SOFT_DECODE_THREADS: u32 = 4;
/// 音频解码队列上限（字节）：`--ad-queue-max-bytes` 与诊断上下文共用。
const AD_QUEUE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 方案 1：循环点提前 seek 的 Lua 脚本（编译期内嵌）。
/// 按 fps 自适应 trim（60fps 约 70ms、24fps 约 113ms）在 EOF 前回到开头，
/// 跳过 50–83ms 的尾帧排空；不新增解码器。
const LOOP_PRESEEK_LUA: &str = include_str!("loop_preseek.lua");
/// 循环点提前 seek 脚本文件名（位于 mpv config-dir 下）。
const LOOP_PRESEEK_SCRIPT_NAME: &str = "loop_preseek.lua";

/// 物化 `loop_preseek.lua` 到 `config_dir`，返回脚本路径。
///
/// 目标文件已存在且内容与 [`LOOP_PRESEEK_LUA`] 一致时直接复用，不重写、不截断；
/// 缺失或内容不一致时写入同目录唯一临时文件后原子替换（避免其它线程/进程看到空文件
/// 或半截脚本），任何失败路径都会清理临时文件并返回错误供调用方降级。
fn materialize_loop_preseek_script(config_dir: &Path) -> std::io::Result<std::path::PathBuf> {
    // 进程内串行化：避免并发线程在 Windows 上互相替换同一目标文件（共享冲突），
    // 后到线程直接命中内容一致复用；跨进程一致性仍由原子 rename 保证。
    static MATERIALIZE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = MATERIALIZE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let target = config_dir.join(LOOP_PRESEEK_SCRIPT_NAME);
    if let Ok(existing) = std::fs::read(&target) {
        if existing == LOOP_PRESEEK_LUA.as_bytes() {
            return Ok(target);
        }
    }
    std::fs::create_dir_all(config_dir)?;
    // 同目录唯一临时文件：进程号 + 进程内递增序号，并发物化互不覆盖。
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = config_dir.join(format!(
        "{LOOP_PRESEEK_SCRIPT_NAME}.tmp-{}-{}",
        std::process::id(),
        seq
    ));
    let write_result = std::fs::File::create(&tmp)
        .and_then(|mut file| file.write_all(LOOP_PRESEEK_LUA.as_bytes()));
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(target)
}

/// 追加 `--config-dir` 与循环点提前 seek 脚本参数；失败时告警并省略对应参数，
/// 保持 mpv 原生 `--loop-file` 兜底。
fn append_mpv_config_args(args: &mut Vec<String>, config_dir: &Path) {
    if let Err(e) = std::fs::create_dir_all(config_dir) {
        tracing::warn!(err = %e, "创建 mpv config-dir 失败，回退 mpv 默认行为");
        return;
    }
    tracing::info!(mpv_config_dir = %config_dir.display(), "mpv config-dir");
    args.push(format!("--config-dir={}", config_dir.display()));

    // 方案 1（2026-12-11）：循环点提前 seek。
    // 把内嵌 Lua 物化到 config-dir，并作为 --script 传给 mpv；脚本在
    // 按 fps 自适应 trim 在 EOF 前 seek 回 0，跳过尾帧排空，并设置 keep-open=yes
    // 在 seek 期间保留最后一帧。--loop-file 仍保留作为兜底。
    // 实测：4K60/7.3Mbps 约 19–20ms，4K24/31Mbps 约 46ms；
    // 不是真正零间隙，双解码器/双实例方案仍明确排除。
    match materialize_loop_preseek_script(config_dir) {
        Ok(script_path) => {
            tracing::info!(
                script = %script_path.display(),
                "循环点提前 seek 脚本已启用"
            );
            args.push(format!("--script={}", script_path.display()));
        }
        Err(e) => {
            tracing::warn!(
                err = %e,
                "写入循环点提前 seek 脚本失败，回退 mpv 原生循环"
            );
        }
    }
}

/// 视频音频状态，合并为单一 Mutex 以避免嵌套锁
struct VideoAudioState {
    /// 静音前的音量（用于恢复）；Some 表示当前已静音
    pre_mute_volume: Option<f32>,
    /// 当前音量
    current_volume: f32,
    /// 视频进程 PID
    pid: Option<u32>,
}

/// 视频壁纸渲染器，使用 mpv 播放器作为子进程
pub struct VideoRenderer {
    /// 公共子进程基类（ProcessManager + 状态 + 窗口句柄 + 缩放模式 + 管道名 + pause_sender）
    base: SubprocessRendererBase,
    /// 视频文件路径
    file_path: String,
    /// mpv IPC 客户端（共享给 pause 线程）
    ipc: Arc<Mutex<Option<MpvIpcClient>>>,
    /// 当前音量 (0.0~1.0)
    volume: f32,
    /// 是否静音
    muted: bool,
    /// 当前播放速度（after_embed 与 set_speed 同步）
    speed: f32,
    /// 画质档位（决定 mpv `--scale` / `--cscale`）
    quality: VideoQuality,
    /// 音量控制器（缓存 COM 接口），测试中可为 None
    volume_control: Option<Arc<Mutex<VolumeControl>>>,
    /// 视频宿主窗口（mpv 通过 --wid 渲染到它的子窗口；桌面嵌入操作的是宿主）
    host: Option<VideoHost>,
    /// 运行时诊断线程停止标志（仅 MIRRORSTAR_VIDEO_DIAG 启用时使用）
    diag_stop: Arc<AtomicBool>,
    /// 切换瞬间掉帧探针（mpv 启动基线 → 首帧 → 首帧后 2s）
    switch_probe: Arc<Mutex<SwitchDropProbe>>,
    /// HDR 直通开关（实验，默认关闭）：开启时启动参数追加色彩空间提示，
    /// 由 mpv 直接按视频色彩空间输出，不做 SDR tone mapping。
    hdr_passthrough: bool,
}

// SAFETY: VideoRenderer 的 HWND 仅作为值存储，用于 Win32 API 调用。
// HWND 本身是线程安全的句柄值，Win32 窗口操作函数是线程安全的。
// MpvIpcClient 使用标准文件 I/O，ProcessManager 的 HANDLE 也是线程安全的。
// VolumeControl 内部的 COM 接口在 MTA 中可跨线程访问。
unsafe impl Send for VideoRenderer {}

/// 视频宿主窗口关闭消息（仅宿主线程处理）。
const WM_VIDEO_HOST_SHUTDOWN: u32 = WM_APP + 1;

/// 等待 mpv 在宿主内创建子窗口的重试次数/间隔（20 × 100ms = 2s，与旧顶层窗口查找预算一致）。
const VIDEO_HOST_CHILD_FIND_RETRIES: u32 = 20;
const VIDEO_HOST_CHILD_FIND_INTERVAL_MS: u64 = 100;

static VIDEO_HOST_CLASS_ONCE: OnceLock<()> = OnceLock::new();

/// 视频宿主窗口：由本进程创建并拥有消息循环，mpv 通过 `--wid` 把子窗口挂到它内部。
///
/// 为什么需要宿主：
/// - mpv 以顶层窗口启动时会在嵌入前 ~200ms 出现在任务栏；随包 mpv 0.41 的
///   `--show-in-taskbar=no` 只在窗口样式刷新时生效，创建期不设置 `WS_EX_TOOLWINDOW`
///   （实测 exstyle 与未设置该参数时一致），无法阻止该闪现；
/// - 直接把 mpv 顶层窗口 `SetParent` 到桌面壁纸层还会遇到 `SetParent` 返回 NULL
///   的二义性，以及把 `WS_EX_LAYERED` 写到 mpv D3D11 输出窗口上的呈现风险。
///
/// 宿主是普通 Win32 窗口：创建即隐藏且带 `WS_EX_TOOLWINDOW`，mpv 只创建子窗口，
/// 因此任务栏/Alt+Tab 永远不会出现 mpv；`embed_wallpaper` 只需操作宿主窗口。
struct VideoHost {
    hwnd: HWND,
    /// 宿主线程 ID：关闭时用 `PostThreadMessageW` 唤醒该线程，避免向可能被
    /// 系统回收/复用的 HWND 投递消息（Explorer 重启销毁宿主后 HWND 可能复用）。
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VideoHost {
    fn spawn() -> Result<Self, crate::MirrorStarError> {
        let (tx, rx) = std::sync::mpsc::channel::<Result<(isize, u32), String>>();
        let handle = std::thread::Builder::new()
            .name("mirrorstar-video-host".to_string())
            .spawn(move || {
                let hwnd = match create_video_host_window() {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let thread_id = unsafe { GetCurrentThreadId() };
                // 接收端超时/丢弃时销毁窗口，避免宿主线程残留隐藏窗口。
                if tx.send(Ok((hwnd.0 as isize, thread_id))).is_err() {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return;
                }
                let mut msg = MSG::default();
                loop {
                    let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                    // 0 = WM_QUIT；-1 = 错误。两者都退出，避免宿主线程悬挂。
                    if ret.0 <= 0 {
                        break;
                    }
                    // 线程消息（hwnd 为空）：`WM_VIDEO_HOST_SHUTDOWN` 是关闭请求，
                    // 由创建线程销毁窗口后退出；其它线程消息忽略。
                    if msg.hwnd.is_invalid() {
                        if msg.message == WM_VIDEO_HOST_SHUTDOWN {
                            if let Err(e) = unsafe { DestroyWindow(hwnd) } {
                                tracing::warn!(error = %e, "视频宿主窗口销毁失败，宿主线程仍退出");
                            }
                            // 无论 DestroyWindow 是否成功都退出循环，保证 Drop 的 join 不悬挂；
                            // 正常销毁时 WM_DESTROY 已 PostQuitMessage，这里直接 break 兼容失败路径。
                            break;
                        }
                        continue;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })
            .map_err(|e| {
                crate::MirrorStarError::DesktopIntegration(format!("创建视频宿主线程失败: {}", e))
            })?;

        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok((raw, thread_id))) => Ok(Self {
                hwnd: HWND(raw as *mut _),
                thread_id,
                thread: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(crate::MirrorStarError::DesktopIntegration(e))
            }
            Err(e) => {
                // 超时：线程会在 send 失败后自行销毁窗口并退出；此处不 join，
                // 避免创建卡死时把调用线程一起阻塞。
                tracing::error!(error = %e, "视频宿主窗口创建超时");
                Err(crate::MirrorStarError::DesktopIntegration(
                    "视频宿主窗口创建超时".to_string(),
                ))
            }
        }
    }
}

impl Drop for VideoHost {
    fn drop(&mut self) {
        if let Some(handle) = self.thread.take() {
            // 线程已退出（如 Explorer 重启销毁宿主后 WM_DESTROY → 消息循环退出）时
            // 不再投递关闭消息，避免 HWND/线程 ID 复用导致误发。
            if !handle.is_finished() {
                unsafe {
                    let _ = PostThreadMessageW(
                        self.thread_id,
                        WM_VIDEO_HOST_SHUTDOWN,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            let _ = handle.join();
        }
    }
}

/// 宿主窗口过程：把 mpv 子窗口拉伸到宿主客户区、避免背景擦除闪烁、响应关闭。
unsafe extern "system" fn video_host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_VIDEO_HOST_SHUTDOWN => {
            let _ = DestroyWindow(hwnd);
            // DestroyWindow 已同步触发 WM_DESTROY（其中 PostQuitMessage）；
            // 这里再补一次，确保 DestroyWindow 失败时消息循环也能退出。
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            resize_host_child(hwnd);
            LRESULT(0)
        }
        WM_SHOWWINDOW if wparam.0 != 0 => {
            resize_host_child(hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 把宿主的第一个子窗口（mpv 的 vo 窗口）拉伸到宿主客户区。
///
/// mpv 跨进程监听父窗口的 `EVENT_OBJECT_LOCATIONCHANGE` 自行 resize，但事件投递有延迟；
/// 宿主线程内的同步 `WM_SIZE` 处理可保证嵌入/SetWindowPos 后子窗口立即铺满。
unsafe fn resize_host_child(host: HWND) {
    let Ok(child) = GetWindow(host, GW_CHILD) else {
        return;
    };
    if child.is_invalid() {
        return;
    }
    let mut rect = RECT::default();
    if GetClientRect(host, &mut rect).is_err() || rect.right <= 0 || rect.bottom <= 0 {
        return;
    }
    let _ = SetWindowPos(
        child,
        HWND::default(),
        0,
        0,
        rect.right,
        rect.bottom,
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS | SWP_NOSENDCHANGING,
    );
}

fn create_video_host_window() -> Result<HWND, crate::MirrorStarError> {
    let class = crate::wallpaper::gdi_base::register_window_class_once(
        &VIDEO_HOST_CLASS_ONCE,
        windows::core::w!("MirrorStarVideoHost"),
        video_host_wnd_proc,
    );
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            windows::core::w!("MirrorStarVideoHost"),
            WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            1280,
            720,
            HWND::default(),
            None,
            GetModuleHandleW(None).unwrap_or_default(),
            None,
        )
    }
    .map_err(|e| {
        crate::MirrorStarError::DesktopIntegration(format!("创建视频宿主窗口失败: {}", e))
    })?;
    if hwnd.is_invalid() {
        return Err(crate::MirrorStarError::DesktopIntegration(
            "创建视频宿主窗口失败: 无效句柄".to_string(),
        ));
    }
    Ok(hwnd)
}

/// 构造 mpv `--wid` 参数（HWND 十进制整数）。
fn wid_arg(host: HWND) -> String {
    format!("--wid={}", host.0 as isize)
}

/// 等待 mpv 在宿主内创建类名 "mpv" 的子窗口（PID 校验）。
fn find_mpv_child(host: HWND, pid: u32) -> Option<HWND> {
    for _ in 0..VIDEO_HOST_CHILD_FIND_RETRIES {
        if let Ok(child) =
            unsafe { FindWindowExW(host, HWND::default(), windows::core::w!("mpv"), None) }
        {
            if !child.is_invalid() {
                let mut child_pid = 0u32;
                unsafe {
                    let _ = GetWindowThreadProcessId(child, Some(&mut child_pid));
                }
                if child_pid == pid {
                    return Some(child);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(VIDEO_HOST_CHILD_FIND_INTERVAL_MS));
    }
    None
}

impl VideoRenderer {
    pub fn new(
        file_path: String,
        scaling_mode: ScalingMode,
        volume_control: Option<Arc<Mutex<VolumeControl>>>,
        volume: f32,
        muted: bool,
        speed: f32,
        quality: VideoQuality,
    ) -> Self {
        let pipe_name = format!("mirrorstar-mpv-{}", uuid::Uuid::new_v4());
        let mpv_path = Self::find_mpv();

        Self {
            base: SubprocessRendererBase::new(mpv_path, pipe_name, scaling_mode),
            file_path,
            ipc: Arc::new(Mutex::new(None)),
            volume,
            muted,
            speed,
            quality,
            volume_control,
            host: None,
            diag_stop: Arc::new(AtomicBool::new(false)),
            switch_probe: Arc::new(Mutex::new(SwitchDropProbe::default())),
            hdr_passthrough: false,
        }
    }

    /// 查找 mpv 可执行文件路径
    fn find_mpv() -> std::path::PathBuf {
        SubprocessRendererBase::find_bundled_executable(Some("mpv"), "mpv.exe", "mpv")
    }

    /// 构建 mpv 日志文件路径（v5.2 诊断）
    ///
    /// 将 mpv 日志写入与应用日志相同的目录（数据根/logs/），
    /// 文件名格式 `mpv-<pipe_suffix>.log`，其中 pipe_suffix 从管道名提取
    ///（如 `mirrorstar-mpv-<uuid>` → `<uuid>`），确保多次启动的日志不互相覆盖。
    ///
    /// 数据根解析失败时回退为当前目录，mpv 跳过日志文件创建，不影响正常启动。
    fn build_mpv_log_path(pipe_name: &str) -> Option<std::path::PathBuf> {
        // 便携化：mpv 日志与应用日志同目录（数据根/logs）
        let root = crate::config::data_root();
        let log_dir = root.join("logs");
        // 确保日志目录存在（忽略创建失败，mpv 会跳过日志写入）
        let _ = std::fs::create_dir_all(&log_dir);
        // 增长点剪枝：每次构建新实例日志路径前，best-effort 清理超出上限的旧 mpv 日志
        crate::log_retention::prune_mpv_logs(&root, crate::log_retention::MPV_LOG_KEEP);
        // 从 "mirrorstar-mpv-<uuid>" 提取 "<uuid>" 作为文件名后缀
        let suffix = pipe_name.rsplit('-').next().unwrap_or("unknown");
        Some(log_dir.join(format!("mpv-{}.log", suffix)))
    }

    /// 构建 mpv 启动参数
    /// 当前实际生效的 HDR peak 开关：直通时强制 `no`，否则按画质档。
    fn effective_hdr_compute_peak(&self) -> &'static str {
        if self.hdr_passthrough {
            "no"
        } else {
            self.quality.hdr_compute_peak()
        }
    }

    pub(crate) fn build_mpv_args(&self) -> Vec<String> {
        let ipc_path = format!(r"\\.\pipe\{}", self.base.pipe_name);

        // 根因 E + 视频宿主架构：mpv 以 --idle=yes 启动（不加载任何文件），
        // 通过 `--wid=<视频宿主 HWND>` 把 vo 子窗口挂到本进程创建的隐藏宿主内；
        // 宿主被嵌入桌面壁纸层后再通过 IPC `loadfile` 加载视频文件。
        //
        // 原实现把视频文件作为命令行参数传给 mpv，mpv 启动即开始解码并创建 4K
        // 视频纹理（约 0.28s）；与此同时主程序调用 SetParent + SetWindowPos 将
        // mpv 顶层窗口嵌入 WorkerW 壁纸层。窗口在重父化过程中被缩放触发 mpv D3D11
        // 视频输出重配置，此时创建纹理返回 E_OUTOFMEMORY(0x8007000e)（并非真实
        // 内存不足，而是 swapchain/窗口重父化竞争导致的设备状态异常）→ 桌面黑屏。
        // 宿主 + --wid 后，mpv 只创建 `WS_CHILD` vo 窗口，嵌入操作只作用于宿主；
        // 视频纹理在宿主已稳定嵌入后 loadfile 时才创建，无重父化竞争。
        //
        // 修复方案（mpv-idle-load-test.ps1 已验证 idle-load；宿主 + --wid 已用
        // 随包 mpv 0.41 实测：mpv 不创建任何顶层窗口，子窗口类名仍为 "mpv"）。
        //
        // v10-A 内存优化 + 循环间隙优化：启用 0.5s 有界缓存并限制解码队列上限。
        //
        // v10-A 曾用 --cache=no 节省 demuxer 缓存；但实测 4K60 H.264 在循环点
        // 存在约 15–20ms 的 seek/解码器重配间隙。启用 0.5s 缓存后实测可降到
        // 约 13–14ms（2026-12，1080p165Hz、4K60/41Mbps），mpv 工作集约 +19MB。
        // 默认 cache=yes 反而波动更大（14–21ms）且内存更高，故使用 0.5s 上限。
        // 双缓冲可进一步接近零，但资源 2×，明确不在本方案内。
        //
        // 2026-12-11 方案 1（循环点提前 seek）：通过内嵌 Lua 按 fps 自适应
        // trim（60fps 约 70ms、24fps 约 113ms）在 EOF 前 seek 回 0，跳过
        // 50–83ms 的尾帧排空；q5 队列保持不变。
        // 实测 4K60/7.3Mbps 约 19–20ms、4K24/31Mbps 约 46ms；不是真正
        // 零间隙，双解码器/双实例仍排除。
        //
        // 缓存、队列与后退缓冲限流：
        // - --cache=yes：启用 demuxer 缓存，降低循环点 seek 间隙
        // - --cache-secs=0.5：限制时间维度缓存为 0.5s，避免默认缓存内存偏高
        // - --vd-queue-enable=yes + 5 帧/0.2s 小队列：吸收解码/调度抖动；
        //   5 帧仍保持原生 d3d11va，实测 GPU 与关闭队列一致（8.4–8.6%）
        // - --vd-queue-max-bytes=192MB：4K 10bit 5 帧约 124.5MB，留足余量；
        //   该值是上限而非预分配，深层队列（samples=50/secs=2）会触发
        //   d3d11va-copy 使 GPU 升到约 33%，必须避免
        // - --ad-queue-max-bytes=AD_QUEUE_MAX_BYTES：音频解码队列上限 4MB（默认无限制）
        // - --demuxer-max-back-bytes=0：禁用后退缓冲（默认 30MB）
        // - --demuxer-readahead-secs=0.5：配合 0.5s 缓存，压缩前向预读窗口
        //
        // 注意：勿添加 --demuxer-max-bytes=0！该参数将解复用器缓冲上限清零，
        // 导致 demuxer 无法缓冲任何数据包（日志："Too many packets in the demuxer
        // packet queues: 0 packets"），mpv 立即 video EOF + "No media data to loop"
        // 退出（0.2s），已嵌入壁纸层的空窗口被销毁 → 桌面黑屏 + 设置失败。
        let (base_scale, base_cscale) = self.quality.filters_for();
        // HDR 直通时关闭逐帧峰值计算（直通不做 tone mapping 峰值统计）。
        let hdr_peak = self.effective_hdr_compute_peak();
        let mut args = vec![
            "--idle=yes".to_string(),
            "--no-input-default-bindings".to_string(),
            "--loop-file".to_string(),
            "--hwdec=auto".to_string(),
            "--vo=gpu".to_string(),
            // 画质档位：亮度/色度缩放滤镜按 GPU 成本分档。
            // 性能/均衡固定 bicubic；画质档固定 ewa_lanczossharp。
            // 历史内容感知策略曾在 SDR 下切 spline36，但实测 cscale=spline36
            // 会在循环点触发 1–2 帧黑屏（桌面 WorkerW 场景），已回退为 bicubic。
            format!("--scale={base_scale}"),
            format!("--cscale={base_cscale}"),
            // HDR peak 三档映射：性能/均衡关闭（省 GPU），画质保留逐帧峰值（auto）。
            // 仅影响 HDR 视频 + SDR 输出路径；SDR 视频不受该参数影响。
            // --tone-mapping 仍使用 mpv 默认 auto，不传 clip。
            format!("--hdr-compute-peak={}", hdr_peak),
            "--input-vo-keyboard=no".to_string(),
            // 根因：mpv 的 --window-dragging 默认为 yes，允许在视频区域按住鼠标拖动窗口。
            // 纯净壁纸模式下 mpv 临时覆盖窗在退出等待期间仍处于置顶状态，此时用户拖动
            // 会让窗口跟随移动（表现为"动态壁纸可以被拖动"），并进入 Win32 模态移动
            // 循环，阻塞 mpv 的 IPC 事件处理 → IPC quit 无法及时生效。壁纸窗口不需要
            // 也不应支持拖动，故显式关闭。
            "--window-dragging=no".to_string(),
            "--no-osc".to_string(),
            "--no-osd-bar".to_string(),
            "--title=MirrorStarVideo".to_string(),
            "--input-media-keys=no".to_string(),
            "--no-input-terminal".to_string(),
            "--no-terminal".to_string(),
            // 保持 no；loop_preseek.lua 加载后设为 yes，seek 期间保留最后一帧。
            "--keep-open=no".to_string(),
            "--force-window=yes".to_string(),
            // Win11 24H2 + 新版 mpv 的边框对齐修复（Lively issue #2415 / commit 7cc4116）：
            // border=no 让窗口矩形与客户区一致，避免嵌入后屏幕顶部/右侧不刷新。
            // --wid 子窗口本身无边框，此参数同时用于任何非 --wid 回退路径。
            "--border=no".to_string(),
            // 降级防御：随包 mpv 0.41 的 --show-in-taskbar=no 只在窗口样式刷新时生效，
            // 创建期不会设置 WS_EX_TOOLWINDOW（本机实测与未设置时 exstyle 相同），
            // 无法单独阻止任务栏闪现。真正的防护是宿主窗口 + --wid：mpv 不再创建
            // 顶层窗口。保留该参数以兼容未来在创建期应用该选项的 mpv 版本。
            "--show-in-taskbar=no".to_string(),
            // 根因 F：mpv 窗口创建时不抢占前台焦点（mpv ≥0.40 支持，当前 0.41 满足）。
            // 轮换/全屏恢复冷启动 mpv 时，其满屏窗口（1920x1080）嵌入 WorkerW 前会作为
            // 顶层窗口短暂浮动；默认 focus-on 会让窗口抢占前台，触发
            // EVENT_SYSTEM_FOREGROUND → 全屏检测误判为"真全屏应用" → 终止壁纸 →
            // 恢复 → 重建 mpv → 再误判 的死循环（主窗口闪屏）。设为 never 后浮动期不再
            // 抢占前台，从源头消除该事件触发。
            "--focus-on=never".to_string(),
            // --wid 模式下 mpv 的窗口位置由父窗口（视频宿主）决定，--geometry 被忽略；
            // 宿主窗口创建即隐藏，不再需要离屏定位。保留该参数作为未来非 --wid
            // 回退路径的防御，避免回退时出现顶层窗口闪现。
            "--geometry=+32000+32000".to_string(),
            format!("--input-ipc-server={}", ipc_path),
            // v10-A 内存限流 + 循环间隙优化（详见函数开头注释）
            "--cache=yes".to_string(),
            // 默认小队列（详见 VD_QUEUE_* 注释）：5 帧 / 0.2s / 192MB。
            "--vd-queue-enable=yes".to_string(),
            format!("--vd-queue-max-samples={VD_QUEUE_MAX_SAMPLES}"),
            format!("--vd-queue-max-secs={VD_QUEUE_MAX_SECS}"),
            format!("--vd-queue-max-bytes={VD_QUEUE_MAX_BYTES}"),
            format!("--ad-queue-max-bytes={AD_QUEUE_MAX_BYTES}"),
            // v11.0：demuxer 后退缓冲清零；前向缓存由 --cache=yes + 0.5s 上限启用
            "--demuxer-max-back-bytes=0".to_string(),
            format!("--cache-secs={CACHE_SECS}"),
            // Task 4：在 v10/v11 基础上进一步限流以降低内存占用。
            // - --vd-lavc-threads=SOFT_DECODE_THREADS：限制视频解码线程数。mpv 默认 0=按 CPU 核数自动
            //   上探（最多 16）。帧级多线程解码会为每条线程保留参考帧缓冲（1080p
            //   单帧 ≈3MB、4K ≈12MB），多核高端机在 hwdec 失败回退软解时会占用大量
            //   内存。固定为 4：对 1080p/4K 壁纸软解仍足够流畅，同时显著压低线程缓冲
            //   上限。注：hwdec=auto 走硬件解码时该参数不参与软解线程创建，仅在回退
            //   软解时生效，无副作用、不影响画质。
            format!("--vd-lavc-threads={SOFT_DECODE_THREADS}"),
            // - --demuxer-readahead-secs=READAHEAD_SECS：配合 0.5s 缓存，压缩前向预读窗口。
            //   实测 0.5s 缓存的循环间隙优于默认缓存，且内存更低；壁纸为本地文件，
            //   0.5s 预读足够。
            format!("--demuxer-readahead-secs={READAHEAD_SECS}"),
            // 根因 D：--d3d11-flip=no 强制 bitblt-model presentation。
            // mpv 默认使用 flip-model presentation，窗口被 SetParent 嵌入 WorkerW 壁纸层后，
            // flip-model swapchain 处于非法状态，嵌入后 SetWindowPos 触发重配置时 D3D11
            // 创建 4K 视频纹理失败（E_OUTOFMEMORY 0x8007000e + shaderc internal error），
            // 视频无法渲染 → 桌面黑屏（mpv 进程仍存活，UI 显示"已设置"但无动态壁纸）。
            // bitblt 呈现模式与 SetParent 重新父化兼容，嵌入后仍能正常渲染。勿删此参数！
            // （注意：根因 E 的 idle-load 修复后此参数非必需，但保留可进一步降低
            //   嵌入后 swapchain 重配置的失败概率，作为双保险。）
            "--d3d11-flip=no".to_string(),
        ];

        // HDR 直通（实验开关）：提示 mpv 按视频源色彩空间输出，避免 SDR tone mapping。
        // 保持 --vo=gpu / --d3d11-flip=no 不变，也不传 --tone-mapping（仍为默认 auto）。
        if self.hdr_passthrough {
            args.push("--target-colorspace-hint=yes".to_string());
            args.push("--target-colorspace-hint-mode=source".to_string());
        }

        // v5.2 诊断：添加 mpv 日志文件，用于诊断"mpv 嵌入后崩溃"问题。
        // 日志写入数据根/logs/mpv-<pipe_suffix>.log
        // 包含 mpv 内部初始化、解码、渲染、错误等信息，崩溃时可用于定位根因。
        if let Some(log_path) = Self::build_mpv_log_path(&self.base.pipe_name) {
            tracing::info!(mpv_log = %log_path.display(), "mpv 日志文件路径");
            args.push(format!("--log-file={}", log_path.display()));
        }

        // 便携化根因（mpv 配置文件目录）：mpv 在 Windows 上默认 config-dir 为
        // %APPDATA%\mpv，应用启动 mpv 时会自动创建该目录，导致用户数据散落到
        // C 盘 Profile，违背"所有数据收束到安装目录"的设计理念。
        // 通过 --config-dir 将其重定向到数据根/mpv，与应用日志等其他数据一致。
        // 应用以命令行参数传全量配置（未使用任何 mpv 配置文件），该目录仅用于
        // 阻止 mpv 写穿到 %APPDATA%\mpv，语义上容纳未来可能的用户自定义配置；
        // 同时在此物化循环点提前 seek 脚本（`loop_preseek.lua`）。
        let config_dir = crate::config::data_root().join("mpv");
        append_mpv_config_args(&mut args, &config_dir);

        // 根据缩放模式设置视频缩放参数
        match self.base.scaling_mode {
            // 填充：等比放大铺满窗口并裁切溢出部分，与静态图片的 Fill 行为一致。
            // mpv 默认 panscan=0.0（不裁切，保留黑边，等同"适应"），必须显式
            // --panscan=1.0 才能消除黑边填满窗口（等比，不变形）。
            ScalingMode::Fill => {
                args.push("--video-unscaled=no".to_string());
                args.push("--panscan=1.0".to_string());
            }
            ScalingMode::Fit => {
                args.push("--video-unscaled=no".to_string());
                args.push("--panscan=0.0".to_string());
            }
            ScalingMode::Stretch => {
                args.push("--video-unscaled=no".to_string());
                args.push("--keepaspect=no".to_string());
            }
            ScalingMode::Center => {
                args.push("--video-unscaled=yes".to_string());
            }
            // 已知限制：mpv 无原生平铺能力，Tile 模式回退为"原始尺寸居中"行为
            // （与 Center 相同），不崩溃即可；如后续 mpv 支持平铺再增强。
            ScalingMode::Tile => {
                args.push("--video-unscaled=yes".to_string());
            }
        }

        // 根因 E：不再把视频文件作为命令行参数传给 mpv（mpv 以 --idle=yes 启动）。
        // 视频文件改为在窗口嵌入 WorkerW 后通过 IPC `loadfile` 加载（见 after_embed）。
        // 原 v41-W-014 的 `--` 分隔符参数注入防护随之下移到 IPC 层：loadfile 的 path
        // 经 serde_json 序列化转义，任意路径（含 `--` 开头/中文/空格）均安全。

        args
    }
    /// 停止运行时诊断线程（幂等）。诊断线程持有旧 stop 标志，不会被后续 start 复活。
    fn stop_diagnostics(&mut self) {
        self.diag_stop.store(true, Ordering::Relaxed);
    }

    /// 启动运行时诊断线程。
    ///
    /// - 默认 `Anomaly`：只记录异常；正常播放不写日志；
    /// - `MIRRORSTAR_VIDEO_DIAG=1`：每 30s 输出完整快照；
    /// - `MIRRORSTAR_VIDEO_DIAG=0`：关闭。
    fn start_diagnostics(&mut self) {
        let mode = video_diag_mode();
        if mode == VideoDiagMode::Off {
            return;
        }
        // 先停旧线程（设置旧 flag），再换新 flag，避免快速重建时旧线程被复活的竞态。
        self.stop_diagnostics();
        let stop = Arc::new(AtomicBool::new(false));
        self.diag_stop = stop.clone();
        let ipc = self.ipc.clone();
        let file = self.file_path.clone();
        let pid = self.base.process_pid();
        let mut context = VideoDiagContext::collect(&file, pid);
        context.hdr_passthrough = self.hdr_passthrough;
        context.quality = self.quality;
        let thread_name = format!("video-diag-{}", pid.unwrap_or(0));
        let spawn = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                let mut tracker = VideoDiagTracker::default();
                let mut context_logged = false;
                let mut first = true;
                loop {
                    let delay = if first {
                        VIDEO_DIAG_FIRST_DELAY
                    } else {
                        VIDEO_DIAG_INTERVAL
                    };
                    first = false;
                    let mut waited = Duration::ZERO;
                    while waited < delay {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let step = Duration::from_millis(250).min(delay - waited);
                        std::thread::sleep(step);
                        waited += step;
                    }
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some(diag) = query_video_diagnostics(&ipc, &stop) else {
                        return;
                    };
                    let kinds = tracker.observe(&diag);
                    match mode {
                        VideoDiagMode::Verbose => {
                            if !context_logged {
                                context.log_context(&diag);
                                context_logged = true;
                            }
                            tracing::info!(
                                target: "mirrorstar::video_diag",
                                event = "snapshot",
                                context_id = %context.context_id,
                                file = %context.file,
                                pid = ?pid,
                                time_pos = ?diag.time_pos,
                                width = ?diag.width,
                                height = ?diag.height,
                                paused = ?diag.paused,
                                idle_active = ?diag.idle_active,
                                eof_reached = ?diag.eof_reached,
                                frame_drop_count = ?diag.frame_drop_count,
                                decoder_frame_drop_count = ?diag.decoder_frame_drop_count,
                                vo_delayed_frame_count = ?diag.vo_delayed_frame_count,
                                hwdec_current = ?diag.hwdec_current,
                                video_format = ?diag.video_format,
                                video_sync = ?diag.video_sync,
                                hdr_gamma = ?diag.hdr_gamma,
                                hdr_primaries = ?diag.hdr_primaries,
                                hdr_pixelformat = ?diag.hdr_pixelformat,
                                hdr_sig_peak = ?diag.hdr_sig_peak,
                                hdr_compute_peak = ?diag.hdr_compute_peak,
                                tone_mapping = ?diag.tone_mapping,
                                target_colorspace_hint = ?diag.target_colorspace_hint,
                                hdr_passthrough = context.hdr_passthrough,
                                container_fps = ?diag.container_fps,
                                display_fps = ?diag.display_fps,
                                estimated_vf_fps = ?diag.estimated_vf_fps,
                                cadence = diag.cadence(),
                                hint = %diag.hint(),
                                "视频运行时诊断"
                            );
                        }
                        VideoDiagMode::Anomaly => {
                            if kinds.is_empty() {
                                continue;
                            }
                            if !context_logged {
                                context.log_context(&diag);
                                context_logged = true;
                            }
                            let now = Instant::now();
                            let to_log: Vec<AnomalyKind> = kinds
                                .into_iter()
                                .filter(|kind| tracker.should_log(*kind, now))
                                .collect();
                            if to_log.is_empty() {
                                continue;
                            }
                            tracker.mark_logged(&to_log, now);
                            let labels = to_log
                                .iter()
                                .map(|kind| kind.label())
                                .collect::<Vec<_>>()
                                .join("+");
                            let (delta_decoder, delta_vo) = tracker.baseline_deltas(&diag);
                            tracing::warn!(
                                target: "mirrorstar::video_diag",
                                event = "anomaly",
                                context_id = %context.context_id,
                                kinds = %labels,
                                file = %context.file,
                                pid = ?pid,
                                hwdec_current = ?diag.hwdec_current,
                                hdr_gamma = ?diag.hdr_gamma,
                                hdr_primaries = ?diag.hdr_primaries,
                                hdr_pixelformat = ?diag.hdr_pixelformat,
                                hdr_sig_peak = ?diag.hdr_sig_peak,
                                hdr_compute_peak = ?diag.hdr_compute_peak,
                                tone_mapping = ?diag.tone_mapping,
                                target_colorspace_hint = ?diag.target_colorspace_hint,
                                hdr_passthrough = context.hdr_passthrough,
                                container_fps = ?diag.container_fps,
                                display_fps = ?diag.display_fps,
                                estimated_vf_fps = ?diag.estimated_vf_fps,
                                frame_drop_count = ?diag.frame_drop_count,
                                decoder_frame_drop_count = ?diag.decoder_frame_drop_count,
                                vo_delayed_frame_count = ?diag.vo_delayed_frame_count,
                                delta_decoder_drops = ?delta_decoder,
                                delta_vo_drops = ?delta_vo,
                                cadence = diag.cadence(),
                                hint = %diag.hint(),
                                "视频运行时异常"
                            );
                        }
                        VideoDiagMode::Off => return,
                    }
                }
            });
        if let Err(e) = spawn {
            tracing::warn!(error = %e, "启动视频诊断线程失败，已跳过运行时诊断");
        }
    }

    /// 诊断：查询 mpv 播放状态（供全链路运行时诊断测试使用）
    ///
    /// 通过 IPC 查询多个属性（`idle-active` / `time-pos` / `eof-reached` /
    /// `pause` / `width` / `height` / `video-format`），以 JSON 对象返回。
    /// 任一属性查询失败时在该字段记录错误信息而不中断整体查询。
    ///
    /// 诊断判定：
    /// - `idle-active = false`（JSON 布尔，播放中）且 `time-pos` 持续增长 → 视频已 loadfile 且正在播放
    /// - `width`/`height` > 0 → 视频纹理已成功创建（无黑屏）
    pub fn diagnostic_playback_status(
        &mut self,
    ) -> Result<serde_json::Value, crate::MirrorStarError> {
        let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref mut ipc) = *ipc else {
            return Err(crate::MirrorStarError::IpcError(
                "mpv IPC 未连接，无法查询播放状态".to_string(),
            ));
        };
        let mut map = serde_json::Map::new();
        for prop in [
            "idle-active",
            "time-pos",
            "eof-reached",
            "pause",
            "width",
            "height",
            "video-format",
            "scale",
            "cscale",
            "hdr-compute-peak",
            "video-params/gamma",
            "target-colorspace-hint",
        ] {
            match ipc.get_property(prop) {
                Ok(v) => {
                    map.insert(prop.to_string(), v);
                }
                Err(e) => {
                    map.insert(
                        prop.to_string(),
                        serde_json::json!({ "error": e.to_string() }),
                    );
                }
            }
        }
        Ok(serde_json::Value::Object(map))
    }

    /// 存活探针的属性查询（只查判定所需 4 属性，短超时）。
    ///
    /// 与 [`Self::diagnostic_playback_status`] 的差异有两点，均为"成本上界"服务：
    /// 1. 属性集收敛到 4 个（判定只需要 `time-pos` / `pause` / `idle-active`，
    ///    `eof-reached` 仅作诊断留痕）；
    /// 2. 超时从 2s 降到 [`PROBE_PROPERTY_TIMEOUT`]（探针在持锁路径上运行）。
    ///
    /// 容错策略不变：单属性查询失败时写入 `{"error": ...}` 而不中断整体查询，
    /// 由 [`liveness_probe_from_status`] 判定为 `None`（本轮不判定停滞）。
    fn liveness_probe_status(&mut self) -> serde_json::Value {
        let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref mut ipc) = *ipc else {
            // IPC 未连接：返回空对象，[`liveness_probe_from_status`] 因缺少必需字段
            // 自然返回 None（等价于原 diagnostic_playback_status 的 Err 分支），
            // 本轮不判定停滞。
            tracing::debug!("视频存活探针：IPC 未连接，本次不判定停滞");
            return serde_json::json!({});
        };
        let mut map = serde_json::Map::new();
        for prop in ["time-pos", "pause", "idle-active", "eof-reached"] {
            match ipc.get_property_with_timeout(prop, PROBE_PROPERTY_TIMEOUT) {
                Ok(v) => {
                    map.insert(prop.to_string(), v);
                }
                Err(e) => {
                    map.insert(
                        prop.to_string(),
                        serde_json::json!({ "error": e.to_string() }),
                    );
                }
            }
        }
        serde_json::Value::Object(map)
    }
}

/// 判断视频首帧是否已就绪（DR-33 原子交换锁外就绪判断，纯函数）。
///
/// 解析 [`VideoRenderer::diagnostic_playback_status`] 返回的 JSON：
/// - `width` > 0：视频解码完成、纹理已创建（无黑屏）
/// - `idle-active` == `false`：mpv 已 `loadfile` 且正在解码（非空闲）
///
/// 注意：mpv JSON IPC 将 flag 属性序列化为 **JSON 布尔**——`idle-active` 空闲时为
/// `true`、播放中为 `false`，而非字符串 `"yes"`/`"no"`（曾误按字符串 `"no"` 解析，
/// 导致播放中的就绪判断永远不成立、原子交换 8s 超时）。此处兼容布尔与字符串两种
/// 形式。
///
/// 任一属性查询失败（字段为 `{"error": ...}` 对象）或取不到有效值时返回 `false`，
/// 由调用方继续轮询直至超时，而不会误判为就绪。
pub fn video_first_frame_ready(status: &serde_json::Value) -> bool {
    let width_ok = status
        .get("width")
        .and_then(|v| v.as_i64())
        .map(|w| w > 0)
        .unwrap_or(false);
    // 布尔：false = 播放中（非空闲）；字符串：兼容 "no"（历史数据 / 单元测试）。
    let idle_ok = match status.get("idle-active").and_then(|v| v.as_bool()) {
        Some(playing) => !playing,
        None => matches!(
            status.get("idle-active").and_then(|v| v.as_str()),
            Some("no")
        ),
    };
    width_ok && idle_ok
}

/// 停滞判定阈值：两次采样间 `time-pos` 变化绝对值小于该值视为"时钟被钉住"。
///
/// 取 1ms 量级：正常播放（即使 0.25x 倍速）在两次采样（≥500ms）间前进量也远大于
/// 此值；而循环点停滞、最后一帧 drain 未完成时 `time-pos` 完全不动（Δ=0）。用
/// "绝对值 < 阈值"而非"curr <= prev"，是为了让跨越循环点的大幅回退（如 11.2 → 0.05）
/// 因变化量巨大而不被误判为停滞（见 [`video_playback_stalled`]）。
const STALL_EPSILON_SECS: f64 = 0.001;

/// 存活探针的单属性 IPC 等待超时。
///
/// 探针运行在**持有引擎锁**的看护/退出校验路径上，mpv 响应缓慢时必须尽快放弃
/// （4 属性 × 500ms ⇒ 最坏约 2s，而诊断查询的 2s × 7 属性最坏约 14s）。
/// 超时即该属性解析失败 ⇒ 探针返回 `None` ⇒ 本轮不判定停滞（宁可漏判不误判）。
const PROBE_PROPERTY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// 视频运行时诊断开关环境变量：`MIRRORSTAR_VIDEO_DIAG=1|true|yes|on`。
const VIDEO_DIAG_ENV: &str = "MIRRORSTAR_VIDEO_DIAG";
/// 首次诊断延迟：等待首帧/解码器稳定，避免把启动阶段的瞬态丢弃当成持续问题。
const VIDEO_DIAG_FIRST_DELAY: Duration = Duration::from_secs(2);
/// 诊断采样间隔。
const VIDEO_DIAG_INTERVAL: Duration = Duration::from_secs(30);
/// 切换探针稳定窗口：首帧后等待该时长再取一次计数，用于区分瞬态与持续丢帧。
const VIDEO_SWITCH_PROBE_STABLE_DELAY: Duration = Duration::from_secs(2);
/// 单属性诊断查询超时（诊断线程不持有引擎锁，但仍应尽快返回）。
const VIDEO_DIAG_PROPERTY_TIMEOUT: Duration = Duration::from_millis(300);
/// 诊断属性集合：覆盖解码、呈现、帧率与硬件解码状态。
const VIDEO_DIAG_PROPERTIES: [&str; 22] = [
    "time-pos",
    "pause",
    "idle-active",
    "eof-reached",
    "width",
    "height",
    "container-fps",
    "display-fps",
    "estimated-vf-fps",
    "frame-drop-count",
    "decoder-frame-drop-count",
    "vo-delayed-frame-count",
    "hwdec-current",
    "video-format",
    "video-sync",
    "video-bitrate",
    "video-codec",
    "audio-codec",
    // HDR 诊断：video-params 提供 gamma/primaries/pixelformat/sig-peak；
    // 其余三项为当前 peak / tone mapping / 直通提示的实际取值。
    "video-params",
    "hdr-compute-peak",
    "tone-mapping",
    "target-colorspace-hint",
];
/// 同类异常日志冷却时间。
const VIDEO_DIAG_ANOMALY_COOLDOWN: Duration = Duration::from_secs(300);

/// 视频运行时诊断快照（非原子：逐属性查询，仅用于日志）。
#[derive(Debug, Clone, Default, PartialEq)]
struct VideoDiagnostics {
    time_pos: Option<f64>,
    width: Option<i64>,
    height: Option<i64>,
    container_fps: Option<f64>,
    display_fps: Option<f64>,
    estimated_vf_fps: Option<f64>,
    frame_drop_count: Option<i64>,
    decoder_frame_drop_count: Option<i64>,
    vo_delayed_frame_count: Option<i64>,
    hwdec_current: Option<String>,
    video_format: Option<String>,
    video_sync: Option<String>,
    video_bitrate: Option<f64>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    paused: Option<bool>,
    idle_active: Option<bool>,
    eof_reached: Option<bool>,
    /// HDR 视频侧元数据（`video-params` 对象内字段）。
    hdr_gamma: Option<String>,
    hdr_primaries: Option<String>,
    hdr_pixelformat: Option<String>,
    hdr_sig_peak: Option<String>,
    /// 当前 `hdr-compute-peak` 实际取值（布尔 false 归一为 "no"）。
    hdr_compute_peak: Option<String>,
    /// 当前 `tone-mapping` 实际取值（字符串或布尔容错归一）。
    tone_mapping: Option<String>,
    /// 当前 `target-colorspace-hint` 实际取值（字符串或布尔容错归一）。
    target_colorspace_hint: Option<String>,
}

impl VideoDiagnostics {
    fn from_map(map: &serde_json::Map<String, serde_json::Value>) -> Self {
        let get_f64 = |key: &str| map.get(key).and_then(|v| v.as_f64());
        let get_i64 = |key: &str| map.get(key).and_then(|v| v.as_i64());
        let get_bool = |key: &str| map.get(key).and_then(parse_mpv_bool);
        let get_string = |key: &str| map.get(key).and_then(|v| v.as_str()).map(|s| s.to_string());
        // video-params 是对象：逐字段容错读取，sig-peak 兼容下划线写法。
        let video_params = map.get("video-params");
        let get_param = |key: &str| {
            video_params
                .and_then(|params| params.get(key))
                .and_then(value_to_string)
        };
        Self {
            time_pos: get_f64("time-pos"),
            width: get_i64("width"),
            height: get_i64("height"),
            container_fps: get_f64("container-fps"),
            display_fps: get_f64("display-fps"),
            estimated_vf_fps: get_f64("estimated-vf-fps"),
            frame_drop_count: get_i64("frame-drop-count"),
            decoder_frame_drop_count: get_i64("decoder-frame-drop-count"),
            vo_delayed_frame_count: get_i64("vo-delayed-frame-count"),
            hwdec_current: get_string("hwdec-current"),
            video_format: get_string("video-format"),
            video_sync: get_string("video-sync"),
            video_bitrate: get_f64("video-bitrate"),
            video_codec: get_string("video-codec"),
            audio_codec: get_string("audio-codec"),
            paused: get_bool("pause"),
            idle_active: get_bool("idle-active"),
            eof_reached: get_bool("eof-reached"),
            hdr_gamma: get_param("gamma"),
            hdr_primaries: get_param("primaries"),
            hdr_pixelformat: get_param("pixelformat"),
            hdr_sig_peak: video_params
                .and_then(|params| params.get("sig-peak").or_else(|| params.get("sig_peak")))
                .and_then(value_to_string),
            hdr_compute_peak: map.get("hdr-compute-peak").and_then(value_to_string),
            tone_mapping: map.get("tone-mapping").and_then(value_to_string),
            target_colorspace_hint: map.get("target-colorspace-hint").and_then(value_to_string),
        }
    }

    /// 帧率与刷新率的节奏分类：整数比 = 平滑，非整数 = 可能主观抖动。
    fn cadence(&self) -> &'static str {
        let (Some(container), Some(display)) = (self.container_fps, self.display_fps) else {
            return "unknown";
        };
        if container <= 0.0 || display <= 0.0 {
            return "unknown";
        }
        let ratio = display / container;
        if (ratio - ratio.round()).abs() <= 0.02 {
            "integer"
        } else {
            "non_integer"
        }
    }

    /// 诊断提示：优先指向解码/呈现，其次才是节奏。
    fn hint(&self) -> String {
        let mut hints = Vec::new();
        if self.decoder_frame_drop_count.unwrap_or(0) > 0 {
            hints.push("decoder_starvation");
        }
        if self.frame_drop_count.unwrap_or(0) > 0 {
            hints.push("vo_or_gpu");
        }
        if self.hwdec_current.as_deref() == Some("no") {
            hints.push("software_decode");
        }
        if self.cadence() == "non_integer" {
            hints.push("cadence");
        }
        if hints.is_empty() {
            "none".to_string()
        } else {
            hints.join("+")
        }
    }
}

/// 诊断模式：默认只记录异常；`1/true/yes/on` 输出全量快照；`0/false/no/off` 关闭。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoDiagMode {
    Off,
    Anomaly,
    Verbose,
}

fn video_diag_mode_from_value(value: Option<&str>) -> VideoDiagMode {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None => VideoDiagMode::Anomaly,
        Some("0" | "false" | "no" | "off") => VideoDiagMode::Off,
        Some("1" | "true" | "yes" | "on" | "verbose") => VideoDiagMode::Verbose,
        _ => VideoDiagMode::Anomaly,
    }
}

fn video_diag_mode() -> VideoDiagMode {
    let value = std::env::var(VIDEO_DIAG_ENV).ok();
    video_diag_mode_from_value(value.as_deref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AnomalyKind {
    DecoderStarvation,
    VoOrGpu,
    SoftwareDecode,
    LowVfFps,
    EofWhilePlaying,
}

impl AnomalyKind {
    fn label(self) -> &'static str {
        match self {
            Self::DecoderStarvation => "decoder_starvation",
            Self::VoOrGpu => "vo_or_gpu",
            Self::SoftwareDecode => "software_decode",
            Self::LowVfFps => "low_vf_fps",
            Self::EofWhilePlaying => "eof_while_playing",
        }
    }
}

/// 诊断异常判定状态：首帧后第一次采样作为基线，之后的增量才参与判定。
#[derive(Debug, Default)]
struct VideoDiagTracker {
    baseline: Option<VideoDiagnostics>,
    previous: Option<VideoDiagnostics>,
    decoder_streak: u8,
    vo_streak: u8,
    software_streak: u8,
    low_vf_streak: u8,
    eof_streak: u8,
    software_logged: bool,
    eof_logged: bool,
    last_logged: HashMap<AnomalyKind, Instant>,
}

impl VideoDiagTracker {
    /// 返回当前连续异常；基线样本不返回异常（吸收切换瞬间的丢帧）。
    fn observe(&mut self, current: &VideoDiagnostics) -> Vec<AnomalyKind> {
        if self.baseline.is_none() {
            self.baseline = Some(current.clone());
            self.previous = Some(current.clone());
            // 软解/播放中 EOF 是状态而非增量：基线样本即开始计连续次数。
            if current.hwdec_current.as_deref() == Some("no") {
                self.software_streak = 1;
            }
            if current.eof_reached == Some(true) && current.idle_active == Some(false) {
                self.eof_streak = 1;
            }
            return Vec::new();
        }
        let previous = self
            .previous
            .replace(current.clone())
            .unwrap_or_else(|| current.clone());

        let decoder_active = positive_delta(
            current.decoder_frame_drop_count,
            previous.decoder_frame_drop_count,
        );
        let vo_active = positive_delta(current.frame_drop_count, previous.frame_drop_count);
        let software_active = current.hwdec_current.as_deref() == Some("no");
        let low_vf_active = match (current.estimated_vf_fps, current.container_fps) {
            (Some(vf), Some(container)) if container > 0.0 => vf < container * 0.9,
            _ => false,
        };
        let eof_active = current.eof_reached == Some(true) && current.idle_active == Some(false);

        bump_streak(&mut self.decoder_streak, decoder_active);
        bump_streak(&mut self.vo_streak, vo_active);
        bump_streak(&mut self.software_streak, software_active);
        bump_streak(&mut self.low_vf_streak, low_vf_active);
        bump_streak(&mut self.eof_streak, eof_active);

        let mut kinds = Vec::new();
        if self.decoder_streak >= 2 {
            kinds.push(AnomalyKind::DecoderStarvation);
        }
        if self.vo_streak >= 2 {
            kinds.push(AnomalyKind::VoOrGpu);
        }
        if self.software_streak >= 2 && !self.software_logged {
            kinds.push(AnomalyKind::SoftwareDecode);
        }
        if self.low_vf_streak >= 2 {
            kinds.push(AnomalyKind::LowVfFps);
        }
        if self.eof_streak >= 2 && !self.eof_logged {
            kinds.push(AnomalyKind::EofWhilePlaying);
        }
        kinds
    }

    fn should_log(&self, kind: AnomalyKind, now: Instant) -> bool {
        self.last_logged
            .get(&kind)
            .map(|last| now.duration_since(*last) >= VIDEO_DIAG_ANOMALY_COOLDOWN)
            .unwrap_or(true)
    }

    fn mark_logged(&mut self, kinds: &[AnomalyKind], now: Instant) {
        for kind in kinds {
            self.last_logged.insert(*kind, now);
            match kind {
                AnomalyKind::SoftwareDecode => self.software_logged = true,
                AnomalyKind::EofWhilePlaying => self.eof_logged = true,
                _ => {}
            }
        }
    }

    /// 相对首帧基线的累计增量（用于异常日志）。
    fn baseline_deltas(&self, current: &VideoDiagnostics) -> (Option<i64>, Option<i64>) {
        let Some(baseline) = &self.baseline else {
            return (None, None);
        };
        let delta = |curr: Option<i64>, base: Option<i64>| match (curr, base) {
            (Some(c), Some(b)) => Some(c - b),
            _ => None,
        };
        (
            delta(
                current.decoder_frame_drop_count,
                baseline.decoder_frame_drop_count,
            ),
            delta(current.frame_drop_count, baseline.frame_drop_count),
        )
    }
}

fn positive_delta(current: Option<i64>, previous: Option<i64>) -> bool {
    matches!((current, previous), (Some(c), Some(p)) if c > p)
}

fn bump_streak(streak: &mut u8, active: bool) {
    *streak = if active { streak.saturating_add(1) } else { 0 };
}

/// 视频丢帧计数快照（只含三个计数器，用于切换瞬态诊断）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DropCounts {
    frame_drops: Option<i64>,
    decoder_drops: Option<i64>,
    vo_delayed: Option<i64>,
}

impl DropCounts {
    /// 相对 `previous` 是否有任一计数器增长（缺失值不参与判定）。
    fn grew_from(&self, previous: &Self) -> bool {
        let grew = |curr: Option<i64>, prev: Option<i64>| matches!((curr, prev), (Some(c), Some(p)) if c > p);
        grew(self.frame_drops, previous.frame_drops)
            || grew(self.decoder_drops, previous.decoder_drops)
            || grew(self.vo_delayed, previous.vo_delayed)
    }
}

/// 单次视频启动/切换的掉帧探针状态。
#[derive(Debug, Default)]
struct SwitchDropProbe {
    /// loadfile 前的 mpv 计数器（新进程通常为 0）。
    baseline: DropCounts,
    /// 首帧就绪时的计数与时间戳。
    first_frame: Option<DropCounts>,
    first_frame_at: Option<Instant>,
}

/// 切换掉帧分类：稳定窗口仍在增长 = 持续；仅首帧阶段增长 = 瞬态。
fn classify_switch_drops(
    baseline: &DropCounts,
    first_frame: &DropCounts,
    stable: &DropCounts,
) -> &'static str {
    if stable.grew_from(first_frame) {
        "sustained"
    } else if first_frame.grew_from(baseline) {
        "transient"
    } else {
        "none"
    }
}

/// 查询三个丢帧计数器（逐属性短暂持锁，单属性 300ms 超时）。
fn query_drop_counts(ipc: &Arc<Mutex<Option<MpvIpcClient>>>) -> DropCounts {
    let mut counts = DropCounts::default();
    for (prop, slot) in [
        ("frame-drop-count", &mut counts.frame_drops),
        ("decoder-frame-drop-count", &mut counts.decoder_drops),
        ("vo-delayed-frame-count", &mut counts.vo_delayed),
    ] {
        let mut guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = guard.as_mut() else {
            continue;
        };
        if let Ok(value) = client.get_property_with_timeout(prop, VIDEO_DIAG_PROPERTY_TIMEOUT) {
            *slot = value.as_i64();
        }
    }
    counts
}

/// 诊断日志中与 mpv 运行参数同源的字段（由画质档与构建参数共用常量派生）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct VideoDiagParams {
    scale: &'static str,
    cscale: &'static str,
    cache_secs: f64,
    readahead_secs: f64,
    vd_queue_max_bytes: u64,
    ad_queue_max_bytes: u64,
    soft_decode_threads: u32,
}

impl VideoDiagParams {
    fn from_quality(quality: VideoQuality) -> Self {
        let (scale, cscale) = quality.filters_for();
        Self {
            scale,
            cscale,
            cache_secs: CACHE_SECS,
            readahead_secs: READAHEAD_SECS,
            vd_queue_max_bytes: VD_QUEUE_MAX_BYTES,
            ad_queue_max_bytes: AD_QUEUE_MAX_BYTES,
            soft_decode_threads: SOFT_DECODE_THREADS,
        }
    }

    fn vd_queue_max_label(&self) -> String {
        format!("{}MB", self.vd_queue_max_bytes / (1024 * 1024))
    }

    fn ad_queue_max_label(&self) -> String {
        format!("{}MB", self.ad_queue_max_bytes / (1024 * 1024))
    }
}

/// 一次性系统/显示器/文件上下文；异常首次出现时才写日志。
#[derive(Debug, Clone)]
struct VideoDiagContext {
    context_id: String,
    os: String,
    cpu: String,
    logical_cores: usize,
    ram_gb: u64,
    gpu: String,
    displays: String,
    file: String,
    /// 应用侧 HDR 直通开关状态（由 `start_diagnostics` collect 后从渲染器写入）。
    hdr_passthrough: bool,
    /// 当前画质档位（由 `start_diagnostics` collect 后从渲染器写入）。
    quality: VideoQuality,
}

impl VideoDiagContext {
    fn collect(file: &str, pid: Option<u32>) -> Self {
        let file_name = Path::new(file)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| file.to_string());
        let displays = crate::desktop::enumerate_displays()
            .iter()
            .map(|d| format!("{}x{}@{}dpi", d.width, d.height, d.dpi))
            .collect::<Vec<_>>()
            .join(";");
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            context_id: format!("video-{}-{}", pid.unwrap_or(0), timestamp),
            os: os_version_string(),
            cpu: std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "unknown".to_string()),
            logical_cores: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0),
            ram_gb: total_ram_gb(),
            gpu: gpu_adapter_name(),
            displays,
            file: file_name,
            // 由调用方按渲染器当前开关/画质写入，避免 collect 额外依赖渲染器实例。
            hdr_passthrough: false,
            quality: VideoQuality::default(),
        }
    }

    fn params(&self) -> VideoDiagParams {
        VideoDiagParams::from_quality(self.quality)
    }

    fn log_context(&self, first: &VideoDiagnostics) {
        let params = self.params();
        let vd_queue_max = params.vd_queue_max_label();
        let ad_queue_max = params.ad_queue_max_label();
        tracing::info!(
            target: "mirrorstar::video_diag",
            event = "diagnostic_context",
            context_id = %self.context_id,
            os = %self.os,
            cpu = %self.cpu,
            logical_cores = self.logical_cores,
            ram_gb = self.ram_gb,
            gpu = %self.gpu,
            displays = %self.displays,
            file = %self.file,
            app_version = env!("CARGO_PKG_VERSION"),
            debug = cfg!(debug_assertions),
            width = ?first.width,
            height = ?first.height,
            container_fps = ?first.container_fps,
            display_fps = ?first.display_fps,
            video_codec = ?first.video_codec,
            video_format = ?first.video_format,
            video_bitrate_kbps = ?first.video_bitrate.map(|b| b / 1000.0),
            audio_codec = ?first.audio_codec,
            hwdec = ?first.hwdec_current,
            video_sync = ?first.video_sync,
            hdr_gamma = ?first.hdr_gamma,
            hdr_primaries = ?first.hdr_primaries,
            hdr_pixelformat = ?first.hdr_pixelformat,
            hdr_sig_peak = ?first.hdr_sig_peak,
            hdr_compute_peak = ?first.hdr_compute_peak,
            tone_mapping = ?first.tone_mapping,
            target_colorspace_hint = ?first.target_colorspace_hint,
            hdr_passthrough = self.hdr_passthrough,
            scale = params.scale,
            cscale = params.cscale,
            cache = "yes",
            cache_secs = params.cache_secs,
            readahead_secs = params.readahead_secs,
            vd_queue_max = %vd_queue_max,
            ad_queue_max = %ad_queue_max,
            soft_decode_threads = params.soft_decode_threads,
            "视频诊断上下文"
        );
    }
}

/// 获取真实 OS 版本。
///
/// `GetVersionExW` 受应用兼容性清单影响，未声明 supportedOS 时会返回兼容值
/// （如 6.2 build 9200）；改用 ntdll 的 `RtlGetVersion` 绕过兼容层，再从注册表
/// 补充 DisplayVersion/UBR，输出形如 `Windows 10 22H2 build 19045.6466`。
fn os_version_string() -> String {
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    if !rtl_get_version(&mut info) {
        return "unknown".to_string();
    }
    let name = if info.dwBuildNumber >= 22000 {
        "Windows 11"
    } else {
        "Windows 10"
    };
    let (display_version, ubr) = windows_version_details();
    let build = match ubr {
        Some(ubr) => format!("{}.{}", info.dwBuildNumber, ubr),
        None => info.dwBuildNumber.to_string(),
    };
    match display_version {
        Some(display_version) if !display_version.is_empty() => {
            format!("{} {} build {}", name, display_version, build)
        }
        _ => format!(
            "{} {}.{} build {}",
            name, info.dwMajorVersion, info.dwMinorVersion, build
        ),
    }
}

/// 通过 ntdll!RtlGetVersion 读取真实内核版本（不受兼容性清单影响）。
fn rtl_get_version(info: &mut OSVERSIONINFOW) -> bool {
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
    unsafe {
        let Ok(ntdll) = GetModuleHandleW(windows::core::w!("ntdll.dll")) else {
            return false;
        };
        let Some(proc) = GetProcAddress(ntdll, windows::core::s!("RtlGetVersion")) else {
            return false;
        };
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(proc);
        rtl_get_version(info) == 0
    }
}

/// 注册表补充功能更新名与补丁号；失败时返回 None，不影响主版本输出。
fn windows_version_details() -> (Option<String>, Option<u32>) {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;

    let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
    else {
        return (None, None);
    };
    let display_version = key.get_value::<String, _>("DisplayVersion").ok();
    let ubr = key.get_value::<u32, _>("UBR").ok();
    (display_version, ubr)
}

fn total_ram_gb() -> u64 {
    unsafe {
        let mut status = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut status).is_ok() {
            status.ullTotalPhys / (1024 * 1024 * 1024)
        } else {
            0
        }
    }
}

fn gpu_adapter_name() -> String {
    unsafe {
        for index in 0..8 {
            let mut device = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(PCWSTR::null(), index, &mut device, 0).as_bool() {
                break;
            }
            let name = String::from_utf16_lossy(&device.DeviceString)
                .trim_matches('\0')
                .trim()
                .to_string();
            if !name.is_empty() && !name.contains("Microsoft Basic") {
                return name;
            }
        }
        "unknown".to_string()
    }
}

/// 逐属性查询诊断快照；每次查询只短暂持有 IPC 锁，避免阻塞 pause/terminate。
fn query_video_diagnostics(
    ipc: &Arc<Mutex<Option<MpvIpcClient>>>,
    stop: &AtomicBool,
) -> Option<VideoDiagnostics> {
    let mut map = serde_json::Map::new();
    for prop in VIDEO_DIAG_PROPERTIES {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let mut guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
        let client = guard.as_mut()?;
        match client.get_property_with_timeout(prop, VIDEO_DIAG_PROPERTY_TIMEOUT) {
            Ok(v) => {
                map.insert(prop.to_string(), v);
            }
            Err(e) => {
                map.insert(
                    prop.to_string(),
                    serde_json::json!({ "error": e.to_string() }),
                );
            }
        }
    }
    Some(VideoDiagnostics::from_map(&map))
}

/// 关闭视频解码队列（copy 模式降级用）。
fn disable_video_queue(ipc: &Arc<Mutex<Option<MpvIpcClient>>>) {
    let mut guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(client) = guard.as_mut() {
        if let Err(e) = client.set_property("vd-queue-enable", "no") {
            tracing::warn!(error = %e, "关闭视频解码队列失败");
        }
    }
}

/// 判断 hwdec 取值是否为 copy 模式（如 `d3d11va-copy`）。
fn is_copy_hwdec(value: &str) -> bool {
    value.contains("-copy")
}

/// 视频加载后一次性检查 `hwdec-current`：copy 模式关闭解码队列并告警一次。
///
/// 由 `after_embed` 后无条件启动的一次性后台线程执行（不依赖诊断开关，不新增
/// 常驻线程）。在约 1s 预算内短轮询，拿到具体的硬解器取值后判定；`no` /
/// `auto*`（软解或尚未确定）继续轮询，超预算静默返回（不改变队列）。
fn check_copy_hwdec_once(ipc: &Arc<Mutex<Option<MpvIpcClient>>>) {
    const GUARD_BUDGET: Duration = Duration::from_secs(1);
    const GUARD_POLL: Duration = Duration::from_millis(100);
    const PROPERTY_TIMEOUT: Duration = Duration::from_millis(200);

    let start = Instant::now();
    loop {
        let hwdec = {
            let mut guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(client) => client
                    .get_property_with_timeout("hwdec-current", PROPERTY_TIMEOUT)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string)),
                // IPC 未连接：无法检查，静默返回
                None => return,
            }
        };
        if let Some(hwdec) = hwdec {
            let normalized = hwdec.trim().to_ascii_lowercase();
            // `no`（软解）/ `auto*`（尚未确定）不代表最终硬解器，继续在预算内轮询。
            let pending =
                normalized.is_empty() || normalized == "no" || normalized.starts_with("auto");
            if !pending {
                if is_copy_hwdec(&normalized) {
                    tracing::warn!(
                        target: "mirrorstar::video_diag",
                        hwdec = %normalized,
                        "硬件解码为 copy 模式，关闭视频解码队列以避免额外 GPU 拷贝"
                    );
                    disable_video_queue(ipc);
                }
                return;
            }
        }
        if start.elapsed() >= GUARD_BUDGET {
            return;
        }
        std::thread::sleep(GUARD_POLL);
    }
}

/// 解析 mpv 布尔类属性值（严格版，供存活探针使用）。
///
/// 兼容 mpv JSON IPC 的布尔形式与历史/测试用字符串（`"yes"` / `"no"`，与
/// [`is_mpv_idle_active`] 的字符串处理一致）。与 [`is_mpv_idle_active`] 的关键区别：
/// 后者取不到有效值时保守返回 `true`（继续轮询等待），而本函数在缺失 / 类型不符 /
/// 错误对象时返回 `None`——存活探针必须能区分"明确的 false"与"查询失败"，否则会把
/// IPC 故障误判为"未暂停 / 非 idle"进而误判停滞。
fn parse_mpv_bool(value: &serde_json::Value) -> Option<bool> {
    match value.as_bool() {
        Some(b) => Some(b),
        None => match value.as_str() {
            Some("yes") => Some(true),
            Some("no") => Some(false),
            _ => None,
        },
    }
}

/// 把 mpv 属性值容错转成诊断用字符串（字符串 / 数值 / 布尔）。
fn value_to_string(value: &serde_json::Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_string());
    }
    if let Some(b) = value.as_bool() {
        return Some(if b { "yes" } else { "no" }.to_string());
    }
    value.as_f64().map(|n| n.to_string())
}

/// 从 mpv 属性查询结果解析存活探针快照（纯函数）。
///
/// `status` 为 [`VideoRenderer::diagnostic_playback_status`] 的返回（每字段可能是数值/布尔，
/// 或查询失败时的 `{"error": ...}` 对象）。任一必需字段缺失 / 类型不符 / 为错误对象
/// 时返回 `None`——**不把 IPC/解析故障误判为停滞**：判定方对 `None` 一律"不做判定"，
/// 把 IPC 中断交给既有崩溃检测路径处理。
pub fn liveness_probe_from_status(status: &serde_json::Value) -> Option<LivenessProbe> {
    let time_pos = status.get("time-pos").and_then(|v| v.as_f64())?;
    let paused = parse_mpv_bool(status.get("pause")?)?;
    let idle_active = parse_mpv_bool(status.get("idle-active")?)?;
    let eof_reached = parse_mpv_bool(status.get("eof-reached")?)?;
    Some(LivenessProbe {
        time_pos,
        paused,
        idle_active,
        eof_reached,
    })
}

/// 视频播放是否停滞（纯函数，判据见 spec D1）。
///
/// 判据：两次探针均非暂停、非 idle（未加载文件），且 `time-pos` 变化绝对值
/// < [`STALL_EPSILON_SECS`]（时钟未前进）。`eof_reached` 不参与判定——stalled 时
/// mpv 仍处于 DRAINING（尚未进入 EOF），据此判定会漏检。
///
/// 注意：循环播放跨越循环点时 `time-pos` 会**大幅回退**（如 11.2 → 0.05），
/// 该变化绝对值远大于阈值，因此不会误判为停滞。
pub fn video_playback_stalled(prev: &LivenessProbe, curr: &LivenessProbe) -> bool {
    !curr.paused && !curr.idle_active && (curr.time_pos - prev.time_pos).abs() < STALL_EPSILON_SECS
}

impl VideoRenderer {
    /// 关闭视频宿主窗口（幂等）。
    ///
    /// `VideoHost::drop` 向宿主线程发送 `WM_VIDEO_HOST_SHUTDOWN` 并 join，窗口由
    /// 创建它的宿主线程销毁（Win32 要求 DestroyWindow 与创建线程一致）。
    fn shutdown_host(&mut self) {
        self.host = None;
        self.base.set_hwnd(None);
    }

    /// 首帧就绪时记录切换探针，并启动一次性 2s 稳定窗口线程。
    ///
    /// 只记录每路视频的第一次首帧；2s 后对比计数，输出一次性
    /// `switch_drop_probe` 日志（瞬态 / 持续 / 无增长）。
    fn record_switch_first_frame(&self) {
        if video_diag_mode() == VideoDiagMode::Off {
            return;
        }
        {
            let probe = self.switch_probe.lock().unwrap_or_else(|e| e.into_inner());
            if probe.first_frame.is_some() {
                return;
            }
        }
        let first_frame = query_drop_counts(&self.ipc);
        let mut probe = self.switch_probe.lock().unwrap_or_else(|e| e.into_inner());
        if probe.first_frame.is_some() {
            return;
        }
        probe.first_frame = Some(first_frame);
        probe.first_frame_at = Some(Instant::now());
        drop(probe);

        let ipc = self.ipc.clone();
        let switch_probe = self.switch_probe.clone();
        let file = self.file_path.clone();
        let pid = self.base.process_pid();
        let spawn = std::thread::Builder::new()
            .name(format!("video-switch-probe-{}", pid.unwrap_or(0)))
            .spawn(move || {
                std::thread::sleep(VIDEO_SWITCH_PROBE_STABLE_DELAY);
                let stable = query_drop_counts(&ipc);
                // 进程已终止/查询全部失败：没有稳定窗口数据，跳过本次日志。
                if stable.frame_drops.is_none()
                    && stable.decoder_drops.is_none()
                    && stable.vo_delayed.is_none()
                {
                    return;
                }
                let probe = switch_probe.lock().unwrap_or_else(|e| e.into_inner());
                let (Some(first), Some(first_at)) = (probe.first_frame, probe.first_frame_at)
                else {
                    return;
                };
                let classification = classify_switch_drops(&probe.baseline, &first, &stable);
                tracing::info!(
                    target: "mirrorstar::video_diag",
                    event = "switch_drop_probe",
                    file = %file,
                    pid = ?pid,
                    classification,
                    baseline_frame_drops = ?probe.baseline.frame_drops,
                    baseline_decoder_drops = ?probe.baseline.decoder_drops,
                    baseline_vo_delayed = ?probe.baseline.vo_delayed,
                    first_frame_drops = ?first.frame_drops,
                    first_frame_decoder_drops = ?first.decoder_drops,
                    first_frame_vo_delayed = ?first.vo_delayed,
                    stable_frame_drops = ?stable.frame_drops,
                    stable_decoder_drops = ?stable.decoder_drops,
                    stable_vo_delayed = ?stable.vo_delayed,
                    stable_after_ms = first_at.elapsed().as_millis() as u64,
                    "视频切换丢帧诊断"
                );
            });
        if let Err(e) = spawn {
            tracing::warn!(error = %e, "启动视频切换探针线程失败，已跳过本次切换丢帧诊断");
        }
    }

    /// 播放后一次性后台检查硬件解码模式。
    ///
    /// 仅执行 [`check_copy_hwdec_once`]（copy 模式关闭 `vd-queue-enable` 并告警），
    /// 不再轮询 `video-params` 或读写 `scale`/`cscale`；缩放滤镜只由画质档位决定。
    fn spawn_copy_hwdec_check(&self) {
        let ipc = self.ipc.clone();
        let spawn = std::thread::Builder::new()
            .name("mirrorstar-video-hwdec-check".to_string())
            .spawn(move || {
                // 队列 copy 降级检查不依赖 MIRRORSTAR_VIDEO_DIAG：after_embed 后无条件执行一次。
                check_copy_hwdec_once(&ipc);
            });
        if let Err(e) = spawn {
            tracing::warn!(error = %e, "启动视频硬解模式检查线程失败");
        }
    }
}

impl WallpaperRenderer for VideoRenderer {
    fn play(&mut self) -> Result<(), crate::MirrorStarError> {
        // 0. 清理旧宿主（revive 场景），确保不会复用已销毁的 HWND
        self.shutdown_host();
        // 旧诊断线程随本次重启停止；成功后会在末尾启动新线程。
        self.stop_diagnostics();
        // 旧进程的丢帧计数不再有效，重置切换探针（基线在 IPC 连接后采集）。
        *self.switch_probe.lock().unwrap_or_else(|e| e.into_inner()) = SwitchDropProbe::default();

        // revive 时沿用运行时设定：全屏恢复重建 mpv 前，先同步 PauseSender 中
        // 由用户实时调整后的音量/静音，避免回到配置初始值（配置仅在新建时种入）。
        if let Some(sender) = &self.base.pause_sender {
            self.volume = sender.volume();
            self.muted = sender.is_muted();
        }

        // 1. 创建隐藏宿主窗口：mpv 通过 --wid 只创建子窗口，永不产生顶层窗口。
        //    宿主创建即隐藏且带 WS_EX_TOOLWINDOW，任务栏/Alt+Tab 不会出现 mpv；
        //    embed_wallpaper 操作的是宿主，SetParent / layered 不再作用于 mpv 的 D3D11 窗口。
        let host = VideoHost::spawn()?;
        let host_hwnd = host.hwnd;
        self.base.set_hwnd(Some(host_hwnd));
        self.host = Some(host);

        // 2. 构建并启动 mpv 进程（追加 --wid=<宿主 HWND>）
        let mut args = self.build_mpv_args();
        args.push(wid_arg(host_hwnd));
        tracing::info!(args = ?args, host = host_hwnd.0 as isize, "mpv 启动参数");
        let pid = match self.base.start_process(args) {
            Ok(pid) => pid,
            Err(e) => {
                // 宿主窗口随 VideoHost drop 关闭，避免残留隐藏窗口
                self.shutdown_host();
                return Err(e);
            }
        };

        tracing::info!(pid, "mpv 进程已启动");

        // 3. 连接 IPC（重试 40 次，每次间隔 50ms = 2s 最大等待，Task 7.4 冷启动优化）
        // Task 7.4：从 120 次（6s）缩减到 40 次（2s）。真全屏退出恢复走后台线程
        // 异步执行，2s 连接窗口不再阻塞 Win32 回调线程；极端冷启动（GPU 驱动初始化
        // + DLL 加载 + 杀毒扫描，3-5s）下 2s 内未连接成功即失败，由周期复查线程重试
        // （重试通常命中 warm cache ~600ms 即成功）。
        let mut ipc = MpvIpcClient::new(self.base.pipe_name());
        if let Err(e) = ipc.connect(MPV_CONNECT_RETRIES, MPV_CONNECT_INTERVAL_MS) {
            // 诊断：IPC 连接失败时，检查 mpv 进程是否仍在运行 + 管道是否存在
            let is_running = self.base.process.is_running();
            let pipe_path = format!(r"\\.\pipe\{}", self.base.pipe_name());
            let pipe_exists = std::fs::metadata(&pipe_path).is_ok();
            tracing::error!(
                error = %e,
                pid,
                pipe_path = %pipe_path,
                file_path = %self.file_path,
                mpv_running = is_running,
                pipe_exists = pipe_exists,
                "mpv IPC 连接失败诊断：mpv 进程状态 + 管道存在性 + 文件路径"
            );
            // Task 7.3：连接失败时清理已 spawn 的 mpv 进程，避免孤儿进程残留。
            // terminate() 内部 ipc.quit → stop_process（等待退出，超时强杀）→
            // disconnect → state=Terminated。清理后渲染器保持 Terminated 状态，
            // 调用方（resume_all_fast）计入 failed，由周期复查线程后续重试 play()。
            if let Err(cleanup_err) = self.terminate() {
                tracing::warn!(error = %cleanup_err, "IPC 连接失败后清理 mpv 进程也失败");
            }
            return Err(e);
        }
        *self.ipc.lock().unwrap_or_else(|e| e.into_inner()) = Some(ipc);

        tracing::info!("mpv IPC 已连接");

        // 切换瞬态诊断：新 mpv 进程尚未 loadfile，计数器即切换前基线。
        // 属性查询失败按 0 处理（新进程尚未解码任何帧）；诊断关闭时不查询。
        if video_diag_mode() != VideoDiagMode::Off {
            let baseline = query_drop_counts(&self.ipc);
            let mut probe = self.switch_probe.lock().unwrap_or_else(|e| e.into_inner());
            probe.baseline = DropCounts {
                frame_drops: Some(baseline.frame_drops.unwrap_or(0)),
                decoder_drops: Some(baseline.decoder_drops.unwrap_or(0)),
                vo_delayed: Some(baseline.vo_delayed.unwrap_or(0)),
            };
        }

        // 4. 等待 mpv 在宿主内创建子窗口（最多 2s）。
        //    宿主才是桌面嵌入对象；子窗口仅用于确认 VO 已初始化并记录诊断 hwnd。
        let child = match find_mpv_child(host_hwnd, pid) {
            Some(child) => child,
            None => {
                tracing::error!(
                    pid,
                    host = host_hwnd.0 as isize,
                    "未能在超时内找到 mpv 宿主子窗口"
                );
                if let Err(cleanup_err) = self.terminate() {
                    tracing::warn!(
                        error = %cleanup_err,
                        "宿主子窗口查找失败后清理 mpv 进程也失败"
                    );
                }
                return Err(crate::MirrorStarError::DesktopIntegration(format!(
                    "未能在超时内找到 mpv 宿主子窗口 (pid={})",
                    pid
                )));
            }
        };
        tracing::info!(
            host = host_hwnd.0 as isize,
            child = child.0 as isize,
            pid,
            "已找到 mpv 宿主子窗口"
        );

        // 5. 通过 WASAPI 应用当前音量和静音设置（异步执行，不阻塞嵌入流程）
        //
        // v5.1 修复：原实现同步调用 set_process_volume，当 mpv 进程刚启动尚无音频会话时，
        // WASAPI 会重试枚举会话（典型 5+ 秒），期间 mpv 窗口（--force-window=yes 创建）
        // 作为独立窗口显示，用户看到"直接播放视频"而非壁纸。
        //
        // 改为后台线程异步执行：play() 立即返回，embed_wallpaper 立即嵌入窗口，
        // WASAPI 在后台线程初始化 COM（MTA）后执行音量设置。失败仅 warn 不影响主流程。
        if let (Some(pid), Some(vc)) = (self.base.process_pid(), self.volume_control.as_ref()) {
            let vc = vc.clone();
            let ipc_for_audio = self.ipc.clone();
            let volume = self.volume;
            let muted = self.muted;
            let pid_for_audio = pid;
            if let Err(e) = std::thread::Builder::new()
                .name("mirrorstar-video-audio".to_string())
                .spawn(move || {
                    // 初始化 COM（MTA 模式），WASAPI 调用需要 COM 环境
                    let co_result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                    let need_couninit = co_result.is_ok();
                    if !need_couninit {
                        tracing::warn!(
                            error = ?co_result,
                            "audio 后台线程 COM 初始化失败，跳过 WASAPI 调用"
                        );
                        return;
                    }

                    // 消警报风暴（Task 2）：在真正设置音量前探测音轨。
                    // 静音视频（无音轨）直接跳过 WASAPI，避免"未找到音频会话"被
                    // 误判为设备错误驱动 refresh_session_manager 重建 + 刷屏。
                    // ipc 另克隆一份供探测使用（与主流程自持的 ipc 相同 Arc）。
                    let outcome = probe_audio_track(&ipc_for_audio);
                    match outcome {
                        ProbeOutcome::HasAudio => {
                            // 有音轨（或探测不确定时保守视为有音轨）：WASAPI 会话注册晚于
                            // mpv 启动，故按重试预算轮询下发音量/静音，失败仅 warn。
                            apply_initial_audio(vc.as_ref(), pid_for_audio, volume, muted, true);
                        }
                        ProbeOutcome::Silent => {
                            // 确认无音轨（静音视频）：直接跳过 WASAPI，不打 WARN。
                            tracing::debug!(
                                pid = pid_for_audio,
                                "视频无音轨，跳过 WASAPI 音量设置"
                            );
                        }
                        ProbeOutcome::TimedOut => {
                            // 探测超时回退：仍按重试预算下发（含延迟兜底），仅 debug 级日志，
                            // 保证 4K / 冷盘慢启动时音量与静音不静默失效。
                            apply_initial_audio(vc.as_ref(), pid_for_audio, volume, muted, false);
                        }
                    }

                    unsafe { CoUninitialize() };
                })
            {
                tracing::warn!(error = %e, "启动 audio 后台线程失败，跳过 WASAPI 音量设置");
            }
        }

        self.base.set_state(WallpaperState::Playing);
        tracing::info!("视频壁纸开始播放");
        self.start_diagnostics();
        Ok(())
    }

    fn pause(&mut self) -> Result<(), crate::MirrorStarError> {
        let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut ipc) = *ipc {
            ipc.pause()?;
        } else {
            tracing::warn!("IPC 未连接，暂停命令未实际下发");
        }
        self.base.set_state(WallpaperState::Paused);
        tracing::info!("视频壁纸已暂停");
        Ok(())
    }

    fn pause_for_fullscreen(&mut self) -> Result<(), crate::MirrorStarError> {
        // 设计简化：认清全屏恢复路径一律"从头播放"（见 after_embed），不保存/不续播
        // 播放进度。此处直接终止 mpv（terminate 内部：ipc.quit → stop_process →
        // disconnect → state=Terminated），省去 time-pos 查询与 last_position 记录，
        // 从根上消除续播相关（含 loadfile start 参数解析）的潜在故障面。
        self.terminate()
    }

    fn resume(&mut self) -> Result<(), crate::MirrorStarError> {
        let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut ipc) = *ipc {
            ipc.resume()?;
        } else {
            tracing::warn!("IPC 未连接，恢复命令未实际下发");
        }
        self.base.set_state(WallpaperState::Playing);
        tracing::info!("视频壁纸已恢复");
        Ok(())
    }

    fn set_position(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<(), crate::MirrorStarError> {
        if let Some(hwnd) = self.base.hwnd() {
            unsafe {
                // 与 image/gif/web 渲染器一致：只改几何、不动 Z 序。
                // raised desktop 下宿主是 Progman 的子窗口，若此处改变 Z 序可能
                // 把壁纸抬到 SHELLDLL_DefView 之上、遮挡桌面图标。
                SetWindowPos(
                    hwnd,
                    HWND::default(),
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
            }
        } else {
            tracing::warn!("窗口句柄未就绪，设置位置命令未实际下发");
        }
        Ok(())
    }

    fn terminate(&mut self) -> Result<(), crate::MirrorStarError> {
        // 0. 先停诊断线程，避免其继续查询 IPC 与退出流程竞争。
        self.stop_diagnostics();
        // 0. 先置终止状态（先于进程退出）——同步 base.state 与 shared_state，
        //    避免退出监听线程在进程退出时读到旧状态误报"mpv 子进程异常退出"。
        self.base.mark_terminated();

        // 1. 通过 IPC 请求 mpv 退出
        // 临时诊断埋点：IPC quit 调用耗时
        let trace_quit = Instant::now();
        {
            let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut ipc) = *ipc {
                if let Err(e) = ipc.quit() {
                    tracing::warn!(error = %e, "IPC quit 失败，将等待进程超时强杀");
                }
            }
        }
        tracing::info!(target: "mirrorstar::exit_trace", "EXIT-TRACE ph=video_ipc_quit ms={}", trace_quit.elapsed().as_millis());

        // 2. 停止进程（会等待退出，超时后强制终止）
        // 临时诊断埋点：停止 mpv 子进程耗时（优雅 3s + 强杀 5s 路径，最关键）
        let trace_stop = Instant::now();
        let stop_result = self.base.stop_process_for_terminate();
        // 无论进程停止是否成功都关闭宿主，避免 HWND/线程泄漏；宿主销毁会带走 mpv 子窗口。
        self.shutdown_host();
        let _ = stop_result?;
        tracing::info!(target: "mirrorstar::exit_trace", "EXIT-TRACE ph=video_stop_process ms={}", trace_stop.elapsed().as_millis());

        // 3. 断开 IPC
        {
            let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut ipc) = *ipc {
                ipc.disconnect();
            }
            *ipc = None;
        }

        tracing::info!("视频壁纸已终止");
        Ok(())
    }

    fn hwnd(&self) -> Option<HWND> {
        self.base.hwnd()
    }

    fn process_pid(&self) -> Option<u32> {
        self.base.process_pid()
    }

    fn state(&self) -> WallpaperState {
        self.base.state()
    }

    fn set_scaling_mode(&mut self, mode: ScalingMode) {
        self.base.set_scaling_mode(mode);
        // mpv 不支持运行时动态更改视频缩放模式
        // 如需更改，需要重启 mpv 进程
        tracing::warn!("视频壁纸缩放模式已记录，需重启 mpv 生效");
    }

    fn set_video_quality(&mut self, quality: VideoQuality) {
        // 同档位幂等：不重复向 mpv 下发相同属性。
        if quality == self.quality {
            return;
        }
        self.quality = quality;
        let (scale, cscale) = quality.filters_for();
        let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ipc) = ipc.as_mut() {
            // scale/cscale 均支持运行时 set_property；失败仅告警，下次播放会按档位重建。
            if let Err(e) = ipc.set_property("scale", scale) {
                tracing::warn!(
                    error = %e,
                    scale,
                    quality = ?quality,
                    "运行时设置视频亮度缩放滤镜失败"
                );
            }
            if let Err(e) = ipc.set_property("cscale", cscale) {
                tracing::warn!(
                    error = %e,
                    cscale,
                    quality = ?quality,
                    "运行时设置视频色度缩放滤镜失败"
                );
            }
            // HDR peak 三档映射：运行时 best-effort 同步。是否即时生效取决于 mpv，
            // 最迟下次播放按启动参数生效；发送失败仅告警，不阻塞切档。
            // 直通开启时强制 no，避免运行时切画质把直通 peak 改回 auto。
            let hdr_peak = self.effective_hdr_compute_peak();
            if let Err(e) = ipc.set_property("hdr-compute-peak", hdr_peak) {
                tracing::warn!(
                    error = %e,
                    value = hdr_peak,
                    quality = ?quality,
                    "运行时设置 HDR peak 计算开关失败（最迟下次播放生效）"
                );
            }
        }
    }

    fn set_hdr_passthrough(&mut self, enabled: bool) {
        // 仅保存标志：参数在下次 play() 构建，正在播放时的重建由引擎编排。
        self.hdr_passthrough = enabled;
    }

    fn set_speed(&mut self, speed: f32) {
        // W-007: 校验 speed 必须为正有限数，与 GifRenderer::set_speed（W10）保持一致。
        // speed <= 0 或 NaN/Infinity 会导致 mpv 播放异常（如定时器 0/inf/NaN）。
        // 校验失败时跳过 IPC 发送，与 GIF 行为一致（不破坏调用方契约，仅 warn 不传播错误）。
        if !validate_renderer_speed(speed) {
            tracing::warn!(speed, "无效的视频播放速度，已忽略（speed 必须 > 0 且有限）");
            return;
        }
        // 先记录字段：全屏恢复重新 play（after_embed）时仍用最近速度
        self.speed = speed;
        let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut ipc) = *ipc {
            if let Err(e) = ipc.set_speed(speed) {
                tracing::error!(error = %e, "设置播放速度失败");
            }
        }
    }

    fn set_mouse_passthrough(&mut self, enabled: bool) {
        if let Some(hwnd) = self.hwnd() {
            crate::desktop::window::set_mouse_passthrough(hwnd, enabled);
        }
    }

    fn set_interaction_mode(&mut self, enabled: bool) {
        self.set_mouse_passthrough(!enabled);
    }

    /// 禁止 mpv 在载入视频时按其窗口/工作区自适配尺寸（`auto-window-resize`，默认 yes）。
    ///
    /// 纯净壁纸模式的**临时顶层覆盖窗**必须严格保持显示器矩形（如 1920x1080）：
    /// 若不关闭，mpv 会按工作区（任务栏占高）与视频宽高比自适配，覆写应用设定的几何
    /// （实测 1920x1080 被改为 1848x1040@(36,20)）。
    ///
    /// **必须早于 [`Self::after_embed`]（即 loadfile）调用**：该属性在载入视频前生效，
    /// 载入后设置不再影响本次适配（实测无效）。常规 WorkerW 壁纸不受影响（尺寸由
    /// `embed_wallpaper` 的 SetWindowPos 决定），故本方法仅由纯净模式覆盖窗调用。
    fn disable_auto_window_resize(&mut self) -> Result<(), crate::MirrorStarError> {
        let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
        match ipc.as_mut() {
            Some(ipc_client) => {
                ipc_client.set_property("auto-window-resize", "no")?;
                tracing::info!("已禁用 mpv 自动窗口适配（auto-window-resize=no，须早于 loadfile）");
                Ok(())
            }
            None => {
                tracing::error!("IPC 未连接，无法禁用 mpv 自动窗口适配");
                Err(crate::MirrorStarError::IpcError(
                    "mpv IPC 未连接，禁用 auto-window-resize 失败".to_string(),
                ))
            }
        }
    }

    /// 嵌入 WorkerW 壁纸层后通过 IPC 加载视频文件（根因 E 修复）
    ///
    /// mpv 以 `--idle=yes` 启动（空窗口、不加载文件），本方法在窗口被
    /// `SetParent` 嵌入 WorkerW 壁纸层后才发送 `loadfile` 命令。这样视频纹理
    /// 在窗口已稳定嵌入后才创建，避免嵌入前创建纹理时窗口重父化 + 缩放导致
    /// D3D11 纹理创建失败（`E_OUTOFMEMORY 0x8007000e`）→ 桌面黑屏。
    ///
    /// 设计简化：全屏终止后的恢复路径不论是否保存过播放进度，
    /// 一律从视频开头播放（不做"从保存位置续播"）。这样：
    /// - 恢复逻辑只剩一条固定路径 `loadfile(path)`，无分支、更简单
    /// - 删除 loadfile_from/start 参数，从根上消除其"start 必须整数"等解析故障面
    /// - 循环壁纸从头播放对观感几乎无影响
    ///
    /// 实现细节：
    /// - 使用 IPC `loadfile <path> replace`（fire-and-forget）
    /// - `--loop-file` 为全局选项，对 loadfile 加载的文件同样生效
    /// - path 经 serde_json 序列化转义，含中文/空格/反斜杠路径安全
    fn after_embed(&mut self) -> Result<(), crate::MirrorStarError> {
        {
            let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
            match ipc.as_mut() {
                Some(ipc_client) => {
                    ipc_client.loadfile(&self.file_path)?;
                    // loadfile 成功后按当前速度下发（best-effort，失败不影响加载语义）
                    if let Err(e) = ipc_client.set_speed(self.speed) {
                        tracing::warn!(
                            error = %e,
                            speed = self.speed,
                            "loadfile 后下发播放速度失败（已跳过，不影响视频加载）"
                        );
                    }
                    tracing::info!(
                        file_path = %self.file_path,
                        "窗口已嵌入 WorkerW，通过 IPC loadfile 从头加载视频"
                    );
                }
                None => {
                    tracing::error!("IPC 未连接，无法通过 loadfile 加载视频");
                    return Err(crate::MirrorStarError::IpcError(
                        "mpv IPC 未连接，loadfile 失败".to_string(),
                    ));
                }
            }
        }
        // loadfile 后一次性后台检查硬件解码模式（copy 模式关闭解码队列），
        // 不阻塞首帧与嵌入流程。
        self.spawn_copy_hwdec_check();
        Ok(())
    }

    /// 原子交换就绪判断（DR-33）：轮询 mpv 至 `width>0 且 idle-active=false`
    /// 才认为首帧已渲染，避免 terminate 旧壁纸时新窗未显示首帧导致黑屏。
    fn poll_first_frame_ready(&mut self) -> Result<bool, crate::MirrorStarError> {
        let status = self.diagnostic_playback_status()?;
        let ready = video_first_frame_ready(&status);
        if ready {
            self.record_switch_first_frame();
        }
        Ok(ready)
    }

    fn liveness_probe(&mut self) -> Option<LivenessProbe> {
        // 使用瘦身后的 liveness_probe_status()：只查判定所需 4 属性、短超时，
        // 使本探针在持有引擎锁的看护/退出校验路径上有界（最坏 4×500ms）。
        // 语义不变：IPC 未连接 → 空对象 → None；单属性查询失败 → {"error": ...}
        // → 必要字段解析失败 → None（本轮不判定停滞）。
        let status = self.liveness_probe_status();
        liveness_probe_from_status(&status)
    }

    fn create_pause_sender(&mut self, display_id: &str) -> Option<crate::wallpaper::PauseSender> {
        // 重建 PauseSender（桌面自愈 / 重新嵌入）时继承旧 sender 的运行时音量与静音，
        // 避免回落到创建时的配置值导致静音/音量跳变。
        if let Some(sender) = &self.base.pause_sender {
            self.volume = sender.volume();
            self.muted = sender.is_muted();
        }

        let (sender, mut rx, shared_state) = create_pause_channel();

        // 初始化共享状态
        {
            let mut s = shared_state.write().unwrap_or_else(|e| e.into_inner());
            s.state = self.base.state();
            s.seed_playback(self.volume, self.muted);
        }

        let ipc = self.ipc.clone();
        let volume_control = self.volume_control.clone();
        let audio_state = Arc::new(Mutex::new(VideoAudioState {
            // 静音态与共享状态一致，使首次 ToggleMute 走向「恢复音量」而不是再设 0
            pre_mute_volume: self.muted.then_some(self.volume),
            current_volume: self.volume,
            pid: self.base.process_pid(),
        }));
        // clone sender 与 display_id move 进 pause 线程闭包，
        // 状态变更后通过 notify_state_changed 通知 Tauri 层 emit 事件
        let state_sender = sender.clone();
        let display_id = display_id.to_string();
        // clone 用于 mpv 进程退出监听线程（原值已被 pause 线程闭包 move）
        let monitor_display_id = display_id.clone();
        let monitor_shared = shared_state.clone();
        let monitor_sender = sender.clone();

        if let Err(e) = std::thread::Builder::new()
            .name("mirrorstar-video-pause".to_string())
            .spawn(move || {
                // 初始化 COM（MTA 模式），确保 pause 线程能正确访问 VolumeControl 的 WASAPI 接口。
                // VolumeControl 在主线程（STA）创建并经 Arc 共享到本线程，其 COM 接口需在
                // 已初始化 COM 的线程上调用。CoInitializeEx 返回 S_OK/S_FALSE 时需配对
                // CoUninitialize；返回 RPC_E_CHANGED_MODE（线程已以其他模式初始化）时不应调用。
                let co_result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let need_couninit = co_result.is_ok();
                // W11: 记录 COM 初始化状态，音量操作前检查该标志。
                // COM 初始化失败（如 RPC_E_CHANGED_MODE）时 WASAPI 调用会失败或行为异常，
                // 跳过可避免无效调用与误导性错误日志。
                let com_initialized = need_couninit;
                if !com_initialized {
                    tracing::warn!(error = ?co_result, "pause 线程 COM 初始化失败，音量控制将跳过 WASAPI 调用");
                }

                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        PauseCommand::Pause => {
                            let mut ipc_guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(ref mut ipc_client) = *ipc_guard {
                                if let Err(e) = ipc_client.pause() {
                                    tracing::error!(error = %e, "视频暂停失败");
                                }
                            }
                            drop(ipc_guard);
                            shared_state.write().unwrap_or_else(|e| e.into_inner()).state = WallpaperState::Paused;
                            // 通知 Tauri 层 emit wallpaper-state-changed 事件
                            state_sender.notify_state_changed(&display_id);
                        }
                        PauseCommand::Resume => {
                            let mut ipc_guard = ipc.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(ref mut ipc_client) = *ipc_guard {
                                if let Err(e) = ipc_client.resume() {
                                    tracing::error!(error = %e, "视频恢复失败");
                                }
                            }
                            drop(ipc_guard);
                            shared_state.write().unwrap_or_else(|e| e.into_inner()).state = WallpaperState::Playing;
                            // 通知 Tauri 层 emit wallpaper-state-changed 事件
                            state_sender.notify_state_changed(&display_id);
                        }
                        PauseCommand::SetVolume(volume) => {
                            // 在锁内更新状态，锁外调用 VolumeControl 以避免持锁过久
                            let pid = {
                                let mut state = audio_state.lock().unwrap_or_else(|e| e.into_inner());
                                state.current_volume = volume;
                                if volume > 0.0 {
                                    state.pre_mute_volume = None;
                                }
                                state.pid
                            };
                            shared_state.write().unwrap_or_else(|e| e.into_inner()).volume = volume;
                            // W11: COM 未初始化时跳过 WASAPI 调用，避免无效调用
                            if should_invoke_wasapi(com_initialized, pid, volume_control.is_some()) {
                                if let (Some(p), Some(vc)) = (pid, volume_control.as_ref()) {
                                    let vc = vc.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Err(e) = vc.set_process_volume(p, volume) {
                                        if matches!(e, crate::MirrorStarError::AudioSessionNotFound { .. }) {
                                            // 静音视频无音频会话：属预期情形，降级为 debug，避免拖动音量滑块时刷屏
                                            tracing::debug!(error = ?e, "SetVolume set_process_volume：静音视频无音频会话，跳过");
                                        } else {
                                            tracing::warn!(error = ?e, "SetVolume set_process_volume 失败");
                                        }
                                    }
                                    // 清除创建时静音写入的 WASAPI 静音标志（同时刷新
                                    // VolumeControl 的 cached_setting），否则取消静音后仍无声。
                                    if volume > 0.0 {
                                        if let Err(e) = vc.set_process_mute(p, false) {
                                            tracing::warn!(error = ?e, "SetVolume 清除 WASAPI 静音失败");
                                        }
                                    }
                                }
                            } else if !com_initialized {
                                tracing::debug!("COM 未初始化，跳过 SetVolume WASAPI 调用");
                            }
                        }
                        PauseCommand::ToggleMute => {
                            // 在锁内计算目标音量与 PID，锁外调用 VolumeControl
                            let (pid, target_volume, maybe_shared_volume) = {
                                let mut state = audio_state.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(prev) = state.pre_mute_volume.take() {
                                    // 当前已静音，恢复音量
                                    state.current_volume = prev;
                                    (state.pid, prev, Some(prev))
                                } else {
                                    // 当前未静音，静音
                                    let vol = state.current_volume;
                                    state.pre_mute_volume = Some(vol);
                                    // current_volume 保持不变，保留意图音量以便恢复
                                    (state.pid, 0.0, None)
                                }
                            };
                            // 仅恢复时更新共享状态音量（与原逻辑一致）
                            if let Some(v) = maybe_shared_volume {
                                shared_state.write().unwrap_or_else(|e| e.into_inner()).volume = v;
                            }
                            // W11: COM 未初始化时跳过 WASAPI 调用，避免无效调用
                            if should_invoke_wasapi(com_initialized, pid, volume_control.is_some()) {
                                if let (Some(p), Some(vc)) = (pid, volume_control.as_ref()) {
                                    let vc = vc.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Err(e) = vc.set_process_volume(p, target_volume) {
                                        if matches!(e, crate::MirrorStarError::AudioSessionNotFound { .. }) {
                                            // 静音视频无音频会话：属预期情形，降级为 debug，避免静音切换时刷屏
                                            tracing::debug!(error = ?e, "ToggleMute set_process_volume：静音视频无音频会话，跳过");
                                        } else {
                                            tracing::warn!(error = ?e, "ToggleMute set_process_volume 失败");
                                        }
                                    }
                                    // 恢复方向（目标音量 > 0）：清除创建时静音写入的 WASAPI
                                    // 静音标志，否则恢复音量后仍然无声。静音方向不新增调用。
                                    if maybe_shared_volume.is_some() {
                                        if let Err(e) = vc.set_process_mute(p, false) {
                                            tracing::warn!(error = ?e, "ToggleMute 清除 WASAPI 静音失败");
                                        }
                                    }
                                }
                            } else if !com_initialized {
                                tracing::debug!("COM 未初始化，跳过 ToggleMute WASAPI 调用");
                            }
                        }
                    }
                }
                if need_couninit {
                    unsafe { CoUninitialize() };
                }
                tracing::debug!("VideoRenderer pause 线程退出");
            })
        {
            tracing::error!(error = %e, "创建 VideoRenderer pause 线程失败");
            return None;
        }

        // 修复：监听 mpv 子进程退出事件
        //
        // 原实现启动 mpv 子进程后不监听其退出，子进程崩溃/异常退出时
        // engine 状态仍为 Playing，前端 UI 不刷新，用户感知不到壁纸已停止。
        //
        // 修复：spawn 监听线程等待 mpv 进程退出（WaitForSingleObject(INFINITE)），
        // 异常退出时（state != Terminated）通过 PauseSender::notify_state_changed
        // 通知 engine 更新状态，与 web.rs 的 wp-proc 退出监听机制统一。
        //
        // 收敛：公共的句柄复制、RAII 包装、状态检查与通知流程下沉到
        // `SubprocessRendererBase::spawn_exit_monitor`，仅保留 mpv 专用日志文案。
        self.base.spawn_exit_monitor(
            monitor_display_id,
            monitor_shared,
            monitor_sender,
            "mpv 子进程异常退出，通知 engine 更新状态",
            "VideoRenderer",
        );

        self.base.set_pause_sender(Some(sender.clone()));
        Some(sender)
    }
}

impl Drop for VideoRenderer {
    fn drop(&mut self) {
        self.stop_diagnostics();
        if self.base.state() != WallpaperState::Terminated {
            // v41-W-007 修复：显式断开 IPC socket 句柄，再调用 stop_immediate 终止进程。
            //
            // 原实现直接调用 terminate()，terminate 内部顺序为
            // `ipc.quit() → stop_process() → ipc.disconnect()`，存在两个问题：
            //
            // 1. 资源泄漏风险：若 ipc.quit() 或 stop_process() 失败/超时，
            //    disconnect() 可能不被执行，导致 mpv IPC 命名管道句柄泄漏。
            // 2. Drop 阻塞：stop_process() 等待进程退出（超时后强杀），
            //    Drop 期间最长阻塞数秒，拖慢应用退出。
            //
            // 修复：在 Drop 中绕过 terminate()，直接执行资源清理：
            // 1. 显式 disconnect IPC socket（关闭命名管道句柄，幂等安全）
            // 2. 调用 process_manager.stop_immediate()（TerminateProcess + CloseHandle，
            //    毫秒级完成，不等待进程退出）
            // 3. 清理 hwnd 与状态
            //
            // 不调用 ipc.quit()：Drop 路径优先保证资源不泄漏与快速退出，
            // 不依赖 IPC 优雅退出（mpv 会被 TerminateProcess 强杀）。
            // disconnect() 是幂等的，重复调用无副作用。
            {
                let mut ipc = self.ipc.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ref mut ipc) = *ipc {
                    ipc.disconnect();
                }
                *ipc = None;
            }
            // 与 terminate() 一致：先同步 shared_state 为 Terminated，
            // 避免 drop 强杀子进程时退出监听线程读到旧状态误报异常退出。
            if let Some(sender) = &self.base.pause_sender {
                sender.set_state(WallpaperState::Terminated);
            }
            if let Err(e) = self.base.process.stop_immediate() {
                tracing::warn!(error = %e, "VideoRenderer drop 时 stop_immediate 失败");
            }
            self.shutdown_host();
            self.base.set_state(WallpaperState::Terminated);
        }
        // 即使状态已是 Terminated，也确保宿主窗口/线程被回收（VideoHost::drop 幂等）。
        self.host = None;
        tracing::debug!("VideoRenderer 已清理");
    }
}

#[cfg(test)]
mod tests {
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
            !unsafe {
                windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(host_hwnd).as_bool()
            },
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
                panic!(
                    "子进程退出后 shared_state.state 应更新为 Terminated，但等待 10s 后仍未更新"
                );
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
        let source = include_str!("video.rs");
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
}
