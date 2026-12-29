# 视频壁纸性能参数优化

| 项目   | 内容                                      |
| ---- | --------------------------------------- |
| 项目名称 | MirrorStar Wallpaper（镜星壁纸）              |
| 文档版本 | v1.11                                   |
| 更新日期 | 2026-12-11                              |
| 文档状态 | 参数方案已确认；缓存/队列/三档画质/HDR peak 三档映射/异常诊断已实现并通过功能测试；HDR 直通实验开关（手动，默认关闭）、HDR 诊断字段、队列 copy 独立化已实现；预览画质播放器参数已实现；HDR 显示器/Windows HDR 自动检测与 WorkerW HDR 真机视觉验证待做；帧率不匹配已决策不处理；阶段性回归完成（2026-12-10）：自动化测试与视频/预览冒烟通过；真实 WorkerW HDR 视觉与 copy 分支仍受限；0.1.9 vs 0.1.8 性能对比已实机实测（第 14 节，v1.8）；2026-12-11：SDR `spline36` 循环点黑屏已定位并回退为 `bicubic`，性能档=均衡档，保留三档 UI 为后续代理/转码预留；方案 1 循环点提前 seek 已实现（见 3.3）；2026-12-11：方案 2（轮切关闭时连续流）设计已记录，未落地（见第 16 节）（v1.11） |

> 本文档记录视频壁纸（mpv）性能参数的完整结论：循环点缓存、诊断、色度/亮度缩放、软解线程、解码队列、HDR peak 与三档画质。文档同时区分“已实现”“已确认待实现”“未解决”，避免把设计当成现状。

***

## 1. 结论摘要

- **画质档收敛为三档**：性能、均衡（默认）、画质；不做 4/5 档。
- **GPU 最大杠杆是 `cscale`（色度放大）**：EWA → 双三次可降约 5.5pp；4K60 SDR 视频 + 1080p 屏下旧组合实测约 8.6% / 8.5% / 14.0%；性能档与均衡档差异在测量噪声内，真正台阶是 `cscale` 是否用 EWA。
- **内容感知缩放（已回退为固定档位）**：性能/均衡固定 `bicubic`；画质档固定 `ewa_lanczossharp`。历史上的 SDR `bicubic→spline36` 切换因 `cscale=spline36` 在 4K60 桌面循环点触发 1–2 帧黑屏，已于 2026-12-11 回退；性能档=均衡档，保留三档 UI 为后续低分辨率代理/转码预留。
- **循环点提前 seek（方案 1）**：Lua 按 fps 自适应 trim（60fps 约 70ms、24fps 约 113ms）在 EOF 前 seek 回 0，跳过尾帧排空；`keep-open=yes` 在 seek 期间保留最后一帧；q5 队列不变。实测 60fps 实际切约 67ms（比固定 100ms 多保留 33ms），24fps 实际切约 83ms（与固定 100ms 相同）；seek 18–46ms；不是真正零间隙。
- **HDR 最大杠杆是 `hdr-compute-peak`**：4K60 HDR 默认 14.5%，关闭峰值计算后约 9.7%；三档映射已实现（性能/均衡 `no`，画质 `auto`）；只关 peak，不换 `clip`。
- **队列固定 5 帧 / 0.2s / 192MB**：GPU 基本不变，4K 10bit 内存约 +14MB；深层队列本身不会切换 hwdec 模式；在已是 `d3d11va-copy` 时，队列会放大额外拷贝，GPU 约 33%，禁止。
- **缓存固定 0.5s**：循环点间隙约 15–17ms → 13–14ms，mpv 工作集约 +19MB。
- **帧率/刷新率不整除（如 60fps@165Hz）已决策暂不处理**：不做提示、不改播放速度、不插帧，仅诊断保留 cadence 字段。
- **不做**：4/5 档、`dscale`/`deband`/插帧高级开关、4K 屏升采样档位、低配代理、多屏共享解码、实时 GPU 负载采集、帧率/刷新率节奏修正（仅诊断）。

***

## 2. 名词通俗解释

> 每小节末尾标注“生效条件”：参数不生效时，调它不会改变 GPU 占用或画质。

### 2.1 `cscale`（色度放大）

一句话：视频是 YUV420，色度样本只有亮度的 1/4，显示前必须放大回全分辨率；这不是可选画质增强，而是播放必经步骤，“关掉”只能换成更便宜的算法。

- **亮度 Y**：每个像素都有；
- **色度 U/V**：水平和垂直方向各减半，只占 1/4 样本；放大算法就是 `cscale`。

| 取值 | 通俗解释 | 实测 GPU（4K60→1080p） |
|---|---|---|
| `bilinear` | 最便宜，色彩边缘偏软 | ~8.6% |
| `bicubic` | 便宜，边缘比双线性好 | ~8.5% |
| `spline36` | 更细腻，SDR 下几乎免费 | ~8.4% |
| `ewa_lanczos` | 锐利，成本明显上升 | ~14.0% |
| `ewa_lanczossharp` | 最锐利，成本最高 | ~14.0% |

> 结论：`bilinear/bicubic/spline36` 是一个成本档，`ewa_*` 是另一个大台阶。色度是 4K 视频最稳定的 GPU 大头。

**生效条件**：只要播放 YUV420 视频（几乎所有视频）就生效；4K 视频在 1080p 屏上，色度放大是最稳定的 GPU 大头，`bilinear/bicubic/spline36` 与 `ewa_*` 的成本台阶见上表。

### 2.2 `scale`（亮度放大）

`--scale` 只负责亮度上采样，且只有视频分辨率小于输出窗口（放大）时才生效。

- `bicubic`：成本低，边缘略软；
- `ewa_lanczossharp`：高质量锐利放大，4K 屏上更清晰，但成本更高；
- **1080p 屏放 4K 视频**：这是缩小，走 `--dscale`，`scale` 完全不参与，所以之前降 `scale` 没效果。

**生效条件**：仅在放大时生效。1080p 屏放 4K 视频永远用不到 `scale`；只有 4K 屏放 1080p 视频才会用到。画质档使用 `ewa_lanczossharp`；性能/均衡档 SDR/HDR 均固定 `bicubic`。本机 1080p 屏无法体现这些档位的成本，尚未实测。

### 2.3 `--vd-lavc-threads=4`（软件解码线程）

- 只在**硬件解码失败、回退软件解码**时生效；正常 `d3d11va` 硬解时完全不参与；
- 它是限制 CPU 解码线程数与参考帧内存的限流参数，不是降 GPU 的旋钮；与 `--scale` 等缩放滤镜无关；
- 4 线程是内存/CPU 的折中（每线程要保留参考帧，4K 单帧约 12.4MB）；
- 实测 4K60 软解 GPU 约 12.6%，反而比硬解 8.6% 更高，因为帧要上传并在 GPU 做色彩转换；
- 4 → 8 线程在本机没有明显差异；弱 CPU + 4K 软解仍需低配代理或换编码。

**生效条件**：仅在硬解失败回退软解时生效；硬解时改它不会改变 GPU 或画质。

### 2.4 `tone-mapping` 与 `peak`

- **tone mapping**：HDR 视频亮度范围很大，SDR 屏幕放不下，需要把高光“压”进屏幕范围；`auto` 让 mpv 自动选曲线（通常 bt.2390）。
- **peak**：画面里最亮的那一点。`hdr-compute-peak=auto` 会逐帧统计亮度直方图，找峰值，再决定怎么压。
- 4K60 下每秒要统计约 5 亿像素，这是 HDR 的隐藏 GPU 大头。

实测（4K60 HDR，SDR 屏）：

