# 壁纸轮换调度器

[← 返回文档索引](../index.md) > 架构与技术栈 > 壁纸轮换调度器

| 项目   | 内容                        |
| ---- | ------------------------- |
| 项目名称 | MirrorStar Wallpaper（镜星壁纸） |
| 文档版本 | v3.0                      |
| 更新日期 | 2026-11-24                |
| 文档状态 | 已实现（已按真实代码合并重组，2026-10；2026-11-24 按当前实现校准）        |

> 定位：本文档为壁纸轮换功能（随机壁纸 / 定时更换 / 开机更换 / 播放顺序）的唯一权威文档，设计定稿于 2026-09-08（经多轮深度讨论与边界审计）。

---

## 1. 背景与动机

### 1.1 现状缺口（已确认）

- 应用**开机后不会自动恢复或更换任何壁纸**，WorkerW 壁纸画面不跨重启保留 → 空屏缺口。
- 换壁纸路径：手动「设为壁纸」与轮换共用壳层 `wallpaper_switch::switch_wallpaper` 共享编排；WorkerW 默认走 `WallpaperEngine` 的**原子交换**（`prepare_atomic_swap` → `build_new_renderer` → `embed_atomic_into` → `wait_new_ready` → `commit_atomic_swap`），旧壁纸保持显示直到新壁纸首帧就绪；仅 Native 目标（走 core Native 窄入口 `set_native_wallpaper_for_display`）、Web 目标、纯净模式活跃与无旧窗时回退三阶段（关旧 → 锁外创建渲染器 → 锁内嵌入 WorkerW 注册）。
- 现有配置层（`AppConfig`）无任何轮换概念；多屏排列（Arrangement）为三值 `Arrangement::{PerMonitor, AllSame, Span}`，且唯一来源为顶层 `AppConfig.arrangement`（DR-2 布局域，独立于轮换配置）。
- 无任何调度 / 定时 / 随机 / 顺序机制。

### 1.2 目标

构建一套**可组合、可暂停、可持久、可扩展**的壁纸轮换体系，覆盖：随机壁纸、定时更换、开机更换、播放顺序控制、多屏协同，并修复开机空屏缺口。

### 1.3 非目标（本期明确不做）

本期不实现作息/锁屏/电源切换池触发、加权随机、轮换倒计时 UI、类型感知间隔建议等进阶能力；**完整清单见 §19（本期不做·二期）**。

---

## 2. 设计定位

**调度器 = 换壁纸动作的唯一决策者。**

- 决策三件事：**WHEN**（何时触发）、**WHICH**（从哪个候选池取）、**HOW**（用什么采样算法）→ 解析出目标壁纸 id。
- **渲染执行完全下放**给 `WallpaperEngine`：轮换与手动设壁纸共用同一原子交换编排（旧壁纸保持显示至新壁纸首帧就绪）；仅 Native 目标 / Web 目标 / 纯净模式活跃 / 无旧窗时回退 `set_wallpaper` 三阶段。调度器不进入渲染层。
- 负责轮换播放状态（游标 / 当前壁纸 / 洗牌袋）的持久化与恢复。

一句话：**调度器决策，渲染层执行，配置层落盘。**

### 2.1 复用清单（不侵入）

| 现有组件 | 复用方式 |
|---|---|
| `WallpaperEngine` 原子交换（`prepare_atomic_swap` / `build_new_renderer` / `embed_atomic_into` / `wait_new_ready` / `commit_atomic_swap`） | 手动设壁纸与轮换 apply 的共同默认执行入口（旧壁纸保持显示至新壁纸首帧就绪） |
| `set_wallpaper` 三阶段流程（`prepare_set_wallpaper` → 锁外 `construct_renderer` → `complete_set_wallpaper`） | 仅 Native 目标 / Web 目标 / 纯净模式 / 无旧窗时的回退路径 |
| `PauseReason` 位图（FULLSCREEN/BATTERY/TRAY） | 轮换暂停的抑制信号源 |
| `pause_all_fast` / `resume_all_fast` / `terminate_all_fast` | 轮换完成后跟随暂停；全屏 terminate 策略 |
| `workerw_check` 桌面就绪兜底 | 既有后台兜底检查；调度器启动不阻塞等待 |
| `DISPLAYS_SETTING` per-display 防并发集合（`DisplaySettingGuard`） | 串行化 guard 的接入点 |
| `ConfigManager.update_config` + 防抖 + 热重载 | 轮换配置读取 / 热重载响应 / 写盘模式 |
| `Arrangement` 枚举 + `layout::plan` | 多屏排列唯一来源 = 顶层 `AppConfig.arrangement`（§4.4，DR-2 布局域） |
| `mirrorstar_core::scheduler::order` | 采样算法（sequential / shuffle_bag / pseudo_random）与候选过滤 |
| `mirrorstar_core::scheduler::boot` | 启动解析决策树 `resolve_boot`（纯函数） |
| `mirrorstar_core::config::playback::PlaybackStore` | `playback.toml` 独立持久化（单元状态 / 历史栈） |
| `VolumeControl`（共享 COM 缓存） | 新壁纸音量自动继承 |
| `global_state_changed` broadcast 通道 | `wallpaper-state-changed` 事件转发 |
| `mirrorstar_core::ui_proto` + `ui_process::bridge` | Slint UI 子进程经 NDJSON stdio 调用命令 / 接收事件，业务命令零复制 |

---

## 3. 核心概念

| 概念 | 定义 |
|---|---|
| **调度单元（Rotation Unit）** | 轮换与状态的最小载体。由多屏排列决定：`PerMonitor` → 每屏一个；`AllSame`/`Span` → 全体一个。 |
| **候选池（Pool）** | 一个**有序 id 列表**（自定义顺序的载体）。一张壁纸可属 0~N 池。每单元绑定一个激活池。 |
| **采样算法（Order）** | 池内取下一张的方式：顺序循环 / 洗牌袋 / 纯随机。 |
| **触发源（Trigger）** | 唤醒调度器的一类时机，可组合共存。 |
| **多屏排列（Arrangement）** | 定义调度单元与物理屏的映射：`PerMonitor` / `AllSame` / `Span`。**唯一来源 = 顶层 `AppConfig.arrangement`**（DR-2 布局域，独立于轮换配置）。 |

---

## 4. 数据模型

### 4.1 config.toml — 轮换配置

遵循现有 `validate()` clamp 模式，非法值回退默认。

```toml
[rotation]
enabled = false          # 全局主开关；false 时启动仍执行"恢复当前壁纸"（见 §9）
on_boot = false          # 应用启动时是否"推进下一张"（而非仅恢复）；仅启动生效
interval_minutes = 30    # 定时间隔（分钟）；范围 1–1440，默认 30；下限 clamp 1 分钟（60s，防短间隔反复 spawn/kill 视频进程），见 DR-16
order = "sequential"     # sequential | shuffle_bag | pseudo_random；默认 sequential
# 多屏排列已迁移至顶层 AppConfig.arrangement（§4.4，DR-2 布局域），不再属于 [rotation]
```

```rust
struct RotationConfig {
    enabled: bool,
    on_boot: bool,
    interval_minutes: u32,
    order: Order,            // Sequential | ShuffleBag | PseudoRandom
    // 多屏排列已提升为顶层 AppConfig.arrangement（布局策略层，§4.4），不再属于本配置
}
```

- `interval_minutes` 双保险：命令层 `update_rotation_config` 硬校验 `[1, 1440]` 并返回 `InvalidConfig`；手改 config.toml 时 core `validate()` clamp 到同范围。
- `order` 默认 `Sequential`；旧配置持久化的 `shuffle_bag` 默认值经 `migrate_order_default` 一次性迁移为 `sequential`（`order_default_migrated` 置位后不再覆盖用户选择）。
- 旧版 `[rotation] arrangement` 自动迁移到顶层 `arrangement`（`migrate_legacy_arrangement`），保存时不再写出旧键。

