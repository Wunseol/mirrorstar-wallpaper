# 壁纸渲染

[← 返回文档索引](../index.md) > 架构与技术栈 > 壁纸渲染

| 项目   | 内容                        |
| ---- | ------------------------- |
| 项目名称 | MirrorStar Wallpaper（镜星壁纸） |
| 文档版本 | v3.1                      |
| 更新日期 | 2026-11-24                |
| 文档状态 | 已实现（2026-11-24 按当前代码审计校准）        |

> 本文由原《壁纸渲染》与《桌面集成》的渲染路径章节（Native / WorkerW 双路径）合并去重而成。**Native/WorkerW 渲染路径的选择与对比、原生壁纸 API 实现**统一收敛至本文，其它文档不再重复展开。WorkerW 嵌入的机制细节（SetParent / 坐标转换 / DPI / Explorer 重启等）见[桌面集成与 Windows 系统 API](./04-桌面集成与Windows系统API-Desktop-Integration-and-Windows-API.md)。

---

## 1. 渲染路径选择（Native vs WorkerW）

对于每种壁纸类型，系统在两条路径中择一：

| 壁纸类型 | 渲染路径 | 资源占用 |
|----------|----------|----------|
| JPG / JPEG / PNG / BMP / TIF / TIFF / DIB（单显示器） | 原生壁纸 API（`SystemParametersInfoW` + 注册表缩放） | 零运行时资源 |
| JPG / JPEG / PNG / BMP / TIF / TIFF / DIB（多显示器） | image crate 解码 + WorkerW 嵌入（GDI 双缓冲） | 窗口 + GPU 上下文 |
| WebP / ICO | image crate 解码 + WorkerW 嵌入（GDI 双缓冲） | 窗口 + GPU 上下文 |
| GIF | image crate 解码 + WorkerW 嵌入 | 窗口 + 帧缓冲 |
| 视频 | mpv.exe 子进程 + WorkerW 嵌入 | 窗口 + 解码器 |
| 网页 | WebView2（wp-proc 子进程）+ WorkerW 嵌入 | 窗口 + 浏览器运行时 |

**设计原则**：单显示器下静态图片优先走 Native 路径（零资源）；多显示器下静态图片统一走 WorkerW 嵌入路径（`determine_wallpaper_mode_with_workerw_override(..., true)`）——`SystemParametersInfoW` 与 `clear_native_wallpaper()` 都是整机全局操作，无法按显示器独立设置，多屏必须用独立渲染器才能保证每屏独立/同图/跨屏几何与清除互不影响。WebP/ICO 及所有动态壁纸始终走 WorkerW 嵌入路径。从 Native 切换到 WorkerW（或反之）时，先调用 `clear_native_wallpaper()` 清除原生壁纸，再启动对应渲染。

> **格式边界**：添加入口识别格式为 `jpg/jpeg/png/bmp/webp/tif/tiff/ico`（`config/detect.rs` 的 `IMAGE_EXTS`，无 `dib`）。原生 API 实际支持 `jpg/jpeg/png/bmp/tif/tiff/dib`；`.dib` 不在添加识别列表，当前无法通过添加入口加入。

### 1.1 WallpaperMode 双路径判定

```rust
const NATIVE_SUPPORTED_EXTENSIONS: &[&str] =
    &["jpg", "jpeg", "png", "bmp", "tif", "tiff", "dib"];

/// 判断文件格式是否支持 Windows 原生壁纸 API
pub fn is_native_supported(file_path: &str) -> bool {
    let ext = Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    NATIVE_SUPPORTED_EXTENSIONS.contains(&ext.as_str())
}
```

> 实测自 `crates/mirrorstar-core/src/desktop/native_wallpaper.rs`，`NATIVE_SUPPORTED_EXTENSIONS = &["jpg", "jpeg", "png", "bmp", "tif", "tiff", "dib"]`。判定大小写不敏感。

| 文件格式 | WallpaperMode | 说明 |
|----------|---------------|------|
| jpg/jpeg/png/bmp/tif/tiff/dib | `Native` | 使用 `SystemParametersInfoW` + 注册表，零资源 |
| WebP / ICO | `WorkerW` | 不被原生 API 支持，image crate 解码 + GDI 双缓冲 + WorkerW 嵌入 |
| 其余（GIF/视频/网页等） | `WorkerW` | 不支持原生 API，回退到 GDI 双缓冲/子进程 + WorkerW 嵌入 |

> 添加入口按 `IMAGE_EXTS` 识别图片（不含 `dib`），因此 `.dib` 虽能被原生 API 设置，却无法从添加入口加入。