| 配置 | GPU |
|---|---|
| 默认 auto + peak auto | 14.5% |
| auto + peak=no | 9.7% |
| bt.2390 + peak=no | 9.8% |
| clip + peak auto | 14.7% |
| clip + peak=no | 9.8–9.9% |

> 结论：贵在“逐帧找峰值”，不是压缩曲线。关 peak 比换 `clip` 更划算。

### 2.5 解码队列（`vd-queue`）

- 队列是解码器与渲染之间的缓冲：解码器先解出几帧放进去，渲染端再按节奏取用；
- 5 帧约等于 83ms@60fps、200ms@24fps 的画面缓冲；
- `--vd-queue-max-bytes=201326592`（192MB）是上限，不是预分配；4K P010 下实测只增加约 14MB；
- 队列过深会触发 `d3d11va-copy`，GPU 升到约 33%，所以禁止加大。

**生效条件**：始终生效；但只有硬件解码退化为 `-copy` 时才会成为 GPU 风险点。

### 2.6 常见误解问答

- **`cscale` 是可选画质增强吗？** 不是。YUV420 的色度只有 1/4 样本，显示前必须放大；能选的只是放大算法，最便宜也要做。
- **性能档和均衡档 GPU 差不多，是不是没意义？** 是。当前两档完全一样（SDR/HDR 都 `bicubic`，peak 都 `no`）；保留两档只为后续低分辨率代理/转码预留。真正的成本台阶仍是是否使用 EWA（画质档）。
- **画质档为什么用最贵的 EWA `scale`？** 画质档要的是 4K 屏上的锐度；其成本要在 4K 屏升采样时才体现，尚未实测。性能/均衡档不再使用 EWA。
- **`--vd-lavc-threads=4` 能降 GPU 吗？** 不能。它只在软解回退时限制 CPU 线程与参考帧内存，硬解时不参与。
- **队列固定 5 帧是不是很吃内存？** 不是。192MB 是上限而非预分配；4K P010 下实测仅 +14MB。

***

## 3. 最终三档参数

统一采用 mpv 默认值（代码未显式传参）：`--tone-mapping=auto`、`--dscale=hermite`、`--deband=no`；队列与缓存为代码显式传参。

| 参数（中文） | 性能档 | 均衡档（默认） | 画质档 |
|---|---|---|---|
| `--scale`（亮度放大） | `bicubic` | `bicubic` | `ewa_lanczossharp`（EWA 锐利） |
| `--cscale`（色度放大） | `bicubic` | `bicubic` | `ewa_lanczossharp`（EWA 锐利） |
| `--hdr-compute-peak`（HDR 峰值计算） | `no`（关闭） | `no`（关闭） | `auto`（自动） |
| 4K60 SDR 预期 GPU（旧组合实测） | ~8.6% | ~8.5% | ~14.0% |
| 4K60 HDR 预期 GPU（SDR 屏，旧组合实测） | ~9.7% | ~9.8% | ~14.5% |

说明：

- 表中 GPU 数据为早期组合实测（4K60 SDR 视频 → 1080p 屏），绝对值仅作历史参考；
- 性能/均衡档完全一致（SDR/HDR 均 `bicubic`），保留三档 UI 仅为后续低分辨率代理/转码预留；画质档始终 EWA；
- `spline36` 已从 SDR 路径回退：`cscale=spline36` 会在循环点黑屏（见 3.2）；其与 `bicubic` 的 GPU 差异在测量噪声内；
- `--hdr-compute-peak` 三档映射已实现（代码显式传参）；
- `hdr-compute-peak` 只影响 HDR 视频在 SDR 屏幕上的高光映射；SDR 视频不受影响；
- HDR 屏直通成功时，跳过 tone mapping/peak，上表 HDR 数据不适用；
- 4K 屏升采样仍未实测，不据此修改 `scale` 策略。

### 3.1 内容感知探测（已删除，缩放滤镜只由画质档决定）

- 启动参数：性能/均衡 `bicubic`；画质 `ewa_lanczossharp`，`scale/cscale` 由 `VideoQuality` 单一来源决定。
- `loadfile` 后不再探测 `video-params`，也不再读写 `scale/cscale`；原有内容感知探测链路（轮询线程、状态字段与临时接口）已整体删除。
- 一次性后台线程仅保留 `hwdec-current` 检查（copy 模式关闭 `vd-queue-enable`，见 6.3）；HDR 信息由运行时诊断线程查询 `video-params` 提供。
- 因此当前不存在“播放中切缩放器”的丢帧路径；历史上 `bicubic → spline36` 的 0–1 帧切换数据仅作记录。

### 3.2 2026-12-11 循环点黑屏回归：`spline36` 回退

- 现象：4K60 / 7.3Mbps 视频壁纸在桌面 WorkerW 下，每次循环点黑屏 1–2 帧；小窗口/隐藏宿主不复现。
- 桌面参数矩阵（cache/queue/缩放器六组 + 单轴两组）：
  - `spline36` 三组（A/C/D）全黑；`ewa`/`bicubic` 三组（B/E/F）全不黑；
  - `cscale=spline36`（G）黑；`scale=spline36`（H）不黑。
- 结论：黑屏来自 **`cscale=spline36` 色度缩放路径**，与 cache/queue 无关，也不是 62–66ms 循环窗口本身。
- 回退：性能/均衡 SDR 目标由 `spline36` 改回 `bicubic`；画质档 `ewa_lanczossharp` 不变。
- 代价：`spline36` 与 `bicubic` 的 GPU 差异在测量噪声内（约 8.4% vs 8.5%），回退无可见性能损失。
- 设计：保留三档 UI；性能档=均衡档，当前仅为后续低分辨率代理/转码预留。

### 3.3 循环点提前 seek（方案 1，2026-12-11）

- 实现：`loop_preseek.lua` 物化到 mpv config-dir（内容已一致时直接复用，否则写同目录临时文件后原子替换；失败告警并省略 `--script`）并通过 `--script` 加载；trim 按 fps 自适应 `max(0.07, 2/fps + 0.03)`（60fps 约 70ms、24fps 约 113ms），在 `duration - trim` 执行 `seek 0 absolute`，跳过 50–83ms 的尾帧排空；脚本设置 `keep-open=yes`，在 seek 期间保留最后一帧；`--loop-file` 保留作为兜底。
- 队列保持 q5（5 帧 / 0.2s / 192MB），不改 `vd-queue`。
- 实测（桌面 WorkerW，fixed=100ms vs adaptive）：
  - 4K60 / 41Mbps：fixed 实际切 100ms；adaptive 实际切 **67ms**（多保留 33ms，约 2 帧）；
  - 4K60 / 7.3Mbps：fixed 100ms；adaptive **67ms**（多保留 33ms）；
  - 4K24 / 31Mbps：fixed 实际切 83ms；adaptive 实际切 **83ms**（相同，未多切）。
  - 所有组均未出现 `video EOF reached`；seek 本身 18–46ms，与 trim 基本无关。
- 结论：自适应默认优于固定 100ms——60fps 保留更多内容，24fps 不额外损失，EOF 兜底未被触发；固定 100ms 不再作为默认。
- 轮播：每个壁纸独立生效，轮播逻辑不变；`rotation.interval_minutes` 当前为 30 分钟（轮播关闭），实测 1 分钟配置的切换间隔为 **60.4s**（含切换耗时）。
- 与方案 2 的区别：方案 1 只有单解码器、无第二实例；真正零间隙需要连续流或长循环文件。

***

## 4. 统一参数

> 本节混有“代码显式传参”与“mpv 默认值”两类：默认值只代表设计意图，不代表代码现状。

### 4.1 缓存与队列

