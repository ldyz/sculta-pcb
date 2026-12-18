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

纯 numpy/scipy（无需 torch）的 2 层 GCN + mean/max 池化 + 板级标量 MLP，输出 `[unrouted, bad_logit, log_copper_cost, quality]`。支持 pointwise 与 pairwise/listwise quality loss。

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
- 当前 GNN 只是在离线候选池上验证价值，尚未接入默认自动布局流程。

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

### 自动布线 GNN 辅助原型（2026-12-18）

- `src/autoroute.rs` 新增 `SCULTA_PCB_ROUTE_LOG` / `SCULTA_PCB_ROUTE_TAG`：记录每次 `route_attempt`（order/failed/blockers/ops/seconds）及最终 summary。
- 脚本：
  - `tools/route_collect.py`：在真实板 bad 候选布局上运行布线并采日志（`data/route_logs_real.jsonl`，372 布局 / 2764 有效尝试行）。
  - `tools/route_gnn.py`：网级 GCN（网络几何/拥塞/共享器件+bbox 重叠图，pairwise failed-vs-routed 损失）；`train` / `rank` / `eval` / `stats` 子命令，模型 `data/route_gnn.pt`，按 repo 划分 `data/route_splits.json`。
  - `tools/route_eval.py`：用 `SCULTA_PCB_ROUTE_PRIORITY` 对比 default / GNN priority / 启发式 / 随机顺序，支持真实板与 433 候选池。
- 结果：held-out pair acc GNN 0.622(val)/0.568(test) vs HPWL 基线 0.577/0.555；但真实路由测试中模型 priority 未能超过默认（默认 o1 短优先+chain/neighborhood 已很强，失败分数高的网络多为长网络，提前布线反而占通道），433 final 256 attempts 各模式均 unr=1。详见 `tools/ROUTE_GNN_RESULTS.md`。