### 1.2 原生模式 vs WorkerW 模式对比

| 维度 | Native 模式 | WorkerW 模式 |
|------|-------------|--------------|
| 窗口 | 无 | 需创建无边框窗口 |
| 线程 | 无 | 壳内渲染线程（图片/GIF）；视频/网页为独立子进程 |
| GDI 对象 | 无 | GDI 双缓冲表面 |
| 内存占用 | ~0MB | 壳进程活跃 Private 7.7–8.6MB / WS 21.7–22.8MB（2026-11-24 dev 视频播放，UI 关闭）；暂停态 Private 8.7MB / WS 22.9MB；历史估计 ~10–30MB（待复测） |
| 暂停/恢复 | 空操作（no-op） | 需控制渲染循环 |
| 缩放模式 | 注册表 `WallPaperStyle`/`TileWallpaper` | GDI 双缓冲缩放算法 |
| 支持格式 | jpg/jpeg/png/bmp/tif/tiff/dib | 所有格式（含 WebP/ICO） |

> **内存口径**：仅计主进程（壳），不含 mpv / WebView2 等子进程；数据为 2026-11-24 dev（Debug 0.1.5，1920×1080 视频）实测。Native 模式的 ~0MB 为设计值，未单独复测。

### 1.3 桌面嵌入路径（raised desktop / 旧层级）

WorkerW 路径并非只有一种嵌入方式，`desktop/worker_w.rs` 按桌面层级选择 `EmbedPath`：

| EmbedPath | 触发条件 | 实现 |
|-----------|----------|------|
| `RaisedLayered(defview)` | Windows 11 raised desktop 且 `SHELLDLL_DefView` 可用 | 壁纸窗口作为**宿主**（DefView 的直接父窗口：`Progman` 或 Progman 直接子 `WorkerW`）的 **layered 子窗口**（`WS_CHILD` + `WS_EX_LAYERED`，alpha=255），插入到 DefView 正下方（z-order 锚点） |
| `LegacyWorkerW` | 旧层级；或 raised desktop 但 DefView 缺失的降级 | `SetParent(WorkerW)` + `HWND_BOTTOM`（经典 WorkerW 嵌入） |

- raised desktop 判定：Progman 带 `WS_EX_NOREDIRECTIONBITMAP`（`progman_is_raised_desktop` / `is_raised_desktop`）。
- raised 路径的宿主不固定为 Progman：`find_defview_deep` 先查 Progman 直接子，未命中再递归 Progman 直接子窗口子树（深度 ≤ 3）；宿主 = DefView 的直接父窗口，经 `choose_wallpaper_host` 校验（宿主 == Progman，或宿主的父窗口 == Progman）。
- raised 路径下 `SetParent` 可能返回 NULL 但父链已正确，嵌入以父链校验为准；关闭鼠标穿透时保留 `WS_EX_LAYERED` 并重设 alpha=255，避免画面冻结。
- raised desktop 下 `clear_native_wallpaper()` 与 `refresh_desktop()` 都会跳过 `SPI_SETDESKWALLPAPER`，避免销毁承载动态壁纸的 WorkerW / layered 子窗口。
- 运行期通过 `heal_desktop_layer` 复检 z 序（`ZOrderRepair`：`NotApplicable` / `Ok` / `Fixed` / `NeedsReembed` / `Failed`），必要时调用方重嵌。

### 1.4 缩放记忆与关闭语义（SD-03 / SD-04）

- **缩放记忆跨关闭保留**：`wallpaper_scaling_modes` 是按显示器的用户偏好（`set_scaling_mode` 即使无活跃壁纸也会写入），`close_wallpaper` 只清理 4 个运行态映射（`pause_senders` / `wallpaper_mode` / `wallpaper_sources` / `wallpapers`），不再清除缩放记忆；`cleanup_internal` / `shutdown` 仍全量清空。
- **各路径写回对齐**：原子交换（`commit_atomic_swap`）、legacy 三阶段 / Web / 纯模式回退（`complete_set_wallpaper` 后 `note_applied_scaling`）与 Native（`set_native_wallpaper_internal`）均在成功后按实际生效缩放写回记忆；仅当与当前生效值不同才写 per-display 条目（避免物化 `"all"` / 默认回退）。
- **按路径关闭全部匹配显示器**：`close_wallpaper_by_path` 收集 `wallpaper_sources` 中全部路径匹配的 `display_id` 逐个关闭（单个失败记录并继续，最终返回首错），多屏同图（AllSame / Span / PerMonitor 多屏同壁纸）删除时不会残留其它屏继续播放已删文件。

