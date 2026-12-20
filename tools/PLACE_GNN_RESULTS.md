# Placement GNN 基线实验（Stage 1：用数据决定是否上 JEPA）

日期：2026-12-18  
目录：`/home/julei/sculta-pcb`

## 目标

先不做大型求解器/世界模型，而是验证一个最小问题：

> 给定同一块板的一组候选布局，小模型能否在**未见过的板**上，比现有启发式
> (`heur_score`) 更可靠地挑出可布通、DRC 干净、铜线成本低的布局？

如果连这个受控的 rerank 任务都赢不了启发式，就不值得上 JEPA；若能赢，再考虑扩展到更大规模、真实板、在线搜索或 JEPA。

## 数据生成

脚本：`tools/place_dataset.py`  
模板：合成板，2 或 3 颗 SOIC IC（74HC164 / 74HC4024 / 可选 74HC595）+ 1 个排针 + 6×R + 6×C 0402，尺寸随机（2-IC: 20/22/24 × 14/16/18 mm；3-IC: 26/28/30 × 16/18/20 mm），随机 GND/3V3 与信号网络。

每块板：

1. 运行原生自动布局，`SCULTA_PCB_AP_DUMP_DIR` 导出 `rs_candidates.jsonl`；
   `SCULTA_PCB_AP_RS=12`、`SCULTA_PCB_AP_KICKS=1`、`SWEEPS=3`；
   保留 12 个 RS restarts + 1 个 final 候选；
2. 对前 4 个启发式布局各生成 16 个合法局部扰动（移动 1–3 个无源器件或交换两个无源器件；缩放 0.25–2 mm；不允许越界和 courtyard 重叠），作为 hard negatives；
3. 每个候选调用原生 `board ... --no-fab` 自动布线 + DRC 打标签，记录 routability、DRC、copper_cost（走线长度 + 8×过孔）以及布局特征。

最终数据：

- `data/place_dataset_v1_64_f2.jsonl`：**928 行 / 32 块板**；每块板约 13 个基础候选 + 16 个扰动候选。
- 标签布线尝试次数：**64**（`SCULTA_PCB_ROUTE_ATTEMPTS=64`）。
- 干净率 74.7%，非干净 235 行；31/32 块板至少有一个干净候选，1 块板全干净候选不可用。
- 启发式 top-1 干净 **28/32**（31 块可干净板中 28 块 = 0.903）。
- Oracle 上限 31/31 = 1.000。

### 特征

Rust 侧 `src/autoplace.rs` 的 `placement_feat` / `dump_ap_candidate` 输出（`board --no-route` 也写 dump）：

- 每个器件节点：世界坐标、尺寸、cu 尺寸、pad 数、IC/固定标记、bbox、最近 cu 间距、到 IC 间距、附近外网 pad 数、出线射线阻断率；
- 板级标量：HPWL、交叠、边缘、吸引子、ratnest 交叉；bbox/cu 利用率、IC 附近铜密度、pad 拥挤度、IC 引脚外网数、射线阻断统计、网络 bbox 重叠、网络 bbox 面积；以及新增**近似全局布线拥塞**：每网 MST + 1 mm 网格贪心 L 型路径，统计 `mst_len`、`cong_max/p95/mean`、`cong_overflow2/3/4`、`cong_sq`。
- 与 unrouted 相关性最强：`cong_mean` +0.724、`attract` +0.662、`cu_util` +0.624、`bbox_util` +0.621、`cross` +0.482。
- 与 DRC errors 相关性：`ray_blocked_short` +0.560、`ic_pin_foreign` +0.537、`edge` +0.487。

### 标签噪声发现

最初用 12 次布线尝试打标签，干净率只有 59.4%。抽 12 个失败样本改跑 64 次，有 5 个翻转为 CLEAN。于是用 `relabel` 子命令全量重打标签（64 attempts）：

- 干净率 59.4% → 74.7%
- 前 114 个 prefix 失败中 51 个在 64 attempts 下变干净。

说明**标签预算不足会严重污染监督信号**；后续又报告了一个 256 attempts 的抽样检查：6 个 64-attempt 失败样本中 1 个翻转 CLEAN，说明 64-attempt 标签仍有少量残余噪声（样本很小，仅作提示）。

## 模型

脚本：`tools/place_gnn.py`（numpy/scipy 实现；另支持可选 PyTorch CUDA GPU 后端 `--device auto|cpu|cuda`，见 Stage 3）。

- 图节点：器件；节点特征 28 维（位置、尺寸、是否 IC、pad 数、度数、最小 cu gap、最近 IC 间距、邻近外网 pad、射线阻断、网络 span、附近 1/2 mm 邻居数等）。
- 边：同网络 clique（权重 1/(k-1)）+ 间距 <2 mm 的 proximity 边（权重 0.35·(1-gap/2)）；自环 + 对称归一化 `D^-1/2 (A+I) D^-1/2`。
- 模型：2 层 GCN → masked mean+max 池化 → 拼 35 维板级标量 → MLP → 4 个输出：`[unrouted, bad_logit, log copper_cost, quality]`。
- 损失：
  - unrouted：Huber 回归
  - bad：加权 BCE（正样本权重 clip(neg/pos, 1, 4)）
  - clean copper cost：Huber，权重 0.3
  - 可选 pairwise/listwise quality head（`--loss pairwise --q-weight 0.5`）：同一块板内严重度 `sev = 10·bad + unrouted + drc + 0.001·copper_cost`，`i` 比 `j` 差时最小化 `softplus(q_j - q_i)`。
- 训练：GroupKFold（按 `board_id` 整板留出），每折内做标准化，2 seeds 平均；默认 5 folds、160 epochs、hidden 32、head 24、lr 0.004。

## 评估协议

