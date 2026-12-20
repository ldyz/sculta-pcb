# tools

## 自动布局数据生成与 GNN 基线

两个脚本组成 Stage 1 数据闭环：生成合成板 → 原生自动布局候选 → 原生布线/DRC 打标签 → 训练/评估小 GNN 候选重排器。

### 1) 生成数据 `place_dataset.py`

```bash
# 生成 2/3-IC 合成板（本次实际：32 boards, 12 RS candidates, 16 perturbed hard negatives per base layout）
python3 tools/place_dataset.py gen \
  --boards 32 --candidates 12 --perturb 16 --route-attempts 12 \
  --workers 6 --seed 31 --workdir /tmp/sculta_place_dataset_v1

python3 tools/place_dataset.py analyze data/place_dataset_v1.jsonl
```

输出 JSONL 每行一个布局候选，字段包括：

- 身份：`board_id, tag, perturbed, base_tag, rc`
- 候选布局：`poses, region, nodes`（含 world bbox、pad 数、IC/fixed 标记、节点级间隙/射线特征）、`nets`、`feat`
- 标签：`route_status, unrouted, drc_errors, drc_warnings, drc_unconnected, board_w, board_h, track_len, vias, copper_cost`（`copper_cost = track_len + 8*vias`）

`gen` 会用 `SCULTA_PCB_AP_DUMP_DIR` 抓取原生自动布局 RS 候选和 final 候选，并对前 4 个启发式布局做合法局部扰动（不越界、不 courtyard 重叠）。

#### 重打标签 `relabel`

同一次布局换更多布线尝试（减少标签噪声）：

```bash
python3 tools/place_dataset.py relabel data.jsonl --out data_64.jsonl \
  --route-attempts 64 --workers 6
```

注意：实验发现 12 attempts 标签噪声很大（失败样本重跑 64 attempts 约 45% 变 CLEAN），监督学习前建议用 64 或更高 attempts。

#### 刷新特征 `refresh`

Rust 特征 schema 变化后，保持旧标签、只重跑 `board --no-route` 刷新布局特征：

```bash
python3 tools/place_dataset.py refresh data_64.jsonl --out data_64_f2.jsonl \
  --workdir /tmp/sculta_place_dataset --workers 6
```

### 2) 小 GNN 训练/评估 `place_gnn.py`

可配置深度（`--layers`，默认 2，可到 3/4…，可加 `--residual` 残差与 `--broadcast-global`）的 GCN + mean/max 池化 + 板级标量 MLP，输出 `[unrouted, bad_logit, log_copper_cost, quality]`。支持 pointwise 与 pairwise/listwise quality loss；`--backend auto|numpy|torch`（numpy 无需 torch；torch 可跑 CUDA 或 CPU，`--device auto|cpu|cuda`）。

```bash
python3 tools/place_gnn.py data/place_dataset_v1_64_f2.jsonl \
  --folds 5 --epochs 160 --hidden 32 --head 24 --lr 0.004 \
  --seeds 2 --loss pairwise --q-weight 0.5 --split-seed 12345 \
  --verbose --save-preds data/preds.jsonl
```

评估按 `board_id` 整板 GroupKFold 留出；报告：

- held-out 回归/分类：unrouted MAE/corr、bad AUC/acc、clean copper cost corr
- 完整候选池及基础候选池的 rerank：`clean_pick, exact_best, better_frac, cost_regret`，对比 `heuristic / random / oracle`
- 消融：pointwise vs pairwise、是否含 congestion 特征

### 数据与结果

- 主数据：`data/place_dataset_v1_64_f2.jsonl`（928 行 / 32 板，64-attempt 标签 + congestion 特征）
- 预测：`data/place_v1_64_f2_pairwise_preds.jsonl`
- 详细结果与结论：`tools/PLACE_GNN_RESULTS.md`（pairwise GNN held-out clean_pick 0.968–1.000 vs 启发式 0.903；建议先集成并扩充监督 rerank，再评估 JEPA）

## 依赖与注意

- Rust 侧需重新编译安装带新特征的二进制：`cargo build --release --offline` 后以 `.new` + `mv` 安装到 `~/bin/sculta-pcb`。
- 数据集生成默认在 `/tmp/sculta_place_dataset*`，保留 `cand.spipe` 供 `relabel/refresh` 复用。
- 当前 GNN 已接入默认自动布局流程（`src/autoplace.rs` 在 RS 候选 + polish final 上重排 + 门控局部搜索），运行时由纯 Rust `src/gnn.rs` 原生推理，不需要 Python（见 Stage 4/5）。