| 参数（中文） | 值（中文） | 作用 |
|---|---|---|
| `--cache`（解复用缓存） | `yes`（开启） | 提前缓存视频数据，降低循环/seek 间隙 |
| `--cache-secs`（缓存时长） | `0.5`（0.5 秒） | 限制缓存时间，避免默认缓存内存偏高 |
| `--demuxer-readahead-secs`（前向预读） | `0.5`（0.5 秒） | 配合 0.5s 缓存，压缩预读窗口 |
| `--demuxer-max-back-bytes`（后退缓存） | `0`（关闭） | 省内存，壁纸不需要后退 |
| `--vd-queue-enable`（解码队列开关） | `yes`（开启） | 解码器与屏幕之间的小仓库 |
| `--vd-queue-max-samples`（队列最多帧数） | `5`（5 帧） | 60fps 约 83ms、24fps 约 200ms 缓冲 |
| `--vd-queue-max-secs`（队列最多时长） | `0.2`（0.2 秒） | 保证 24fps 也能取到约 5 帧 |
| `--vd-queue-max-bytes`（队列内存上限） | `201326592`（192MB） | 覆盖 4K 10bit 5 帧（约 124.5MB）；上限非预分配 |
| `--ad-queue-max-bytes`（音频队列上限） | `4194304`（4MB） | 音频缓存，不影响 GPU |

### 4.2 解码、输出与同步

| 参数（中文） | 值（中文） | 说明 |
|---|---|---|
| `--hwdec`（硬件解码） | `auto`（自动） | 决定 GPU/CPU 路径；失效时 GPU 反而升高 |
| `--vo`（视频输出） | `gpu`（GPU 渲染） | 固定输出后端 |
| `--vd-lavc-threads`（软件解码线程） | `4`（4 线程） | 仅硬解失败时生效 |
| `--d3d11-flip`（D3D11 呈现模式） | `no`（关闭） | 保证 WorkerW 嵌入稳定；GPU 无实测差异 |
| `--video-sync`（音视频同步） | `audio`（以音频时钟为主） | mpv 默认值，代码未显式传参；避免按刷新率渲染导致 GPU 暴涨 |
| `--panscan`（画面铺满） | 按缩放模式：`1.0` / `0.0` / 不设置 | Fill=1.0 / Fit=0.0 / Stretch 不设置（用 `--keepaspect=no`）；纯几何参数 |

### 4.3 缩放与画质默认

| 参数（中文） | 值（中文） | 说明 |
|---|---|---|
| `--tone-mapping`（色调映射） | `auto`（自动，通常 bt.2390） | mpv 默认值，代码未显式传参；不换 `clip`；clip 不省 GPU，画质更差 |
| `--dscale`（亮度缩小） | `hermite`（Hermite） | mpv 默认值，代码未显式传参；4K→1080p 使用；换 spline36/EWA 会 +10.4/+5.6pp |
| `--deband`（去色带） | `no`（关闭） | mpv 默认值，代码未显式传参；开启实测 +11.6pp，不能默认开 |
| `--gamut-mapping`（色域映射） | 默认 `clip`（裁切） | 实测无额外 GPU 成本 |
| `--dither`（抖动） | 默认 `fruit` | 实测无 GPU 差异 |
| `--correct-downscaling` / `--linear-downscaling` | 默认开启 | 实测无 GPU 差异 |

***

## 5. 实测数据

### 5.1 三档 / 历史对比

| 场景 | 优化前 | 当前均衡档 | 画质档 |
|---|---|---|---|
| 4K60 SDR GPU | 16.1–18% | 8.5–10% | 14.0% |
| 4K24 SDR GPU | ~9.4% | 4.2–4.6% | — |
| 1080p60 SDR GPU | 4.1% | 3.7–4.2% | 4.6% |
| 4K60 私有内存 | ~413MB | ~449–484MB | ~449MB |

> 以上为早期组合数据；性能档 8.6% 与均衡档 8.5% 的差异在测量噪声内。2026-12-10 的滤镜 PK 与切换丢帧仅作历史记录；`spline36` 已回退（见 3.2）。测试素材/窗口不同，绝对值不可直接对比。

### 5.2 `cscale` 扫描（4K60 SDR 视频 → 1080p 屏）

| cscale | GPU | 结论 |
|---|---|---|
| bilinear | 8.6% | 便宜档 |
| bicubic | 8.5% | 便宜档 |
| spline36 | 8.4% | 便宜档；HDR 下 +2.2pp |
| ewa_lanczos | 14.0% | 昂贵档 |
| ewa_lanczossharp | 14.0% | 昂贵档 |

### 5.3 `dscale` / `deband`（4K60 SDR）

| 参数 | GPU | 相对基准 |
|---|---|---|
| 基准（dscale=hermite，deband=no） | 8.6% | — |
| `deband=yes` | 20.2% | +11.6pp |
| `dscale=spline36` | 19.0% | +10.4pp |
| `dscale=ewa_lanczos` | 14.2% | +5.6pp |
| `dscale=bilinear` | 8.7% | 0（不推荐） |

> 因此 `dscale`、`deband` 不作为三档参数，后续如需只做高级开关。

### 5.4 HDR

| 场景 | GPU | 私有内存 |
|---|---|---|
| SDR 4K60 | 8.5% | ~484MB |
| HDR 4K60，peak auto | 14.5% | ~1.17GB |
| HDR 4K60，peak no | 9.7% | ~1.15GB |
| HDR 1080p，peak auto | 5.3% | ~425MB |
| HDR 1080p，peak no | 3.1% | ~411MB |
| HDR 4K，8bit（peak auto / no） | 14.1% / 11.7% | ~500MB |
| HDR 4K，10bit/P010（peak auto / no） | 14.5% / 9.7% | ~1.15GB |

结论：

- HDR 10bit 内存约为 SDR 的 2–2.4 倍，主因是 P010/10bit 解码 surface，不是 5 帧队列；
- 队列在 4K P010 下只增加约 14MB；
- 1080p 10bit 内存约 420MB，随分辨率下降明显。

### 5.5 队列对比

| 队列 | GPU | 内存 | 备注 |
|---|---|---|---|
| 关闭 | 8.4% | ~449MB | 基准 |
| 5 帧 | 8.5% | ~465–484MB | 默认；GPU 基本不变 |
| 深层（samples=50/secs=2） | 33% | +150–240MB | `d3d11va-copy`，禁止 |

***

## 6. 诊断

### 6.1 默认异常诊断

- 默认 `MIRRORSTAR_VIDEO_DIAG` 未设置 → **Anomaly** 模式；
- 正常播放不写日志；
- 首帧后 2s 作为基线，吸收切换瞬间丢帧；
- 发现解码/VO 丢帧、软解、低渲染帧率、播放中 EOF 时，输出一次：
  - `event=diagnostic_context`：OS/build、CPU/逻辑核、RAM、GPU、显示器分辨率/DPI、文件名、视频编码/分辨率/帧率/码率、参数；
  - `event=anomaly`：异常类型、丢帧增量、cadence、hwdec、hint；
- HDR 诊断字段（异常上下文与全量快照均携带）：
  - 视频侧元数据（取自 `video-params`）：`gamma`、`primaries`、`pixelformat`、`sig_peak`；
  - 当前生效参数：`hdr-compute-peak`、`tone-mapping`、`target-colorspace-hint`；
  - 应用侧开关：`hdr_passthrough`（HDR 直通实验开关状态）；
  - 正常播放不因这些字段写日志（仅在异常上下文或 `MIRRORSTAR_VIDEO_DIAG=1` 快照时输出）。