### 4.2 wallpapers.toml — 壁纸库扩展

```rust
struct Pool { id: String, name: String, member_ids: Vec<String> }  // 有序，成员去重（DR-24）
// WallpaperEntry 增加 groups: Vec<String>（所属池 id）
```

- 池即有序列表：**顺序算法追随用户自定义顺序**（拖拽排序），洗牌袋/纯随机忽略顺序（DR-3）。
- 池成员重复 id 在写入时去重。
- **隐式"全部"池（DR-35）**：`active_pool = None` 回退的"全部"池是一个隐式全集 = 库中所有壁纸（类型过滤后），**不随池成员变化，永远存在**。它不同于显式池：成员始终是全集，不存在"全部池被编辑"。

### 4.3 playback.toml — 播放状态（独立于配置）

**非配置、不参与 config 热重载**，与 config 解耦避免互相污染（DR-15）。

```rust
struct PlaybackState {
    version: u32,                 // schema 版本，损坏/旧版本回退重建
    units: HashMap<String, Unit>, // key: display_id | "all"
}
struct Unit {
    key: String,
    current_wallpaper_id: Option<String>,
    active_pool: Option<String>,  // None = 回退"全部"池
    order_cursor: Option<String>, // id 锚定（DR-5，重排后从当前 id 继续）
    bag_remaining: Vec<String>,   // 洗牌袋剩余（已剔除 Web）
    history: Vec<String>,         // 轮换历史栈（栈顶最近，上限 100；支持"上一张"）
    enabled: bool,                // 该单元是否参与轮换
}
```

### 4.4 多屏排列（Arrangement）与调度单元

将现有 `Arrangement::{PerMonitor, Span}` 重构为三值枚举：

```
enum Arrangement { PerMonitor, AllSame, Span }
```

| 多屏排列 | 调度单元 | 物理 apply 分发 | 资源成本 |
|---|---|---|---|
| `PerMonitor` | N 个（每屏独立池/游标） | 1 屏 = 1 次原子交换；排列切换重定位每屏窗口 | 1 渲染器/屏 |
| `AllSame` | 1 个（全体同图） | 1 张壁纸 → 每屏各应用一次（**逐屏原子交换**） | N 渲染器 |
| `Span` | 1 个（跨屏贯通） | 设计目标 1 个跨屏渲染器（实际逐屏原子交换，见 §8.5）；排列切换时 N 个活跃窗口全部重定位为宿主全尺寸 | 设计目标 1（实际 N） |

**结论**：资源成本 =（解析 1 次）＋（物理 apply N 次；当前 PerMonitor/AllSame/Span 均为 N，Span 的单跨屏渲染器/1 次 apply 仍为设计目标）。"启动一次设置"指**一次解析**，物理分发量由多屏排列决定（DR-12）。

**"同步随机 / 跨屏去重"不再是独立需求**——AllSame/Span 作为单一调度单元，天然全体同图、天然一池一致（DR-2）。

**编排切换迁移（DR-22）**：
- `PerMonitor → AllSame/Span`：优先保留主屏单元；主屏无当前壁纸时回退取首个有当前壁纸的显示器单元，合并到 `all`。
- `AllSame/Span → PerMonitor`：把 `all` 单元的 `current_wallpaper_id` / `active_pool` / `enabled` / `history` 分发到**每个** live 显示器单元，并失效采样器（清袋、游标锚定迁移后的 current，SD-19）。
- `PerMonitor` 主屏切换（Windows 设为主显示器 / 拔掉主屏由系统提升）**不做单元状态迁移**：单元 key 是显示器 id，各屏独立持有自己的当前壁纸 / 池 / 游标；旧主屏状态覆盖新主屏单元会导致单元状态与各屏渲染器脱节。
- 切换时游标/袋失效重建（不沿用旧单元残留采样），历史栈随单元迁移（排列切换后「上一张」仍可用），当前壁纸尽量保留；`scrub_unit_refs` 同步清理 `history` 中已删壁纸的悬空引用（SD-19）。
- 排列切换（`rebuild_for_layout`）在按单元 apply 当前壁纸后，会对**全部活跃 WorkerW 渲染器**执行几何同步（复用 `worker_w::calculate_embed_coords` 的宿主相对坐标；Span = 宿主全尺寸，AllSame/PerMonitor = 显示器矩形减宿主原点），即使壁纸来源/缩放相同（`same_target` 短路）也必须重新定位；同时更新 `active_wallpapers` 的 `Arrangement`，保证 Explorer 重启/桌面自愈按新排列回嵌。
- 排列切换完成后调度器发出 `units-changed`，显示器拓扑变化发出 `displays-changed`；UI 收到后重拉 `get_unit_states`，状态栏“单元=”只统计当前排列 live 单元（不含历史孤儿单元）。

> 注：`AllSame` 换图为顺序逐屏 N 次原子交换，换图窗口期各屏存在瞬时 新/旧 混杂，属**已知接受项**（DR-39）。

### 4.5 类型参与规则（三层模型）

**Web 类型壁纸不参与轮换**（轮换成本过重：WebView2 冷启动历史估算最长 8s，该数值为旧口径、待复测）（DR-18）。

```
轮换候选 = 池成员 ∩ 类型允许          ← 两层过滤
手动/恢复豁免 = 不受上述限制          ← 第三层
```

| 层 | 规则 |
|---|---|
| 类型/文件层 | `scheduler::order.rs::filter_candidates`：剔除 `WallpaperType::Web` 与文件缺失者；Image/GIF/Video 参与轮换 |
| 池层 | 池成员决定候选范围；UI 允许把 Web 加入池（便于手动管理），采样自动跳过 |
| 豁免层 | 手动设 Web = 临时覆盖；启动恢复 Web（手动设的延续）**必须允许** |

采样实现：顺序游标 / 洗牌袋**初始化时即剔除 Web**，不靠运行时撞上再跳（DR-18）。

---

## 5. 调度器生命周期

单个后台 tokio 任务（`src-tauri/src/scheduler.rs::run_loop`），随主进程常驻。

```
初始化（run_loop 启动阶段）
  ├─ 读 RotationConfig、Arrangement；layout::plan 建立布局平面
  ├─ 读 playback.toml，按 key 重建单元状态
  ├─ 引擎同步 arrangement（set_arrangement，避免 Span/AllSame 几何错位）
  ├─ **启动对账（DR-34）**：current / active_pool / order_cursor / bag_remaining 中引用
  │    已删壁纸或已删池的条目 → 清理 / 回退"全部"；显示器 key 与当前枚举不匹配的孤儿
  │    单元 → 保留但不参与轮换迭代；编排切换按 DR-22 迁移主屏/all 单元状态
  └─ 枚举显示器 → 建/对齐单元（WorkerW 就绪由 workerw_check 后台兜底）
```
```
主循环
  loop {
    每次醒来重读 AppConfig；**【SD-17】pure_mode::is_active() 时布局冻结**：不推进
      applied_arrangement / 不 reconcile / 不 rebuild（避免关闭已摘出的置顶窗口），
      退出模式唤醒后按最新配置与拓扑补做
    否则：编排变化 → engine.set_arrangement
    记录布局形状签名（主屏 + 单元→显示器集合）→ reconcile_and_align（启动对账 / 引用清理）
    编排变化 或 布局形状变化（主屏切换 / 单元分配变化）或 pending_layout_rebuild → rebuild_for_layout + units-changed
    若有待补位标记（Wake / PoolApply / 拓扑变化）→ current 为空的 live 单元立即从生效池补位
    若 pure_mode::is_active() 或 pause_reasons 非空 → 不安排定时轮换（持帧）
    否则保留未到期 timer（sleep_until 无漂移），无则 now + interval
    select! {
      定时到点 → 执行前重读暂停/纯模式，仍抑制则跳过本轮；否则 rotate_all()
      wake_rx.recv() → 合并排队通知，失效重建全部采样器（DR-23，按当前 layout）+ 重算 deadline（SD-20 缓冲不丢失）
      manual_rx → 目标单元 next（暂停不抑制；纯模式内跳过）
      pool_apply_rx → 切池后立即按新池换一张（池 1 张也应用；纯模式内跳过）
      display_check.tick()（3s）→ 失效显示器缓存后比较拓扑快照（id / 分辨率 / 位置 / DPI / 主屏）
         空枚举快照（EnumDisplayMonitors 瞬时失败）→ 视为无效跳过本轮（SD-28，保留已知拓扑）
         纯净模式内 → 仅记录拓扑 / emit displays-changed 并置 pending_layout_rebuild（SD-17）
         真变化 → 失效 SCREEN_SIZE 缓存 + emit displays-changed + 重新对账
                  + rebuild_for_layout + units-changed + 标记待补位
    }
  }
execute_unit(unit):
  1. 采样：order 决定 target id（池过滤后 <2 → 跳过；Web/缺文件已剔除）
  2. apply(unit, target) —— 见 §8，原子交换、串行执行（DR-17）
  3. 回写 cursor / bag（无论成败，失败也推进：DR-19）
  4. 成功后更新 current / 历史栈 → 写 playback（原子写，低频直接落盘）
  5. emit `wallpaper-rotated` 事件（DR-30）
  6. 若 apply 完成时处于暂停态 → 新壁纸跟随暂停（DR-20）
```