5 折 GroupKFold，所有指标只在 held-out 板上、按候选池 rerank 计算：

- `clean_pick`：在至少有一个干净候选的板上，选中的候选是干净候选的比例；
- `exact_best`：选中了该板铜成本最低的干净候选比例；
- `better_frac`：选中候选比随机候选更优的比例（越低越好）；
- `cost_regret`：相对该板最优干净候选的平均对数成本差（越低越好）。

对比策略：`model_q`（quality 标量最高）、`model_mix`（`3·p_bad + max(0,u) + 0.01·cost`）、`model`（字典序 p_bad/unrouted/cost）、`heuristic`（现有 `heur_score`）、`random`、`oracle`。

## 结果

数据：`data/place_dataset_v1_64_f2.jsonl`（含 congestion 特征、64-attempt 标签）  
最优配置：pairwise/listwise 损失，`--q-weight 0.5 --hidden 32 --head 24 --lr 0.004`，160 epochs，2 seeds。

### 回归/分类头（held-out 板）

| split-seed | bad AUC | bad acc | unrouted MAE | unrouted corr | clean cost log MAE | clean cost corr |
|---|---|---|---|---|---|---|
| 12345 | 0.899 | 0.872 | 0.513 | +0.793 | 0.3255 | +0.398 |
| 777 | 0.917 | 0.878 | — | — | — | — |

### 完整候选池重排（32 块板，31 块有干净候选）

split-seed 12345：

| 策略 | clean_pick | exact_best | better_frac | cost_regret |
|---|---|---|---|---|
| oracle | 1.000 | 1.000 | — | 0 |
| **model_q** | **0.968** | **0.938** | **0.220** | **0.078** |
| model_mix | 0.871 | 0.844 | — | — |
| model | 0.871 | 0.844 | — | — |
| heuristic | 0.903 | 0.875 | 0.390 | 0.140 |
| random | 0.759 | — | — | — |

split-seed 777：

| 策略 | clean_pick | exact_best | better_frac | cost_regret |
|---|---|---|---|---|
| oracle | 1.000 | 1.000 | — | 0 |
| **model_q** | **1.000** | **0.969** | **0.223** | **0.088** |
| heuristic | 0.903 | 0.875 | 0.390 | 0.140 |

### 仅基础候选池（13 个 RS+final，不含扰动）

split-seed 12345：

| 策略 | clean_pick | exact_best |
|---|---|---|
| model_q | 0.935 | 0.906 |
| model_mix | 0.903 | — |
| model | 0.903 | — |
| heuristic | 0.903 | 0.875 |

split-seed 777：`model_q` clean_pick 1.000、exact_best 0.969；heuristic 0.903。

### 错误分析

- split 12345 上启发式漏掉 3 块板（`b31_16 final` unr=3、`b31_27 final` unr=5、`b31_4 final` unr=4）；
- `model_q` 全部选中了这 3 块板的干净候选，但新增 1 个误选 `b31_2 p3`（扰动候选，unr=1、drc=0，模型 p_bad≈0.01、quality=-2.03）；
- 说明模型主要优势是**能利用扰动/非启发式候选**，以及识别紧拥塞布局的布线失败风险；不过仍会漏掉少数轻微失败。

### 消融

1. **无 congestion 新特征**（`data/place_dataset_v1_64.jsonl`，pairwise，split 12345）：
   - AUC 0.900；完整池 model_q 0.935、model 0.968、heuristic 0.903；
   - 基础池 model_q 0.935、model 1.000、heuristic 0.903。
   - 新 congestion 特征使完整池 model_q 0.935 → 0.968（多救 1 块板），但主要提升来自 64-attempt 重打标签消除噪声。
2. **pointwise 损失**（f2 数据，200 epochs，2 seeds）：
   - AUC 0.904、acc 0.860、unr MAE 0.537、corr +0.766；
   - 完整池 model clean_pick 0.903（与启发式持平），基础池 0.935。
   - 结论：**pairwise/listwise quality head 对“按候选池排序选优”至关重要**；仅 pointwise 分类/回归头不足以稳定超过启发式。

## 结论（是否上 JEPA）

**数据结论：继续做监督式学习重排是有前景的；暂时不需要直接跳到 JEPA。**

依据：

1. 在完全没见过的板上，监督 GNN（pairwise quality head）在 32 块合成板、928 个候选的小数据上，已把 clean_pick 从启发式的 0.903 提升到 0.968–1.000（两次不同 fold 划分），exact_best 0.938–0.969，cost_regret 从 0.140 降到 0.078–0.088。
2. 无 congestion 特征/pointwise 损失的消融说明性能主要来自：足够干净的标签（64 attempts）、图/几何特征、以及候选间 pairwise 排序目标；这是可解释、可迭代的监督学习收益，不是靠玄学。
3. 当前只是**离线 rerank 基线**，还没有接入生产自动布局搜索，也没有在真实 433 MHz 板上端到端验证；数据集仍偏小、合成模板偏单一，标签还有残余噪声。

建议下一步（按优先级）：

1. 将 `place_gnn.py` 的推理做成 `sculta-pcb` 的可选插件/导出评分器，在自动布局 RS 候选生成后做 rerank，并实测 433 MHz 等真实板；同时把扰动搜索（hard negatives）作为候选生成器的一部分验证收益。
2. 扩充数据集：更多模板/器件封装/层数/真实板，标签提高尝试次数或引入多次路由投票减少噪声；评估跨板泛化。
3. 在上述监督 rerank 稳定后再考虑 JEPA：JEPA 更适合做**无标签/弱标签的 latent 表示预训练 + 下游评分器**，需要更多未标注布局数据与更大模型/训练预算；当前监督基线尚未吃满数据红利，直接上 JEPA ROI 不高。
4. LLM 仍定位为规划/约束提出者（通过 MCP 工具读图、改布局参数），不直接回归坐标；与本 GNN scorer 可互补（LLM 提结构约束，GNN 在候选池里快速筛选）。