## Stage 1b：可部署模型 + 真实 433 板验证

### 导出/推理

```bash
# CV 之后在全部数据上再训练 4 seed ensemble 并保存权重（当前 28 个标量特征 + 标准化裁剪 ±5）
python3 tools/place_gnn.py data/place_dataset_v1_plus_large.jsonl \
  --folds 2 --epochs 160 --hidden 32 --head 24 --lr 0.004 --seeds 1 \
  --loss pairwise --q-weight 0.5 --save-model data/place_gnn_pairwise.npz --full-seeds 4

# 对任意候选 JSONL 重排（按 pred_quality 升序；若含标签还会报 clean_pick 对比）
python3 tools/place_rank.py data/place_gnn_pairwise.npz candidates.jsonl --out ranked.jsonl --top 12
```

- 特征变更（v3）：移除 7 个板级常量标量（`n_parts/n_nets/sqrt_area/pad_density/max_fanout_n/avg_fanout_n/two_pin_frac`），因为候选重排是同板比较，这些常量在跨板推理时会放大 OOD；标准化后节点/标量输入统一裁剪到 ±5。旧 35 标量 npz 与当前 28 标量代码不兼容。
- `place_rank.py` 默认 `--clip 5.0`，输出每候选 `pred_unrouted/pred_p_bad/pred_cost_log/pred_quality/heur`。

### 433 实板候选与零样本结果

- `data/board433_template.spipe`：由 `~/sculta-pcb/ws/events.jsonl` 最终网表重建（49 件/29 网/18.5×33mm，含 `pad_edit` 缩小 USB-C 焊盘和 U1.49 钻孔；DSL 已支持 `pad_edit`）。
- `data/place_dataset_433.jsonl`：433 板 32 RS + final 共 33 候选，256 次布线尝试标签；唯 1 个 CLEAN（rs9，unr=0），final unr=1，启发式 top-1 选 final（非 CLEAN）。模型零样本（v1/v2/v3）都选 final，未选中 rs9：说明仅靠小合成板/大合成板迁移到真实 49 节点密集板仍不足。
- `data/place_dataset_large_v1.jsonl`：433 风格大板 8 块 ×19 候选（28–34×34–36mm，QFN+USB-C+CH340C+SOT-23+晶振/电感/阻容，37–42 节点，64 attempts），40/152 CLEAN；7/8 板有干净候选。
- `data/place_dataset_v1_plus_large.jsonl` = 928 小样本 + 152 大样本 = 1080 行/40 板；v3 held-out：bad AUC 0.879、unrouted corr +0.656；完整池 `model_q` clean_pick 0.868 vs 启发式 0.789（oracle 1.000）；基础池 `model/mix/q` 0.892 vs 启发式 0.811。
- 结论：合成板 held-out 上仍稳定超过启发式，但 433 实板零样本未解决；下一步需要真实/更接近真实板的数据或把学习评分器嵌入搜索/微调，而不是继续纯合成扩量。

### 大板模板生成

```bash
python3 tools/place_dataset.py gen --style large --out data/place_dataset_large_v1.jsonl \
  --boards 8 --candidates 10 --perturb 8 --route-attempts 64 \
  --workers 6 --seed 17 --workdir /tmp/sculta_place_large --sculta ~/bin/sculta-pcb
```

`--style large` 使用 `make_template_large`（QFN-48 MCU + USB-C + CH340C + MCP1703 + 晶振 + 更多阻容/电感；含 USB-C pad_edit 使基线 DRC 干净）；`--style small` 保持原小模板。

## Stage 2：开源 KiCad 真实板采集与训练数据

### KiCad 导入器（Rust 原生）

```bash
# .kicad_pcb → sculta .spipe + 每板嵌入封装目录（支持 v5/v8、顶层/底面器件、仅 2 层铜）
~/bin/sculta-pcb import-kicad board.kicad_pcb --spipe out.spipe --fp-dir out_fp

# 用导入的 spipe 原生建板/布线/DRC（跳过原理图与 ERC）
SCULTA_PCB_FP_EXTRA=/abs/out_fp ~/bin/sculta-pcb board out.spipe --out ws --no-fab --no-schematic
```

### 采集与数据生成