**健壮性**：
- 调度器任务 panic → 日志，配置变更 / 唤醒事件可自愈（DR-32）。
- config / playback 文件损坏 → 回退默认值继续运行，不 panic（DR-32）。
- 手动下一张通道关闭（句柄全部 drop）→ 主循环退出。

---

## 6. 触发系统（可组合）

触发源集合，调度器合并 deadline 并监听事件源；任意源可唤醒调度器（DR-7）。

| 触发源 | 类型 | 行为 |
|---|---|---|
| 定时间隔 | 时间 | `sleep_until(next_deadline)`，无漂移；暂停 / 纯模式期间持帧，恢复后重计（DR-9） |
| 启动 | 事件 | **仅应用启动**时在调度器任务内执行一次 boot 解析（§9） |
| 唤醒 | 事件 | 睡眠/休眠恢复 → **仅重算 deadline，不推进、不重新 boot**（DR-13） |
| 手动下一张 | 事件 | 托盘 / UI 触发，作用于当前/主单元；不受暂停限制（DR-9）；纯模式内跳过 |
| 切换活跃池 | 事件 | `pool_apply_tx` 请求按新池立即换一张（池内仅 1 张也应用；纯模式内跳过） |
| 暂停位图变化 | 事件 | pause_reasons 清空（resume_all_fast 后）→ 唤醒调度器重算 deadline（DR-38） |
| 显示器变化 | 轮询 | 每 3s 比较显示器拓扑快照（id / 分辨率 / 位置 / DPI / 主屏）；**空枚举快照视为无效跳过本轮**（SD-28：不得当作"全部拔出"触发空布局 / 关闭全部渲染器 / 全量重建）；真变化时失效显示器与分辨率缓存 + emit `displays-changed` + 重新对账 + 按新布局重建 + emit `units-changed`；**纯净模式内只记录拓扑 / 通知 UI 并置 `pending_layout_rebuild`，不重建（SD-17），退出模式后补做** |
| 壁纸库增删 | 事件 | `add_wallpaper` / `remove_wallpaper` 成功后 `wake`：失效重建采样器（新图立即进候选）；删除当前壁纸后 reconcile 清理 current，仅对**因删除被清空 current 的 live 单元**在「轮换启用 + 单元启用」（DR-21 同口径）时立即从生效池补位（轮换关闭保持空态，不误伤从未设图的空单元） |

**双触发源处理（DR-13）**：唤醒事件到达时丢弃未完成的定时等待（`select!` 抢先），只重算 deadline，不产生"sleep 过期 + 唤醒事件"两次换图。

**唤醒信号源（实现要点）**：`SchedulerHandle` 持有 `wake: Arc<SchedulerWake>`（SD-20：单消费者无界通道，对外保留 `notify_waiters()` 同名 API）、`manual_tx: UnboundedSender<Option<String>>` 与 `pool_apply_tx: UnboundedSender<String>`（tokio mpsc）。睡眠/休眠恢复、暂停位图清空、config / 池成员 / 编排 / 壁纸增删 / 纯模式退出等变化由各回调调用 `wake.notify_waiters()`（Win32 回调路径经 `SHARED_SCHEDULER` 取句柄）；通知入队即保留，主循环忙碌（`rotate_all` / `rebuild_for_layout`）期间不会丢失，`Why::Wake` 合并排队通知后按当前布局失效采样器并重算 deadline。手动「下一张」经 `manual_tx` 投递目标单元 key；切换活跃池经 `pool_apply_tx`。主循环 `select!` 同时等待 `wake_rx.recv()`、`manual_rx.recv()`、`pool_apply_rx.recv()`、定时 sleep 与 3 秒显示器轮询。显示器变化另由调度器每 3 秒轮询拓扑快照（Windows message-only 窗口收不到 `WM_DISPLAYCHANGE` 广播）。开机解析在调度器任务启动阶段完成（`apply_boot` 一次），不存在"事件先于调度器初始化"的丢失问题。

---

## 7. 采样算法（池内，一单元一实例）

| 算法 | 行为 | 备注 |
|---|---|---|
| 顺序循环 `sequential` | 从激活池有序列表取 `order_cursor` 指向 id 的下一个（末尾绕回）；游标缺失取第一张 | **id 锚定**，池重排后从当前 id 继续（DR-5）；抽中当前壁纸则再取下一个 |
| 洗牌袋 `shuffle_bag` | 候选复制 → 打乱成袋 → 抽一张移出；袋空重洗 | 袋内不重复；剔除 Web；抽中当前壁纸则重抽 |
| 纯随机 `pseudo_random` | 每次独立随机抽取，**排除当前壁纸** | 池过滤后 <2 返回 None（DR-14）；历史文档“可能连续抽中同一张”为旧口径，当前实现已排除当前 id |

边界：
- 池过滤（类型 + 有效文件）后 <2 张 → 单元空闲，不轮换（DR-14）。
- 洗牌袋抽到已删除/缺文件 → 抽取前按当前候选剔除袋内残留，再抽（DR-11/DR-19）。
- 顺序游标指向已删 id → 前跳到第一个有效候选。

---

## 8. apply 执行与编排

### 8.1 串行化（DR-17）

**串行化 guard 按显示器粒度**（`DisplaySettingGuard` → 既有 per-display 防并发集合 `DISPLAYS_SETTING`）：调度器在 `apply_to_display` 入口 acquire 并贯穿准备/构建/嵌入/就绪/commit 全程；手动「设为壁纸」在 `set_wallpaper_inner` 入口同样 acquire——**手动命令与调度器轮换两条路径统一排队**，杜绝并发换图（手动点"设为壁纸"同时定时到点）。调度器侧 acquire 失败视为该屏 Busy，静默跳过。

- 轮换 apply 进行中：手动命令排队；调度器侧新触发丢弃/重排。
- AllSame 多屏 apply：顺序逐屏执行，避免同屏竞态。

实现注意：guard 需跨 `prepare_atomic_swap → build_new_renderer → embed_atomic_into → wait_new_ready → commit_atomic_swap`（含锁外冷启动，最长几秒）持有以挡住同屏手动/自动并发；`build_new_renderer` / `wait_new_ready` 经 `spawn_blocking` 执行，避免阻塞 tokio worker 线程。

原子交换阶段 A→C 期间另置全局 `ATOMIC_SWAP_IN_PROGRESS`（RAII 守卫，任何错误路径自动复位）：全屏终止/恢复检测到该标志时跳过本次，避免交换期间重建 WorkerW / 冷启动 mpv 导致 commit 前校验失败或首帧等待超时。

### 8.2 属性继承（审计确认，DR-25/26/27）