## 复现命令

```bash
cd /home/julei/sculta-pcb

# 1) 生成原始数据（本次实际：32 boards / 928 rows）
# 最终数据集由 gen 之后 relabel + refresh 得到，见 data/ 下文件。
python3 tools/place_dataset.py gen \
  --boards 32 --candidates 12 --perturb 16 --route-attempts 12 \
  --workers 6 --seed 31 --workdir /tmp/sculta_place_dataset_v1

# 2) 用 64 attempts 重打标签（本次输出 data/place_dataset_v1_64.jsonl）
python3 tools/place_dataset.py relabel \
  data/place_dataset_v1.jsonl --out data/place_dataset_v1_64.jsonl \
  --route-attempts 64 --workers 6

# 3) 用带 congestion 特征的新二进制刷新特征（输出 v1_64_f2）
python3 tools/place_dataset.py refresh \
  data/place_dataset_v1_64.jsonl --out data/place_dataset_v1_64_f2.jsonl \
  --workdir /tmp/sculta_place_dataset_v1 --workers 6

# 4) 训练 + 评估小 GNN（pairwise）
python3 tools/place_gnn.py data/place_dataset_v1_64_f2.jsonl \
  --folds 5 --epochs 160 --hidden 32 --head 24 --lr 0.004 \
  --seeds 2 --loss pairwise --q-weight 0.5 --split-seed 12345 \
  --verbose --save-preds /tmp/v1_64_f2_pairwise.jsonl
```

注：`relabel`/`refresh` 保持原行序与 label 字段，`refresh` 只刷新布局特征（`nodes/nets/feat/poses/...`）；board id 为 `b31_0 … b31_31`，对应 `--seed 31`。

## 产物路径

- 数据：`/home/julei/sculta-pcb/data/place_dataset_v1.jsonl`（12-attempt 原始特征）
- 数据：`/home/julei/sculta-pcb/data/place_dataset_v1_64.jsonl`（64-attempt 标签、旧特征）
- 数据：`/home/julei/sculta-pcb/data/place_dataset_v1_64_f2.jsonl`（64-attempt + congestion 特征，当前主数据）
- 预测：`/home/julei/sculta-pcb/data/place_v1_64_f2_pairwise_preds.jsonl`
- 脚本：`tools/place_dataset.py`、`tools/place_gnn.py`
- Rust 特征：`src/autoplace.rs`（已重新编译并安装到 `~/bin/sculta-pcb`）

## 注意事项

- 本实验只验证“候选池 rerank”价值，**尚未修改默认自动布局输出**；生产默认行为仍是原有启发式。
- 交叉验证按整板留出，避免同一块板的候选泄漏；数据集无真实板，结论外推到 433 MHz 等真实项目需补测。
- 运行环境：python3 + numpy/scipy/networkx；无 torch；Rust 侧 `cargo build --release --offline` / `cargo test --release --offline` 通过（9 tests）。

---

# Stage 1b：可部署导出、433 实板零样本与特征域偏移修复

## 1. 可部署模型与推理工具

- `tools/place_gnn.py --save-model PATH --full-seeds N`：在 CV 之后用全部训练行重新训练 N 个 seed 的 ensemble，保存标准化统计、特征名与 4 个输出头权重到 `.npz`。当前 canonical 模型：`data/place_gnn_pairwise.npz`（= `data/place_gnn_pairwise_v3.npz`）。
- `tools/place_rank.py MODEL.npz CANDIDATES.jsonl [--out ranked.jsonl] [--top N] [--clip 5]`：对任意带 `nodes/nets/feat` 的候选 JSONL 推理，按 `pred_quality` 升序排名；若候选带路由标签，同时输出与 heuristic 的 clean_pick / mean copper_cost 对比。
- 候选质量约定：训练时 `pair i` 比 `j` 差（`sev_i > sev_j + 0.05`，`sev = 10*bad + unrouted + drc + 0.001*copper_cost`）时最小化 `softplus(q_j - q_i)`，因此**quality 越小越好**。

## 2. 433 MHz 实板候选数据

- `data/board433_template.spipe`：从 `~/sculta-pcb/ws/events.jsonl` 最终网表状态重建（49 件 / 29 网 / 18.5×33 mm / GND B.Cu 铺铜），包含原事件中的 23 条 `pad_edit`（J1 USB-C 22 个焊盘 0.38→0.29mm、U1.49 钻孔 0.3）。为支持重建，Rust DSL 新增 `pad_edit <ref> <pad|*> [from w h] [size w h] [from_drill d] [drill d]` 语法。
- `data/place_dataset_433.jsonl`：对 433 板用 `SCULTA_PCB_AP_RS=32`、`KICKS=1`、`SWEEPS=3` 生成 33 个候选（32 RS + final），逐个以 256 次布线尝试打标签。
  - 结果：**仅 rs9 CLEAN**（unr=0,drc=0,cost=960.38）；final unr=1,drc=0,cost=946.36；其余 unr 3–28。启发式 top-1 选 final（不是 CLEAN），oracle 选 rs9。
- 零样本预测（原小数据模型）：
  - v1（32 板小数据，4-seed ensemble）：p_bad 对所有候选≈0、pred_unrouted≈0，quality 第 1 final、rs9 第 15；未选中唯一 CLEAN。
  - 定位到**严重域偏移**：433 板 49 节点 + QFN/USB 封装，而训练集只有 15–16 节点小 SOIC 板；7 个板级常量标量（`n_parts`, `n_nets`, `sqrt_area`, `pad_density`, `max_fanout_n`, `avg_fanout_n`, `two_pin_frac`）在 small 训练集方差极小，433 的 z-score 达 5–82，直接把网络推到饱和。即使推理时裁剪 ±5，v1/v2 仍全选 final。