- `MIRRORSTAR_VIDEO_DIAG=0`：关闭诊断线程；
- `MIRRORSTAR_VIDEO_DIAG=1`：全量快照模式；
- 轻量状态查询 `diagnostic_playback_status` 额外返回 `scale`、`cscale`、`hdr-compute-peak`、`video-params/gamma`、`target-colorspace-hint`，用于确认缩放器实际取值、HDR peak 三档映射与直通参数的实际取值。

### 6.2 切换丢帧探针

- 记录 mpv 启动基线、首帧、首帧后 2s 三组计数；
- 输出 `event=switch_drop_probe`，分类 `transient` / `sustained` / `none`；
- 实例：4K60→4K24 切换，三阶段计数全 0，`stable_after_ms≈2031`，分类 `none`。

### 6.3 队列 copy 降级

- 硬件解码退化为 `d3d11va-copy` 时，队列会触发额外拷贝，GPU 从 8.6% 升到约 33%；
- 检查已独立化：每次视频加载后一次性查询 `hwdec-current`，含 `-copy` 时自动 `vd-queue-enable=no` 并告警一次；
- 不依赖 `MIRRORSTAR_VIDEO_DIAG`，`MIRRORSTAR_VIDEO_DIAG=0` 时同样生效；不新增常驻轮询线程。

### 6.4 帧率/刷新率不匹配（已决策不处理）

- 60fps@165Hz 比值为 2.75，不整除，理论上可能出现节奏抖动；
- 用户已决策暂不处理：不做提示、不改播放速度、不插帧；
- 仅在异常日志中保留 `cadence=non_integer` 字段，便于后续排查；
- 原因：壁纸场景主观收益低，改速度影响观感，插帧增加 GPU 与复杂度；
- 后续仅在用户反馈时重新评估。

***

## 7. HDR 策略

### 7.1 已确认（已实现）

- 性能/均衡：`hdr-compute-peak=no`；
- 画质：`hdr-compute-peak=auto`；
- `tone-mapping=auto`，不换 `clip`；
- 仅影响 HDR 内容 + SDR 输出；SDR 视频不受影响。

三档映射已在启动参数与运行时切档中落地；`tone-mapping=auto` 不变。

### 7.2 HDR 屏直通（实验开关，默认关闭）

- 设置面板提供「HDR 直通（实验）」开关，**默认关闭**；
- 开启时视频启动参数追加：
  - `--target-colorspace-hint=yes`
  - `--target-colorspace-hint-mode=source`
  - `--hdr-compute-peak=no`（直通不做逐帧峰值，覆盖三档值）
- 保持 `--vo=gpu`、`--d3d11-flip=no` 不变，不为了 HDR 改动嵌入稳定性；`--tone-mapping` 仍为 mpv 默认 `auto`，不换 `clip`；
- 本轮为手动直通：不自动检测 HDR 显示器 / Windows HDR，由用户自行确认自身环境；环境不支持时可能发灰/偏色/黑屏；
- 开关变化立即重建正在播放的视频（终止 → 重新 play/嵌入/loadfile）；Paused/Terminated 的渲染器只更新标志，下次播放生效；
- 未验证：WorkerW 子窗口的 HDR 输出，需 HDR 显示器真机视觉验证。

### 7.3 内存

- 4K 10bit/P010 私有内存约 1.15GB；
- 5 帧队列仅约 14MB，不是主因；
- 本轮保持 5 帧；低配代理/1080p 代理是后续治本方向。

***

## 8. 实施状态

| 项目 | 状态 |
|---|---|
| 0.5s 缓存 + 0.5s 预读 + 关闭后退缓存 | 已实现 |
| 5 帧 / 0.2s / 192MB 队列 | 已实现 |
| 三档 `scale/cscale`（性能/均衡 bicubic，画质 ewa；SDR spline36 已回退） | 已实现（2026-12-11 回退） |
| 内容感知探测链路（SDR/HDR 切换缩放器） | 已删除（`scale/cscale` 由画质档单一来源决定，见 3.1） |
| SDR spline36 循环点黑屏回归 | 已定位并回退（2026-12-11，见 3.2） |
| 循环点提前 seek（方案 1，q5） | 已实现（2026-12-11，见 3.3） |
| 三档 `hdr-compute-peak` 映射 | 已实现 |
| 默认异常诊断 + 上下文 | 已实现 |
| OS 版本修复 | 已实现 |
| 切换丢帧探针 | 已实现 |
| 帧率/刷新率不匹配处理 | 已决策不处理（仅诊断字段） |
| 队列 copy 降级（独立于诊断开关的一次性检查） | 已实现 |
| 预览 mpv 画质播放器参数 | 已实现 |
| HDR 诊断字段（gamma/primaries/pixelformat/sig_peak/peak/tone-mapping/直通提示） | 已实现 |
| HDR 直通实验开关（手动，默认关闭） | 已实现（视觉验证待真机） |
| HDR 显示器/Windows HDR 自动检测 | 待实现 |
| WorkerW HDR 真机视觉验证 | 待验证 |
| 阶段性回归（2026-12-10） | 已完成（见第 13 节） |
| 文档（本文） | 已完成（v1.10） |

### 8.1 未落地清单（待实现/待验证）

- HDR 显示器/Windows HDR 自动检测（含条件回退）；
- WorkerW HDR 真机视觉验证（需 HDR 显示器）；
- 三档 UI 的后续分化（性能档目前=均衡档，待低分辨率代理/转码落地后再定义差异）；
- 轮切状态自适应循环策略（方案 2 连续流，未落地，见第 16 节）；
- 真实 4K 屏 `scale` 调优；
- 低配代理/转码（1080p/1440p）；
- 多屏 AllSame/Span 共享解码；
- `VideoConfig.hwdec` 接通与软解线程自适应；
- `dscale` / `deband` / 插帧高级开关；
- 8K/HDR 队列 sizing；
- GPU 驱动/显存、逐屏刷新率/HDR 诊断补齐。

### 8.2 已决策不做

- 画质扩展为 4/5 档；
- 帧率/刷新率节奏修正（仅保留诊断字段，不改播放速度、不插帧）；
- 实时 GPU 负载采集；
- 为 HDR 直通改 `gpu-next`/flip-model（本轮不做）。

***

## 9. 未解决与后续

1. HDR 直通：HDR 显示器/Windows HDR 自动检测与 WorkerW 子窗口真机视觉验证；
2. 真实 4K 屏上的 `scale` 档位与 GPU 成本；
3. 低配代理/转码（1080p/1440p）；
4. 多屏 AllSame/Span 重复解码（共享解码）；
5. `VideoConfig.hwdec` 接通、软解线程自适应；
6. `dscale` / `deband` / 插帧高级开关；
7. 8K/HDR 队列 sizing；
8. GPU 驱动/显存、逐屏刷新率/HDR 诊断补齐；
9. 三档 UI 的后续分化：性能档当前=均衡档，待代理/转码落地后再定义；
10. 循环点 62–66ms 固有窗口的后续处理（最后一帧保持/无 seek 连续流，另行评估）。

> HDR peak 三档映射、HDR 诊断字段与队列 copy 独立化均已落地，不在未解决清单。

***

## 10. 测试口径