```bash
# GitHub 匿名搜索允许 license 的 repo → data/kicad_candidates.json
python3 tools/kicad_collect.py search --max-repos 700

# 浅克隆 / 扫描导入 / 筛选去重
python3 tools/kicad_collect.py clone --limit 60 --max-size-kb 12000 --min-stars 1 --workers 4
python3 tools/kicad_collect.py scan --workers 8
python3 tools/kicad_dataset.py select --in data/kicad_boards.jsonl --out data/kicad_selected.jsonl

# 真实板 base + 扰动候选数据集，和原生 autoplace hard negatives
python3 tools/kicad_dataset.py gen --in data/kicad_selected_v1.jsonl \
  --out data/place_dataset_kicad.jsonl --limit 36 --perturb 12 --route-attempts 16 --workers 5
python3 tools/kicad_dataset.py ap --in data/kicad_selected_v1.jsonl \
  --out data/place_dataset_kicad_ap.jsonl --max-parts 45 --candidates 5 --route-attempts 8 --workers 5
```

- 真实板标签：相对同板 `base` 的 DRC 类别扣减，并**忽略 `silk*` 类**（丝印压焊盘等 cosmetic 错误不计入 `drc_errors`）；`route_ok = (unrouted==0 and drc_errors==0)`。原始计数保存在 `drc_errors_raw/drc_categories/drc_baseline_categories`。
- 主要数据文件：
  - `data/kicad_boards.jsonl` / `data/kicad_selected*.jsonl`：采集与筛选清单；`data/kicad_selected_v1.jsonl` 为人工选定 36 块（board_id `k000..k035`）。
  - `data/place_dataset_kicad_v2_plus_ap.jsonl`：624 行 / 36 板真实板候选（clean 442 / bad 182）。
  - `data/place_dataset_syn_plus_kicad.jsonl`：合成 1080 行 + 真实 624 行 = 1704 行 / 76 板。
- 合并训练与结果：
  - 模型 `data/place_gnn_pairwise_kicad.npz`；5-fold held-out bad AUC 0.820 / acc 0.799；真实板子集 `model` clean_pick 0.971 vs 启发式 0.800（real-only 训练 `model_q` 0.914 vs 0.800）。
  - 433 实板零样本仍选 final（rs9 排第 11），未解决；详见 `tools/PLACE_GNN_RESULTS.md` Stage 2。

```bash
python3 tools/place_gnn.py data/place_dataset_syn_plus_kicad.jsonl \
  --folds 5 --epochs 160 --hidden 32 --head 24 --lr 0.004 --seeds 2 \
  --loss pairwise --q-weight 0.5 --split-seed 12345 \
  --save-preds data/place_syn_kicad_preds.jsonl \
  --save-model data/place_gnn_pairwise_kicad.npz --full-seeds 4
```

### Stage 3：扩量 + GPU 训练（2026-12-18）

- `import-kicad` 现支持 KiCad 10+ `(net "name")` 语法与多层板展平到 2 层（`src_copper_layers/flattened_inner_layers`）；重扫 1434 个 `.kicad_pcb` 得 883 可导入，`select` 得 493 去重板（新 242）。round4 取 63 板（`k300..k362`）→ `data/place_dataset_kicad_r4.jsonl`（559 行/63 板）。
- 数据：`data/place_dataset_real_kicad_all.jsonl`（164 板/1674 行）、`data/place_dataset_syn_kicad_r4.jsonl`（204 板/2754 行）。
- `place_gnn.py` 新增 `--device auto|cpu|cuda`：PyTorch 后端 `TorchGCN`（`~/.venvs/torch`，torch 2.9.1+cu128，RTX 3060）与 numpy `TinyGCN` 数值/梯度对齐；2195 行训练 27 秒。
- 结果（h64/head24/240 epochs/8 seeds CV，5-fold group-by repo）：新 base `model_q` clean_pick all .925 / real .951 / r4 .939（启发式 .888/.919/.939）；bg all .932 / real .943 / r4 .918；ensemble real `model` .959、r4 exact .935。模型 `data/place_gnn_pairwise_r4.npz`、`data/place_gnn_pairwise_r4_bg.npz`；433 零样本仍选 final，未解决。详见 `tools/PLACE_GNN_RESULTS.md` Stage 3。