| 属性 | 继承方式 |
|---|---|
| 音量 / 静音 | 新渲染器创建时读取引擎 `RendererConfig` 快照（由 `set_playback_settings` 从 `AppConfig.audio` 种入）+ 共享 `VolumeControl` → 自动一致（DR-27） |
| 缩放模式 | **继承该单元/屏当前生效的缩放模式**（读 `wallpaper_scaling_modes` per-display 记忆），而非回 Fill（DR-25） |
| 播放速度 | `RendererConfig.video_speed` 由 `set_playback_settings` 从 `AppConfig.video.speed` 种入，新渲染器创建时即携带该速度（VideoRenderer 在 `after_embed`/IPC 连接后应用）→ **DR-26 的历史缺口已闭合**（2026-11-24 核对；旧文档“新渲染器不继承 speed”已过时） |

### 8.3 失败路径（DR-19）

apply 失败（文件损坏/离线/进程 spawn 失败）：
- 保持旧壁纸不动；
- 游标**推进跳过**（不原地卡死重试）；
- 记录日志（tracing）。

### 8.4 切换中间态：原子交换（方案 C，DR-33）

**问题**（已核实代码）：`set_wallpaper` 三阶段是**阶段 1 锁内先 `close_wallpaper` 关旧 → 阶段 2 锁外建新（视频/Web 冷启动）→ 阶段 3 锁内嵌入**，在"旧已关、新未就绪"之间存在无壁纸窗口（历史口径：Image 瞬时 / GIF 短 / Video 约 1s / Web 最长 8s，属旧版本估算、待复测；Web 已排除出轮换 DR-18）。该三阶段现在仅用于**回退路径**（Native 目标 / Web 目标 / 纯净模式活跃 / 无旧窗）；手动「设为壁纸」与轮换默认共用下述原子交换，旧壁纸保持显示到新壁纸首帧就绪。

**约束（代码核查结论）**：
- `construct_renderer`（锁外，含 `play()`）与 `embed_wallpaper`（锁内）**本就是两阶段分离**——"构建"≠"嵌入显示"。
- `embed_wallpaper` 已证明安全：`SetParent → SetWindowPos(HWND_BOTTOM) → 无 WS_VISIBLE 创建 → ShowWindow`，**新窗口嵌入路径自身不闪窗**。
- 视频媒体必须嵌入且定尺寸后才能 `after_embed` 加载（DR E：修复 E_OUTOFMEMORY）。

**选型：原子交换（方案 C）**——**旧壁纸保持显示作占位，新壁纸就绪后才关旧**，彻底消除无壁纸窗口，且不改、不增渲染器类型。原子交换现为**手动设壁纸与轮播的共同默认路径**；先关后设仅保留给 Native 目标、Web 目标、纯净模式活跃与无旧窗场景。

| 方案 | 消除窗口 | 需预知下张 | 内存 | 改动 |
|---|---|---|---|---|
| A 双缓冲预加载 | 完全 | 是 | 高/全程双持 | 大 |
| B 重排三阶段 | 完全 | 否 | 低 | 中 + 闪窗风险 |
| **C 保持显示+原子交换** | **完全** | **否** | **低/短暂重叠** | **小** |
| D 过渡纯色占位 | 部分/仍闪 | 否 | 极低 | 小 |

C 优于 A（不需预知、不长期双持）、优于 B（无需重构 prepare/complete 契约、无"新空窗压旧上"闪窗风险）。

> 注：`Span` 实际按 `all` 单元逐屏执行原子交换（每屏一个渲染器、窗口覆盖虚拟桌面，见 §8.5）；下述 display_id 级各步对每个物理显示器各执行一次。

#### 运行时序

```
prepare_atomic_swap(display_id)                        [引擎锁内, 廉价]
  ├─ 快照 renderer_config / clear_native
  ├─ 记录当前 renderer id —— 旧壁纸不动（不 close/不 hide/不 pause、
  │   不离开槽位），继续播放盖住屏幕
  └─ 返回 AtomicSwapPrepare：Swap(AtomicSwapPending) | Fallback（Native 目标 /
     Web 目标 / 纯净模式活跃 / 无旧窗 → 回退 set_wallpaper 三阶段，先关后设）

build_new_renderer(pending)                            [锁外 spawn_blocking, 旧壁纸持续可见]
  └─ 创建渲染器（视频 spawn mpv + IPC 连接 ≤2s：40×50ms）
     Err → 旧壁纸原封不动，零回滚成本
     BuildOutcome::Skip（new.id == 旧.id）→ 短路跳过整个 swap

原子交换三步（阶段 A→B→C）                            [旧壁纸全程稳定在上层]
  步骤A [锁内]: embed_atomic_into(new, display_id)
                → 新窗以 HWND_BOTTOM 藏在旧之下
                + 经 embed_wallpaper_pending 嵌入，不登记 active_wallpapers
                + after_embed（视频: IPC loadfile, fire-and-forget）
  步骤B [锁外]: wait_new_ready(new, ATOMIC_SWAP_READY_TIMEOUT=8s, 100ms)
                - 视频: poll_first_frame_ready 轮询 mpv 至 width>0 且 idle-active=no
                - 图片/GIF: 轮询首次 WM_PAINT 完成标志（first_frame_ready）
                - 网页: trait 默认立即就绪（无内容渲染信号，已知限制）
                - 失败/超时 → terminate new, 返回 Err（旧照常, 零成本）
  步骤C [锁内]: commit_atomic_swap(new, display_id, source, type)
                + 一次换槽 old→new（wallpapers / pause_senders / mode / sources）
                + 写回 wallpaper_scaling_modes；commit_active_wallpaper 登记新窗
                + 按当前全局 PauseReason 对新补发暂停（DR-20, 重读当前态）
                + terminate 旧（失败则强毁旧 hwnd 兜底）
                → 新（已就绪渲染）瞬时浮现, 无黑屏
```

> **当前实测（2026-11-24 dev）**：视频壁纸切换（上一张 379ms / 下一张约 431ms），目标 <0.5s，已达标；**图片切换已实测 825–1943ms**（视频→5115×2826 JPG 就绪 849.6 / 完成 1139.9ms；JPG→7500×5000 PNG 1838.7 / 1943.2ms；回切 825.3 / 929.2ms），**未达 <0.5s**，瓶颈为大图解码/降采样；目标不放宽，列为待优化。

#### 关键设计点

- **旧壁纸无需暂停**：占位 = 旧壁纸保持原状继续显示/播放。构建窗口内我们不关它、不碰它，它天然盖住屏幕（视频继续播、图片静止）。**暂停反而让视频停在某帧、体验更差，因此不做**。
- **z 序决定性（DR-33）**：新窗以 `HWND_BOTTOM` 藏在旧壁纸之下，故新窗加载期间**旧画面稳定在上层可见**；步骤 C terminate 旧、揭示**已就绪**的新窗 → 切换是一帧瞬时跳变，无黑屏。
- **首帧就绪等待（DR-33，锁外）**：`after_embed` 为 fire-and-forget（video.rs 注释），不保证首帧已渲染。**必须在步骤 B 锁外轮询 mpv 至 `width>0 且 idle-active=no`（`poll_first_frame_ready`）后才 terminate 旧**；图片/GIF 自 2026-11 起同样轮询首次 WM_PAINT 完成标志，网页类型为默认立即就绪。等待在锁外进行且旧壁纸在上层盖屏，故不占引擎锁。
- **引擎单槽 / 回滚 / 一致**：旧壁纸从头到尾**不脱离槽位、不被关闭**，只在步骤 C 锁定临界区内"旧→新一次性换槽 + terminate 旧"。故全程 map 一致、**无瞬时不一致**；build / wait_new_ready 任一失败 → 返回 Err，旧壁纸原封不动，**无需 resume**（失败零代价）。
- **Native 图片路径**：`ScalingMode` 部分 Image 走 `set_native_wallpaper_internal`（SystemParametersInfo，无 WorkerW/hwnd），无旧窗可压在下面 → **该路径回退现行为**（先关后设），Native 设置本身很快，可接受。Web 目标（无内容首帧信号）、纯净模式活跃（需保持 `lifted` / 临时覆盖窗状态）同样回退先关后设。
- **并发交换（计数标志）**：全局 `ATOMIC_SWAP_IN_PROGRESS` 已由 `AtomicBool` 改为计数型 `AtomicUsize`（guard 构造 +1、Drop −1，`atomic_swap_in_progress()` 返回 `count > 0`），支持手动与轮播在不同显示器并发交换：先完成的一方不会复位标志，全屏处置与桌面自愈不会在任一交换中途插入。