- 环境：Windows 10 Pro 22H2 19045.6466，RTX 5060，1080p165Hz；
- 视频：4K60 H.264（约 41Mbps）、4K24 H.264、1080p60 H.264；
- HDR：4K60 HEVC Main10 / P010，BT.2020 + PQ；部分为 SDR 内容加 HDR10 元数据的合成片段；
- 内容感知/滤镜 PK（2026-12-10）：4K60 约 13Mbps（由 4K24 素材转 60fps）与 720p60 升采样到 1080p；仅用于滤镜相对成本与切换丢帧，不与 41Mbps 基线绝对值直接对比；
- 指标：按 mpv PID 的 GPU Engine 利用率、WS/私有内存、CPU、`estimated-vf-fps`、`frame-drop-count`、`decoder-frame-drop-count`、`hwdec-current`；
- 说明：
  - 独立 mpv 与嵌入应用存在 DWM/窗口差异；
  - 4K 输出窗口会被 Windows 钳制到显示器工作区，本机无法真实模拟 4K 屏；
  - 私有内存不等于显存；
  - HDR 合成片段可测成本，但不能替代真实 HDR 内容的观感验证。

***

## 11. 参数速查

### 三档差异

| 档位 | scale | cscale | hdr-compute-peak |
|---|---|---|---|
| 性能 | `bicubic` | `bicubic` | no |
| 均衡（默认） | 同性能 | 同性能 | no |
| 画质 | `ewa_lanczossharp` | `ewa_lanczossharp` | auto |

> 内容感知探测链路已删除，缩放滤镜只由画质档决定；性能/均衡固定 `bicubic`，画质固定 `ewa`。`spline36` 因 `cscale` 循环点黑屏已回退（见 3.2）；`--scale` 仅在 4K 屏升采样时生效。

### 代码显式传参（与 video.rs 一致）

```text
--cache=yes
--cache-secs=0.5
--demuxer-readahead-secs=0.5
--demuxer-max-back-bytes=0
--vd-queue-enable=yes
--vd-queue-max-samples=5
--vd-queue-max-secs=0.2
--vd-queue-max-bytes=201326592
--ad-queue-max-bytes=4194304
--hwdec=auto
--vo=gpu
--vd-lavc-threads=4
--d3d11-flip=no
--panscan=1.0（仅 Fill；Fit=0.0；Stretch 用 --keepaspect=no）
--scale/--cscale（性能/均衡 bicubic，画质 ewa）
--hdr-compute-peak（性能/均衡 no，画质 auto）
```

> HDR 直通（实验开关，默认关闭）：仅开关开启时追加 `--target-colorspace-hint=yes`、`--target-colorspace-hint-mode=source`；直通时 `--hdr-compute-peak` 强制 `no`（覆盖三档映射）。

**mpv 默认值（代码未显式传参）：**

- `--video-sync=audio`
- `--tone-mapping=auto`
- `--dscale=hermite`
- `--deband=no`
- `--gamut-mapping=clip`
- `--dither=fruit`
- `--correct-downscaling` / `--linear-downscaling` 默认开启

**待实现：**

- 详见第 8.1 节未落地清单（`--hdr-compute-peak` 三档映射已实现，不在此列）。

> 禁止：`--vd-queue-max-samples` 过大（如 50）或 `--vd-queue-max-secs=2`；深层队列本身不会切换 hwdec 模式，但在已是 `d3d11va-copy` 时会放大额外拷贝，GPU 约 33%。

***

## 12. 预览 mpv 参数（画质播放器）

预览（UI 进程自启的独立 mpv，见 `crates/mirrorstar-ui/src/preview/video.rs`）定位是**播放器**，不是缩略预览：画质优先、尽量不卡顿，资源可以比壁纸侧宽松。参数固定为画质档，不随 SDR/HDR 内容或壁纸档位切换。

### 12.1 参数表

| 类别 | 参数 | 值 | 说明 |
|---|---|---|---|
| 画质档 | `--scale` / `--cscale` | `ewa_lanczossharp` | 固定 EWA，不因 SDR/HDR 切换 |
| 画质档 | `--dscale` | `hermite` | 4K→1080p 缩小走它；不做 EWA 缩小 |
| 画质档 | `--hdr-compute-peak` | `auto` | 固定自动峰值 |
| 画质档 | `--tone-mapping` | 默认 `auto` | 代码不传，不换 `clip` |
| 缓存 | `--cache` | `yes` | 开启解复用缓存 |
| 缓存 | `--cache-secs` | `10` | 10 秒时间缓存 |
| 缓存 | `--demuxer-readahead-secs` | `2` | 2 秒前向预读 |
| 缓存 | `--demuxer-max-back-bytes` | `104857600` | 100MiB 后退缓冲（便于回拖） |
| 缓存 | `--demuxer-max-bytes` | `268435456` | 256MiB 解复用上限（上限非预分配） |
| 队列 | `--vd-queue-enable` | `yes` | 开启小解码队列 |
| 队列 | `--vd-queue-max-samples` | `3` | 3 帧 |
| 队列 | `--vd-queue-max-secs` | `0.2` | 0.2 秒 |
| 队列 | `--vd-queue-max-bytes` | `134217728` | 128MiB 上限 |
| 线程 | `--vd-lavc-threads` | `0` | 软解线程自动；硬解不参与 |
| 解码 | `--hwdec` | `auto` | 与壁纸侧一致 |
| 输出 | `--vo` | `gpu` | GPU 渲染 |

### 12.2 不抄壁纸的部分

- `--d3d11-flip`：预览保持 mpv 默认 `yes`，不传壁纸侧的 `no`（预览嵌入自定义子窗口，不涉及 WorkerW）；
- 不传 `--panscan`：画面由宿主子窗口铺满，不需要几何铺排；
- 不做 HDR 直通：不传 `--target-colorspace-hint*`；
- 不写 mpv 日志文件；
- 音频保持播放器行为，仅按 `volume` / `muted` 传初始音量与静音。

### 12.3 copy 降级保护

- IPC 连接成功后做一次 `hwdec-current` 检查（≤1s 短轮询、约 100ms 间隔，拿到非空值即判定）；
- 取值含 `-copy`（如 `d3d11va-copy`）时通过 IPC `set_property("vd-queue-enable", "no")` 关闭队列，并记录一次警告；
- 正常 `d3d11va` / `no` 等不改队列、不写日志；
- 不新增常驻线程，检查完立即回到控制循环。

### 12.4 资源估算

- 3 帧 4K 10bit（P010）约 75MB（单帧约 24.9MB），`vd-queue-max-bytes=128MB` 留有余量且是上限非预分配；
- 缓存按 `cache-secs=10` 与 `demuxer-max-bytes=256MB` 有界，`demuxer-max-back-bytes=100MB` 限制后退缓冲；
- 相对壁纸侧的 0.5s 缓存 / 5 帧队列，预览内存占用更高，这是"播放器"定位的取舍。

### 12.5 能力边界

预览与壁纸各自启动独立 mpv，同一视频在两侧同时播放就是两次解码；上述参数只能降低预览自身的渲染（缩放算法）与缓存/队列成本，无法消除二次解码。预览侧未做真实 GPU/性能实测。

***

## 13. 阶段性验证（2026-12-10）

> 本轮为阶段性回归，验证范围为代码/参数/文档一致性与运行时冒烟；真机 HDR 视觉、真实 WorkerW 嵌入态与 copy 分支仍受限，见 13.4 与 8.1。

### 13.1 自动化回归

| 检查项 | 命令 | 结果 |
|---|---|---|
| 格式 | `cargo fmt --all -- --check` | 通过 |
| 核心测试 | `cargo test -p mirrorstar-core` | 804 passed / 0 failed / 31 ignored |
| UI 测试 | `cargo test -p mirrorstar-ui` | 195 passed / 0 failed |
| 核心静态检查 | `cargo clippy -p mirrorstar-core --all-targets -- -D warnings` | 通过 |
| UI 类型检查 | `cargo check -p mirrorstar-ui --all-targets` | 通过 |