```bash
~/.venvs/torch/bin/python tools/place_gnn.py data/place_dataset_syn_kicad_r4.jsonl \
  --device cuda --folds 5 --epochs 240 --hidden 64 --head 24 --lr 0.004 --seeds 8 \
  --loss pairwise --q-weight 0.5 --split-seed 12345 --group-by repo \
  --save-preds data/place_syn_kicad_r4_preds.jsonl \
  --save-model data/place_gnn_pairwise_r4.npz --full-seeds 8
```

## Stage 4：加深 GNN + Rust 原生推理 + 接入自动布局（2026-12-19）

### 模型与训练

- `place_gnn.py` 的 `TinyGCN` / `TorchGCN` 泛化为可配置层数 `--layers N`（默认 2，>=2）、`--residual`（第 2 层起残差连接）、`--broadcast-global`；权重导出为 `g{l}_W / g{l}_b` + `Wh/bh/Wo/bo`（同时支持旧 2 层 `W1..W4` 权重加载）。新增 `--backend auto|numpy|torch`：`--device cpu` 默认用 PyTorch CPU 线程（比 numpy 快很多），无 torch 时回退 numpy；`--device cuda` 仍用 GPU。
- 训练数据 `data/place_dataset_syn_kicad_r4.jsonl`（204 板 / 2754 行）；CV 配置 `--folds 5 --epochs 240 --hidden 64 --head 24 --lr 0.004 --seeds 8 --loss pairwise --q-weight 0.5 --split-seed 12345 --group-by repo`：

| 架构 | all clean_pick/exact/regret | real (162 板) | real_old (100) | real_r4 (62) | syn (40) | base pool (40) |
|---|---|---|---|---|---|---|
| L2 base（Stage 3） | .925/.851/.043 | .951/.858/.029 | .959/.820/.028 | .939/.919/.030 | .842/.825/.097 | — |
| L3 无残差 | .932/.861/.042 | .959/.870/.030 | .959/.840/.032 | .959/.919/.028 | .842/.825/.084 | .838/.800/.065 |
| L3 + residual | .919/.856/.046 | — | — | — | — | .811/.800/.059 |
| **L4 + residual** | **.932/.866/.043** | **.959/.877/.026** | **.959/.840/.024** | **.959/.935/.029** | .842/.825/.104 | **.865/.825/.068** |
| heuristic | .888/.812/.086 | .919/.821/.075 | .905/.780/.081 | .939/.887/.066 | .789/.775/.130 | .811/.775/.108 |

  - 选定 **4 层 + residual**：真实板 exact/regret、base 池 clean_pick（接入自动布局时实际使用的 RS+final 池）都最好；4 层以上收益不明确且更贵。
  - 最终可部署集成：全量 2754 行、8 seeds、`--layers 4 --residual`，保存为**未压缩** `data/place_gnn.npz`（1.2 MB，Rust 原生读取）；嵌入二进制 `include_bytes!("../data/place_gnn.npz")`。
  - 预测文件：`data/place_syn_kicad_r4_l3_preds.jsonl`、`data/place_syn_kicad_r4_l4r_preds.jsonl`。

### Rust 原生推理（零依赖）

- `src/gnn.rs`：不引入任何 crate（仅 std + serde_json），自带 ZIP central-directory、stored/DEFLATE（fixed+dynamic Huffman）解压、`.npy` 解析（f8/f4/i8/i4/b1/u1/i1/U）、特征计算（节点 28 + 标量 28 + 邻接，完全对齐 Python `build_node_features/build_adjacency/build_scalar_features`）、任意层 GCN（残差/全局广播/ensemble 平均）。兼容旧 `W1..W4` 与新 `g{l}_W` 两种 npz schema。
- CLI：`sculta-pcb place-gnn <model.npz|default> <candidates.jsonl> [--out FILE] [--top N]`；`sculta-pcb info` 显示已加载模型与来源（如 `embedded (4 layers, hidden 64, head 24, ensemble 8x, residual=true)`）。
- 模型查找顺序：`SCULTA_PCB_PLACE_GNN`（路径；`0/off/none` 禁用）→ 可执行文件旁 `libs/place_gnn.npz`/`place_gnn.npz`/`../share/sculta-pcb/place_gnn.npz` → `~/.local/share/sculta-pcb/place_gnn.npz` → `./data/place_gnn.npz` → `./place_gnn.npz` → 内嵌模型。
- 数值一致性（Rust vs `place_rank.py`，新 4 层模型，433 的 33 候选）：排序完全一致；最大绝对差 quality `7.1e-7`、p_bad `5.9e-9`、unrouted `1.3e-6`、cost_log `6.5e-7`；旧 2 层模型同样 ~1e-6。
- 速度（原生 CPU，含进程启动与 JSON 解析）：33 候选 **0.11 s**；2754 行整个数据集 **4.8 s**（4 层 8× ensemble）→ 自动布局每板 13 个候选打分是毫秒级，**不需要 GPU**：本机 Intel UHD 630 没有安装 OpenCL/oneAPI/Level Zero 计算运行时（仅 Vulkan ICD，离线 cargo 也无 Vulkan crate），而 CPU 已足够快；训练用 RTX 3060 CUDA（训练期间暂停 `strata-qwen4-uncensored.service` 释放显存，完成后已恢复）。