## 3. 特征修复与大板数据（v3）

- `place_gnn.py` 特征改动：
  - 删除上述 7 个板级常量标量（候选重排是同板比较；这些常量跨板无意义且加剧 OOD）；标量维度 35 → 28。
  - 标准化后节点/标量输入统一 `np.clip(..., -5, 5)`（训练与推理一致；`place_rank.py --clip` 默认 5）。
- `tools/place_dataset.py` 新增 `--style large` / `make_template_large`：433 风格大板（QFN-48 MCU + USB-C + CH340C + SOT-23 LDO + 26MHz 晶振 + 6–9R/12–17C/3–6L，28–34 × 34–36 mm，37–42 节点），复用真实封装并含 pad_edit 使基线 DRC=0。
- `data/place_dataset_large_v1.jsonl`：8 块大板 ×19 候选 = 152 行（64 attempts），**40/152 CLEAN**，7/8 板有干净候选。
- 合并数据 `data/place_dataset_v1_plus_large.jsonl`：1080 行 / 40 板（小数据 928 + 大板 152）。
- v3 训练（pairwise，2 folds / 1 seed CV + 4 seed full-fit）：
  - held-out bad AUC 0.879、acc 0.846；unrouted MAE 0.937、corr +0.656；clean cost log corr +0.357。
  - 完整池：`model_q` clean_pick 0.868 / exact_best 0.850 / cost_regret 0.065 vs 启发式 0.789 / 0.775 / 0.130；`model_mix`/`model` 0.895；oracle 1.000。
  - 基础池（RS+final）：`model_q/mix/model` clean_pick 0.892 / exact_best 0.875 vs 启发式 0.811 / 0.775；oracle 1.000。
- v3 在 433 零样本：p_bad 不再饱和（final 0.005、rs7 0.027、rs25 0.196、rs9 0.908），但 top-1 仍为 final，rs9 排第 13；**未解决 433 唯干净候选选择问题**。

## 4. 当前结论与下一步

- 合成数据（小+大）上，GNN rerank 依然稳定优于启发式（基础池 clean_pick 0.892 vs 0.811），且特征修复解决了输出饱和。
- 真实 433 板上唯一 CLEAN 候选 rs9 的启发式几何指标反而比 final 差（hpwl 357 vs 308、cross 71 vs 28、attract 229 vs 100、cong_mean 0.886 vs 0.836），仅凭当前特征很难从 32 个近失败候选中识别；零样本迁移仍不足。
- 下一步优先级：
  1. 不要把更多纯合成数据当作唯一解；先收集/生成**真实板或带真实网表结构**的布局数据（至少包含若干 433 类 49 节点板；必要时应用户许可将 433 候选池作为微调/验证集做留一板实验）。
  2. 把学习评分器接入**搜索循环**（如 GNN 作为 SA/polish 中的快速代价项或候选扰动筛选），而不只是最终 rerank；这样能产生模型真正想要的候选（例如降低特定拥塞特征），弥补特征-成功关系弱的问题。
  3. 在推理/训练中加入更强的 domain randomization（封装/板尺寸/网络拓扑分布）与更细的路由失败标签（unrouted 距离/尝试次数），或者评估 JEPA/预训练 latent 表示在大量无标签布局上的价值。

---

# Stage 2：开源 KiCad 真实板采集、导入与真实板 GNN

## 1. KiCad 导入器（Rust 原生）

- 新增 `src/kicad_import.rs` 与 CLI 子命令：

```bash
sculta-pcb import-kicad board.kicad_pcb --spipe out.spipe --fp-dir out_fp
```

  - 解析 `.kicad_pcb`（v5 `module` / v8 `footprint` 均支持），读取顶层 `Edge.Cuts` 几何得板框 bbox 并整体平移坐标到板原点。
  - 仅支持 2 层铜（F.Cu/B.Cu，遇内层报 `unsupported copper layers` 跳过该板）；支持底面器件（footprint 层 B.Cu，库名加 `B` 后缀、导出封装保留 pad 层与 B.Cu，`geom.rs` 侧镜像 pad X）。
  - 提取所有封装（含 PCB 内嵌 footprint），把 child `(at x y angle)` 减去母 footprint 旋转角后导出为 `<fp_dir>/<lib>.pretty/<name>.kicad_mod`；`SCULTA_PCB_FP_EXTRA` 让 `build_board` 在标准库前加载这些封装。
  - 输出 `.spipe`：`part <ref> <value> fp=<lib>:<name>`、`net <name>: ref.pad,...`、`board WxH`、`place <ref> x y rot`；因为无原理图符号，构建需配合新增的 `board <spipe> --no-schematic`（走 `project::build_board_raw`）。
  - 返回 JSON 统计（`ok/parts/nets/pins/board_w/board_h/copper_layers/back_parts/...`）。

## 2. 开源板采集管线 `tools/kicad_collect.py` / `tools/kicad_dataset.py`