说明：`mirrorstar-core` 中另有 1 个预存 flaky 测试 `mpv_backend_cleans_temp_dir_on_failure`，单独运行并终止测试挂起的 mpv 子进程后 1 passed；判定为环境性 flaky，不是本次优化回归失败。

### 13.2 视频运行时冒烟

临时 1920x1080@60fps 6s 素材；SDR=H.264 bt709，HDR=HEVC Main10 bt2020/smpte2084。结果：

| 场景 | 期望 | 实际 | 结果 |
|---|---|---|---|
| SDR + 均衡 | scale/cscale=bicubic，gamma=srgb，peak=no | bicubic/bicubic，srgb，no | PASS（2026-12-11 回归后） |
| HDR + 均衡 | bicubic/bicubic，gamma=pq，peak=no | bicubic/bicubic，pq，no | PASS |
| SDR + 画质 | ewa_lanczossharp，peak=auto | ewa/ewa，auto | PASS |
| HDR + 均衡 + 直通 | target-colorspace-hint=yes/source，peak=no | yes/source，no | PASS |

说明：

- 4 场景 `decoder-frame-drop-count=0`，state=Playing，terminate 正常，无崩溃。
- 隐藏宿主窗口下 VO 侧 `frame-drop-count` 稳定后仍约 4–8/s 增长；对照可见窗口预览为 0，判断为隐藏/离屏测试宿主的环境因素，不代表真实 WorkerW 嵌入态；真实 WorkerW 视觉回归仍待做。

### 13.3 预览运行时冒烟

按预览 `build_mpv_args` 同参启动随包 mpv（独立窗口，非真实 UI `--wid` 宿主），实测：

| 参数 | 实际 |
|---|---|
| scale/cscale/dscale | ewa_lanczossharp / ewa_lanczossharp / hermite |
| hdr-compute-peak / tone-mapping | auto / auto |
| cache-secs | 10 |
| demuxer-max-back-bytes / max-bytes | 104857600 / 268435456 |
| vd-queue-enable / max-samples / max-bytes | true / 3 / 134217728 |
| vd-lavc-threads | 0 |
| d3d11-flip | true |

`hwdec-current=d3d11va`，1920x1080，gamma=srgb，3s 内 frame-drop 0→0；stderr/stdout 为空，无参数解析错误，IPC quit 后正常退出。

### 13.4 已知限制

- 无 HDR 显示器：HDR 直通只验证了参数/属性，未做真实视觉验收。
- `d3d11va-copy` 分支只有单测覆盖；本机实际为 `d3d11va`，未真实复现 copy。
- 视频冒烟使用隐藏宿主，VO 丢帧不代表真实 WorkerW 嵌入态；真实壁纸视觉/丢帧仍需真机回归。
- 预览冒烟是独立 mpv，不是真实 UI `--wid` 宿主路径。
- 本轮未重新跑 GPU/内存 benchmark，性能数字引用此前实测。
- 缩略图 flaky 测试为预存环境问题，已单独处理并记录。

### 13.5 结论

近期优化（缓存/队列、HDR peak 三档、HDR 直通实验开关、HDR 诊断字段、队列 copy 独立化、预览画质播放器参数）代码、测试、文档一致。**2026-12-11 补充**：SDR `cscale=spline36` 循环点黑屏已定位并回退为 `bicubic`；性能档=均衡档，三档 UI 保留给后续代理/转码。循环点 62–66ms 固有窗口仍属单实例 mpv 限制，另行评估。

***

## 14. 0.1.9 vs 0.1.8 性能对比（历史基线 + 0.1.9 实测）

> 本节全部为 2026-12-10 的实测与文档基线整理：0.1.8 不重新构建，只引用历史数据；0.1.9 为回退前 Release 安装版。历史 0.1.8 为 Debug 构建，且素材/窗口/日期不同，**不能当作严格同条件 A/B**，只看方向与量级。
>
> **2026-12-11 注**：本节中 `spline36` 的数值均为回退前历史数据；当前性能/均衡档使用 `bicubic`，与 `spline36` 的 GPU 差异在测量噪声内（见 15）。

### 14.1 基线来源与口径

| 来源 | 数据 | 日期 / 条件 |
|---|---|---|
| 文档 09 §16「2026-12-09 实机矩阵」 | 4K60 H.264 41Mbps：GPU 16–18%，mpv 工作集/私有 189/413MB，丢帧 0/0/0；4K24：169/398MB、6–16%；1080p60：124/187MB、约 4% | 2026-12-09，Windows 10 22H2 / RTX 5060 / 1080p165Hz / **Debug 0.1.8** / d3d11va，应用内 mpv（WorkerW 嵌入） |
| 本篇 §5.1「三档 / 历史对比」 | 4K60 SDR：优化前 16.1–18%，均衡档 8.5–10%，画质档 14.0%；4K60 私有内存 413 → 449–484MB | 优化过程记录（0.1.9 参数落地前后），未标注构建类型；其中「优化前」列为旧组合实测 |
| 本篇 §5.4「HDR」 | 4K60 HDR：peak auto 14.5%，peak no 9.7%，私有约 1.15–1.17GB | 同上；SDR 屏 + 合成/真实 HDR10 片段 |
| 本篇 §5.5 / §1「队列、缓存」 | 队列关闭 449MB → 5 帧 465–484MB（GPU 8.4→8.5%）；0.5s 缓存工作集约 +19MB | 同上 |

口径提示：

- 0.1.8 唯一带日期、构建类型（Debug）和完整丢帧/内存的实机数据是文档 09 §16；本篇 §5.1/§5.4 的「优化前」来自优化过程，不等于 0.1.8 安装包。
- 历史 4K60 素材为 H.264 ~41Mbps；本次受控 SDR 素材正是该壁纸文件（42Mbps），可比性最好。
- 历史 GPU 均为「按 mpv PID 的 GPU Engine 利用率」，与本次口径一致；历史未记录 CPU。

### 14.2 测试方法

- 环境：Windows 10 22H2 19045 / RTX 5060 / 1080p165Hz / i3-12100F（8 逻辑核）；0.1.9 Release 安装版 + 随包 `mpv\mpv.exe`。
- 实机：先测当前运行中的 0.1.9（4K 视频壁纸），再停应用做受控测试。通过 mpv IPC 读取 `video-params/gamma`、`scale`、`cscale`、`hdr-compute-peak`、`hwdec-current`、`frame-drop-count`、`decoder-frame-drop-count`；预热 5s 后稳态采样 30s。
- 受控：先 `Stop-Process` 主应用与 mpv 并确认无残留；用随包 mpv 独立窗口（**可见**，工作区钳制到 1792x1008）跑三场景；公共参数与壁纸侧一致（`hwdec=auto`、`vo=gpu`、`d3d11-flip=no`、0.5s 缓存、5 帧/0.2s/192MB 队列、`vd-lavc-threads=4`、`loop-file` 等），仅替换素材与 `scale/cscale/hdr-compute-peak`；每场景预热 5s、稳态 30s，场景前后各读一次丢帧。
- 素材：
  - SDR：壁纸库中的 4K60 H.264 bt709 42Mbps 原文件（9.68s，即历史 4K60 41Mbps 同一素材族）；
  - HDR：同一素材经 `hevc_nvenc` 转码为 HEVC Main10 P010 41.8Mbps，`bt2020/smpte2084`（`hevc_metadata` 写入 VUI），属「SDR 内容 + HDR10 标记」的合成片段，只用于测成本，不代表真实 HDR 观感。
- 指标：`\GPU Engine(*)\Utilization Percentage` 按 mpv PID 汇总（总/`engtype_3d`/`engtype_videodecode`）；CPU = 进程 CPU 时间差 ÷ 采样时长 ÷ 逻辑核数；内存取工作集（WS）与私有提交；丢帧取 mpv 计数。

