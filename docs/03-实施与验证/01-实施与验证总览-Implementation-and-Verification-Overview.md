# 实施与验证总览

[← 返回文档索引](../index.md) > 实施与验证

| 项目   | 内容                        |
| ---- | ------------------------- |
| 项目名称 | MirrorStar Wallpaper（镜星壁纸） |
| 文档版本 | v1.0                      |
| 更新日期 | 2026-11-24                |
| 文档状态 | 已实现（基于真实代码审计与 2026-11-24 实测）        |

> 本文合并原《实施规划总览》与《开发阶段划分》，将项目阶段与里程碑收敛为单一路径。
>
> **架构基线**：主窗口已重构为独立原生 UI 子进程（`crates/mirrorstar-ui/`，Slint 1.18 软件渲染）；原基于 Vite + TypeScript 的前端（`src/`、`index.html`、`package.json` 等）及其测试（Vitest / ESLint / Prettier / CDP e2e）已在 2026-10-02 的「主窗口原生 UI 重构」中**整体删除**。当前测试体系为 Rust 单元/集成测试（`cargo test --workspace`）+ PowerShell 驱动脚本 e2e（`crates/mirrorstar-ui/`）。

***

## 1. 实现概述

### 1.1 总体实现策略

项目采用**增量式开发**策略，每个阶段交付一个可运行的完整产品，各阶段以前一阶段为基础，确保仓库始终处于可编译、可运行状态。

核心原则：

- **每个里程碑交付可运行程序**
- **风险前置**：把技术风险最高的部分（桌面集成、视频播放）放在最前阶段尽早验证
- **垂直切片**：每个阶段实现从底层到呈现层的完整垂直功能切片
- **质量门**：提交前在本地执行 `cargo check` / `clippy` / `fmt --check` / `test` / `cargo audit`，确保可编译可测试

### 1.2 开发方法论

迭代式开发，每个阶段为一个迭代周期，阶段内部短周期迭代，阶段结束进行里程碑评审与验收，达标后进入下一阶段。

### 1.3 阶段依赖关系

```mermaid
graph LR
    P3[P3: Web 壁纸子进程 ✅] --> P4[P4: 体验优化 ✅]
    P4 --> P2[P2: 架构优化与清理 ✅]
    P2 --> P5[P5: 打包发布 ✅ 已打包 0.1.10（2026-12-31）]
    P5 --> P6[P6: 主窗口原生 UI 重构 ✅]

    style P3 fill:#4CAF50,color:#fff
    style P4 fill:#4CAF50,color:#fff
    style P2 fill:#4CAF50,color:#fff
    style P5 fill:#4CAF50,color:#fff
    style P6 fill:#4CAF50,color:#fff
```

> 说明：原 Phase 1「前端 UI 补全」随主窗口原生 UI 重构失效，其 UI 能力已由 Phase 6 的原生 UI 子进程重新实现；故本文不再单列独立阶段，仅在 §2 以历史条目保留。

***

## 2. 阶段与里程碑

阶段与里程碑合并为单一视图（真实状态）。

### 2.1 阶段状态

| 阶段 | 内容 | 状态 |
|------|------|------|
| Phase 3 | Web 壁纸子进程 | ✅ 已完成 |
| Phase 4 | 体验优化 | ✅ 已完成 |
| Phase 2 | 架构优化与代码清理 | ✅ 已完成 |
| Phase 5 | 打包发布 | ✅ 已打包 0.1.10（2026-12-31） |
| Phase 6 | 主窗口原生 UI 重构 | ✅ 已完成 |
| Phase 1 | 前端 UI 补全 | ⚫ 已废弃（历史，能力迁至 Phase 6） |

### 2.2 里程碑