---

## 2. 静态图片壁纸

### 选择：Native API（`SystemParametersInfoW`）+ WorkerW 回退

- **`is_native_supported()`**：检测扩展名是否受原生壁纸 API 支持（JPG/JPEG/PNG/BMP/TIF/TIFF/DIB 共 7 种；WebP/ICO 不受支持）
- **`set_native_wallpaper(image_path, scaling_mode, monitor_id)`**：事务式设置——先读取旧 `WallPaperStyle`/`TileWallpaper` 备份，写入新缩放模式，再调用 `SystemParametersInfoW(SPI_SETDESKWALLPAPER)`；设置失败时回滚注册表后返回原始错误。`monitor_id` 非 `None` 时直接拒绝（原生 API 只作用于整个桌面，不支持指定显示器）
- **WebP / ICO 回退**：执行 image crate 解码 + GDI 双缓冲 + WorkerW 嵌入
- 历史数据：旧文档标注「约 10ms 完成」，2026-11-24 未复测（原因为纯注册表 + SPI 调用，无窗口/线程），标注为历史/待复测

### 2.1 SystemParametersInfoW 方案

```rust
/// 使用原生 API 设置静态壁纸（先备份、后修改、失败回滚）
pub fn set_native_wallpaper(
    image_path: &str,
    scaling_mode: ScalingMode,
    monitor_id: Option<&str>,
) -> Result<(), MirrorStarError> {
    // 原生模式作用于整个桌面，不支持指定显示器
    if let Some(id) = monitor_id {
        return Err(MirrorStarError::DesktopIntegration(format!(
            "原生壁纸模式不支持指定显示器: {}", id
        )));
    }

    // ① 事务准备：读取旧注册表值用于失败回滚（读取失败返回 None，不阻塞主流程）
    let old_values = read_wallpaper_style();

    // ② 写入新缩放模式（WallPaperStyle / TileWallpaper 均为 REG_SZ）
    let (new_style, new_tile) = scaling_mode_to_style(scaling_mode);
    write_wallpaper_style(new_style, new_tile)?;

    // ③ 设置壁纸图片
    if let Err(e) = set_wallpaper_image(image_path) {
        // ④ 失败回滚注册表到调用前状态，仍返回原始错误
        if let Some((old_style, old_tile)) = old_values {
            if let Err(rollback_err) = write_wallpaper_style(&old_style, &old_tile) {
                tracing::error!(error = %rollback_err, "回滚注册表失败，系统可能处于不一致状态");
            }
        }
        return Err(e);
    }
    Ok(())
}

/// 内部：编码宽字符后调用 SPI_SETDESKWALLPAPER
fn set_wallpaper_image(image_path: &str) -> Result<(), MirrorStarError> {
    let wide_path = encode_wide(image_path);
    unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide_path.as_ptr() as *mut _),
            SPIF_UPDATEINIFILE | SPIF_SENDWININICHANGE,
        )?;
    }
    Ok(())
}
```

> 缩放模式 → 注册表映射收敛在纯函数 `scaling_mode_to_style`（`("0","0")` Center、`("2","0")` Stretch、`("6","0")` Fit、`("10","0")` Fill、`("0","1")` Tile），由单元测试锁定。

### 2.2 缩放模式 → 注册表映射

注册表路径 `HKEY_CURRENT_USER\Control Panel\Desktop`，`ScalingMode` 枚举实际为五个值 **`Fill` / `Fit` / `Stretch` / `Tile` / `Center`**（默认 `Fill`，**没有 Original**）：

| ScalingMode | WallPaperStyle | TileWallpaper | 效果 |
|-------------|---------------|---------------|------|
| Center | 0 | 0 | 居中显示 |
| Stretch | 2 | 0 | 拉伸填充 |
| Fit | 6 | 0 | 等比适应 |
| Fill | 10 | 0 | 等比裁切填充 |
| Tile | 0 | 1 | 平铺（原始尺寸重复铺满） |

***

## 3. 视频播放（mpv.exe 子进程）

### 选择：外部 mpv.exe 子进程

- **轻量高效 + 硬件加速**：`--hwdec=auto`，4K 视频流畅播放
- **全格式支持**：基于 FFmpeg，支持 mp4/mkv/webm/avi 等常见格式
- **进程隔离**：独立子进程，崩溃不影响主应用；通过命名管道 JSON IPC 控制
- **无 FFI 依赖**：不嵌入 libmpv2 / mpv-2.dll，避免 FFI 绑定与 DLL 版本耦合

