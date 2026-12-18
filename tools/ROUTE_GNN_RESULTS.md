# 自动布线 GNN 辅助原型（路由尝试日志 / 网表排序）

日期：2026-12-18  
目录：`/home/julei/sculta-pcb`

## 问题

用户问：自动布线能否也用 GNN 辅助？  
已有 placement GNN 负责在布局候选池中挑更可布通的布局；本原型验证另一个更直接的接口：

> 给定一个已经固定的布局，用 GNN 对网络排序（或预测布线失败风险），能否帮助现有原生 grid A* 顺序布线器提高 CLEAN 率 / 降低 unrouted？

## 实现

### 1. Rust 侧路由尝试日志（`src/autoroute.rs`）

- 新增环境变量：
  - `SCULTA_PCB_ROUTE_LOG=<jsonl>`：每个 `route_attempt` 追加一行 `{tag, attempt, kind, order, routed, failed, blockers, ops, seconds}`，结束时追加一行 summary `{tag, result: true, used, unrouted, nets_failed, best_order, net_count, seconds}`。
  - `SCULTA_PCB_ROUTE_TAG=<tag>`：日志标签。
- 已重新编译并安装到 `/home/julei/bin/sculta-pcb`，`cargo test --release --offline` 9 passed。
- 路由优先级环境变量 `SCULTA_PCB_ROUTE_PRIORITY=<net1,net2,...>` 原有逻辑保留：给定先头顺序，其余网络按名称序补齐，作为 attempt 1。

### 2. 数据采集 `tools/route_collect.py`

- 从真实板布局数据集 `data/place_dataset_real_kicad_all.jsonl` 中挑选带 spipe 候选的 bad 布局，设置 `SCULTA_PCB_FP_EXTRA` 后运行 `sculta-pcb board --no-fab --no-schematic`，预算 8 attempts。
- 支持 `--append` 续采；当前 `data/route_logs_real.jsonl`：
  - **372 个布局（83 块板）/ 2764 个有效尝试行**（另有 372 summary 行；20+ 个 CLEAN 布局只有 attempt 1 且无 failure 标签）。
  - 其中 26 个布局首次尝试即 CLEAN（无失败标签），346 个布局有失败对照。

### 3. 网级 GNN `tools/route_gnn.py`

- 图节点 = 网络（spipe `net NAME: ref.pad,...` 映射到 dataset row 的 `nodes`/`feat`）。
- 节点特征 68 维（48 个网络几何/拓扑特征 + 20 个板级特征）：网络 span/bbox/HPWL、器件数/pad 数/IC 比例、局部铜间距/射线阻挡/外网 pad、共享器件度数、网络 bbox 重叠计数与 Jaccard 重叠、HPWL 排名、板级拥塞标量（`cong_mean/max/p95/overflow*`、`cu_util`、`bbox_util` 等）。
- 边：共享器件的网络（权重 1/(deg-1)）+ 网络 bbox Jaccard 重叠（0.5·IoU），自环后做 `D^-1/2 (A+I) D^-1/2` 对称归一化。
- 模型：2 层 GCN（hidden 64，dropout 0.1）+ 线性输出每个网络的失败风险分数。
- 损失：同一次尝试内 failed 网络 vs routed 网络的 pairwise `softplus(s_r - s_f)`（failed 分数应更高）。
- 划分：按 repo 分组留出（`data/route_splits.json`：train/val/test = 53/12/11 repos，256/54/62 布局；测试板从未参与训练）。
- 训练设备：PyTorch CUDA（`~/.venvs/torch`，RTX 3060）。

### 4. 真实路由器评估 `tools/route_eval.py`

- 对指定 split / tags / 433 候选，分别以 `default`（无 priority）、`model`（GNN 分数降序作为 priority）、`hpwl_desc`、`pins_desc`、`random` 等模式运行 `sculta-pcb board`，预算 16/256 attempts，解析 summary 日志。
- 支持 `--spipe-template` 评估 433 重跑候选池（`/tmp/place433_rerun/scored/{tag}/cand.spipe`）。

## 结果

### 1. 离线失败预测（GNN vs 简单基线）

按 repo 留出，average pairwise accuracy（failed 网络分数高于 routed 网络的比例）：

| 模型 | val (53 布局) | test (59 布局) |
|---|---|---|
| 2 层 GCN（64 hidden，pairwise） | **0.622** | **0.568** |
| 只用 `hpwl_center` 打分 | 0.577 | 0.555 |

- GNN 在 val 上明显超过单一 HPWL 基线，但在 test 上优势很小（0.568 vs 0.555）；不同板子方向不一致：例如 `k302` 板 pair_acc ~0.71，而 `k228`/`k328` 板仅 ~0.2–0.34（这些板上失败网络并不符合"越长越易失败"）。
- 模型主要学到的是"长/大网络更容易在默认短优先顺序里失败"，排序输出与 `hpwl_desc` 高度相似。

### 2. 真实路由评估（held-out test split，attempts=16）

最终在 59 个 held-out 布局（11 个 repo，全部 bad 布局）上对比 `default` 与 GNN priority：

| 模式 | 布局数 | CLEAN | mean unrouted | 相对 default |
|---|---|---|---|---|
| default | 59 | 0/59 | **11.80** | — |
| model priority | 59 | 0/59 | 12.51 | better 0 / worse 6 / tie 53 |

（小样本试跑 18 布局 / attempts=16：default mean_unr 10.89 vs model 11.67，worse 2；`hpwl_desc` 与 model 同样 worse 2 且各布局结果相同。）

### 3. 433 实板