其余细节（同目标短路、config 新鲜度、terminate 旧兜底、并发纪律、新壁纸暂停跟随 DR-20、内存、事件）均并入上文「运行时序」注释，不再单独展开。

#### 双窗安全（DR-40）

- 唯一权威 = engine `wallpapers` map 与 `DesktopIntegrator.active_wallpapers`：Explorer 重嵌 / 移除均按这两张 map 读写，不扫描 WorkerW 子窗口（已核实 `desktop/mod.rs`）。阶段 A 使用不登记的嵌入入口 `embed_wallpaper_pending`，commit 成功后才由 `commit_active_wallpaper` 登记，因此**已嵌入但未注册的 pending 新窗，对布局逻辑天然不可见**，不会误被重嵌 / 误清除；阶段 B/C 失败时两张表仍指向旧窗，无需回滚。
- **不采用全局事件屏蔽**。
- DPI / 显示器变化由各壁纸窗按自己的 hwnd 自处理（`gdi_base.rs` 的 `WM_DPICHANGED`/`WM_DISPLAYCHANGE` 处理），pending 新窗同样能正确自定位。
- **桌面重建（Explorer 重启）**：pending 新窗在 commit 前不在 engine `wallpapers` 与 `DesktopIntegrator.active_wallpapers` 两张 map 内，自愈只会处理旧窗（必要时重建旧渲染器并重嵌）；随后 `commit_atomic_swap` 的父链校验会因新窗失效而失败，弃置 pending 新窗，旧壁纸保持/恢复，不产生孤儿窗口。
- **commit 前校验**：pending 窗的父窗口仍为当前 WorkerW，否则放弃 commit（terminate 新窗），由正常重嵌接管旧窗。

### 8.5 Span（跨屏合并）编排的实际行为（Task 4 审计）

> **审计结论（代码核查）**：当前实现的 Span 为"**每屏渲染器窗口覆盖虚拟桌面**"（N 渲染器、N 份解码，视觉近似跨屏）；设计文档所述"**单跨屏渲染器、1 次 apply**"（见 §4.4 表格与 §8.4 注释）为**已知差距**，如需消除另立 spec。

**当前实现语义（引擎侧 `Arrangement::Span` 从未实例化单跨屏渲染器）**：

1. **调度单元**：`reconcile_and_align` 将 Span 映射为 `all` 单元（与 AllSame 同路径）→ 1 个单元覆盖全部显示器。
2. **apply 分发**：`apply_wallpaper_to_unit` 对 `all` 单元覆盖的每个显示器**顺序逐屏**执行一次原子交换（`apply_to_display`，per-display guard），即 **N 次物理 apply、每屏 1 个渲染器**（视频场景每屏 1 个 mpv 进程）。
3. **窗口定位**：`worker_w::embed_wallpaper` 的 Span 分支将渲染器窗口 `SetWindowPos` 到 **WorkerW 全尺寸**（覆盖整个虚拟桌面）；渲染器几何由嵌入时的布局/`WallpaperRenderer::set_position` 决定（不存在独立的 `update_positions` 方法）→ **每个渲染器窗口都覆盖整个虚拟桌面**。
4. **Z 序叠加**：N 个窗口均以 `HWND_BOTTOM` 嵌入 WorkerW，内容为同一 source 的 N 份独立解码/渲染，尺寸、起点一致并互相重叠 → 顶层窗口内容即整张图，各屏显示其在虚拟屏幕坐标下对应区域的裁切。

**视觉语义**：因 N 份画面完全相同（同图、同尺寸、同起点、重叠），**视觉上呈现"一张壁纸横跨多屏无缝显示"**，观感与单跨屏渲染器一致；但并非"一个渲染器渲染跨屏合成画面"，而是"N 份独立解码 + N 份全虚拟桌面尺寸渲染叠加掩盖"。

**资源成本**（vs 设计目标"单跨屏渲染器、1 次 apply"）：

| 维度 | 当前实现（Span） | 设计目标 |
|---|---|---|
| 渲染器数量 | N（每屏 1 个） | 1 |
| 物理 apply 次数 | N（逐屏原子交换） | 1 |
| 解码份数 | N 份（每份同一 source） | 1 份 |
| 每份渲染输出尺寸 | 虚拟桌面全尺寸（非本屏尺寸） | 1 份全尺寸 |

额外成本 ≈ (N−1) 份解码 + (N−1) 份虚拟桌面全尺寸渲染（被顶层窗口盖住，纯浪费）；视频场景为 N 个 mpv 进程。

**与设计文档的差距**：§4.4 表格"Span：1 个跨屏渲染器 / 物理 apply 1 次"的表述**未在代码中落地**——Span 与 AllSame 共用 `all` 单元路径，引擎侧 Span 仅影响嵌入/定位几何，渲染器数量恒为显示器数 N。**如需消除差距（实现真正的单跨屏渲染器、1 次 apply）另立 spec**。

---

## 9. 启动解析（仅应用启动一次）

**应用启动时只做一次解析、一次 apply 流程**（DR-12），避免"先恢复再推进"开两次渲染器。`apply_boot` 在调度器主循环启动阶段调用一次；睡眠/休眠恢复与显示器变化**不重新 boot**，只重算 deadline（或按新布局重建），不推进轮换。

```
resolve_boot(unit):
  target =
    if current 存在:
        if rotation.enabled and on_boot and unit.enabled and 池过滤后 ≥2 张:
            next(unit)                  # 推进下一张（on_boot 门控）
        else:
            unit.current_wallpaper_id   # 恢复上次（可含 Web，豁免）
    else:                               # current 已删 / 无上次壁纸
        if rotation.enabled and unit.enabled and 池过滤后 ≥1 张:
            next(unit)                  # 填充池内下一张，避免启动空屏（DR-21）
        else:
            None                        # 清理留空，等手动或下次定时
  推进/重置游标 → apply → 写 playback → emit
```

- **恢复当前 = 无条件基础行为**（不受 `rotation.enabled` 门控），修启动空屏（DR-2/DR-12）。
- 启动恢复的壁纸若是 Web（手动设的延续）→ **允许恢复**（豁免层，DR-18）。
- on_boot 推进时跳过 Web 取池内下一张。
- 实现细节：`apply_boot` 逐单元执行并记录 `restore/advance/none` 与耗时；Restore/Advance 成功后更新 current、写入历史栈并 emit `wallpaper-rotated`；单单元失败计入汇总日志但不阻断其余单元。

> 语义确认：`on_boot` 仅在**应用启动**时生效——`on_boot=true` 则启动时推进一张，否则只恢复 current；睡眠/休眠恢复**不重新 boot**，只重算 deadline（DR-13）。

---

## 10. 暂停机制（两套，必须分清）

### Layer 1 · 渲染器播放暂停（已有）

`PauseReason` 位图（FULLSCREEN / BATTERY / TRAY）→ `pause_all_fast` 逐渲染器下发命令（是否杀进程取决于 `pause.fullscreen_action`，默认 `terminate`）：

| 类型 | 暂停成本 | 全屏暂停 |
|---|---|---|
| Image | 状态翻转 ≈0 | 状态翻转 |
| GIF | 冻结帧 | 冻结（内存按策略释放） |
| Video | mpv 暂停 | **杀进程，恢复=冷启动** |
| Web | 暂停 | **杀进程，恢复=冷启动** |