```bash
# GitHub 匿名搜索（MIT/Apache/BSD/CC0/CC-BY/CC-BY-SA/CERN-OHL 允许列表，写 data/kicad_candidates.json）
python3 tools/kicad_collect.py search --max-repos 700
# 浅克隆候选仓库到 data/kicad_repos/<owner>_<repo>
python3 tools/kicad_collect.py clone --limit 60 --max-size-kb 12000 --min-stars 1 --workers 4
# 扫描所有 *.kicad_pcb 并逐个 import-kicad，写 data/kicad_boards.jsonl
python3 tools/kicad_collect.py scan --workers 8

# 筛板：件数 8–140、网数 6–130、尺寸/面积/引脚范围；按布局 poses 签名去重
python3 tools/kicad_dataset.py select --in data/kicad_boards.jsonl --out data/kicad_selected.jsonl

# 生成真实板候选布局数据集（base + 合法强扰动；原生布线/DRC 打标签）
python3 tools/kicad_dataset.py gen --in data/kicad_selected_v1.jsonl \
  --out data/place_dataset_kicad.jsonl --limit 36 --perturb 12 --route-attempts 16 --workers 5

# 用原生 autoplace RS/final 候选补充困难负样本（parts<=45）
python3 tools/kicad_dataset.py ap --in data/kicad_selected_v1.jsonl \
  --out data/place_dataset_kicad_ap.jsonl --max-parts 45 --candidates 5 --route-attempts 8 --workers 5
```

- 采集结果：569 个允许 license 候选 repo；浅克隆/手工纳入 86 个 repo；扫描 121 个 `.kicad_pcb`（后续二次 clone 后 251 found / 154 import ok），`select` 得 71 块去重板；人工挑选 36 块多样化板映射为 `k000..k035`（`data/kicad_selected_v1.jsonl`，覆盖 USB/键盘/MCU/无线/传感器等，含 2 层 + 底面器件）。
- 真实板标签约定：
  - `route_status/unrouted/drc_warnings/drc_unconnected/copper_cost` 来自原生 `board --no-schematic`（`SCULTA_PCB_ROUTE_ATTEMPTS`，数据集使用 8–16 attempts）。
  - **DRC 基线扣减**：真实板自带封装可能有固有细间距告警；以同板 `base` 布局的 `drc_categories` 为基线，`drc_errors = sum(max(0, cats[k] - base[k]) for k not startswith "silk")`，**忽略 `silk*` 类**（丝印压焊盘等 cosmetic）。原始报错保留在 `drc_errors_raw/drc_categories/drc_baseline_categories`。
  - `route_ok = (unrouted == 0 and drc_errors == 0)`，与 GNN 的 `bad` 标签一致。
- 由于真实板多数扰动仍可 CLEAN，`ap` 子命令生成的原生 autoplace 候选（RS + final，失败率更高）作为 hard negatives；最终数据：
  - `data/place_dataset_kicad_v2_plus_ap.jsonl`：**624 行 / 36 板**，修复标签后 clean 442 / bad 182（bad 以 AP 候选 `unrouted` 为主，少量 `hole_to_hole`）；35/36 板同时含 clean 与 bad 候选。
  - `data/place_dataset_syn_plus_kicad.jsonl`：合成 1080 行/40 板 + 真实 624 行/36 板 = **1704 行 / 76 板**（当前合并训练集）。

## 3. 真实板 held-out 结果

- 仅真实板训练（4-fold GroupKFold by board，2 seeds，`data/place_kicad_preds.jsonl`）：
  - held-out：unrouted MAE 3.820 / corr +0.824；bad AUC 0.802 / acc 0.692；clean cost log corr +0.249。
  - 候选池重排：`model_q` clean_pick 0.914 / exact_best 0.889 / better_frac 0.342 / cost_regret 0.084；`heuristic` 0.800 / 0.778 / 0.533 / 0.156；random 0.730；oracle 1.000。
- 合成+真实合并训练（5 folds 按 76 板 GroupKFold，2 seeds，`--split-seed 12345`；模型 `data/place_gnn_pairwise_kicad.npz`，预测 `data/place_syn_kicad_preds.jsonl`）：
  - 全体 held-out：unrouted MAE 1.882 / corr +0.795；bad AUC 0.820 / acc 0.799；clean cost log MAE 0.552 / corr +0.440。
  - 全体候选池（76 板）：`model_q` clean_pick 0.877 / exact_best 0.842 / cost_regret 0.067；`model` 0.918 / 0.882 / cost_regret 0.089；`heuristic` 0.795 / 0.776 / 0.143；oracle 1.000。
  - **仅真实板子集（36 板）**：`model` clean_pick **0.971** / exact_best 0.944；`model_q` 0.914 / 0.889 / cost_regret 0.032（real-only 为 0.084）；`heuristic` 0.800 / 0.778；oracle 1.000。合并训练在真实板重排上明显优于 real-only 与启发式。
- 433 实板零样本（`data/place_dataset_433.jsonl`）：
  - 合并模型仍选 final（quality 0.937，rs9 排第 11）；旧合成 v3 也选 final（rs9 第 13）。p_bad 在 433 上普遍接近 0.84–1.0（绝对分数域偏移比 v3 更明显，但排序略改善）。
  - 特征 z-score 检查显示 433 与训练域无极端 OOD（仅 `pad_cell_p90` z≈3.6，节点特征最大平均 z<1），主要问题仍是 rs9 的几何/拥塞特征反而比 final 差，当前 28 维特征难以区分这个唯一 CLEAN 候选。

## 4. 产物与下一步

- 产物：
  - 导入/采集：`src/kicad_import.rs`、`tools/kicad_collect.py`、`tools/kicad_dataset.py`；`data/kicad_candidates.json`、`data/kicad_repos/`、`data/kicad_boards.jsonl`、`data/kicad_selected*.jsonl`、`data/kicad_spipe/`、`data/kicad_fp/`。
  - 数据：`data/place_dataset_kicad_v2_plus_ap.jsonl`、`data/place_dataset_syn_plus_kicad.jsonl`。
  - 模型：`data/place_gnn_pairwise_kicad.npz`（syn+real 4-seed ensemble）；`data/place_kicad_preds.jsonl`、`data/place_syn_kicad_preds.jsonl`。