### 集成方式

```
VideoRenderer → 创建隐藏宿主窗口（WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE） → 启动 mpv.exe（--idle=yes + --wid=<宿主> + IPC 管道） → MpvIpcClient 通过命名管道 JSON IPC 加载视频 → 查找宿主内 mpv 子窗口（类名 "mpv" + PID 校验） → 将宿主 SetParent 嵌入桌面壁纸层
```

**宿主窗口 + `--wid`**：本进程先创建隐藏的 Win32 宿主窗口（`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`，无 `WS_VISIBLE`），mpv 通过 `--wid=<宿主 HWND>` 只创建 `WS_CHILD` 的 vo 子窗口，**不产生任何顶层窗口**（任务栏 / Alt+Tab 不会出现 mpv）。嵌入操作只作用于宿主，避免把 `WS_EX_LAYERED` 写到 mpv D3D11 输出窗口上，也规避了 mpv 顶层窗口 `SetParent` 的 NULL 二义性。

### 启动策略：先 idle 后 loadfile（避免黑屏竞态）

mpv **不以视频路径作为命令行参数**启动，而是先 `--idle=yes` 启动空窗口，稳定嵌入 WorkerW 后通过 IPC `loadfile` 加载视频。这避免了"启动即解码 + 窗口重父化 resize"时 D3D11 纹理创建的竞态（曾导致桌面黑屏）。

> **实测（2026-11-24 dev）**：视频壁纸切换（点击到开始播放并嵌入）上一张 **379ms**、下一张 **~431ms**，满足 <0.5s 目标；冷启动 `setup_ready` 43ms 见[桌面集成与 Windows 系统 API](./04-桌面集成与Windows系统API-Desktop-Integration-and-Windows-API.md) §1.10。

### mpv 启动参数（实测自 video.rs::build_mpv_args）

```
mpv.exe --idle=yes \
  --no-input-default-bindings \
  --loop-file \
  --hwdec=auto \
  --vo=gpu \
  --scale=ewa_lanczossharp \
  --input-vo-keyboard=no \
  --window-dragging=no \
  --no-osc \
  --no-osd-bar \
  --title=MirrorStarVideo \
  --input-media-keys=no \
  --no-input-terminal \
  --no-terminal \
  --keep-open=no \
  --force-window=yes \
  --border=no \
  --show-in-taskbar=no \
  --focus-on=never \
  --geometry=+32000+32000 \
  --wid=<宿主 HWND> \
  --input-ipc-server=\\.\pipe\mirrorstar-mpv-{uuid} \
  --cache=yes \
  --vd-queue-enable=yes \
  --vd-queue-max-samples=5 \
  --vd-queue-max-secs=0.2 \
  --vd-queue-max-bytes=201326592 \
  --ad-queue-max-bytes=4194304 \
  --demuxer-max-back-bytes=0 \
  --cache-secs=0.5 \
  --vd-lavc-threads=4 \
  --demuxer-readahead-secs=0.5 \
  --d3d11-flip=no \
  --config-dir=<data_root>/mpv \
  --log-file=<data_root>/logs/mpv-<suffix>.log
```

要点：

- `--wid=<宿主>`：把 mpv 的 vo 子窗口挂到本进程创建的隐藏宿主内；mpv 不产生顶层窗口（宿主随后被嵌入桌面壁纸层）
- `--idle=yes`：初始不加载文件（配合 IPC `loadfile`，见上方竞态说明）
- `--loop-file`：循环播放；`--hwdec=auto` + `--vo=gpu`：硬件加速
- `--scale=ewa_lanczossharp`：均衡/画质档的高质量升采样（1080p → 4K 壁纸更锐利）；性能档为 `bicubic`。色度由 `--cscale` 按档位单独控制，与缩放模式的 panscan/keepaspect 互不冲突
- `--border=no`：窗口矩形与客户区一致，避免嵌入后屏幕顶部/右侧不刷新（Win11 24H2 边框对齐问题）
- `--show-in-taskbar=no`：任务栏闪现在 `--wid` 宿主架构下已从根源消除（mpv 不再创建顶层窗口），保留此参数以兼容未来版本
- `--focus-on=never`：mpv 不抢占前台焦点，避免冷启动浮动期触发 `EVENT_SYSTEM_FOREGROUND` 被误判为真全屏
- `--geometry=+32000+32000`：`--wid` 下位置由宿主决定（参数被忽略），保留作为非 `--wid` 回退路径的离屏防御
- `--input-ipc-server`：暴露命名管道，供 `MpvIpcClient` 发送 mpv 原生 JSON 协议命令
- `--window-dragging=no`：禁用 mpv 自带的窗口拖动；否则用户在视频区域按下并拖动会进入 Win32 模态移动循环，导致 mpv 命令处理停摆、退出延迟（纯净模式退出时临时覆盖窗仍置顶，表现为"壁纸可被拖动"）
- **缓存与内存限流**：`--cache=yes` + `--cache-secs=0.5`（启用 0.5s 有界 demuxer 缓存，降低循环点 seek/解码器重配间隙；2026-12 实测 1080p165Hz 下 4K60 循环间隙约 15–17ms → 13–14ms，mpv WS 约 +19MB）、默认小队列 `--vd-queue-enable=yes` + 5 帧/0.2s/192MB（4K60 保持原生 d3d11va，GPU 8.4–8.6%；深层队列会退化为 d3d11va-copy）、`--ad-queue-max-bytes=4194304`（音频解码队列上限 4MB）、`--demuxer-max-back-bytes=0`（禁用后退缓冲）
  > 注意：勿加 `--demuxer-max-bytes=0`，该参数会导致 demuxer 无法缓冲而立即 EOF 退出（桌面黑屏）。