### 接入 `auto_place`

- `src/autoplace.rs`：收集 RS restarts + coordinate-sweep 的 final 候选，逐候选构造与训练一致的 graph/feature 行，用内嵌 GNN 打分（`pred_quality` 最小者胜出，替换 heuristic best）；`SCULTA_PCB_PLACE_GNN=off` 可回退纯启发式；`SCULTA_PCB_AP_DEBUG=1` 打印 `AP_GNN <tag> q=... p_bad=... unr=... cost=...` 和 `AP_GNN selected <tag>`。
- 端到端：`blinker555`、`regulator7805`、433 模板（`data/board433_template.spipe`）均 `ROUTE: CLEAN`、DRC errors=0/warnings=0/unconnected=0。
- 已知局限：433 零样本仍选 final（rs9 从 L2 第 15 升到第 5，仍未选中唯一 CLEAN 候选）。
- 布线 GNN（`route_collect.py` / `route_gnn.py` / `route_eval.py` / `SCULTA_PCB_ROUTE_LOG` / `SCULTA_PCB_ROUTE_PRIORITY`）已完全移除：负结果，且明确不再用 GNN 辅助布线。

## Stage 5：特征/关系图 v2、数据扩展与 GNN 局部搜索（2026-12-19）

- 特征 v2：节点 46 维 / 标量 41 维（2mm 外网焊盘、`min_pad_gap`、节点拥塞/逃逸环/网络路径拥塞、fanout/密度/拥塞分位等）；`place_gnn.py`、`place_rank.py`、`src/autoplace.rs`、`src/gnn.rs` 同步镜像；npz 保存特征名，按名字映射列，旧 v1 模型兼容。
- 多关系图 `--relations 3`（同网 clique / <1mm / 1–2mm 三通道，`g{l}_W{r}`）；Rust 原生推理支持 `n_rel=1|3`。实测单通道合并图重排更好（clean_pick .919 vs .892），3 关系图成本回归略好（cost MAE .513 vs .556）；部署选 rel=1。
- 工具：`tools/refresh_features.py`（复用 `cand.spipe` 仅刷新特征，保留标签）；新增数据 `data/place_dataset_v2_all.jsonl`（2863 行 / 231 板 = 合成 40 板 + 真实 191 板；v3 4 板 + v3b 24 板新增）。
- `place_gnn.py` 新增 `--attempt-weight`（按 label_attempts 可靠性加权，默认关）；严格分组 `--group-by owner` 与 `repo` 均支持。
- 最终模型 `data/place_gnn.npz`（L4 residual h64 8-seed，全量 2863 行；旧模型备份 `data/place_gnn_v1.npz`）。CV（repo）：bad AUC .847、unrouted MAE 3.439、model_q clean_pick .919 / exact .847 / cost_regret .038（启发式 .903/.825/.086；真实板 .946 vs .932）。
- 自动布局局部搜索：beam generate-and-rank，环境变量 `SCULTA_PCB_AP_GNN_SEARCH/ROUNDS/MUTS/BEAM`；新增启发式一致性门控 `SCULTA_PCB_AP_GNN_HEUR_GATE`（默认开；只接受 GNN q 与真实启发式代价同时改善的变异）。6 板 held-out 端到端：无门控 5/6 铜成本升高且 1 板 CLEAN→4 DRC；门控后 1 板铜成本 -2.0%、5 板持平、0 板退化。
- Rust/Python 预测一致性：quality 最大差 8.4e-7；`cargo test --release` 10 passed。详见 `tools/PLACE_GNN_RESULTS.md` Stage 5。
