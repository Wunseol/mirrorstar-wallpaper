//! 壁纸模式分发：根据壁纸来源与类型决定使用 Native API 还是 WorkerW 嵌入。
//!
//! # 模式切换状态机（v41-W-015）
//!
//! `WallpaperMode` 有两个状态，由 `determine_wallpaper_mode` 根据壁纸类型与来源决定：
//!
//! - `Native`：静态图片 + 原生 API 支持的格式（.jpg/.png 等）。零资源占用，
//!   不创建渲染器，不嵌入 WorkerW，直接调用 `native_wallpaper::set_wallpaper`。
//! - `WorkerW`：GIF / Video / Web，或原生 API 不支持的图片格式。创建对应渲染器，
//!   通过 `DesktopIntegrator::embed_wallpaper` 嵌入 WorkerW 层。
//!
//! ## 切换条件
//!
//! | 类型 | 来源 | 格式原生支持 | 模式 |
//! |------|------|--------------|------|
//! | Image | File | 是 | Native |
//! | Image | File | 否 | WorkerW |
//! | Image | Url | — | WorkerW（仅 File 支持 Native） |
//! | Gif/Video/Web | * | — | WorkerW |
//!
//! ## 切换副作用
//!
//! - **进入 Native**：`set_native_wallpaper_internal` 设置原生壁纸，`pause_senders`
//!   不注册（Native 模式无快速控制路径），`wallpaper_mode` 记录 Native。
//! - **进入 WorkerW**：`construct_renderer` 创建渲染器并 `play()`（含 IPC 连接），
//!   `embed_and_register_renderer` 嵌入 WorkerW + 注册 `pause_senders` +
//!   `wallpaper_sources`，`wallpaper_mode` 记录 WorkerW。
//! - **模式切换**（同显示器重新设置壁纸）：`prepare_set_wallpaper` 先关闭现有壁纸
//!   （Native 调用 `clear_native_wallpaper`，WorkerW 调用 `close_wallpaper` 清理渲染器），
//!   再按新类型决定模式。Native → WorkerW 或 WorkerW → Native 均通过此路径完成。
//!
//! ## 分发风格
//!
//! 本模块只保留纯函数模式判定（[`determine_wallpaper_mode`] /
//! [`determine_wallpaper_mode_with_workerw_override`]）与 Native 窄入口
//! （[`WallpaperEngine::set_native_wallpaper_for_display`]）。
//! WorkerW 壁纸的设置/切换（含视频缩放模式重启）统一由壳层共享切换编排
//! （`src-tauri/src/wallpaper_switch.rs::switch_wallpaper`）执行：锁外构建渲染器
//! （`construct_renderer`）、原子交换或三阶段回退；core 不再保留同步 WorkerW 编排。

use crate::desktop::native_wallpaper;
use crate::wallpaper::{ScalingMode, WallpaperSource, WallpaperType};
use crate::MirrorStarError;

use super::manager::WallpaperEngine;

/// 壁纸模式：跟踪当前壁纸使用原生 API 还是 WorkerW 嵌入
#[derive(Debug, Clone, PartialEq)]
pub enum WallpaperMode {
    /// 静态图片使用 Windows 原生 API（零资源占用）
    Native,
    /// 动态壁纸使用 WorkerW 嵌入
    WorkerW,
}

/// 根据壁纸来源和类型决定使用 Native 还是 WorkerW 模式（单屏默认策略）
///
/// - Image + 支持原生 API 的文件格式 → Native
/// - Image + 不支持原生 API 的格式 → WorkerW
/// - Gif/Video/Web → WorkerW
pub fn determine_wallpaper_mode(
    source: &WallpaperSource,
    wallpaper_type: WallpaperType,
) -> WallpaperMode {
    determine_wallpaper_mode_with_workerw_override(source, wallpaper_type, false)
}

/// 兼容多屏拓扑的模式判定。
///
/// Native 使用整机 `SystemParametersInfoW` + 全局清除，无法按显示器独立设置；
/// `force_workerw_for_static = true`（当前枚举到多块显示器）时，静态图片改走
/// WorkerW 渲染器，保证每屏独立/跨屏/同图排列下的窗口几何与清除互不影响。
/// 单显示器保持 Native（零运行时资源）。
pub fn determine_wallpaper_mode_with_workerw_override(
    source: &WallpaperSource,
    wallpaper_type: WallpaperType,
    force_workerw_for_static: bool,
) -> WallpaperMode {
    match wallpaper_type {
        WallpaperType::Image => {
            if !force_workerw_for_static {
                if let WallpaperSource::File(path) = source {
                    if native_wallpaper::is_native_supported(path) {
                        return WallpaperMode::Native;
                    }
                }
            }
            WallpaperMode::WorkerW
        }
        WallpaperType::Gif | WallpaperType::Video | WallpaperType::Web => WallpaperMode::WorkerW,
    }
}