- 已知局限：
  - 真实板 36 块、存在同系列近似重复（如 FunBox/pmw3360/OpenLighting 等）；AP 候选仅 8 attempts 标签仍有噪声，k019 等板扰动受限。
  - 433 唯一 CLEAN 候选零样本选择仍未解决。
- 下一步优先级：
  1. 扩充真实板数量（clone 候选列表剩余 repo，放宽导入器以支持更多板型/层数或提取有用的 2 层子集），按仓库/板族分组做 held-out 防泄漏评估。
  2. 提高 AP 候选/失败样本的 attempts（16→64）并补更多 hard negatives，降低标签噪声。
  3. 增强边特征（同网 clique、net-aware message passing、距离/阻挡特征）与把 GNN 嵌入候选搜索（SA/polish 快速打分），再评估 433 类密集板迁移。

## Stage 3：样本扩量（KiCad 10 + 多层展平）与 GPU 训练（2026-12-18）

### 导入器与采集扩量

- `src/kicad_import.rs` 支持 **KiCad 10+ 的无 code `(net "name")` pad 语法**，并将 **多层板展平到 2 层原生栈**（保留外层 copper/pad，去掉内层 `.Cu` 的显式层并回退 `*.Cu`，记录 `src_copper_layers/flattened_inner_layers`）。
- 重新扫描 1434 个 `.kicad_pcb`：**883 可导入**（旧 737；源层数 2:733 / 4:132 / 6:16 / 8:1 / 16:1，多层展平 150）。
- `kicad_dataset.py select` 去重得 **493 块候选板**（`data/kicad_selected_v2.jsonl`），其中新板 242；本轮取 **round4 63 块**（`data/kicad_selected_round4.jsonl`，63 个不同 repo，parts 8–63）生成 `data/place_dataset_kicad_r4.jsonl`：**559 行 / 63 板（k300–k362）**，clean 401 / bad 158，base DRC 按类别扣减。
- 数据汇总：
  - 真实板 `data/place_dataset_real_kicad_all.jsonl` = 旧 101 板 1115 行 + r4 63 板 559 行 = **164 板 / 1674 行**
  - 合成+真实 `data/place_dataset_syn_kicad_r4.jsonl` = 合成 1080 行/40 板 + 真实 1674 行/164 板 = **204 板 / 2754 行**（bad 904 / clean 1850）

### GPU 训练后端

- 代码：`tools/place_gnn.py` 新增 `TorchGCN`（与 `TinyGCN` 同初始化/同计算图）、`train_torch_model`（autograd + Adam + 与 numpy 相同的 Huber/加权 BCE/pairwise softplus 损失与梯度裁剪）、`predict_torch`，CLI 增加 `--device auto|cpu|cuda`（auto 检测到 CUDA 即用 GPU）；保存的 npz 权重格式与 `place_rank.py` 兼容。
- 环境：`~/.venvs/torch`（Python 3.12）+ PyTorch `2.9.1+cu128`（RTX 3060 12GB，驱动 CUDA UMD 13.4）；wheel 经阿里云镜像 curl HTTP/2 手动下载后离线安装（HTTP/1.1 被限速 ~52KB/s，HTTP/2 ~6.8MB/s）。
- 校验：TorchGCN 与 TinyGCN 同权重前向最大差 <3e-7，全部参数梯度相对误差 <3e-7；GPU 重跑旧配置（2195 行/141 板，5 folds × 2 seeds × 160 epochs）**27 秒**（CPU 需数小时），指标与 numpy 版完全一致（bad AUC 0.817 vs 0.818）。
- 训练期间暂停本地模型服务释放显存，训练完成后已重启 `strata-qwen4-uncensored.service`。

### 结果（`--split-seed 12345 --group-by repo --loss pairwise --q-weight 0.5`，CV 5 folds）

held-out 候选池重排（`clean_pick / exact_best / cost_regret`，括号为板数）：

| 模型 | 训练数据 | all (204) | real (164) | real_old (101) | real_r4 (63) | syn (40) |
|---|---|---|---|---|---|---|
| heuristic | — | .888/.812/.086 | .919/.821/.075 | .905/.780/.081 | .939/.887/.066 | .789/.775/.130 |
| 旧 base（h32 s2） | 141 板 | .893/.807/.058 | .932/.800/.034 | .932/.800/.034 | — | .816/.825/.111 |
| 旧 bg（h32 s2） | 141 板 | .875/.793/.053 | .905/.790/.032 | .905/.790/.032 | — | .816/.800/.097 |
| **新 base（h64 s8）** | 204 板 | **.925/.851/.043** | **.951/.858/.029** | **.959/.820/.028** | **.939/.919/.030** | .842/.825/.097 |
| **新 bg（h64 s8）** | 204 板 | **.932/.842/.039** | .943/.833/.026 | .959/.800/.030 | .918/.887/.019 | **.895/.875/.085** |
| 新 base+bg ensemble | 204 板 | .925/.837/.040 | .943/.840/.027 | .946/.800/.028 | .939/.903/.025 | .868/.825/.087 |

（上表为 `model_q` 排序；`model`/`model_mix` 排序下新 base+bg ensemble：real `model` clean_pick **.959** / exact .864，real_r4 `model` **.959** / exact **.935**。）

- 新合并训练（base）在全体与真实板子集都显著超过启发式和旧模型；新模型的 `unrouted` 预测也更准（新 base MAE 4.57 / bg 3.88，旧 4.44；bg 相关系数 +.756 最高，bad AUC 0.837）。
- 超参 GPU 扫描：h96/head32/q_weight1.0/lr.003 反而下降（base model_q .907，bg .907）；h64+8 seeds 最佳，保留 `data/place_gnn_pairwise_r4.npz`（base）与 `data/place_gnn_pairwise_r4_bg.npz`（bg），预测 `data/place_syn_kicad_r4_preds.jsonl` / `..._bg_preds.jsonl`；旧基线备份为 `..._cpu_baseline.*`。
- 433 实板零样本仍未解决：新 base/bg 仍选 final（rs9 分别排第 15 / 13），几何/拥塞特征与唯一 CLEAN 候选 rs9 的矛盾依旧。
- 回归：`cargo test --release --offline` 9 passed。