### 14.3 实机 0.1.9（当前壁纸）

| 项目 | 实测 |
|---|---|
| 壁纸 | `8c074d4b…` 4K24 SDR H.264（3840x2160，~31Mbps，24fps） |
| 进程 | 主进程 + mpv（UI 进程未运行，主窗口未打开，故无 UI 数据） |
| IPC 属性 | `gamma=srgb`、`primaries=bt.709`、`pixelformat=d3d11`、`hwdec-current=d3d11va`、`scale=spline36`、`cscale=spline36`、`hdr-compute-peak=no`、`demuxer-cache-duration=0.5s` |
| GPU 总 / 3D / VideoDecode | 4.67% / 0.97% / 3.70%（30 个 1s 采样均值，峰值 6.55%） |
| CPU | mpv 0.28%（8 逻辑核归一），主进程约 0% |
| 内存 | mpv WS 170.9MB / 私有 428.5MB；主进程 26.4 / 7.7MB |
| 丢帧 | frame 0 / decoder 0 |

说明：启动参数为 `bicubic`；该 0.1.9 实测发生于回退前，播放后内容感知探测到 SDR 切到 `spline36`；当前版本 SDR 保持 `bicubic`。峰值约 6.55% 出现在循环点附近。

### 14.4 受控三场景（0.1.9 实测，4K60）

窗口可见（1792x1008），全部 60fps、`d3d11va`、丢帧 0/0：

| 场景 | scale / cscale / peak | gamma | GPU 总 | 3D | VideoDecode | CPU | WS | 私有 | 丢帧 |
|---|---|---|---|---|---|---|---|---|---|
| 4K60 SDR 均衡 | spline36 / spline36 / no | srgb | **8.57%** | 0.85% | 7.71% | 2.24% | 221.1MB | 462.8MB | 0 / 0 |
| 4K60 HDR 均衡 | bicubic / bicubic / no | pq（bt.2020） | **10.94%** | 0.98% | 9.94% | 2.15% | 303.6MB | 1194.6MB | 0 / 0 |
| 4K60 SDR 画质 | ewa_lanczossharp / ewa_lanczossharp / auto | srgb | **14.31%** | 6.75% | 7.55% | 2.27% | 234.0MB | 445.2MB | 0 / 0 |

### 14.5 0.1.8 历史 → 0.1.9 实测

| 指标 | 0.1.8 历史 | 0.1.9 实测 | 绝对变化 | 百分比 | 备注 |
|---|---|---|---|---|---|
| 4K60 SDR 均衡 GPU | 16–18% | 8.57% | −7.4～−9.4pp | 约 −47%～−52% | 同素材族 41/42Mbps，可比性最好 |
| 4K60 SDR 画质 GPU | 14.0% | 14.31% | +0.3pp | +2.2% | 测量噪声内，基本持平 |
| 4K60 HDR 均衡 GPU | 14.5%（0.1.8 默认 peak auto 口径） | 10.94% | −3.6pp | −24.6% | 同时含「peak auto→no」参数变化，非纯实现优化 |
| 4K60 SDR 私有 / WS | 413 / 189MB | 462.8 / 221.1MB | +49.8 / +32.1MB | +12.1% / +17.0% | 缓存 + 队列的内存代价 |
| 4K60 HDR 私有 | ~1.15GB（peak no，auto 约 1.17GB） | 1194.6MB | 约 0～+45MB | ≤+4% | P010 解码表面主导，非队列 |
| 4K24 GPU（实机） | 6–16% | 4.67% | 区间过宽 | 仅参考 | 素材/窗口不同 |
| 4K24 私有 / WS（实机） | 398 / 169MB | 428.5 / 170.9MB | +30.5 / +1.9MB | +7.7% / +1.1% | 与缓存/队列增量吻合 |
| CPU | 无记录 | mpv 0.28%（实机）/ 2.2–2.3%（独立 mpv） | — | — | 历史无 CPU 基线，不可严格对比 |
| 丢帧（frame/decoder/vo） | 0 / 0 / 0 | 0 / 0 / 0 | — | — | 仅可见窗口有效，隐藏宿主会引入 VO 丢帧 |

### 14.6 结论

- **GPU（SDR 均衡）**：4K60 从 16–18% 降到 8.57%，约降 8.4pp / 约 50%。收益来自 `cscale` 从 EWA 档退到 cheap 档（当时为 `spline36`，2026-12-11 回退后为 `bicubic`；两者差异在噪声内）：3D 引擎只剩 0.85%，VideoDecode 7.71% 是硬解固定成本，降不动。
- **GPU（HDR 均衡）**：10.94%，相对历史默认 `peak auto` 的 14.5% 降 3.6pp（−25%）。但相对同代「peak no」的 9.7% 反而高 1.2pp，差异来自素材（合成 HDR10 标记、HEVC 10bit 解码更贵）与窗口口径，只能作方向参考。
- **GPU（画质档）**：14.31% 对 14.0%，持平（+0.3pp）；3D 回升到 6.75%，说明画质档仍保留 EWA，没有被「优化」牺牲。
- **内存代价**：4K60 SDR 私有 413→462.8MB、WS 189→221.1MB（+50/+32MB）。方向与「0.5s 缓存 +19MB、5 帧队列 +14MB」一致，剩余差额来自独立 mpv、循环节奏与素材口径；HDR 10bit 私有约 1.19GB，与历史 1.15GB 基本一致，主因是 P010 解码面，不是队列。
- **CPU / 丢帧**：0.1.8 未记录 CPU，CPU 不可严格对比；0.1.9 CPU 很低（独立 mpv 2.2–2.3%，实机 0.28%）。丢帧三场景与实机均 0/0/0，但只在可见窗口下成立。
- 未测预览 mpv 与 4K 屏升采样；未做 HDR 视觉验收。

### 14.7 已知限制

- 0.1.8 是 Debug 安装版（文档 09），0.1.9 是 Release 安装版 + 独立 mpv，不是同构建、同宿主 A/B。
- 历史数字来自不同日期/素材/窗口；§5.1/§5.4 的「优化前/当前」是优化过程数据，只有文档 09 的 4K60 41Mbps 与本次素材同族。
- 按约定不构建、不运行 0.1.8；也未做完整应用 A/B。
- HDR 素材是「SDR 内容 + PQ/BT.2020 标记」的合成片段，只测成本；未做 HDR 视觉验收。
- 受控测量用独立 mpv + 可见窗口（1792x1008），与 WorkerW 嵌入在 DWM/窗口层面有差异；隐藏宿主会引入 VO 丢帧，本次未使用。
- 循环/素材长度影响 GPU 峰值与内存：6s 循环 10.05%/633MB、60s 单次 8.55%/500MB、9.68s 真实壁纸节奏 8.57%/462.8MB；表中采用 9.68s 节奏。
- 实机 UI 进程未运行，未含 UI 内存/CPU；未测预览 mpv。
- GPU 为 GPU Engine 计数器按 PID 汇总，不是 PresentMon/GPU-Z，不含显存占用。
- 测试期间临时停止并重新拉起 0.1.9，未修改 `config.toml` / `wallpapers.toml`。

***

## 15. 2026-12-11 循环点黑屏回归与 spline36 回退

> 本节记录 4K60 视频壁纸在桌面 WorkerW 下循环点黑屏的定位与修复；第 14 节的 0.1.9 实测为回退前历史数据，`spline36` 数值不再代表当前行为。

### 15.1 现象与复现条件