| 里程碑 | 对应阶段 | 状态 |
|--------|----------|------|
| M3 Web 壁纸子进程稳定运行 | Phase 3 | ✅ 达成 |
| M4 用户体验完善 | Phase 4 | ✅ 达成 |
| M2 架构整洁、可维护 | Phase 2 | ✅ 达成 |
| M5 可分发安装包 | Phase 5 | ✅ 已生成安装包；正式发布待定 |
| M6 主窗口原生 UI 低内存 | Phase 6 | ✅ 达成 |
| M1（历史）前端交互完整可用 | Phase 1 | ⚫ 已废弃（由 M6 取代） |

### 2.3 阶段要点

**Phase 3：Web 壁纸子进程 ✅**

- `mirrorstar-wp-proc` 为**库 crate**，由主壳 `mirrorstar-wallpaper.exe` 的 `--wp-proc` 模式复用（同一 exe、双入口），不再是独立二进制。
- 通过命名管道 IPC 将 WebView2 渲染隔离到子进程，实现崩溃隔离与内存优化；主进程负责 WorkerW 嵌入。
- 配套 `WpProcIpcClient`（`mirrorstar-core/src/ipc/wp_proc.rs`）与 `WebRenderer` 代理层（`mirrorstar-core/src/wallpaper/web.rs`）。
- 独立的 `mirrorstar-watchdog` crate 已移除。

**Phase 4：体验优化 ✅**

- 壁纸预览与「设为壁纸」、搜索、关于页面、加载动画、电池供电暂停、全屏处置选择（终止/暂停/持续）。

**Phase 2：架构优化与代码清理 ✅**

- 移除未使用的 write-only `OnceLock`，收敛为 `SHARED_ENGINE` / `SHARED_CONFIG` / `SHARED_APP_HANDLE`。
- Explorer 桌面自愈：事件驱动（`TaskbarCreated` / WorkerW·Progman 销毁 / 会话解锁 / 睡眠恢复，统一经 `try_heal_desktop_layer`，销毁类事件 1s 去抖）+ `workerw_check` 每 300s 兜底。
- 托盘菜单增加「暂停/恢复壁纸」快捷项，文本随状态动态切换。
- 配置校验、GIF 内存策略、进程/管道会话清理等多项重构。

**Phase 5：打包发布 ✅ 已打包 0.1.10（2026-12-31）**

- `bundle.targets = ["nsis"]`；资源捆绑 `mpv.exe` 与 `mirrorstar-ui.exe`；图标/标识配置就绪。
- 发布由本地执行 `cargo tauri build` 打包 NSIS 安装包后人工发布（不依赖 Node/npm）。
- 0.1.10 NSIS 安装包已生成：`target/release/bundle/nsis/MirrorStar Wallpaper_0.1.10_x64-setup.exe`（2026-12-31，`cargo clean` 后全量重建）。
- 历史记录：0.1.9 安装包为 `target/release/bundle/nsis/MirrorStar Wallpaper_0.1.9_x64-setup.exe`（2026-12-11），已被 0.1.10 替换。
- 待办：正式发布（发布渠道与时间待定）。

**Phase 6：主窗口原生 UI 重构 ✅**

- 新增 crate `crates/mirrorstar-ui/`（Slint 1.18，编译期绑定软件渲染：`default-features = false` + `renderer-software`）。
- 壳（`src-tauri/`）不再创建任何 WebView2 主窗口（`app.windows: []`），仅保留托盘、壁纸引擎、轮换调度、命令桥与 UI 子进程管理。
- 壳 ↔ UI 通过 `mirrorstar-core::ui_proto` 的 NDJSON 行协议 over stdio（`Hello` / `Request` / `Response` / `Event` / `Control`）；业务逻辑仅在壳侧。
- UI 生命周期：按需启动 + 握手 + 窗口隐藏超时退出 + 单实例；用户主动唤起时置前聚焦（`AllowSetForegroundWindow` + `SetForegroundWindow`），纯净模式等非用户主动场景仍禁止抢前台。
- 原生虚拟化壁纸网格；四类预览（图片自绘 / 视频进程内 mpv 子窗口 / GIF 逐帧 / 网页按需临时 WebView2 子窗口）。
- 2026-11-24 实测（Debug 0.1.5）：壳 + UI（不含 mpv）私有工作集 14.1–16.7MB / 工作集 43.2–46.9MB；关闭 UI 93ms；热打开首次 441ms、后续 133–164ms；冷启动 `setup_ready` 43ms。历史基线（原生 UI 重构初期，**历史/待复测**）：合计私有工作集 ≈16.8MB、关闭后回落 ≈7.6MB、idle CPU ≈0.4%。测试细节见 [性能优化](../02-架构与技术栈/09-性能优化-Performance.md) §21、§22.4。