> 详见《06-暂停恢复机制》。

### Layer 2 · 调度器轮换暂停（新增）

- `pause_reasons` 非空 → **抑制定时轮换触发**（换图动作暂停，不是壁纸播放暂停）。
- 位图清空 → **重算下一次 deadline（不补时）**（DR-9）。
- 手动下一张不受暂停限制，但 apply 完成后若处于暂停态 → **新壁纸跟随暂停**（DR-20）。
- **纯净壁纸模式**：`pure_mode::is_active()` 为真时，定时轮换、手动下一张、切池立即换图**全部抑制**（模式内画面与置顶状态不可被破坏）；退出模式后经 `wake` 重算 deadline。

**联动**：调度器读取 `pure_mode::is_active()` 与 `pause_reasons.is_empty()` 决定是否抑制轮换；apply 完成瞬间检测暂停态补发暂停。

---

## 11. 错误处理与边界用例（穷举审计）

### 启动
- S1 无 playback（首次安装）→ 无 current 可恢复；若轮换开且池内有有效壁纸 → 推进填充，否则空屏待手动（DR-21）。
- S2 启动恢复壁纸已删 → 见 §9：轮换开且池按有效壁纸 → 推进填充（避免空屏），否则清理留空（DR-21）。
- S3 WorkerW 未就绪 → 复用 `workerw_check` 重试等待。
- S4 显示器枚举变化（外接屏未接）→ 孤儿 key 忽略，按现有屏重建。
- S5 池空 / 仅 1 张 → 只恢复不轮换。

### 触发
- T1 定时间隔到点 + 暂停中 / 纯模式 → 抑制，恢复后重计。
- T2 手动下一张 + 暂停中 → 执行，完成后跟随暂停；纯模式内 → 跳过。
- T3/T4 唤醒 / 池<2 → 唤醒仅重算 deadline，不推进、不重新 boot；池<2 时单元空闲（DR-14）。
- T5 current 是手动临时覆盖的池外壁纸 → 保持显示，下次轮换回到池内。

### 采样
- C1 洗牌袋抽到已删/缺文件 → 抽取前按当前候选剔除袋内残留，再抽。
- C2 顺序游标指向已删 id → 前跳第一个有效候选。
- C3 纯随机**排除当前壁纸**，不会连续抽中同一张；历史文档“连续同张接受”为旧口径。
- C4 袋空重洗。
- C5 运行中改池（增删/重排/换 active_pool）→ 该单元 bag/cursor **失效重建**，当前壁纸保留（DR-23）。

### apply
- A1 apply 失败 → 保持旧壁纸、游标推进跳过（见 §8.3 / DR-19）。
- A2 apply 进行中又来触发 → 串行化 guard（DR-17）。
- A3 AllSame 多屏顺序 apply 到一半某屏失败 → 记录失败屏，其余继续。
- A4 apply 中退出 → 现有 RAII/terminate 兜底。

### 暂停/恢复
- P1~P3 抑制 / 重计 / 手动不受限（已定）。
- P4 apply 完成时处于暂停态 → 新壁纸跟随暂停（DR-20）。

### 持久化 / 删除 / 多屏排列
- PS1 playback 写失败 → 内存态继续 + 日志。
- PS2 playback 为低频状态，写入采用临时文件 + fsync + rename 原子写，不做增量防抖合并（DR-29 的旧“防抖”表述已简化）。
- PS3 编排切换迁移（DR-22）。
- PS4 active_pool 指向已删池 → 回退"全部"池。
- D1 删当前壁纸 + 轮换开 → 换下一张。
- D2 删当前壁纸 + 轮换关 → 移除并留空。
- D3 删壁纸 → 从所有池 / 游标 / 袋 / current 清理。

### 多屏
- M1 PerMonitor 某屏池<2 → 该屏空闲，其他屏继续。
- M2 AllSame/Span 池<2 → 全体空闲。
- M3 屏拔掉 → 对应单元跳过、保留游标。
- M4 屏插回 → 按 id 集合变化对齐单元并重算 deadline（不重新 boot、不推进）。
- M5 AllSame 手动设置 = 设一张全体生效（一体单元语义）。

---

## 12. 并发与一致性

- **锁序**（遵循现有约定）：`AppState.wallpaper_engine` (tokio Mutex) → engine 内部锁 → `desktop` (std Mutex)。
- **串行化 guard**（§8.1）：手动与自动两条 set 路径统一排队；guard 跨 build / 嵌入 / 首帧就绪 / commit 持有；`build_new_renderer` / `wait_new_ready` 走 `spawn_blocking`，不阻塞 tokio worker。
- **原子交换互斥**：A→C 期间 `ATOMIC_SWAP_IN_PROGRESS` 置位，全屏终止/恢复路径检测后跳过本次，避免交换期间重建桌面层。
- **调度器内部无跨单元锁竞争**：采样纯内存计算；apply 复用现有引擎锁 / desktop 锁序（原子交换按锁内、锁外分段）。
- **单实例**：`ensure_single_instance` 保护（CreateMutexW，`main.rs`）；第二实例经 `single_instance::signal_primary_instance`（命名事件）唤起已运行实例主窗口，天然杜绝多实例双调度器竞争（DR-31）。
- **暂停状态变化唤醒（DR-38）**：暂停抑制轮换期间，`pause_reasons` 清空经 `SchedulerHandle.wake.notify_waiters()` 立刻唤醒调度器重算 deadline（不补时）。纯模式退出同样唤醒。

---

## 13. 配置热重载响应

接入现有 `ConfigManager` 热重载（`update_config` + **500ms** 文件监控防抖 + 300ms 落盘防抖 + 周期性保存）：

| 配置变更 | 调度器响应 |
|---|---|
| `interval_minutes` | 重算下次 deadline；`update_rotation_config` 命令层硬校验 `[1, 1440]`，越界返回 `InvalidConfig`（不由 core 静默 clamp） |
| `order` | 每次采样读取最新 `rotation.order`；池/配置变更时失效重建采样器（袋重洗 / 游标锚定 current） |
| `arrangement` | 多屏排列迁移（§4.4）；变更时 `update_config` / `update_arrangement` / 热更新回调同步 `WallpaperEngine.arrangement`（阻塞获取 engine 锁，不复用“锁忙跳过”），并 `wake` 让调度器重建布局 |
| `enabled`（全局/单元） | 立即参与/退出轮换 |
| 池成员 / 重排 | 该单元 bag/cursor **整体失效重建**（DR-23，不做增量合并） |
| `audio` / `video.speed` | `engine.sync_playback_settings` 同步新建渲染器种子并仅广播变化字段到运行中渲染器（SD-15）；面板原子变更走 `apply_playback_setting` 广播既有渲染器并同步引擎种子（失败回滚配置与运行态） |
| `scaling.modes` | `engine.sync_scaling_modes` 种入 per-display 缩放记忆并对生效模式变化的活跃显示器下发 `set_scaling_mode`（SD-25）；失败保留回滚后的实际模式；显示器拓扑变化 / 启动时清理已消失显示器的孤儿键（保留 `"all"`）并持久化 + 同步引擎记忆（SD-26），UI `displays-changed` 重拉完整设置快照 |
| `gif` | 热重载与 `update_config` 一致调用 `set_gif_memory_strategy` 应用新策略 |
| 顺序约定 | 热重载回调先在异步任务内完成引擎所有 seed（排列 / 缩放 / GIF / 播放 / 画质 / HDR），再 `wake.notify_waiters()`，避免重建早于 seed |
| `on_boot` | 下次应用启动生效（唤醒不重新 boot） |

**通知机制（实现要点）**：调度器不订阅独立配置通道，而是**每次醒来重读** `AppConfig`；"配置已应用"由 `SchedulerHandle.wake: Arc<tokio::sync::Notify>` 统一唤醒（`notify_waiters()`，与暂停位图变化 / 纯模式退出共用，见 §6），避免轮询。`update_config`（命令路径）与文件 watcher 回调均调用 `wake.notify_waiters()`；手动「下一张」经 `manual_tx`，切换活跃池经 `pool_apply_tx`。`update_config` 与调度器 deadline 计算的并发通过 engine 锁/调度器内部互斥串行化。