- 4K60 / 7.3Mbps H.264 视频，桌面 WorkerW 壁纸，每次循环点黑屏 1–2 帧；
- 小窗口/隐藏宿主 `--wid` 测试不复现，必须真实桌面显示；
- 循环日志窗口约 62–66ms（EOF 保持 48–51ms + seek 13–16ms），黑屏与窗口长度无关。

### 15.2 桌面参数矩阵

| 组 | cache | vd-queue | scale/cscale | 黑屏 |
|---|---|---|---|---|
| A | yes/0.5 | 5 | spline36 / spline36 | 黑 |
| B | no/0 | 关 | ewa / ewa | 不黑 |
| C | yes/0.5 | 关 | spline36 / spline36 | 黑 |
| D | no/0 | 5 | spline36 / spline36 | 黑 |
| E | yes/0.5 | 5 | ewa / ewa | 不黑 |
| F | yes/0.5 | 5 | bicubic / bicubic | 不黑 |
| G | yes/0.5 | 5 | bicubic / spline36 | 黑 |
| H | yes/0.5 | 5 | spline36 / bicubic | 不黑 |

### 15.3 结论与修复

- 唯一相关因子是 `cscale=spline36`（色度缩放）；cache/queue 任意组合均不影响；
- 回退：性能/均衡 SDR 目标由 `spline36` 改回 `bicubic`；画质档 `ewa_lanczossharp` 不变；
- 设计：保留三档 UI；性能档=均衡档，当前仅为后续低分辨率代理/转码预留；
- 代价：`spline36` 与 `bicubic` GPU 差异在测量噪声内（约 8.4% vs 8.5%），无可见性能损失；
- 回归验证：同一 4K60 壁纸桌面循环不再黑屏；三组视频（4K24/4K60 7.3Mbps/4K60 41Mbps）循环窗口不劣化。

***

## 16. 未来版本设计：轮切状态自适应循环策略（方案 2 未落地）

> **状态**：设计记录，2026-12-11。当前版本仍使用方案 1（`loop_preseek.lua` + q5）；方案 2 不实现、不默认启用。本节保留设计取舍，供后续版本评估，避免以后重新讨论时丢失上下文。

### 16.1 设计想法

- **轮切关闭**：用户会长时间看同一个壁纸，内部每约 10 秒一次的循环是主要卡顿源，优先方案 2 连续流，做到内部真正零间隙。
- **轮切开启**：壁纸本来就会换，轮切边界已经是一次播放器重启；优先方案 1 提前 seek，低成本、无额外生产者生命周期。
- **默认 auto**：轮切关闭 → 方案 2；轮切开启 → 方案 1。
- **高级覆盖**：允许用户强制“始终无缝（方案 2）”或“始终低开销（方案 1）”。
- **自动回退**：方案 2 的生产者异常、管道阻塞、HDR/多屏不支持时，自动回退方案 1，避免桌面冻结。
- **生效时机**：循环模式在壁纸启动时决定；切换轮切开关后，下一次换壁纸生效，不立即重启当前壁纸。
- **终态可能性**：如果方案 2 原型稳定，未来可统一使用方案 2；轮切只负责换源，不再切换循环策略。

### 16.2 方案 2 的机制

用一个本地生产者把视频重复成一条**时间戳持续增长**的流，mpv 把它当成一条很长的视频播放：

```text
ffmpeg -re -stream_loop -1 -i input.mp4 -c copy -f mpegts <本地管道/HTTP>
```

- 第 1 遍 PTS `0..T`，第 2 遍 `T..2T`，第 3 遍 `2T..3T`……；
- mpv 不看到 EOF，因此不 seek、不重建解码器；
- 仍然只有一个解码器，不违反“禁止双实例”；
- 多一个 FFmpeg 流复制进程（不转码，CPU 很低）和管道/本地 HTTP 生命周期；
- 流不可 seek，但壁纸不需要 seek。

### 16.3 方案 2 的取舍

| 维度 | 方案 1（当前） | 方案 2（未来） |
|---|---|---|
| 内部循环 | 60fps 实际切约 67ms；24fps 约 83ms | **真正零间隙** |
| 内容完整性 | 每次循环丢最后 67–83ms | 不丢帧 |
| 解码器 | 单解码器 | 单解码器（不双实例） |
| 额外进程 | 无 | 1 个 FFmpeg 流复制进程 + 管道/HTTP |
| 复杂度 | 低（已落地） | 高（生产者/看门狗/回退） |
| 暂停/全屏 | 现成 mpv 暂停/恢复 | 需要生产者背压或暂停/重启 |
| 轮切 | 无影响 | 每次轮切需重启生产者；轮切边界仍是播放器重启 |
| 速度/音量 | 现成 mpv 能力 | 倍速对实时流不友好；音量仍由 mpv 控制 |
| HDR/多屏/音频 | 现成文件路径 | TS 是否保留 HDR 元数据、多屏多生产者、音频时基都需验证 |
| 内容接缝 | 仍有首尾帧内容接缝 | 去除播放器间隙，但**不消除内容接缝**；首尾不匹配仍可见 |

详细风险：

1. **时间戳连续性**：`-stream_loop -1 -c copy -f mpegts` 重复时 PTS 是否真正连续；如果重置，mpv 仍会看到断点。必要时需要 `-fflags +genpts` 或自定义 remux。
2. **生产者生命周期**：FFmpeg 退出、阻塞、管道破裂都会让壁纸冻结；需要看门狗、超时和自动回退方案 1。
3. **暂停/全屏恢复**：`-re` 生产者按实时速度写入；mpv 暂停时管道背压，生产者阻塞。长时间暂停后恢复是否连续、缓冲区是否增长，需要实测。
4. **启动/轮切耗时**：生产者首帧 + mpv loadfile + 宿主嵌入；轮切时还要停旧生产者/起新生产者，可能比方案 1 的原子切换更慢。
5. **HDR/音频/多屏/倍速**：TS 流是否保留 HDR10 元数据；WASAPI 音量、倍速、AllSame/Span 多显示器/多生产者是否正常，都需要逐项验证。
6. **资源**：FFmpeg 流复制 CPU 低但非零；管道/本地 HTTP I/O、mpv 的 live 缓存策略与文件模式不同，内存/延迟要重新定参。
7. **内容接缝**：方案 2 只消除“播放器 EOF/seek”间隙；如果视频首尾帧内容不匹配，仍然会看到内容跳变，需要内容侧闭环制作。
8. **工程面**：新增流模式、配置、诊断、回退、测试矩阵；不是一个小改动，必须作为独立版本能力落地。

### 16.4 未来落地前的验证与验收

在写代码前，至少完成单壁纸、轮切关闭的最小原型，并满足：

- 连续播放 5 分钟无 `video EOF reached`、无 `execute seek`；
- 暂停/恢复、全屏暂停/恢复后画面连续，生产者不失控、缓冲区不增长；
- 4K60 / 4K24、7.3 / 31 / 41Mbps 三组素材 CPU/内存可接受；
- 手动切换壁纸、轮切切换时生产者能正确停止/重启，无残留进程；
- HDR、音频、多屏、倍速逐项验证，不支持的场景自动回退方案 1；
- 看门狗能在生产者异常时自动回退，桌面不冻结；
- 回退路径有日志与诊断字段，便于定位。

### 16.5 当前决策

- 方案 2 **不落地**，当前版本继续使用方案 1（fps 自适应 trim + q5）。
- 轮切默认 30 分钟且当前关闭；轮切边界仍是一次播放器重启，方案 1 不改变这一点。
- 本文档只记录设计，不代表已实现；后续版本若启用方案 2，需要新增独立 spec 与验收清单。