***

## 3. 当前进度总结

> 基于当前仓库源码与配置的实测。

### 3.1 已完成能力

| 模块 | 完成度 | 说明 |
|------|--------|------|
| 四种壁纸类型端到端 | ✅ 已实现 | 图片 / GIF / 视频 / 网页（添加→设置→显示→退出恢复） |
| 桌面集成 | ✅ 已实现 | WorkerW 三重查找嵌入、原生壁纸 API 双路径、Explorer 重启恢复、显示器枚举 |
| 渲染优化 | ✅ 已实现 | HALFTONE、双缓冲、专用线程消息循环、GIF 内存策略、图片降采样；GIF/图片暂停释放资源，视频暂停保留当前帧 |
| 全屏检测 | ✅ 已实现 | 系统/对象 WinEvent + 500ms QUNS/前台根探针 + 2s 全量兜底 + 400ms 会话确认 |
| 音量控制 | ✅ 已实现 | 视频经 WASAPI 进程级（mpv）控制，网页经 wp-proc IPC 控制音量/静音；无音频设备时降级 no-op |
| IPC 通信 | ✅ 已实现 | mpv 原生 JSON 管道 + wp-proc 自定义管道（`MpvIpcClient` / `WpProcIpcClient`）+ `ui_proto` NDJSON over stdio（壳 ↔ `mirrorstar-ui`） |
| 进程管理 | ✅ 已实现 | `ProcessManager` 子进程管理 + 退出监听/崩溃检测；异常退出同步 `state()`/`hwnd()` 为死亡态并通知 UI，由 `liveness_watchdog` 下一轮经 `heal_terminated_renderer` 受控重建（退避冷却 60s→5min→15min） |
| 配置管理 | ✅ 已实现 | TOML + 热重载 + 原子写入 + 校验 + 缩略图管理 |
| Tauri 应用层 | ✅ 已实现 | 命令注册 + 托盘 + 单实例 + DPI 感知 + 电源监控 |
| Web 壁纸子进程 | ✅ 已实现 | 壳 `--wp-proc` 模式（`mirrorstar-wp-proc` 库 crate）+ `WpProcIpcClient` + `WebRenderer` |
| 主窗口原生 UI | ✅ 已实现 | `crates/mirrorstar-ui/`（Slint）虚拟化网格、设置、四类预览、键盘/拖放交互 |
| 壁纸轮换调度 | ✅ 已实现 | 调度器与多屏排列（`mirrorstar-core/src/scheduler/`，壳侧 `scheduler.rs`） |
| 打包发布 | ✅ 已打包 0.1.10（2026-12-31），正式发布待定 | NSIS 安装包 + 资源捆绑，产物 `target/release/bundle/nsis/MirrorStar Wallpaper_0.1.10_x64-setup.exe` |

> 各模块的职责与规模细节见 [模块设计](../02-架构与技术栈/02-模块设计-Module-Design.md) 与 [项目目录结构](./03-项目目录结构-Project-Structure.md)。

### 3.2 后续优化方向

> 以下为可选改进项（非当前阻塞项），按价值高低排序，立项时按需实施：