---

## 14. 命令与 UI 接口

### 命令（Tauri command；业务命令经 `ui_proto` 桥被 `mirrorstar-ui` 调用）

```
get_rotation_config / update_rotation_config
list_pools / create_pool / update_pool / delete_pool / reorder_pools   # 池 CRUD（含成员有序）
get_unit_states                                                       # 单元状态回读（UnitStateDto）
set_active_pool(key, pool_id)                                         # 单元绑定激活池 + 立即换图
set_rotation_enabled(key, enabled)                                    # 单元/全局（"all"）开关
next_wallpaper(key?)                                                  # 手动下一张（当前/主单元）
prev_wallpaper(key?)                                                  # 回退历史栈上一张（可返回 None）
```

> 命令名与 Tauri 命令逐字一致；`mirrorstar-ui` 通过 `ui_proto` 的 `Request{command, params}` 发起，`ui_process::bridge` 直接映射到 `commands::*`，不复制业务逻辑（历史上“仅经 WebView invoke”的口径已不适用）。

**手动下一张的目标单元（DR-36）**：`next_wallpaper` 缺省作用于**主显示器单元**（`PerMonitor` 下主屏）或唯一单元（`AllSame`/`Span`），可显式传 key 指定其他屏。

> 注（DR-40/E）`set_active_pool` / `set_rotation_enabled` 在 `Arrangement≠PerMonitor`（即 AllSame/Span 单单元）时须校验目标 key 与当前调度单元一致，拒绝指向不存在单元的 key，避免孤儿单元。校验规则统一由 `layout::validate_unit_key` 提供。

**首次运行默认（DR-37）**：无 playback / 无显式池时 → `active_pool = None`（回退隐式"全部"池）+ `rotation.enabled = false` + `interval_minutes = 30` + `order = sequential` + `on_boot = false`。避免开箱即动。

### 事件

- 复用 `wallpaper-state-changed`（状态刷新）。
- 新增 `wallpaper-rotated { key, wallpaper_id, source }`（DR-30 / SD-49），供 UI 高亮当前壁纸；`source` 取 `auto`（定时轮换 / 删除补位）/ `manual`（手动下一张 / 上一张 / 切池）/ `boot`（开机恢复 / 推进），UI 仅对 `auto` 弹「已自动切换壁纸」提示。
- 显示器热插拔 / 拓扑变化：`displays-changed`（3s 轮询，拓扑快照真变化才发射；空枚举快照视为无效跳过本轮，SD-28）；主屏切换 / 单元分配变化另发 `units-changed`。
- 上述事件与其余壳侧事件共 15 个（含 `units-changed`），由 `ui_process::bridge::FORWARDED_EVENTS` 统一转发给 UI 子进程；UI 对 `wallpaper-removed` 刷新播放态并重拉单元状态。`prev_wallpaper` 在纯净模式内跳过（返回 `None`）；`set_wallpaper` / `remove_wallpaper` 在纯净模式内拒绝。
- AllSame 多屏会 emit N 个状态事件，UI 合并去重。

### UI 元素（原生 UI 子进程 `mirrorstar-ui`）

- **设置面板**：轮换开关（全局）、间隔（NumberStepper 上限 1440）、算法、on_boot、多屏排列（每屏独立/每屏同图/跨屏合并，多屏排列唯一入口）。
- **池编辑器**：池 CRUD + 成员拖拽排序（自定义顺序载体）。
- **单元配置**：每屏/全体绑定激活池、单元轮换开关。
- **壁纸卡片**：显示所属池；Web 壁纸标注"不参与轮换"。
- **手动换图**：UI 按钮（下一张 / 上一张）+ 托盘菜单（DR-28；托盘当前 **5 项**：open / next_wallpaper / pause_resume / pure_mode / quit）。

---

## 15. 性能与资源预算

- 采样纯内存，开销可忽略；重头在渲染器创建（原子交换的 `build_new_renderer`，或回退路径的 `set_wallpaper`）。
- **定时间隔范围 1–1440 分钟（默认 30）**：core 下限 clamp = 1 分钟（60s，DR-16），防短间隔反复 spawn/kill 视频进程、与冷启动竞态；UI NumberStepper 上限 1440；命令层对越界值返回 `InvalidConfig`。
- apply 串行执行（DR-17），杜绝并发换图。
- AllSame 顺序 apply N 屏；多视频同时冷启动的内存峰值需在文档测试阶段验证（历史待测项）。
- playback 为低频状态，采用临时文件 + fsync + rename 原子写（DR-29 的“防抖”为旧表述，已简化）。
- 事件广播容量足够，UI 合并去重。
- 轮换动作打 tracing 日志（换到哪张、为什么、失败原因）（DR-32）。

**当前实测口径（2026-11-24 dev）**：

| 指标 | 实测 | 目标 |
|---|---|---|
| 视频壁纸切换 | 上一张 379ms / 下一张约 431ms | <0.5s（达标） |
| 暂停态主进程内存 | Private 8.7MB / WS 22.9MB | <25MB（达标） |
| 图片壁纸切换 | 825–1943ms（2026-11-24 dev，未达标） | <0.5s |
| WebView2 冷启动 | 历史估算最长 8s（旧口径，待复测） | 不参与轮换（DR-18） |

---

## 16. 启动时序

```
Tauri setup
  ├─ 调度器初始化（见 §5·初始化）：读 RotationConfig/playback → 启动对账（DR-34）→ 枚举显示器建/对齐单元
  ├─ engine.set_arrangement 同步顶层排列
  ├─ apply_boot() → 启动时一次解析 + 一次 apply（§9）
  └─ 进入调度器主循环（§5）：`select!` 等待 `wake.notified()` / `manual_rx` / `pool_apply_rx` / 定时 sleep / 3s 显示器轮询（§6、§13）
```

与现有 Explorer 重启监控 / `WM_DISPLAYCHANGE` / `WM_DPICHANGED` 处理协调：Explorer 重启后壁纸重嵌由现有逻辑负责，调度器状态不受影响；调度器自身用 3s 轮询兜住 message-only 窗口收不到的显示器变化。

---

## 17. 测试策略

| 测试点 | 覆盖 |
|---|---|
| 采样算法（纯函数） | 顺序游标 id 锚定、洗牌袋不重复/袋空重洗、纯随机排除当前、Web 剔除、<2 空闲 |
| 启动解析决策树 | on_boot × enabled × 池≥2 × current 已删 全组合；current 已删 + 轮换开 → 推进填充避免空屏（DR-21） |
| 历史栈 / 上一张 | prev 消费即 pop、连续回退逐级、Busy 不吞历史、失败继续 pop、上限 100；prev 成功后重锚游标 / 清袋（SD-21） |
| 暂停联动 | PauseReason 位图交互（FULLSCREEN/BATTERY/TRAY 叠加）、恢复后重计、新壁纸跟随暂停、纯模式抑制 |
| skip-broken | apply 失败保持旧壁纸 + 游标推进 |
| 池编辑一致性 | 增删/重排/换 active_pool 后 bag/cursor 失效重建 |
| 编排迁移 | PerMonitor↔AllSame/Span 状态合并/分发（含 `history` 同步 + 迁移后采样器失效，SD-19） |
| 删除一致性 | 从池/游标/袋/current/history 全清理（SD-19） |
| 并发 | 手动 set 与轮换同时触发 → guard 串行化 |
| 配置热重载 | 改 interval/order/arrangement 实时生效；防抖 / 内部保存窗口内事件延迟补做不丢失、内容未变跳过回调（SD-37） |
| 启动对账 | 孤儿 key / 引用已删壁纸或池的 current、active_pool、order_cursor、bag_remaining、history 清理与回退 |
| 切换中间态 | 自动轮换无壁纸窗口（原子交换，DR-33） |
| AllSame 换图一致性 | N 次串行 swap 期间各屏短暂不一致为预期（不接受视为 bug） |
| 首次运行 | 无 playback/池 → 默认全部池 + 不自动轮换 |