impl WallpaperEngine {
    /// Native 模式窄入口：关闭指定显示器现有壁纸后，用 Windows 原生 API 设置静态壁纸。
    ///
    /// 仅处理 Native 路由（`SystemParametersInfo` + `wallpaper_mode`/`wallpaper_sources`
    /// 登记 + SD-04 缩放记忆写回）。WorkerW 壁纸的设置/切换由壳层共享切换编排执行
    /// （`src-tauri/src/wallpaper_switch.rs::switch_wallpaper`），core 不再保留同步
    /// WorkerW 编排，因此本入口不接受 WorkerW 类型的目标。
    ///
    /// 调用者：共享切换编排的 `SwitchRoute::Native` 分支。
    pub fn set_native_wallpaper_for_display(
        &mut self,
        display_id: &str,
        source: &WallpaperSource,
        wallpaper_type: WallpaperType,
        scaling_mode: ScalingMode,
    ) -> Result<(), MirrorStarError> {
        let WallpaperSource::File(path) = source else {
            return Err(MirrorStarError::DesktopIntegration(
                "原生壁纸仅支持本地文件".to_string(),
            ));
        };
        tracing::info!(display_id, path = %path, "使用 Windows 原生 API 设置静态壁纸");
        // 先关闭现有壁纸（旧 Native 清除系统壁纸 / 旧 WorkerW terminate 并清理登记），
        // 与三阶段 prepare_set_wallpaper 的关闭语义一致。
        if self.has_wallpaper(display_id) {
            self.close_wallpaper(display_id)?;
        }
        self.set_native_wallpaper_internal(display_id, path, scaling_mode, source, wallpaper_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::volume::VolumeControl;
    use crate::desktop::DesktopIntegrator;
    use crate::wallpaper::{create_pause_channel, PauseSender, WallpaperRenderer, WallpaperState};
    use std::sync::{Arc, Mutex};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    #[test]
    fn determine_mode_image_native_supported() {
        // .jpg files are supported by native API
        let source = WallpaperSource::File("test.jpg".to_string());
        let mode = determine_wallpaper_mode(&source, WallpaperType::Image);
        assert_eq!(mode, WallpaperMode::Native);
    }

    #[test]
    fn determine_mode_multi_display_routes_native_formats_to_workerw() {
        let source = WallpaperSource::File("test.jpg".to_string());
        assert_eq!(
            determine_wallpaper_mode_with_workerw_override(&source, WallpaperType::Image, true),
            WallpaperMode::WorkerW,
            "多显示器下静态图必须走 WorkerW 才能按屏独立/跨屏统一定位"
        );
        assert_eq!(
            determine_wallpaper_mode_with_workerw_override(&source, WallpaperType::Image, false),
            WallpaperMode::Native,
            "单显示器继续使用零资源 Native 路径"
        );
    }

    #[test]
    fn determine_mode_image_native_not_supported() {
        // .webp files are NOT supported by native API
        let source = WallpaperSource::File("test.webp".to_string());
        let mode = determine_wallpaper_mode(&source, WallpaperType::Image);
        assert_eq!(mode, WallpaperMode::WorkerW);
    }

    #[test]
    fn determine_mode_gif_always_workerw() {
        let source = WallpaperSource::File("test.gif".to_string());
        let mode = determine_wallpaper_mode(&source, WallpaperType::Gif);
        assert_eq!(mode, WallpaperMode::WorkerW);
    }

    #[test]
    fn determine_mode_video_always_workerw() {
        let source = WallpaperSource::File("test.mp4".to_string());
        let mode = determine_wallpaper_mode(&source, WallpaperType::Video);
        assert_eq!(mode, WallpaperMode::WorkerW);
    }

    #[test]
    fn determine_mode_web_always_workerw() {
        let source = WallpaperSource::Url("https://example.com".to_string());
        let mode = determine_wallpaper_mode(&source, WallpaperType::Web);
        assert_eq!(mode, WallpaperMode::WorkerW);
    }

    // ========== Mock Renderer & 集成测试 ==========

    /// Mock 渲染器，用于测试 WallpaperEngine 的状态管理
    ///
    /// `hwnd()` 返回 `None` 以跳过 WorkerW 嵌入逻辑，使 `embed_and_register_renderer`
    /// 可以在无 Win32 桌面环境的情况下完成状态注册。
    struct MockRenderer {
        state: WallpaperState,
        played: bool,
        terminated: bool,
        pause_sender: Option<PauseSender>,
    }

    impl MockRenderer {
        fn new() -> Self {
            let (sender, _rx, _shared) = create_pause_channel();
            Self {
                state: WallpaperState::Initializing,
                played: false,
                terminated: false,
                pause_sender: Some(sender),
            }
        }
    }

    impl WallpaperRenderer for MockRenderer {
        fn play(&mut self) -> Result<(), crate::MirrorStarError> {
            self.played = true;
            self.state = WallpaperState::Playing;
            Ok(())
        }
        fn pause(&mut self) -> Result<(), crate::MirrorStarError> {
            self.state = WallpaperState::Paused;
            Ok(())
        }
        fn resume(&mut self) -> Result<(), crate::MirrorStarError> {
            self.state = WallpaperState::Playing;
            Ok(())
        }
        fn set_position(
            &mut self,
            _x: i32,
            _y: i32,
            _w: i32,
            _h: i32,
        ) -> Result<(), crate::MirrorStarError> {
            Ok(())
        }
        fn terminate(&mut self) -> Result<(), crate::MirrorStarError> {
            self.terminated = true;
            self.state = WallpaperState::Terminated;
            Ok(())
        }
        fn hwnd(&self) -> Option<HWND> {
            None // 返回 None 跳过 WorkerW 嵌入
        }
        fn state(&self) -> WallpaperState {
            self.state
        }
        fn create_pause_sender(&mut self, _display_id: &str) -> Option<PauseSender> {
            self.pause_sender.take()
        }
    }

    /// 创建测试用 WallpaperEngine
    ///
    /// 初始化 COM（MTA 模式）并构造真实的 `DesktopIntegrator` 和 `VolumeControl`。
    /// 如果 COM 环境不可用（如无音频设备的环境），返回 `None` 让调用方跳过测试。
    ///
    /// 注意：不调用 `CoUninitialize`，由测试线程退出时自动清理 COM 引用计数。
    fn create_test_engine() -> Option<WallpaperEngine> {
        // 尝试初始化 COM（MTA 模式）。若线程已以其他模式初始化，
        // CoInitializeEx 返回 RPC_E_CHANGED_MODE，但 COM 仍可能可用。
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

        let desktop = Arc::new(Mutex::new(DesktopIntegrator::new()));
        let volume_control = match VolumeControl::new() {
            Ok(vc) => Arc::new(Mutex::new(vc)),
            Err(_) => return None,
        };

        Some(WallpaperEngine::new(desktop, volume_control))
    }

    // ---------- is_native_mode 测试 ----------

    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_is_native_mode() {
        let mut engine = match create_test_engine() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };

        // 未设置任何模式
        assert!(!engine.is_native_mode("monitor_0"));

        // 设置 Native 模式
        engine
            .wallpaper_mode
            .insert("monitor_0".to_string(), WallpaperMode::Native);
        assert!(engine.is_native_mode("monitor_0"));
        assert!(!engine.is_native_mode("monitor_1")); // 其他显示器

        // 设置 WorkerW 模式
        engine
            .wallpaper_mode
            .insert("monitor_1".to_string(), WallpaperMode::WorkerW);
        assert!(!engine.is_native_mode("monitor_1"));

        // 清除 Native 模式记录，避免 Drop 时调用 clear_native_wallpaper
        engine.wallpaper_mode.clear();
    }

    // ---------- close_wallpaper_by_path 测试 ----------

    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_close_wallpaper_by_path_finds_match() {
        let mut engine = match create_test_engine() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };

        let display_id = "monitor_0".to_string();
        let path = "/test/wallpaper.mp4".to_string();

        // 模拟已设置的壁纸状态（WorkerW 模式，无渲染器）
        // 不添加渲染器到 wallpapers，使 close_wallpaper 跳过 terminate 和 desktop.remove_wallpaper
        engine
            .wallpaper_mode
            .insert(display_id.clone(), WallpaperMode::WorkerW);
        engine.wallpaper_sources.insert(
            display_id.clone(),
            (WallpaperSource::File(path.clone()), WallpaperType::Video),
        );

        // close_wallpaper_by_path 应找到并关闭
        let result = engine.close_wallpaper_by_path(&path);
        assert!(result.is_ok());

        // 验证状态已清除
        assert!(!engine.wallpaper_sources.contains_key(&display_id));
        assert!(!engine.wallpaper_mode.contains_key(&display_id));
    }

    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_close_wallpaper_by_path_no_match() {
        let mut engine = match create_test_engine() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };

        let display_id = "monitor_0".to_string();
        let path = "/test/wallpaper.mp4".to_string();

        // 设置壁纸状态
        engine
            .wallpaper_mode
            .insert(display_id.clone(), WallpaperMode::WorkerW);
        engine.wallpaper_sources.insert(
            display_id.clone(),
            (WallpaperSource::File(path.clone()), WallpaperType::Video),
        );

        // 用不匹配的路径调用，应返回 Ok(()) 且不修改状态
        let result = engine.close_wallpaper_by_path("/different/path.mp4");
        assert!(result.is_ok());

        // 验证状态未被修改
        assert!(engine.wallpaper_sources.contains_key(&display_id));
        assert!(engine.wallpaper_mode.contains_key(&display_id));
    }

    // ---------- 使用 MockRenderer 的集成测试 ----------

    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_embed_and_register_renderer_with_mock() {
        let mut engine = match create_test_engine() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };

        let display_id = "monitor_0".to_string();
        let path = "/test/wallpaper.mp4".to_string();
        let source = WallpaperSource::File(path.clone());

        // 使用 MockRenderer（hwnd 返回 None，跳过 WorkerW 嵌入）
        let renderer = Box::new(MockRenderer::new());
        let result = engine.embed_and_register_renderer(
            renderer,
            &display_id,
            &source,
            WallpaperType::Video,
        );
        assert!(result.is_ok());

        // 验证所有状态已注册
        assert!(engine.wallpapers.contains_key(&display_id));
        assert_eq!(
            engine.wallpaper_mode.get(&display_id),
            Some(&WallpaperMode::WorkerW)
        );
        assert!(engine.wallpaper_sources.contains_key(&display_id));
        assert!(engine.pause_senders.contains_key(&display_id));
    }

    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_close_wallpaper_with_mock_renderer() {
        let mut engine = match create_test_engine() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };

        let display_id = "monitor_0".to_string();
        let path = "/test/wallpaper.mp4".to_string();
        let source = WallpaperSource::File(path.clone());

        // 先注册 MockRenderer
        let renderer = Box::new(MockRenderer::new());
        engine
            .embed_and_register_renderer(renderer, &display_id, &source, WallpaperType::Video)
            .unwrap();
        assert!(engine.wallpapers.contains_key(&display_id));

        // 关闭壁纸（会调用 renderer.terminate 和 desktop.remove_wallpaper）
        // desktop.remove_wallpaper 在 active_wallpapers 为空时直接返回 Ok
        let result = engine.close_wallpaper(&display_id);
        assert!(result.is_ok());

        // 验证所有状态已清除
        assert!(!engine.wallpapers.contains_key(&display_id));
        assert!(!engine.wallpaper_mode.contains_key(&display_id));
        assert!(!engine.wallpaper_sources.contains_key(&display_id));
        assert!(!engine.pause_senders.contains_key(&display_id));
    }

    #[ignore = "需 Windows 真机 COM/音频环境"]
    #[test]
    fn test_close_wallpaper_by_path_with_mock_renderer() {
        let mut engine = match create_test_engine() {
            Some(e) => e,
            None => panic!("COM/音频环境不可用：测试辅助返回 None（此测试标记为 #[ignore]，应仅在 Windows 真机环境通过 --ignored 运行）"),
        };

        let display_id = "monitor_0".to_string();
        let path = "/test/wallpaper.mp4".to_string();
        let source = WallpaperSource::File(path.clone());

        // 先注册 MockRenderer
        let renderer = Box::new(MockRenderer::new());
        engine
            .embed_and_register_renderer(renderer, &display_id, &source, WallpaperType::Video)
            .unwrap();

        // 按路径关闭
        let result = engine.close_wallpaper_by_path(&path);
        assert!(result.is_ok());

        // 验证所有状态已清除
        assert!(!engine.wallpapers.contains_key(&display_id));
        assert!(!engine.wallpaper_mode.contains_key(&display_id));
        assert!(!engine.wallpaper_sources.contains_key(&display_id));
        assert!(!engine.pause_senders.contains_key(&display_id));
    }
}
