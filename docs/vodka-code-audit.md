# Vodka / NoMesh 集成代码审查

审查日期：2026-12-12。范围：集成源代码（不是旧 larp/ 目录，也不是未 materialize 的补丁）。审查不改动运行时代码，不是发布批准。

## 审查基线与证据

- 仓库集成 checkpoint：734cad57d726ab58a830dd59da8744101c8af3ed。实际生成源码：926 个 tracked files。
- Vodka 上游：[8c65543](https://github.com/skuza-oss/vodka/tree/8c65543e1b02bdb7c3c84e28a6f285f5685c7121)，923 个 tracked files；逐文件比对共 166 个差异文件，GPU 75、shader 23、app 9、HLE 9、game 2，其余为 launcher、工具、补丁等。
- 旧 NoMesh 完整源码及独立 0.7.1 修复：[7fd9847](https://github.com/cgz12345/larp-nomesh-patch/tree/7fd98478ad1c2320ee404cd5dcad9539c7fb68c4)。
- DILIH：[2409bb1](https://github.com/RicerBoy/DropItLikeItsHot/tree/2409bb1a235f0c61b5494c08a32bba0695d637e0)，FF7 Mesh Shaderless：[c4bfd8f](https://github.com/JimmyMcThiccus/FF7-Rebirth-Mesh-Shaderless-patch/tree/c4bfd8f68bf071c4c6ec0db13b2d75036b2dc32b)。均对照本地实际源码。
- [Windows CI 48845954031](https://github.com/cgz12345/larp-nomesh-patch/actions/runs/48845954031)：materialization、17 个可移植 crash regressions、shader check、FFX prerequisites、GPU diagnostics 测试源码检查、shader/fog tests 通过。Native GPU/frontend step 失败，最终 check job 失败。实际错误见下。没有执行真实游戏或 GPU 硬件实测。
- 以下文件与行号为该 checkpoint 的 **生成源码** 相对路径；可使用仓库 materializer 复现。不是声称已逐行证明 926 个文件无误。初始自动合并 ledger 的 422 个重叠 hunk 是历史人工审核风险清单，非 422 个现存 bug。

## 1. Release blocker / 已确认缺陷

| ID | 位置 | 证据与影响 | 首选方案 |
|---|---|---|---|
| A01 P0 | gpu/host.rs:1798–1878；shader/emit/mod.rs:162,237；shader/emit/sites.rs:72；gpu/pipeline/host.rs:904–908 | 创建默认 device，查询 Mesh/Bary 但没有调用 set_mesh_emulation / set_no_barycentrics / set_host_no_rt；这三个 setter 在整个生成源码没有调用。默认 false，对老卡的 Mesh pipeline 会拒绝创建；clean miss 及手机专项规则未自动接入。 | 恢复旧 NoMesh host.rs:2770–2796,3001–3036 的自动硬件策略，在首次 shader/cache 使用前一次性决策；显式 force 开关保留。 |
| A02 P0 | gpu/host.rs:1808；gpu/barriers/legacy.rs:13；gpu/barriers.rs:455,1137,1158,1279,1353,1411,1456,1463 | 强制 enhanced_barriers；legacy::enable 无调用。即使强开，central record、wait、folded batch 和 upload helper 的部分调用仍直接 Barrier。Legacy allocation 已存在，不能只改开关。 | 复用旧 NoMesh central dispatch 和 sync conversion，补 Vodka 的 coalesced upload / buffer semantics；强制 legacy 与 enhanced GPU 验证。 |
| A03 P0 | gpu/host.rs:229–230,1912,10801–10809,10844,11902 | mesh/ambient fence 初始化为 0、有加载等待，却没有 store；旧 host.rs:11739/11742 会在提交锁内发布。跨 queue 排序失效。clear 不复位 mesh_emu_used、ambient_used 等标志，恢复 fence 后会产生假依赖。 | 在每个实际提交成功后发布最后 fence，与 queue lock 及 ownership 一体；clear 重置状态；测试双队列、slot wrap 和 abort/reuse。 |
| A04 P0 | Windows CI 日志 | app 二进制 vodka 8 个 Rust 错误：larp_hle::settings::recommend 缺失，larp_core::i18n 三处、Hooks.record_set_guard、Command::Recommend、nvprofile 两处。 | 统一 app/core/HLE 的上游代际，不加假实现；native cargo check 全绿才进入发布验收。 |
| A05 P1 | gpu/list.rs:150–217,2183,2277–2419；gpu/host.rs:12037；gpu/draw.rs:9152,9254 | host_list_raw 无条件 note_gpu_work + bump_indirect_epoch。纯状态 setter 被当作 GPU command，barrier-only 可能变成非 barrier-only，间接 clamp 缓存提前失效；原 Vodka lookup 无副作用。 | 保留原 Vodka lookup/state 语义，实际 GPU command/写入单独标记；保留 mesh flush 的真实依赖点。 |
| A06 P1 | game/settings.rs:442–449,569–576；旧 game/settings.rs:378–385,530–536 | 旧 upscaler 3=DittoSR、FG 3=MVFG；新 3=XeSS。配置静默改变意义；旧 071 XeSS 数字也需显式迁移。 | 稳定名称 ID、schema migration、有日志的 fallback；旧用户配置与 env CLI 单测。 |
| A07 P1 | gpu/shadow.rs:1798–1820；旧 shadow.rs:1441–1529 | changed_runs 变回 scalar；Vodka AVX2 first/last bounds 并不提供逐个 changed run。旧代码可直接恢复而不破坏仅写变化字节的语义。 | 复用旧 vectorized visitor + scalar fallback；依据实测择优，保持 copyback 所有权及顺序。 |
| A08 P1 | gpu/mesh_emu.rs:1286,1294–1310,1333,1359 | 单记录 min(gx,group_cap)，多记录 group_cap 和 4096 上限均可截断；并非每个游戏实际触发。 | 增加可见 overflow telemetry；持久正确方案为块式 indirect dispatch / count-aware splitting，不能以缺几何换 FPS。 |
| A09 P1 | gpu/host.rs:1798；examples/Launch-LARP-NoMesh.ps1:186 | launcher 设置 LARP_ADAPTER，但创建 device 时使用默认 adapter，未接入旧 select_device。 | 复用 071 adapter enumeration/selection，明确选择信息与失败原因。 |
| A10 P1 | gpu/host.rs:6371,9430,9706,9831,9844 等；gpu/dlssfg.rs:971–1060 | FG 已防 device removal sentinel；主 relay_land 也在 copyback 前检查 GetDeviceRemovedReason，不能断言其会误写；其余 fence 比较仍可能把 UINT64_MAX 当正常完成。 | 统一 fence status helper，显式 device-removed 分支；不能仅绕开错误。 |
| A11 P1 | examples/Launch-LARP-NoMesh.ps1:19,48,183,228；apps/larp/Cargo.toml:10–11 | 旧 launcher 默认 larp.exe、自动配置 DittoSR；生成 app 名 vodka.exe。若沿用旧发布包将启动错误或暴露无效配置。 | 生成统一 package manifest，校验 EXE、DLL、配置、默认路径；保留旧包兼容别名仅在明确必要时。 |

## 2. 机制审查：保留、重构、缩减

| 领域 | 判断 | 具体依据与行动 |
|---|---|---|
| Vodka 命令流、thin list、coalesced sends、barrier fold | 保留，最高价值 | 不用旧 command-list pool 或 copy batch 重新平行实现；先修 A05。 |
| 描述符 generation/retirement、镜像、pooled buffer heap、copy-span planner | 保留上游 | 避免旧快速堆表和无条件 descriptor sweep；保持引用存活与 cache-only 回收判定。不要以删除 fence 换性能。 |
| Mesh emulation 和 bary/RT fallback | 必须保留、统一 | 项目独有兼容核心；原生 Mesh/DXR 时完全绕过。自动 policy 优先，不要求玩家猜 flags。 |
| Mesh scratch ring | 重构 | gpu/mesh_emu.rs:1515–1625，默认 8 MiB x 32/64 槽，加每槽 metadata，约 262/524 MiB；依据预算调整已有，但 optional compact PSO、indexed signature 及 buffers 一起 eager 初始化，任一失败可能让 baseline 无法工作。拆 optional capability；动态扩张需保持 fence/slot 生命周期，不能直接减少槽数或 cap。 |
| Mesh FAST、COMPACT、INDEXED、ROOT_DELTA、SCOPED、BATCH | 逐项验证/收敛 | 保留可靠 batch 和 baseline fallback；默认关闭未验证 fast/compact/indexed 等实验。FF7 的 recompute 与紧凑 index 可作参考，但跨 lane/shared memory、ABI 及 count buffer 需证明。 |
| Mesh 统计原子 | 测量后精简 | gpu/mesh_emu.rs:466,472,581–582,601 等 hot-path relaxed atomics 跨线程仍有 cache-line contention。诊断关闭时跳过或 batch/thread 局部聚合。不能直接声称有显著 FPS 增益。 |
| SKIP_SHADOW_MESH / pipeline skipping | 诊断或显式低画质 | 跳过实际绘制是画质权衡，不能算等价优化，更不能默认开。 |
| Non-RT ambient 基础漫反射 + 反射回退 | 保留 | gpu/ambient.rs:162–174,317；无 DXR 时必要的近似补偿；必须先修 host policy；保留精确 phone hash rule，不用全局亮度“修手机”。 |
| 光照世界缓存、history、coherent/compact、AO、更多 probes | 合并实验项 | ambient.rs:1560–1622；分别增加 pass/历史和显存，缺少受控质量与 timing 数据；生产默认维持低成本空间路径，实验用 profile，比较 noon/night/interior/phone/车灯等样本。 |
| FG（DLSS/FSR/XeSS）与 SDK | 保留三条有效实现并统一前置校验 | SDK 是成熟实现；共用 resolution、jitter、motion vectors、pre-exposure、reset、queue/window 生命周期和 allocator backlog 限制；不重复写插帧核。 |
| 旧 DittoSR/MVFG | 暂不回搬 | 旧用户有可见功能差异，须提供升级提示和替代；只有证明老卡质量或性能优势才保留额外 backend。 |
| FSR car/edge mask | 当前未接入 | build.rs:127,248 生成额外 shader；fgcar 文件存在，但生成源码没有 mod fgcar 或 crate::fgcar 调用；旧 fsrfg/dlssfg 的 runtime integration 被 defer。若要提供此特性，针对 Vodka pipeline 正确重接并实测；否则移除无人消费的 compile variants，不能对外称已修。 |
| 低延时算法 | 保留平台 SDK，不重复实现 | Reflex / XeLL 及真正显示/FG timing 路径保留，统一本地 latency measurement；不堆相互竞争的调帧开关。 |
| 内存压力/显存缓存 | 保留当前政策，吸收更优驱逐 | gpu/sessionwatch.rs:533–563；mips.rs:1783–1855 strict cap（target budget/24，128–512 MiB），每次 keep 检查、stall 50ms 检查；DILIH 有可选 heap-aware eviction 与 repeated-admission；优先验证实际释放整 heap，不能只看 cache logical bytes。 |
| PSO/Shader cache | 保留强 identity，合并策略 | gpu/pipeline.rs:117–187 cache-only ownership + pipeline age，shader trim 任意顺序可能 recompile；shader_cache.rs:167–233 完整 source+effective policy hash；pipeline/manifest.rs:468–496 的 translation_settings 与 shader fingerprint 不完全相同，虽有 exe/env/directory scope，不足以直接证明错误复用。统一 effective identity；不削弱 driver/adapter/PIX 隔离。 |
| DirectStorage | 保留 Vodka native staging/workers、旧 EOF 修复 | hle/modules/dstorage.rs:1421–1432 元数据长度检查在分配之前，防异常请求。可测 metadata syscall 成本、稳定文件长度缓存，但不删除 EOF 与短读保护。 |
| 存档 | 保留 | hle/modules/xgamesave.rs:299,523 原子目录 rename，坏的较新版本不覆盖完整旧存档，有回归测试。不要为性能移除事务式保护。 |
| perf_flags.rs | 清理无效生产开关 | fast_heap_tables、opt_copy_batch、opt_view_mirror、opt_list_reuse、opt_release_held、opt_skip_untouched_lists 在当前生成源码只有定义；既不优化也无法实际 A/B。删除或映射到真实 Vodka 实验控制，更新文档。 |
| shader arithmetic/inexact optimization | 保留精度默认 | 不为 V100 单独堆旧优化开关；有严格语义等价或画质测试才打开 FP16/近似/重排。 |

## 3. 独立 AVX2 微基准

直接提取生成 shadow.rs scalar changed_runs 与旧 NoMesh AVX2 implementation，Rust -O，同一机器、64 KiB buffers，每轮 200 次、交叉顺序 8 轮，记录第 5 个排序样本。5720 组随机/边界输入（0..519 长度 * 11 种变化概率）结果完全相同，AVX2=true。

| pattern | 当前 scalar (us) | 旧 AVX2 (us) | scalar/AVX2 |
|---|---:|---:|---:|
| equal | 1.91 | 1.38 | 1.38x |
| sparse | 2.41 | 1.60 | 1.50x |
| dense | 15.03 | 0.95 | 15.76x |
| float-like | 35.78 | 23.01 | 1.55x |
| alternating | 54.04 | 52.27 | 1.03x |

只测 changed-run visitor + Vec 输出，不是游戏帧时间，也不等于 GPU 帧率。旧实现是值得恢复的精确算法；还应把旧 merge_piece 直接回调 visitor 的优点整合进 Vodka copyback，而不是新写向量化器。

## 4. 外部实现选择

- Vodka：继续作为唯一主干。上游空列表剔除、屏障折叠、合并提交、资源 generation/retirement、page/tile/planner；不要本地第二套。
- [DILIH 1.3.2](https://github.com/RicerBoy/DropItLikeItsHot/tree/2409bb1a235f0c61b5494c08a32bba0695d637e0)：mips.rs:1596–1792 optional by_heap / keptagain，cache_prune.rs disk cache；开发分支对运行长时间的 VRAM cache 问题有措施，但当前 Vodka 已有 strict in-memory cap，不能重复引入第二套。采用 real heap reclaimed metric。DILIH 没有可直接替代 NoMesh 的有效 mesh fallback（项目 issue #185），切换主干收益不成立。
- [FF7 Mesh Shaderless](https://github.com/JimmyMcThiccus/FF7-Rebirth-Mesh-Shaderless-patch/tree/c4bfd8f68bf071c4c6ec0db13b2d75036b2dc32b)：proxy/proxy.cpp:1457–1520 direct splitting，1524–1592 indirect 实现没有完整 count-buffer 支持。借鉴紧凑输出和分块思路；不直接照搬 FF7 假设到本项目。保留本项目有 count buffer 的场景。
- 旧 NoMesh 自身：硬件探测、legacy barrier 状态转换、跨队列 fencing、AVX2 changed-run、071 独立稳定性修复均已有更合适实现，避免重新发明。
- FFX/Streamline/XeSS：保留官方集成路径。游戏特有 car edge/phone/RT 光照修正必须基于确切资源与 shader identity，而不是宽泛替换。

## 5. 执行顺序和验收

1. P0 A01–A04：恢复完整自动兼容策略、legacy barrier dispatch、跨队列 fence 和 build。恢复并验证两种 queue 模式。
2. A05/A07：回到纯命令流 lookup、精确写入 epoch，恢复旧 AVX2。增加 setter-only empty list、pure-barrier fold、重复 indirect cache hit、随机 copyback 测试。
3. A06/A09/A11：schema migration、adapter、package。A10：统一错误语义。A08：trace 实测上限，做正确 split。
4. 机制收敛：生产版只保留必要兼容、可证明的性能和已验证图像功能；诊断指定 profile，实验路径不影响 baseline。不把 skip/shadow/incorrect geometry 算进性能。
5. 验收矩阵：V100、GTX 1080/1060、RX 5600 XT/RDNA1、RTX 3060、现代 AMD 或 Intel、Windows 与 Linux/Proton；至少 force legacy、native enhanced、Mesh emu vs native、single/two queue、三种 upscaler/FG、低 VRAM（6GB）和 90–120 分钟 soak。没有物理卡的 CI 明确 SKIPPED，不得当作通过。
6. 同机同场景 ABBA：0.7.0 / 纯 Vodka / 兼容 baseline / 优化分支（纯 Vodka 对不支持的卡标 N/A）；相同内部分辨率、质量、shadow、stream budget、cache 热度和 FG off；对比模拟 CPU、submission CPU、Mesh GPU、lighting/post process GPU、copyback、1% low、P95/P99、VRAM/heap 停止增长、错误、画面差异。FG 另测 base FPS、present FPS、延迟、artifact。未实测不写整帧百分比。

**审查结论：当前不是 release candidate。优先将源代码恢复为一条连贯的 Vodka 主干，兼容层只覆写真正不支持的能力，实验与诊断机制分别隔离，并以相同画质和明确的性能证据决定是否保留。**