---

## 18. 决策记录（DR）

| # | 决策 | 状态 |
|---|---|---|
| DR-1 | 调度器 = 换壁纸动作的唯一决策者（WHEN/WHICH/HOW），渲染下放 `WallpaperEngine`（轮换原子交换，Native/无旧窗回退 `set_wallpaper` 三阶段） | 已定 |
| DR-2 | 多屏排列重构为 PerMonitor/AllSame/Span → 调度单元；同步/去重被吸收；**多屏排列唯一来源 = 顶层 `AppConfig.arrangement`**（DR-2 布局域，独立于轮换配置） | 已定 |
| DR-3 | 池即有序播放列表（自定义顺序载体），顺序算法追随它 | 已定 |
| DR-4 | 三种算法全做：顺序循环/洗牌袋/纯随机（2026-11-24 核对：纯随机实现已排除当前壁纸，不再允许连续同张） | 已定 |
| DR-5 | 游标 id 锚定（非 index），重排后从当前 id 继续 | 已定 |
| DR-6 | 关轮换：全局 `rotation.enabled` + 每单元 `enabled` | 已定 |
| DR-7 | 触发系统可组合；本期五源：定时/启动/唤醒（仅重算 deadline）/手动/暂停位图变化（2026-11-24 实现补充：另有切换活跃池 `pool_apply_tx` 与 3s 显示器轮询） | 已定 |
| DR-8 | 定时用 deadline（sleep_until），无漂移 | 已定 |
| DR-9 | 轮换跟随暂停；恢复后重计不补时；手动不受暂停限制 | 已定 |
| DR-10 | 手动设池外壁纸 = 临时覆盖，下次触发换回池内 | 已定 |
| DR-11 | 删除一致性：删壁纸同步清池/游标/袋/current；当前被删换下一张 | 已定 |
| DR-12 | 应用启动只做一次解析一次 apply；恢复当前为无条件基础行为；睡眠/唤醒不重新 boot | 已定 |
| DR-13 | 唤醒仅重算 deadline（不推进、不重新 boot）+ 丢弃未完成的定时等待，杜绝双触发 | 已定 |
| DR-14 | 池过滤后 <2 张 → 单元空闲 | 已定 |
| DR-15 | playback.toml 独立于 config，不参与热重载 | 已定 |
| DR-16 | interval_minutes 范围 1–1440（默认 30），core 下限 clamp = 1 分钟（60s），UI 上限 1440 | 已定 |
| DR-17 | 串行化 guard 按显示器粒度（`DisplaySettingGuard`），调度器 apply 入口与手动 set 入口统一排队 | 已定 |
| DR-18 | 类型参与规则三层；Web 默认不参与轮换，手动/恢复豁免 | 已定 |
| DR-19 | 坏壁纸 skip-broken：保持旧壁纸，游标推进跳过 | 已定 |
| DR-20 | 暂停态下完成的轮换，新壁纸跟随暂停 | 已定 |
| DR-21 | 启动恢复壁纸已删：轮换开且池内有有效壁纸 → 推进填充避免空屏（不受 on_boot 门控）；否则清理留空 | 已定 |
| DR-22 | 编排切换迁移规则（合并到 all / 分发到各屏，游标袋重建） | 已定 |
| DR-23 | 手动设池内壁纸 → 游标定位到该 id 之后；池外 → 游标不动 | 已定 |
| DR-24 | 池成员去重 | 已定 |
| DR-25 | 轮换新壁纸继承该屏当前缩放模式（per-display 记忆） | 已定 |
| DR-26 | apply 完成后应用全局 speed（新渲染器不继承 speed 的缺口）——2026-11-24 核对：缺口已闭合，`RendererConfig.video_speed` 由 `set_playback_settings` 种入并在创建时携带 | 已定 |
| DR-27 | 音量经共享 VolumeControl 自动继承，无需特殊处理 | 已定 |
| DR-28 | 托盘新增"下一张壁纸"菜单项 | 已定 |
| DR-29 | playback 写频防抖（复用 maybe_save_config 模式）——2026-11-24 核对：实现为低频直接原子写（temp+fsync+rename），无防抖合并 | 已定 |
| DR-30 | 新增 `wallpaper-rotated` 事件；复用 `wallpaper-state-changed`（两者均经 ui_process bridge 转发给 `mirrorstar-ui`） | 已定 |
| DR-31 | 单实例保护已存在（`ensure_single_instance`，CreateMutexW，main.rs）；第二实例经命名事件唤起主窗口（`single_instance.rs`），天然防双调度器竞争 | 已确认 |
| DR-32 | 调度器日志（tracing）+ 损坏文件回退 + 任务 panic 自愈 | 已定 |
| DR-33 | 切换中间态：原子交换（方案 C）——旧壁纸保持显示作占位，`prepare_atomic_swap` → `build_new_renderer` → `embed_atomic_into`（HWND_BOTTOM）→ `wait_new_ready`（锁外首帧就绪）→ `commit_atomic_swap` 后才 terminate 旧，杜绝无壁纸窗口；无需暂停、不离开槽位、回滚零代价。适用范围为**轮换 + 手动设壁纸**；`set_wallpaper` 三阶段仅 Native 目标 / Web 目标 / 纯净模式 / 无旧窗回退。详见 §8.4 | 已定 |
| DR-34 | 启动对账：孤儿 key、失效引用（current/active_pool/order_cursor/bag_remaining）清理回退（显示器 id 会变、三文件非原子） | 已定 |
| DR-35 | 隐式"全部"池 = 全集，随库变化，不随池成员 | 已定 |
| DR-36 | 手动下一张缺省作用于主显示器单元 | 已定 |
| DR-37 | 首次运行默认：全部池 + rotation.enabled=false + 30min + sequential + on_boot=false（2026-11-24 核对：`Order::default() = Sequential`，并有旧默认 shuffle_bag→sequential 的一次性迁移） | 已定 |
| DR-38 | 暂停状态为事件唤醒源：pause_reasons 清空（resume_all_fast 后）经 `SchedulerHandle.wake.notify_waiters()` 唤醒调度器重算 deadline，不补时 | 已定 |
| DR-39 | AllSame 换图窗口期各屏瞬时 新/旧 混杂为已知接受项（顺序逐屏原子交换） | 已定 |
| DR-40 | 原子交换双窗安全：以 engine `wallpapers` map 与 `DesktopIntegrator.active_wallpapers` 为唯一权威；pending 新窗在 commit 前对两张 map 与布局逻辑均不可见（阶段 A 使用不登记的嵌入入口，commit 成功后才登记），不屏蔽事件；桌面重建时自愈只处理旧窗，commit 父链校验失败则弃置 pending 新窗 | 已定 |

---

## 19. 本期不做（二期）

- 作息 / 锁屏 / 电源切换池等会切换激活池的触发源。
- 加权随机采样。
- 轮换倒计时 / 进度 UI。
- 类型感知的间隔建议（池内动态壁纸占比提示）——可选优化，非必需。

---

**相关文档：**

- [01-架构与技术栈总览](./01-架构与技术栈总览-Architecture-and-Tech-Stack-Overview.md)
- [02-模块设计](./02-模块设计-Module-Design.md)
- [03-进程架构与IPC](./03-进程架构与IPC-Process-Architecture-and-IPC.md)
- [05-壁纸渲染](./05-壁纸渲染-Wallpaper-Rendering.md)
- [06-暂停恢复机制](./06-暂停恢复机制-Pause-Resume.md)
- [08-依赖与数据流](./08-依赖与数据流-Dependency-and-Data-Flow.md)
- [09-性能优化](./09-性能优化-Performance.md)