- **进一步限流**：`--vd-lavc-threads=4`（限制软解线程数，压低参考帧缓冲上限）、`--demuxer-readahead-secs=0.5`（配合 0.5s 缓存，压缩前向预读窗口）
- `--config-dir=<data_root>/mpv`：重定向 mpv 配置目录，避免写穿到 `%APPDATA%\mpv`，保持数据收束到安装目录
- `--d3d11-flip=no`：强制 bitblt 呈现模式，与 SetParent 重父化兼容，降低嵌入后 swapchain 重配置失败概率（双保险）
- `--log-file`：mpv 日志写入数据根 `logs/mpv-<uuid>.log`，v5.2 引入用于崩溃诊断
- **缩放模式对应参数**：`Fill` → `--video-unscaled=no --panscan=1.0`；`Fit` → `--video-unscaled=no --panscan=0.0`；`Stretch` → `--video-unscaled=no --keepaspect=no`；`Center` / `Tile` → `--video-unscaled=yes`（mpv 无原生平铺能力，Tile 回退为原始尺寸居中）

### mpv.exe 查找：find_mpv()

`find_mpv()` 委托 `SubprocessRendererBase::find_bundled_executable(Some("mpv"), "mpv.exe", "mpv")`，查找顺序为三级：

1. **exe 同目录**：`<exe 所在目录>/mpv/mpv.exe`
2. **向上回溯仓库根**：从 exe 目录开始向上回溯**最多 8 层祖先**，检查 `<祖先>/mpv/mpv.exe`（覆盖开发模式下 exe 在 `target/debug/`、捆绑 mpv 在仓库根 `mpv/` 的场景）
3. **PATH 回退**：让操作系统在系统 PATH 中查找 `mpv.exe`

均未找到时启动失败，提示用户放置捆绑 mpv 或加入 PATH。

### 窗口查找：find_mpv_child(host, pid)

- `FindWindowExW` 在宿主窗口下按类名 `"mpv"` 查找 mpv 的 vo 子窗口
- **重试**：`VIDEO_HOST_CHILD_FIND_RETRIES` = 20 次 × 100ms（总 2s）等待 mpv 创建 VO 子窗口
- **PID 校验**：`GetWindowThreadProcessId` 验证子窗口所属进程与 mpv 子进程 PID 一致
- 该子窗口仅用于确认 VO 已初始化并记录诊断 hwnd；**桌面嵌入对象是宿主窗口**，不是 mpv 子窗口

### 音量控制：WASAPI（非 mpv IPC）

音量控制通过 Core Audio WASAPI（`VolumeControl`，`ISimpleAudioVolume`）按 PID 定位 mpv 音频会话实现，**不使用** mpv IPC 音量命令，与系统音量混合器统一。

### 超时 / 重试参数

mpv / wp-proc 的 IPC 连接重试与窗口查找重试参数（`MPV_CONNECT_RETRIES` / `WP_PROC_CONNECT_RETRIES` / `WINDOW_FIND_RETRIES`）统一权威定义与完整参数表见[进程架构与 IPC](./03-进程架构与IPC-Process-Architecture-and-IPC.md)§4.3，本文不再重复列出。

### VideoRenderer（video.rs）