## Stage 4：加深 GNN + Rust 原生推理（2026-12-19）

### 架构扫描（204 板 / 2754 行，5 folds group-by repo，8 seeds，240 epochs）

在相同数据/超参下把 GCN 从 2 层加深到 3/4 层并测试残差：

| 架构 | all model_q clean/exact/regret | real | real_old | real_r4 | syn | base pool clean/exact/regret | bad AUC |
|---|---|---|---|---|---|---|---|
| L2 base（Stage 3） | .925/.851/.043 | .951/.858/.029 | .959/.820/.028 | .939/.919/.030 | .842/.825/.097 | — | .837（h64 base） |
| L3 | .932/.861/.042 | .959/.870/.030 | .959/.840/.032 | .959/.919/.028 | .842/.825/.084 | .838/.800/.065 | .817 |
| L3 residual | .919/.856/.046 | — | — | — | — | .811/.800/.059 | .807 |
| **L4 residual** | **.932/.866/.043** | **.959/.877/.026** | **.959/.840/.024** | **.959/.935/.029** | .842/.825/.104 | **.865/.825/.068** | .802 |
| heuristic | .888/.812/.086 | .919/.821/.075 | .905/.780/.081 | .939/.887/.066 | .789/.775/.130 | .811/.775/.108 | — |

- 残差在 3 层时下降、4 层时最好；4 层残差在真实板 exact/regret 与 base 池 clean_pick 均为最佳，选定为默认模型。
- 最终模型：全量 2754 行 + 8 seeds + `--layers 4 --residual`，`data/place_gnn.npz`（1.2 MB 未压缩，内嵌进 Rust 二进制）。
- 433 零样本：仍选 final（rs9 排第 5，较 L2 第 15 有改善，但未解决）。

### Rust 原生推理

- `src/gnn.rs` 纯 std 实现 ZIP/Deflate/NPY 读取与 4 层残差 GCN 前向（支持新旧权重 schema），`src/autoplace.rs` 在 RS+final 候选池上直接调用，默认无需 Python/GPU。
- Rust vs Python（`place_rank.py`）对 4 层新模型 33 个 433 候选：排序完全一致，最大绝对差 quality 7.1e-7 / p_bad 5.9e-9 / unr 1.3e-6 / cost_log 6.5e-7。
- 推理耗时（含进程启动与 JSON 解析）：33 候选 0.11 s；2754 行 4.8 s；自动布局内每候选毫秒级。
- Intel UHD 630 缺少 OpenCL/oneAPI/Level Zero 运行时（仅 Vulkan ICD，离线无 Rust Vulkan crate），且 CPU 已足够快，因此不启用 GPU 推理；训练用 RTX 3060 CUDA（训练期间暂停本地大模型服务，完成后恢复）。
- 自动布局端到端：`blinker555` / `regulator7805` / 433 模板全部 `ROUTE: CLEAN`、DRC 0/0/0；`SCULTA_PCB_PLACE_GNN=off` 可回退启发式。
- 布线 GNN 工具与 `autoroute.rs` 中的 route-GNN 钩子已删除（不再用 GNN 布线）。

## Stage 5：特征/关系图升级、数据扩展与 GNN 局部搜索（2026-12-19）

### 特征 v2（46 节点 + 41 标量）与多关系图

- Rust `src/autoplace.rs::placement_feat` 与 Python `place_gnn.py::build_node_features/build_scalar_features` 同步扩到 **46 节点特征 / 41 标量**，并保持 `candidate_row` / `gnn::featurize` 逐项镜像：
  - 节点新增：`foreign_pads_2mm`、`min_pad_gap`（2mm 内跨网焊盘最近间距）、`cong_at_part`（器件铜 bbox 内拥塞）、`cong_escape`（1.5mm 逃逸环带拥塞）、`net_path_cong`（所属网络 L 路径平均拥塞）；
  - 标量新增：板宽高比/器件密度、fanout 统计、`multi_net_frac`、bbox overlap、`cong_over1_frac` / `cong_over2_frac` / `cong_p99`、`min_part_gap`、`fixed_net_frac`。
- 关系图：`build_adjacency(..., relations=3)` 输出 3 个归一化通道——(0) 同网 clique、(1) 强 proximity `<1mm`、(2) 弱 proximity `1–2mm`（每通道 top-10 截断 + 自环，`D^-1/2 (A+I) D^-1/2`）；GCN 每层每关系独立权重 `g{l}_W{r}`。`n_rel=1` 保留旧的合并图。
- 兼容性：npz 保存 `node_names/scalar_names`，Rust `gnn.rs` 与 Python `load_ensemble_npz/place_rank.py` 按名字索引当前特征列，旧 v1 模型仍可加载（已回归验证排序一致）。
- 工具：`tools/refresh_features.py` 复用保留的 `cand.spipe` 用新二进制重算特征（不重布线、保留标签），支持 `/tmp/sculta_kicad*` + `/tmp/sculta_place*`、v2/v3/v3b 板号与 workdir summary 优先映射。

### 数据扩展与严格分组