1. **精细鼠标交互**：RawInput 全局鼠标捕获 + 消息转发，解决交互模式下桌面图标不可点击问题。
2. **应用规则系统**：pause / ignore / kill 规则，支持按窗口标题/进程规则处置。
3. **多显示器感知暂停**：仅暂停全屏显示器上的壁纸（当前全屏检测为全局暂停）。
4. **高对比度模式**：检测系统高对比度并切换到 bottom-most 渲染。
5. **国际化**：多语言支持。
6. **更多壁纸类型**：Unity / Godot 等外部程序壁纸。

> **状态不同步专项（2026-12-29）**：`audit-state-desync-pattern-sweep` 报告 56 项中的 14 项 P1 已全部修复（SD-01~SD-13、SD-50），并顺带修复 6 项低风险项（SD-22/23/29/46/51/54）；`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 816 / UI 196 / 壳 247 等断言）。修复进展与剩余项见 `.trae/specs/audit-state-desync-pattern-sweep/report.md`。
>
> **资源占用专项（2026-12-30，第三批）**：按内存 / GPU / CPU / 磁盘优先级再修 5 项——SD-32（`WebRenderer::play` 失败统一 `terminate` 清理 wp-proc 与 WebView2 数据目录）、SD-07 退避（看护自愈冷却 60s→5min→15min 阶梯 + 5min 稳定窗口复位）、纯净模式视频单实例化 + SD-30（覆盖窗接管后暂停原视频窗口并在退出按暂停位图恢复；暂停位图非空时进入不复活已终止渲染器 / 不新建视频覆盖窗）、SD-18（全屏会话中 Pause→Terminate 补调度确认终止，Terminate→Pause 保持终止仅同步记录）、SD-44（`max_memory_mb` 区间硬校验 + 落盘后按已校验配置下发 GIF 策略）、SD-28（空显示器枚举快照视为无效跳过拓扑检测）。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 819 / UI 196 / 壳 253 等断言）。
>
> **调度器与配置一致性专项（2026-12-30，第四批）**：SD-17（纯净模式内布局冻结 + 退出后补重建）、SD-19（排列迁移同步 `history` + 采样器失效、scrub 清理 `history` 悬空引用）、SD-20（调度器唤醒改为缓冲通道不丢失）、SD-21（「上一张」成功后重锚游标 / 清袋）、SD-37（热重载窗口内事件延迟补做 + 内容未变跳过回调）、SD-38（`update_config` 落盘失败回滚内存）。验证：fmt / clippy 通过，core 822 / 壳 258 定向与全量断言通过。
>
> **并发阻塞 / 暂停恢复 / 音频设备专项（2026-12-30，第五批）**：SD-34（`UiProcessManager` 槽位状态机 `Stopped/Starting/Running` + `Condvar`：冷启动握手最长 10s 移出锁外、分片轮询响应 `shutdown()` 取消，只读查询与事件转发不再被阻塞）、SD-27（`resume_all_fast` 对暂停期间窗口失效 / `Resume` 发送失败的显示器走 `rebuild_renderer`（terminate→play→reembed）自愈，修复全屏暂停期间 Explorer 重启退出后 GDI 壁纸不恢复）、SD-31（单屏手动暂停集合 `manual_paused`：轮换换槽 / legacy 重注册补发 Pause、全局恢复跳过手动暂停屏、其被终止 / 失效重建后保持暂停、`resume_wallpaper_fast` 受全局暂停位图门控）、SD-33（`VolumeControl::with_session` 进入即消费 `device_changed` 并先无条件刷新会话管理器 / 清空缓存再首次尝试）。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 828 / UI 196 / 壳 261 / wp-proc 132 等断言）。
>
> **暂停 / 配置一致性专项（2026-12-30，第六批）**：SD-14（暂停态切换 HDR 直通延迟到恢复时重建 mpv 应用新参数；`set_hdr_passthrough` 按 `PauseSender` 共享运行时态分流，`resume_all_fast` / `resume_wallpaper_fast` 消费 `pending_hdr_rebuild`）、SD-24（Image/GIF 暂停态也转发 `SetScalingMode` 同步壁纸线程缩放模式）、SD-25（`sync_scaling_modes` 检测配置差异下发活跃渲染器，`update_config` / 热重载改用）、SD-15（`sync_playback_settings` 仅广播变化的音量/静音/速度；UI `apply_config` 在配置值变化时同步运行时值）、SD-16（Native 缩放失败回滚记忆、广播缩放部分失败整体回滚运行态与记忆、`apply_scaling_mode` 失败按旧配置恢复引擎映射）。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 833 / UI 197 / 壳 261 / wp-proc 132 等断言）。
>
> **热插拔 / UI 快照 / 托盘同步专项（2026-12-30，第七批）**：SD-26（拓扑变化 / 启动时清理 `scaling.modes` 孤儿键并持久化 + 同步引擎映射；UI `displays-changed` 重拉完整设置快照）、SD-35（UI 启动就绪后按 `selected_display` 口径补查播放态）、SD-36（新增 `get_interaction_mode` 命令并纳入 UI 启动快照，重启后回填交互模式开关）、SD-52（托盘文本 / `tray_paused` 以引擎全局暂停位图为权威，自动暂停/恢复 helper 与托盘点击统一同步；托盘恢复清除全部已置位全局原因）。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 833 / UI 198 / 壳 262 / wp-proc 132 等断言）。
>
> **P2 收尾专项（2026-12-30，第八批）**：SD-55（退出纯净模式按最新 `interaction_mode` 对全部渲染器还原穿透，覆盖未进入 `lifted` 的视频原窗口）、SD-53（`WallpaperEntry.source_path` 记录外部导入源路径，`add_wallpaper` 按规范化托管路径 / 来源路径去重并幂等返回既有 id；UI 拖放去重同时比对两类路径）、SD-39（UI `get_config` 快照改为 base/local/remote 三方合并，未变化的权威字段保留本地乐观修改；缩放乐观修改同步进本地 config；`get_rotation_config` 同类竞态同样三方合并、`apply_rotation` 同步 `config.rotation`；写回失败强制整表替换）。验证：fmt / 全量测试通过（core 838 / UI 202 / 壳 263 / wp-proc 132）。
>
> **P3 配置与调度专项（2026-12-30，第九批）**：SD-40（手动锚定仅对当前池候选锚定顺序游标，池外壁纸保留游标只清袋）、SD-41（移除从未读取的 `GeneralConfig` 死字段与 `[general]` 分区，自启唯一真相为 OS 注册表）、SD-42（`config-changed` 同步重拉 `get_wallpapers`，外部编辑 `wallpapers.toml` 热重载即时刷新 UI 库）、SD-43（UI 单元行未命中默认启用，与后端 `ensure_unit` 对齐）、SD-45（`close_wallpaper_with_clear` 失败回滚全部登记；legacy 三阶段改为先建后关，构建失败旧壁纸不动）。
>
> **P3 命令 / 缓存 / 事件 / 文档专项（2026-12-30，第十批）**：SD-47（下线旧 `toggle_mute` / `set_scaling_mode` 命令与桥接分发，统一显式目标值 `set_mute` / `apply_playback_setting` / `apply_scaling_mode`）、SD-48（缩略图缓存探测加入 mtime 新鲜度校验：`thumbnail_cache_path_if_fresh` / 共享 `cache_file_is_fresh`）、SD-49（`wallpaper-rotated` 负载新增 `source`（auto/manual/boot），UI 仅自动轮换弹自动切换提示）、SD-56（UC-022 / FR-049 速度步长统一为 0.05×）。状态不同步专项 56/56 全部完成，验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 838 / UI 202 / 壳 263 / wp-proc 132 等断言）。
>
> **低风险去重整理（2026-12-30）**：补齐 UI 协议桥缺失的 `get_startup_notices` 分派（SD-13 启动通知补拉在原生 UI 路径实际可达）并新增 `generate_handler!` 与 bridge dispatch 命令表 1:1 一致性测试；UI 5 处配置 patch 提交抽 `submit_config_patch` 共享入口（保留预览音量的静默/不刷新历史行为）；`apply_config_snapshot` / `apply_rotation_snapshot` 合并到共享三方合并辅助（base/force 状态保持独立）。验证：fmt / clippy / 全量测试通过（core 838 / UI 202 / 壳 266 / wp-proc 132）。干净环境 dev 冒烟中进一步发现并修复：`sync_tray_pause_ui` 在非 Tokio 全屏确认/恢复线程调用 `tokio::task::spawn_blocking` 触发 panic（导致恢复线程中断、`RESUME_IN_PROGRESS` 卡死与恢复日志刷屏），改为独立 OS 线程 + 恢复线程 RAII 守卫复位标志，并补源码契约测试；实测视频壁纸设为壁纸（Atomic）、暂停/恢复、手动下一张均正常。
>
> **入口收敛阶段 1（2026-12-31）**：旧播放写命令 `set_volume` / `set_mute` / `set_speed` 直接下线（Tauri 注册表、bridge 分派、命令模块与 UI protocol 示例同步移除；播放设置统一走 `apply_playback_setting`）；删除壁纸遗留 API `create_and_play_renderer` / `prepare_for_wallpaper` 与无状态测试钩子 `set_wallpaper_results`，core 同步 `set_wallpaper` 收敛为 Native 窄入口 `set_native_wallpaper_for_display`；视频缩放模式重启改走共享 `wallpaper_switch`（锁外构建 / 原子交换 / 三阶段回退，旧壁纸占位或失败保持，成功后 `note_applied_scaling` 写回 SD-04；广播缩放逐屏编排，任一屏失败回滚已成功屏运行态并恢复缩放记忆快照，保留 SD-16）；抽取 core 广播失败聚合 helper `collect_per_display` 与命令层异步广播 helper `broadcast_targets`、配置事务 helper `apply_config_transaction`（补事务单测）。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 832 / UI 202 / 壳 272 / wp-proc 132 等断言）。dev 冒烟（复用 5 个测试视频壁纸）：暂停/恢复、音量滑块 / 静音 / 速度微调（`apply_playback_setting` 落盘 `config.toml` 一致）、缩放切换 填充↔适应（视频经共享编排 Atomic 重建：旧 mpv 正常终止、新 mpv 换槽完成，缩放记忆写回）、下一张、卡片设为壁纸均正常；日志无 panic/ERROR（仅既有 WASAPI `AudioSessionNotFound` WARN）。
>
> **入口收敛阶段 2（2026-12-31）**：Task 2.1 在 core `ui_proto::events` 集中定义 15 个壳侧事件常量与 `ALL` 注册表，壳侧全部 `emit` 点 / bridge `FORWARDED_EVENTS`（直接引用注册表）/ UI `main` 事件分支 / `store::apply_event` / `settings::event_toast` 全部改用共享常量，并加「注册表 == 桥接转发集合」「UI 源引用全部事件常量」契约测试；Task 2.2 UI 权威快照三方合并抽为 `merge_snapshot_json`，`auto_start` / `units` / `pools` 新增快照方法接入同一合并语义（陈旧回包保留本地乐观修改、权威变化跟随、写回失败 `force_config_snapshot_replace` 强制整表替换，`AfterMutation::PoolsAndUnits` 失败也置位），并补三类快照单测；Task 2.3 新增 `patch_config` 命令（对当前配置 JSON 深合并 → 解析/校验 → `ConfigManager::update_config` → 引擎同步，与 `update_config` 共用 `commit_config_and_sync`），注册 Tauri + bridge，UI `submit_config_patch` 改发 `{ patch }` 字段 patch 而非本地全量 config，补深合并 / 校验 / 外部字段保留 / UI 载荷单测。验证：fmt / clippy / 全量测试通过（core 835 / UI 207 / 壳 276 / wp-proc 132）。dev 冒烟：视频画质 均衡→画质、全屏处置 释放→暂停 均经 `patch_config` 落盘（`config.toml` 两字段连续更新且音量 0.801 / 速度 1.0 / 其他字段保留，界面回显正常、无错误 Toast / panic/ERROR），随后恢复默认；启用壁纸轮换 开↔关（`rotation.enabled` 落盘与状态栏 轮换 已启用/已停用 跟随）正常。
>
> **入口收敛阶段 3（2026-12-31）**：超大文件内联测试拆分——`wallpaper/manager.rs`（→ `manager/tests.rs`）、`wallpaper/video.rs`（→ `video/tests.rs`）、`config/manager.rs`（→ `manager/tests.rs`）、`scheduler.rs`（→ `scheduler/tests.rs`）、`store.rs`（→ `store/tests.rs`），保持测试名与私有访问不变、测试数量一致（core 835 / UI 207 / 壳 276 / wp-proc 132 全部通过）；`normalize_path_key` 与 `normalize_path_for_compare` 明确职责差异（库条目路径键 vs 开机首帧父目录比较）并补差异测试；`scheduler::tests` 源码契约测试改用压缩空白匹配，消除拆分前 `include_str!` 包含测试自身造成的弱断言。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 通过。未覆盖的真机硬件/环境项与既有基线一致：全屏游戏、音频设备缺失、电池供电切换、HDR 实机、多屏热插拔、GIF/Web 壁纸、纯净壁纸模式（本次 dev 冒烟集中覆盖 5 个本地视频壁纸的单屏场景，其余为自动化单测覆盖）。
>
> **入口收敛补充清理（2026-12-31 第二轮）**：继续清理剩余可安全处理的遗留结构项——移除 `SetWallpaperPending` 恒假 `clear_native` 与无消费 `mode` 字段（W-012 / O-1）；`prepare_atomic_swap` 签名收敛为 `(display_id)`（D-6）；移除 `RendererConfig` 无生产读取的 `arrangement` 字段（D-5）；抽取 `construct_renderer` 的原生壁纸按需清除 helper（R-7）与 `fast_path::lock_pause_reasons` 锁中毒 helper（R-9）；删除 `GdiRendererBase` / `SubprocessRendererBase` 仅测试调用的 `scaling_mode()` getter（D-7 / D-8）；core 共享 `WALLPAPER_WINDOW_PROP` 常量（R-26）；清理引用已删除同步 `set_wallpaper` 路径与过期 TODO 的注释。仍保留的中高风险项（R-4 `embed_and_register_renderer` / `reembed_and_register_renderer` 近乎重复、R-8 单屏 pause/resume 同构、R-12、R-13~R-25 渲染器生命周期 / GIF 内存 / 终结监听重复）属于行为敏感重构，暂不冒险合并。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 835 / UI 207 / 壳 276 / wp-proc 132）；dev 冒烟复验启动原子交换、暂停/恢复、缩放切换 填充↔适应（走共享编排 Atomic 原子交换，旧 mpv 正常终止、新 mpv 换槽完成、`scaling.modes` 落盘同步）与设置 patch（全屏处置 释放→暂停→释放，`fullscreen_action` 连续落盘且音量 0.801 / 速度 1.0 / 画质 均衡 等其他字段保留）正常，退出后无残留 mirrorstar/mpv 进程、日志无 panic/ERROR。

> **代码整洁度清理（2026-12-31 第三轮）**：核对 wallpaper 模块审计表（docs/04 §8），将 7 项已失效/已消解项更正（D-1/D-3 trait 方法实际经 `Box<dyn WallpaperRenderer>` 调用、O-3 `SwapOutcome` 已移除、R-16 已委托 `create_gdi_pause_sender`、R-22 退出监听已委托 `spawn_exit_monitor`、R-27 命名管道路径仅在 `NamedPipeClient::new` 构造），其余待确认项按评估结果标注「已决策保留」并附理由（D-2/D-4、R-8/R-12/R-14/R-15/R-17/R-18/R-21/R-23/R-24/R-28、O-4~O-9）。实施低风险零行为变更清理：11 个 `wallpaper/*.rs` 补 `//!` 模块文档头（F-2）；`embed_and_register_renderer` / `reembed_and_register_renderer` 抽共享 `embed_and_trigger_after_embed`（R-4）；`gif_memory.rs` 抽 `retain_window_around_current` / `reload_frames_for_resume` 并复用 `is_outside_streaming_window`（R-19/R-20）；`subprocess_base.rs` 抽 `poll_find_window` / `window_belongs_to_pid`（R-25）。中风险项 R-13（GDI 绘制骨架合并）留待后续。验证：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace -- --skip mpv_backend_` 全部通过（core 835 / UI 207 / 壳 276 / wp-proc 132）。

### 3.3 2026-11-24 验证快照

> 环境与判定口径同《02 架构与技术栈 / 09 性能优化》§22.4 与《01 需求文档 / 03 非功能性需求》§6.2。以下均为 Debug 0.1.5 实测（2026-11-24）。

| 项目 | 实测值 | 目标 / 判定 |
|------|--------|-------------|
| 暂停态（主进程） | 私有 8.7MB / 工作集 22.9MB；CPU 0.00% | 目标 <25MB / <0.1% → ✅ |
| 活跃视频（主进程） | 私有 7.7–8.6MB / 工作集 21.7–22.8MB；CPU 0.00% | 目标 <30MB / <1% → ✅ |
| 活跃视频（mpv） | 私有 430.8–432.2MB / 工作集 202.5–204.1MB；CPU 15.4–25.5% 单核 / 1.9–3.2% 全机 | 记录值（无独立门槛） |
| 壳 + UI（不含 mpv） | 私有 14.1–16.7MB / 工作集 43.2–46.9MB | 历史门槛 ≤40MB → ✅（当前 NFR 仅约束主进程，此项仅记录） |
| 关闭 UI / 热打开 / 冷启动 | 关闭 93ms；热打开首次 441ms、后续 133–164ms；冷启动 `setup_ready` 43ms | ✅ |
| 视频壁纸切换 | 379–431ms | 目标 <0.5s → ✅ |
| 图片切换 | 825–1943ms（5115×2826 JPG、7500×5000 PNG） | 目标 <0.5s → ❌ 未达标；瓶颈为解码/降采样 |
| 视频暂停 / 恢复 | 手动与托盘命令路径 1.7–10.9ms / 1.9–4.3ms；UI 按钮更新 10.6–13.3ms | ✅ |
| 托盘菜单响应 | 35.3–48.7ms | ✅ |
| GPU 计数器 | 本机可用；mpv 3s 采样 3D 27.77%、videodecode 22.89%、专用显存 571,658,240 B | 记录值 |

**未测项**：GIF 切换、GIF/图片暂停、Release 验收。

> 详细数据与复现步骤见 [性能优化](../02-架构与技术栈/09-性能优化-Performance.md) §22.4；验收条件见 [非功能性需求](../01-需求文档/03-非功能性需求-Non-Functional-Requirements.md) §6.2。

***

## 相关文档

- [开发环境与构建](./02-开发环境与构建-Development-Environment-and-Build.md)
- [项目目录结构](./03-项目目录结构-Project-Structure.md)
- [质量保障](./04-质量保障-Quality-Assurance.md)
- [测试报告](./05-测试报告-Test-Reports.md)
- [架构与技术栈总览](../02-架构与技术栈/01-架构与技术栈总览-Architecture-and-Tech-Stack-Overview.md)
- [模块设计](../02-架构与技术栈/02-模块设计-Module-Design.md)
- [优化演进摘要](../04-优化文档/01-优化演进摘要.md)
- [附录B-版本历史](../04-优化文档/10-附录B-版本历史.md)