- 位于 `crates/mirrorstar-core/src/wallpaper/video.rs`，负责视频壁纸完整生命周期（行数以实测为准）
- 构造函数接收 `file_path`、`ScalingMode`、`Option<Arc<Mutex<VolumeControl>>>`
- 管道名：`mirrorstar-mpv-{uuid}`（每个实例独立命名管道）

***

## 4. GIF 播放

### 选择：image crate (GifDecoder) + GDI 双缓冲

### 设计方案

```
image crate 解码 → 帧缓冲 → GDI 双缓冲渲染到 HWND → 精确帧定时
```

使用 `image::codecs::gif::GifDecoder` 逐帧解码；`image 0.25` 以 `default-features=false` 仅启用实际格式（png/jpeg/gif/bmp/webp/tiff/**ico** + rayon）。

### 内存管理（GifMemoryStrategy）

位于 `mirrorstar-core/src/wallpaper/gif_memory.rs`，按暂停时的内存/恢复权衡分四档：

| 策略 | 行为 | 内存占用 | 恢复速度 |
|------|------|----------|----------|
| `Aggressive` | 暂停时释放所有帧，仅保留当前帧 | 最低 | 慢（需重新解码） |
| `Balanced`（默认） | 暂停时保留最近 N 帧（默认 10） | 折中 | 快 |
| `Performance` | 暂停时保留所有帧 | 最高 | 最快 |
| `Adaptive` | 根据系统可用内存 / GIF 大小自动选择 | 自适应 | 自适应 |

- **帧像素内存预算**：配置 `gif.max_memory_mb` 默认 **40MB**（合法范围 `[10, 500]`），解码后帧总内存不超过该值；配置未注入引擎时库层回退默认 **15MB**（`gif_decode::DEFAULT_MAX_GIF_MEMORY_MB`）；`update_config` 对 `max_memory_mb` 以同一区间硬校验（越界返回 `InvalidConfig`），且引擎策略按落盘后 `ConfigManager` 已校验配置下发（SD-44，避免越界值绕过内存预算护栏）
- **平衡保留帧数**：配置 `gif.balanced_keep_frames` 默认 **10**（合法范围 `[1, 1000]`）
- **暂停按策略执行**：`Aggressive` 释放到仅当前帧；`Balanced`（默认）保留当前帧附近 10 帧；`Performance` 全部保留；`Adaptive` 按可用内存自动选择（充足则全保留，紧张则按预算保留部分帧）
- 上述配置项由 `ConfigManager` 在启动时注入引擎（`set_gif_memory_strategy` / `gif_max_memory_mb`），并支持热重载

***

## 5. 网页壁纸

### 选择：WebView2（webview2-com 0.34，子进程创建）

- **硬件加速**：Chromium 引擎，GPU 合成
- **进程隔离**：WebView2 环境在壳进程 `--wp-proc` 模式子进程中创建，壳进程仅作代理层
- **轻量**：系统预装 WebView2 Runtime，无需捆绑 CEF

### 设计方案

```
WebRenderer（web.rs）→ 以 `--wp-proc` 模式启动壳进程自身 → 子进程用 webview2-com 创建 WebView2 环境 → 查找窗口 HWND + PID 校验 → SetParent 嵌入 WorkerW → WpProcIpcClient 命名管道控制
```

- `WebRenderer` 位于 `mirrorstar-core/src/wallpaper/web.rs`，为代理层（行数以实测为准）
- 子进程接口通过 `mirrorstar-core/src/ipc/wp_proc.rs` 的 `WpProcIpcClient` 通信
- 命令集：`Play` / `Terminate` / `SetPosition` / `Pause` / `Resume` / `SetVolume` / `ToggleMute`（JSON + 换行分隔，无 `Navigate`）
- **来源限制**：添加入口**仅接受本地 `.html` / `.htm` 文件**；远程 http/https 默认拒绝（`ALLOWED_REMOTE_DOMAINS` 为空，仅 `localhost` / `127.0.0.1` 放行）；源字符串以 `javascript:` / `data:` / `vbscript:` / `file:` 开头一律拒绝，本地路径由程序转换为 `file://` 后交给 WebView2
- **WebView2 依赖**：依赖系统预装的 WebView2 Runtime；程序**不提供内置引导安装 / Bootstrapper**，缺失时网页壁纸与网页预览不可用，其余壁纸类型不受影响
- **按需创建 / 关闭即销毁**：仅启用网页壁纸时才启动 wp-proc 子进程，避免闲置时占用 WebView2 运行时资源
- **播放失败清理（SD-32）**：`WebRenderer::play` 在 IPC 连接、`Play` 命令下发或查找 wp-proc 窗口任一步失败时统一调用 `terminate()`（置 `Terminated` → 请求退出 / 停止子进程 → 回收 WebView2 `UserDataFolder` → 断开 IPC），随后返回原始错误，避免失败后残留 wp-proc 子进程与磁盘缓存（与 `VideoRenderer::play` 失败清理同构）
- **缩放模式**：网页壁纸当前**不应用** `ScalingMode`（引擎仅记录该值）；WebView2 视口铺满屏幕区域，页面缩放/布局由网页自身负责
- 命名管道：`\\.\pipe\mirrorstar-wp-{uuid}`；进程与 IPC 细节详见[进程架构与 IPC](./03-进程架构与IPC-Process-Architecture-and-IPC.md)

> **主窗口关系**：主窗口已改为独立 Slint 原生 UI 子进程 `mirrorstar-ui.exe`，壳不再创建 WebView2 主窗口；WebView2 仅用于网页壁纸（`--wp-proc` 子进程）与 UI 预览的按需临时子窗口。

***

## 6. 视频首帧开机静态壁纸

**目标**：应用开机自启前、以及动态壁纸窗口消失（全屏 terminate、系统关机）时，桌面显示当前视频壁纸的首帧，而不是用户原壁纸或黑屏；托盘退出仍恢复用户真正的原壁纸。

### 6.1 首帧缓存

- **触发**：视频壁纸成功应用后（手动设置 / 轮切 / 开机恢复），异步用随包 mpv 抽取约 0.1s 的帧，等比缩放到长边 ≤ 3840（不放大），以 JPEG（质量 90）落盘到 `data_root/boot_frames/boot_{path_hex}.jpg`（`path_hex` 为 16 位十六进制路径哈希）。
- **写入**：同目录唯一临时文件 + `rename` 原子替换；缓存不早于源文件修改时间时直接复用，同一源路径的并发请求在进程内去重。原子替换失败时**保留旧缓存**，不删除可能正被系统壁纸引用的文件（错误向上传播，调用方 best-effort 忽略）。
- **解码防护**：与缩略图一致，解码前设置尺寸与分配上限（单边 ≤ 20000 像素、解码像素缓冲 ≤ 200MB），并保留显式尺寸 / 缓冲二次校验，避免解压炸弹在检查前把超大缓冲读入内存。
- **范围**：仅 `Video`；GIF / 网页不生成首帧。
- **容错**：生成失败仅记日志，不影响视频播放；写入前会再次校验缓存文件是否存在。
- **路径识别**：`is_boot_frame_path` 按 `boot_frames/boot_{16hex}.jpg` 命名（忽略大小写）识别首帧缓存，父目录名为 `boot_frames` 即可，兼容便携版数据根在两次启动间变化，避免托盘退出时把首帧图当成用户原壁纸恢复。
- **生命周期**：缓存文件不随壁纸条目删除而清理——系统壁纸可能仍指向该文件，删除会导致桌面壁纸失效。

### 6.2 运行时跟踪

- 只跟踪**主屏当前视频首帧**：PerMonitor 布局取主屏单元，AllSame / Span 全局编排取全局单元。
- 跟踪项记录显示器、壁纸条目、首帧缓存路径与该屏缩放模式；主屏切到非视频壁纸时清除跟踪，避免 Explorer 自愈或关机时写入过期首帧。
- **删除同步**：删除的正是当前跟踪的视频壁纸时清除跟踪；若跟踪被清除且删除后已无任何壁纸，则恢复用户原壁纸，避免桌面停留在已删除壁纸的首帧。首帧缓存文件仍保留不删除。

### 6.3 三个安全写入时机

写入分两类：**注册表持久化**（`persist_native_wallpaper`，只写 `WallPaperStyle` / `TileWallpaper` / `WallPaper`，不调用 `SystemParametersInfoW`、不广播 `WM_SETTINGCHANGE`，不触发桌面重建 / WorkerW 销毁，注册表值在下次桌面初始化时生效）与**立即刷新**（`SPI_SETDESKWALLPAPER`，会重建桌面壁纸承载层，因此只在"本进程没有存活的动态壁纸窗口"时使用）。当前只有视频全屏 terminate 使用立即刷新：

| 时机 | 写入方式 | 前置条件 | 为什么安全 |
|------|----------|----------|------------|
| 应用启动，`apply_boot` 之前 | 注册表持久化（`persist_native_wallpaper`） | 主屏单元当前壁纸条目为 Video 且首帧缓存已存在 | 只写注册表，不触发桌面重建 / WorkerW 销毁；本进程尚无动态壁纸窗口；缩放模式取该屏配置，缺省 `Fill`；注册表值在下次桌面初始化时生效 |
| 视频全屏 terminate 之后 | `SPI_SETDESKWALLPAPER`（唯一的自动立即刷新时机） | `has_live_wallpaper_window() == false`，且释放引擎锁后用 `try_lock` 二次校验仍无存活壁纸窗口；主屏未在本次终止中失败、缓存存在 | `VideoRenderer::terminate` 内的 `shutdown_host()` 已销毁视频宿主窗口；`try_lock` 取不到锁（并发恢复 / 切换进行中）或已有存活窗口即跳过，避免与全屏恢复竞态；写入在 engine 锁释放后执行，避免持锁阻塞其它命令 |
| 系统关机 / 注销（`WM_QUERYENDSESSION`） | 注册表持久化（`persist_native_wallpaper`） | 跟踪存在且缓存存在 | 独立线程写入 + 主线程 ≤2s 有界等待，不获取 engine 锁、不广播 `WM_SETTINGCHANGE`，避免在关机消息泵中自阻塞与 WorkerW 重建；若 `ExitRequested` 清理恢复了原壁纸，清理末尾再写回首帧并清除会话结束标志 |

### 6.4 托盘退出与跨会话原壁纸

- 用户真正的原壁纸持久化到 `data_root/original_wallpaper.txt`（原子写）。
- 启动时通过 `SPI_GETDESKWALLPAPER` 读取当前系统壁纸：若不是首帧缓存路径，视为用户当前壁纸并更新持久化值；若是首帧缓存，则保留已有持久化值，避免把首帧当成原壁纸。
- `SPI_GETDESKWALLPAPER` 返回空（幻灯片 / 纯色 / Windows 聚焦等非经典桌面）时视为无原壁纸，**不复活**历史持久化值，保持原有 `refresh_desktop` 语义。
- 托盘退出恢复该持久化的原壁纸；关机 / 注销路径在清理末尾通过注册表持久化写回首帧（不广播 `WM_SETTINGCHANGE`），使下次开机前桌面仍停留在首帧画面。若关机 / 注销被取消，则清除会话结束标志，之后托盘退出仍恢复原壁纸。

### 6.5 限制与非目标

- **启动 / 关机只做注册表持久化**：不调用 `SPI_SETDESKWALLPAPER`，当前会话的桌面视觉由动态壁纸覆盖，注册表值在下次桌面初始化时才生效；只有视频全屏 terminate 后才立即刷新静态壁纸。
- **不在每次轮切 / 切换完成后立即写系统壁纸**：Win11 raised desktop 下 `SPI_SETDESKWALLPAPER` 会重建 WorkerW / 桌面壁纸承载层，可能打掉正在播放的动态壁纸窗口；轮切只更新首帧缓存与跟踪。
- **异常断电 / 崩溃**：无法执行关机钩子，下次开机会显示上一次安全写入的首帧——仍是首帧，但可能不是最新一张。
- **多屏**：以"主屏首帧铺满全部屏"的单张系统壁纸呈现，不做按屏合成。
- **GIF / 网页**：不生成首帧、不写入。

### 6.6 涉及代码

| 文件 | 职责 |
|------|------|
| `crates/mirrorstar-core/src/config/thumbnail.rs` | 首帧缓存生成（mpv 抽帧、缩放、JPEG 编码、原子落盘）与缓存路径工具 |
| `crates/mirrorstar-core/src/desktop/mod.rs` | 原壁纸解析与持久化（`original_wallpaper.txt`），启动时区分首帧缓存 |
| `src-tauri/src/state.rs` | 运行时首帧跟踪、无锁写入、会话结束有界写入 |
| `src-tauri/src/scheduler.rs` | 启动期在 `apply_boot` 之前写入首帧 |
| `src-tauri/src/commands/wallpaper.rs` | 视频壁纸设置成功后更新 / 清除跟踪 |
| `src-tauri/src/platform/explorer.rs` | 接收 `WM_QUERYENDSESSION` 并触发会话结束写入 |

***

**相关文档：**

- [架构与技术栈总览](./01-架构与技术栈总览-Architecture-and-Tech-Stack-Overview.md)
- [进程架构与 IPC](./03-进程架构与IPC-Process-Architecture-and-IPC.md)
- [桌面集成与 Windows 系统 API](./04-桌面集成与Windows系统API-Desktop-Integration-and-Windows-API.md)
- [暂停恢复机制](./06-暂停恢复机制-Pause-Resume.md)
- [性能优化](./09-性能优化-Performance.md)