- `data/place_dataset_433_rerun.jsonl`（33 候选，256-attempt 标签：仅 rs9 CLEAN，final unr=1）：
  - attempts=16：`default` / `model` / `hpwl_desc` 在 final 均 unr=2，rs9 均 CLEAN；无差异。
  - attempts=256：final 在 `default` / `model` / `model_asc` / `hpwl_desc` / `pins_desc` / `random` 六种模式下均 unr=1、CLEAN=0（25s 左右），priority 仅改变搜索路径，未找到不同最优结果。

### 4. 顺序上下文代理模型（附加实验，未集成）

- 尝试让每个网络输入附加顺序上下文（位置、前缀冲突/HPWL/重叠加权）预测 `failed` 概率，再在日志中的候选尝试里选预测失败权重（`failed_weight`）最低的尝试：
  - MLP（72 维，含动态特征）val pairwise acc 0.745；在 test 21 布局日志中选出的尝试平均 `failed_weight` 43.95→38.81，但平均 `unrouted` 反而 8.71→11.62，7 胜 10 负 4 平，远低于 oracle 31.57；无法稳定超过默认首尝试。
- 结论：在当前顺序布线器上，简单"预测失败网络 → 提前布线"或"用代理模型选历史尝试"都没有可靠收益。

## 结论与原因分析

**原型结果：当前形式的 GNN 网络排序辅助没有超过现有原生布线器。**

主要原因：

1. **目标方向反了**：默认 `o1` 是 HPWL 升序（短网络先布），在多数板上效果好；默认顺序下 failed 网络多是长/大/高扇出网络（HPWL 高的网络更容易失败），GNN 学到的失败分数排序近似 `hpwl_desc`，把它作为 priority 放到 attempt 1 会让长网络先占通道，实测在 `k211` 等板上从 unr=10 恶化到 17。
2. **priority 的插入方式代价高**：`SCULTA_PCB_ROUTE_PRIORITY` 是 `push_front` 且占用 1 次 attempt 预算；模型 order 往往不如默认 `o1`，反而推迟了默认 heuristics / chain / neighborhood 搜索。
3. **标签与数据规模受限**：现有日志主要来自默认顺序加 guided rip-up chain（8 attempts 下 chain 消耗了大量预算），失败标签强依赖顺序；真正的"顺序质量"学习需要随机/多样化 order 的对照数据（同一布局多种不同 order 的结果）。
4. **默认路由器搜索已较强**：默认 `o1..o4 + 8 random + chain + neighborhood swaps` 在 16/256 次预算内基本覆盖了简单顺序变体；单一 GNN 排序若不与 chain/rip-up 深度结合，很难改变最终最优解。

## 产物

- 脚本：
  - `/home/julei/sculta-pcb/tools/route_collect.py`
  - `/home/julei/sculta-pcb/tools/route_gnn.py`
  - `/home/julei/sculta-pcb/tools/route_eval.py`
- 数据：
  - `/home/julei/sculta-pcb/data/route_logs_real.jsonl`（372 布局 / 2764 有效尝试行）
  - `/home/julei/sculta-pcb/data/route_splits.json`
- 模型：
  - `/home/julei/sculta-pcb/data/route_gnn.pt`
- Rust 修改：
  - `/home/julei/sculta-pcb/src/autoroute.rs`（attempt/summary 日志）

## 后续若要继续（建议）

1. **改训练数据**：对部分训练布局用随机/多样化 priority 顺序（多次不同 order）采日志，学习"给定 order 预测 actual failed / routable"，而不是只从默认 `o1` 失败中推断静态难度。
2. **改接口**：不要让 priority 占用 attempt 1，而是用 GNN 分数参与：
   - 预测 rip-up chain 中应先重排哪个 failed 网络及哪些 blocker；
   - 在邻居/随机候选 order 生成后做快速筛选（surrogate 预测哪些 order 值得真正布线）；
   - 或在 A* 拥塞代价中引入 GNN 预测的冲突/阻塞区域。
3. **结合 placement GNN**：布局阶段的 GNN rerank 已有稳定收益；若注重端到端布线成功率，优先把布线反馈标签（attempts 数/最终 unrouted）加入布局模型，而不是单独优化单个布局内的网络顺序。

## 复现命令

```bash
cd /home/julei/sculta-pcb
# 采日志（首次全量）
python3 tools/route_collect.py --dataset data/place_dataset_real_kicad_all.jsonl \
  --out data/route_logs_real.jsonl --attempts 8 --workers 6 --max-per-board 8 \
  --timeout 150 --append

# 训练网级 GNN
~/.venvs/torch/bin/python tools/route_gnn.py train \
  --logs data/route_logs_real.jsonl --dataset data/place_dataset_real_kicad_all.jsonl \
  --device auto --epochs 160 --hidden 64 --lr 0.002 \
  --out data/route_gnn.pt --splits-out data/route_splits.json

# 在 held-out test 上评估默认顺序 vs 模型 priority
~/.venvs/torch/bin/python tools/route_eval.py --split test --modes default,model \
  --attempts 16 --workers 6 --timeout 240 --out /tmp/route_eval_test.jsonl

# 433 final 256 attempts 对比
~/.venvs/torch/bin/python tools/route_eval.py \
  --dataset data/place_dataset_433_rerun.jsonl \
  --spipe-template '/tmp/place433_rerun/scored/{tag}/cand.spipe' \
  --tags final --modes default,model,model_asc,hpwl_desc,pins_desc,random \
  --attempts 256 --workers 6 --timeout 300 --out /tmp/route_eval_433_final256.jsonl
```