- 回收旧合成板缺失的 `b17_*` 工作目录：重刷 2747 行（原 r4 2754 行仅排除有歧义的 `k234` 7 行）。
- 新增真实板：
  - `data/place_dataset_kicad_v3.jsonl` → 刷新为 `..._v3_v2.jsonl`：4 板 / 20 行（`k363–k366`）；
  - `data/place_dataset_kicad_v3b.jsonl` → 刷新为 `..._v3b_v2.jsonl`：24 板 / 96 行（`k367–k390`，中等规模板，16 attempts）；
  - 合并 `data/place_dataset_v2_all.jsonl`：**2863 行 / 231 板**（合成 1080 行/40 板 + 真实 1783 行/191 板；clean 1943 / bad 920；attempts: 16×1466, 64×928, 8×175, None×152, 24×142）。
- `place_gnn.py` 新增可选 `--attempt-weight`：按 `sqrt(label_attempts/16)` 裁剪 [0.5,1.5] 加权各损失；实测在 repo 分组下 model_q clean_pick 0.926→0.914、AUC 0.828→0.836，排序略降，默认关闭，仅作实验开关。
- 严格分组：同时报告 `--group-by repo` 与更严格的 `--group-by owner`，并保持 `--group-by board` 仅作诊断。

### CV 结果（2863 行 / 231 板，5 folds，L4 residual h64 pairwise，2 seeds，repo 分组）

| 配置 | bad AUC / acc | unr MAE / corr | clean cost MAE / corr | model_q clean_pick / exact / regret | heuristic | real model_q | real_v3 (28 板) |
|---|---|---|---|---|---|---|---|
| **rel=1（部署）** | .847 / .781 | 3.439 / +.807 | .5565 / +.598 | **.919 / .847 / .038** | .903 / .825 / .086 | .946 / .852 / .023 | .960 / .929 / .029 |
| rel=3 h48 | .844 / .782 | 3.668 / +.759 | **.5132 / +.628** | .892 / .843 / .041 | .903 / .825 / .086 | .912 / .847 / .031 | 1.000 / .964 / .042 |
| rel=1 owner 分组（2767 行子集） | .841 / .788 | 3.457 / +.805 | .6057 / +.471 | .908 / .834 / .040 | .890 / .810 / .085 | — | — |
| 旧 28 特征 rel=1（对照 r4 2754 行） | .816 / .769 | 4.566 / +.661 | .5811 / +.446 | .901 / .842 / .044 | .888 / .812 / .086 | — | — |

- v2 特征显著改善回归/分类（unrouted MAE 4.57→3.44，corr .661→.807，bad AUC .816→.847）与重排（rel=1 model_q clean_pick .901→.926 on 2767-row split；合并后 .919 vs 启发式 .903；真实板 real_v3 .960 vs 启发式 1.000 但 cost_regret .029 vs .098）。
- 3 关系图在 h48 下成本回归最好（cost MAE .513）、但整体重排 clean_pick 低于单通道合并图；单通道图本身已含同网 clique + proximity，故最终部署选择 **L4 residual, h64, rel=1**。
- 部署模型：`data/place_gnn.npz`（全量 2863 行，8 seeds，未压缩 1.29MB；旧模型备份 `data/place_gnn_v1.npz`）。Rust 原生推理与 Python `place_rank.py` 在 120 行样本上最大绝对差：unrouted 2.9e-7、p_bad 1.1e-7、cost_log 1.3e-6、quality 8.4e-7。

### GNN 引导的局部搜索（Rust `auto_place`）

- 在候选池 GNN 重排之后新增 generate-and-rank 束搜索：`mutate_layout`（合法平移 0.5/1/2/3.5/6mm、90/180/270° 旋转、交换两个可移动器件、向邻接质心移动；保证板内且无 bbox 重叠）→ `candidate_row` + `model.score_row` 打分 → 精英 beam 保留（默认 `rounds=6, muts=10, beam=3`；`SCULTA_PCB_AP_GNN_ROUNDS/MUTS/BEAM` 可调，`SCULTA_PCB_AP_GNN_SEARCH=0` 关闭）。
- **启发式一致性门控**（`SCULTA_PCB_AP_GNN_HEUR_GATE`，默认开启）：只有同时满足 `GNN q < 池最优` 且 `真实布局启发式代价 < 池选中布局的启发式代价` 的变异才进入 beam/被采纳。原因：在 6 块 held-out 真实板（k391+ 未入训练）上，无门控搜索 5/6 板铜成本升高（+0.3%～+12%）、1 板把 CLEAN 变成 4 个 DRC 错误——局部变异偏离候选池分布且代理模型误差会被 beam 累积。
- 门控后端到端（16 attempts 布线）：

| 板 | 关（启发式/池重排） | 门控搜索 | 变化 |
|---|---|---|---|
| b0 iharhl/airy | INCOMPLETE 7err, cost 441.62 | 同左, 441.62 | 0 |
| b1 0xmanidev/mani-s-hackpad | CLEAN, 588.01 | 同左, 588.01 | 0 |
| b2 bablokb/pcb-pico-en-control | INCOMPLETE 4err, 435.58 | 同左, 435.52 | 0 |
| b3 cnYui/SimWorld | CLEAN, 124.16 | 同左, 124.16 | 0 |
| b4 gauravmm/HierarchicalPcb | CLEAN, 419.96 | **CLEAN, 411.49** | **-2.0%** |
| b5 ryanhulke/nuclear-fusor | CLEAN, 356.03 | 同左, 356.03 | 0 |

  - 门控版 6 板中 1 板改进、5 板持平、0 板退化；其余板 `accepted=0`（`auto_place` 基线本身已被 polish 到局部最优，局部变异很少同时降低 GNN q 与真实代价）。仍保留门控关闭开关供后续扩充 hard-negative 训练数据后再评估。

### 回归

- `cargo test --release`：10 passed / 0 failed。
- 训练期间暂停 `strata-qwen4-uncensored.service` 释放显存，完成后已重启。
