# leafage-evm

[English](README.md)

leafage-evm 是一个基于 [alloy](https://github.com/alloy-rs/alloy)、[revm](https://github.com/bluealloy/revm) 和 [evm2](https://github.com/alloy-rs/evm2) 实现的轻量级 EVM 执行器。专注于**状态查询**（`eth_call`、`estimateGas` 等），**不存储交易数据**。通过 Kafka + S3 获取状态更新，而非 P2P 同步。

## 特性

- **两种节点模式**：
  - **State 节点**：仅保留最近区块的状态（默认 64 个区块），ETH 主网约 120GiB（截至 2026.12）
  - **Archive 节点**：保留完整历史状态，ETH 主网约 240GiB（截至 2026.12，schema v4）
- **多链支持**：Ethereum、OP Stack、Arbitrum Orbit、ZKsync、BSC、Cosmos EVM 等，见下文 `--evm-type`
- **存储**：RocksDB
- **数据库工具**：Archive 批量初始化、Archive → State 迁移、压缩与回退

## 支持的写节点仓库

任何兼容 EVM 的链都有可能获得支持。目前已支持以下链：

| 链                                             | 仓库                                                                                               |
|-----------------------------------------------|--------------------------------------------------------------------------------------------------|
| ETH, Linea                                    | [Chaintable/go-ethereum](https://github.com/Chaintable/go-ethereum)                              |
| AVAX                                          | [Chaintable/avalanchego-x](https://github.com/Chaintable/avalanchego-x)                          |
| OP Stack op-geth: OP, opBNB, Celo, B2, BOB, DBK, Hemi, Katana, Manta, Mantle, Mode, Orderly, Soneium, Unichain, X Layer, Swell | [Chaintable/op-geth](https://github.com/Chaintable/op-geth)                                      |
| OP Stack op-reth: HSK, Ink, Lisk, Zora, Cyber | [Chaintable/optimism](https://github.com/Chaintable/optimism)                                    |
| Base                                          | [Chaintable/base-reth](https://github.com/Chaintable/base-reth)                                  |
| Arb, Gravity, Plume, Hood, ApeChain           | [Chaintable/nitro](https://github.com/Chaintable/nitro)                                          |
| Gnosis                                        | [Chaintable/erigon](https://github.com/Chaintable/erigon)                                        |
| Bitlayer                                      | [Chaintable/bitlayer-l2](https://github.com/Chaintable/bitlayer-l2)                              |
| Oasys                                         | [Chaintable/oasys-validator](https://github.com/Chaintable/oasys-validator)                      |
| Kava                                          | [Chaintable/kava](https://github.com/Chaintable/kava)                                            |
| RSK (Rootstock)                               | [Chaintable/rskj](https://github.com/Chaintable/rskj)                                            |
| Conflux eSpace                                | [Chaintable/conflux-rust-x](https://github.com/Chaintable/conflux-rust-x)                        |
| Scrl                                          | [Chaintable/go-ethereum-scrl](https://github.com/Chaintable/go-ethereum-scrl)                    |
| Bera                                          | [Chaintable/bera-geth](https://github.com/Chaintable/bera-geth)                                  |
| Story                                         | [Chaintable/story-geth](https://github.com/Chaintable/story-geth)                                |
| Tac                                           | [Chaintable/tacchain](https://github.com/Chaintable/tacchain)                                    |
| Mitosis                                       | [Chaintable/reth-mitosis](https://github.com/Chaintable/reth-mitosis)                            |
| XDC                                           | [Chaintable/XDPoSChain](https://github.com/Chaintable/XDPoSChain)                                |
| Citrea                                        | [Chaintable/citrea](https://github.com/Chaintable/citrea)                                        |
| ZKsync: Lens, Era, Abstract, Sophon           | [Chaintable/zksync-era @ debank](https://github.com/Chaintable/zksync-era/tree/debank)           |
| Cronos zkEVM (Croze)                          | [Chaintable/zksync-era @ chain/croze](https://github.com/Chaintable/zksync-era/tree/chain/croze) |
| Fraxtal                                       | [Chaintable/frax-op-reth](https://github.com/Chaintable/frax-op-reth)                            |
| Ronin                                         | [Chaintable/conduit-op-reth](https://github.com/Chaintable/conduit-op-reth)                      |
| World Chain                                   | [Chaintable/world-chain](https://github.com/Chaintable/world-chain)                              |
| Plasma, Botanix                               | [Chaintable/reth-x](https://github.com/Chaintable/reth-x)                                        |
| BSC                                           | [Chaintable/bsc-x](https://github.com/Chaintable/bsc-x)                                          |
| Core                                          | [Chaintable/core](https://github.com/Chaintable/core)                                            |
| Chiliz                                        | [Chaintable/chiliz-chain-v2](https://github.com/Chaintable/chiliz-chain-v2)                      |
| Morph                                         | [Chaintable/go-ethereum-morph-x](https://github.com/Chaintable/go-ethereum-morph-x)              |
| Taiko                                         | [Chaintable/taiko-geth](https://github.com/Chaintable/taiko-geth)                                |
| Metis                                         | [Chaintable/mvm-x](https://github.com/Chaintable/mvm-x)                                          |
| 0G                                            | [Chaintable/0g-geth](https://github.com/Chaintable/0g-geth)                                      |
| Immutable zkEVM                               | [Chaintable/immutable-geth](https://github.com/Chaintable/immutable-geth)                        |
| Kite                                          | [Chaintable/subnet-evm-kite](https://github.com/Chaintable/subnet-evm-kite)                      |
| Merlin                                        | [Chaintable/cdk-erigon](https://github.com/Chaintable/cdk-erigon)                                |
| Flare                                         | [Chaintable/go-flare-x](https://github.com/Chaintable/go-flare-x)                                |
| Kaia (Klaytn)                                 | [Chaintable/kaia](https://github.com/Chaintable/kaia)                                            |
| WEMIX                                         | [Chaintable/go-wemix](https://github.com/Chaintable/go-wemix)                                    |
| Polygon PoS                                   | [Chaintable/bor](https://github.com/Chaintable/bor)                                              |
| Sonic                                         | [Chaintable/sonic](https://github.com/Chaintable/sonic)                                          |
| Monad                                         | [Chaintable/monad-bft-x](https://github.com/Chaintable/monad-bft-x)                              |
| HyperEVM                                      | [Chaintable/nanoreth](https://github.com/Chaintable/nanoreth)                                    |
| Tempo                                         | [Chaintable/tempo](https://github.com/Chaintable/tempo)                                          |
| Arc                                           | [Chaintable/arc-node](https://github.com/Chaintable/arc-node)                                    |
| Apertum                                       | [Chaintable/avalanchego-x @ apertum](https://github.com/Chaintable/avalanchego-x/tree/apertum)   |

## 支持的 JSON-RPC 方法

### eth_*

| 方法 | 说明 |
|------|------|
| `eth_call` | 执行合约调用 |
| `eth_multiCall` | 批量执行合约调用，按顺序执行 |
| `eth_blockNumber` | 获取当前区块高度 |
| `eth_getBalance` | 获取账户余额 |
| `eth_getBlockByNumber` | 按高度获取区块 |
| `eth_getBlockByHash` | 按哈希获取区块 |
| `eth_getCode` | 获取合约代码 |
| `eth_getStorageAt` | 获取存储槽数据 |
| `eth_getTransactionCount` | 获取账户 nonce |
| `eth_chainId` | 获取链 ID |
| `eth_baseFee` | 获取基础费用 |

### DeBankApi（无命名空间前缀）

| 方法 | 说明 |
|------|------|
| `version` | 获取版本信息 |
| `getAddressNonce` | 获取账户 nonce |
| `getAddressBalance` | 获取账户余额 |
| `getAddressCode` | 获取合约代码 |
| `getStorageAt` | 获取存储槽数据 |
| `contractMultiCall` | 批量合约调用，可用 `--multicall-parallelism` 开启并行 |
| `simulateTransactions` | 模拟交易执行 |
| `estimateGas` | 估算 Gas |
| `getLatestBlock` | 获取最新区块 |
| `getBlockByHeight` | 按高度获取区块 |
| `getBlockById` | 按哈希获取区块 |
| `blockIsValid` | 校验区块有效性 |

> **注意**：`eth_getBlockByNumber` 和 `eth_getBlockByHash` 返回区块头字段，`transactions` 通常为空。它们的 `full` 参数会被忽略。leafage-evm 不存储已签名的交易体。DeBank 区块查询方法仅返回区块头。

### pre_*

| 方法 | 说明 |
|------|------|
| `pre_traceCall` | 预执行调用追踪 |
| `pre_traceMany` | 批量预执行追踪 |

### trace_*

| 方法 | 说明 |
|------|------|
| `trace_debankBlock` | 重放区块并返回其执行数据，仅部分链的 Archive 节点支持 |

## 构建

**环境要求**：Rust 1.100+，以及 clang/libclang、`protoc` 和 lld（即 [Dockerfile](Dockerfile) 中安装的包）

```bash
cargo build --release
```

Docker 构建：

```bash
docker build -t leafage-evm .
```

## 运行

### 启动服务

```bash
RUST_LOG=info ./target/release/leafage-evm standalone \
  --db-path /path/to/db \
  --listen-addr 0.0.0.0:8545 \
  --rpc-addr http://geth:8545 \
  --evm-type mainnet \
  --chain-cfg 1
```

### 主要参数

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `--db-path` | - | 数据库路径（必需） |
| `--listen-addr` | 0.0.0.0:8545 | RPC 监听地址 |
| `--rpc-addr` | - | Geth RPC 地址（用于 HTTP 模式状态更新） |
| `--evm-type` | mainnet | EVM 类型：mainnet/apertum/hyper/zksync/arc/arbitrum/ape/op/base/bsc/cosmos/mantlev2/tempo/citrea/celo/polygon/rsk/hemi/monad/conflux |
| `--evm-custom-config` | - | 所选 EVM 类型的附加配置，JSON 格式（示例见下文） |
| `--chain-cfg` | 1 | 链 ID |
| `--spec-id` | `255`（自动） | ETH 主网和 Sepolia 的 RPC 调用按区块高度和时间戳选择分叉。主网从时间戳 `1800974423` 起启用 Amsterdam。显式指定分叉 ID 会让所有高度的调用固定使用该分叉（19 为 Osaka，20 为 Amsterdam）。 |
| `--db-cache` | 2048 | 数据库缓存大小（MB） |
| `--diff-depth-limit` | 64 | 内存中保留的区块差异深度，更深的重组需要手动恢复，见 [StateManage.md](docs/StateManage.md#reorgs-deeper-than-the-limit) |
| `--catchup-safe-depth` | 0 | S3 catch-up 的 reorg 缓冲深度：靠近 Kafka 链头的这些区块改为沿精确的 parent-hash 链回补，而非按块号索引，避免 reorg 时选错分叉支。0 表示禁用（与旧逻辑完全一致）；应设为大于该链的最大 reorg 深度 |
| `--bundle-range-size` | 32 MiB | 多个 StateDiff entry 合并为一次 S3 Range 请求时的目标大小。单个 entry 超过该值时仍会单独读取；`archive-init` 也支持此参数 |
| `--catchup-max-lag-secs` | 10 | 最新区块距当前时间小于该值，或已读到 topic 末尾时，视为追上。预热和 etcd 注册在追上之后进行 |
| `--archive` | false | 启用归档模式 |
| `--archive-schema` | v3 | 新建 Archive 使用的 schema：v1/v2/v3/v4。已有 Archive 保持自己的 schema。`archive-init` 同样适用 |
| `--prometheus-addr` | - | Prometheus 监控地址 |
| `--kafka-s3-config` | - | Kafka + S3 配置文件路径 |
| `--statediff-key` | 按链决定 | StateDiff 的寻址方式：`state-root` 或 `block-hash`，见下文 |
| `--etcd-config` | - | etcd 注册配置：JSON 文件的绝对路径，或直接传入 JSON |
| `--meta` | - | 节点注册到 etcd 的 `ip:port` |
| `--multicall-parallelism` | 0 | 单个 `contractMultiCall` 内部的并行调用数（0 = 按顺序执行） |
| `--evm-exec-concurrency` | 0 | 同时执行的 EVM 请求上限（0 = 不限），建议为核数的 2–4 倍 |
| `--state-read-concurrency` | 0 | 同时进行的状态读取上限（0 = 不限） |
| `--disable-warmup` | false | 关闭注册到 etcd 之前的缓存预热 |
| `--max-connections` | 5000 | 最大并发 RPC 连接数 |
| `--rpc-timeout` | 10000 | RPC 请求超时时间（毫秒） |
| `--iterator-timeout-secs` | 0 | 归档模式迭代器超时（0 = 禁用） |
| `--historical-rpc` | - | 历史 RPC 端点，用于无法获取 block diff 的区块（如 OP pre-bedrock） |
| `--historical-height` | - | 历史 RPC 转发的分叉高度阈值 |
| `--upstream-url` | - | 上游 RPC。与 `--forward-read-precompiles` 一起使用时，填写负责应答 HyperEVM 读预编译的 HyperCore 节点（如 `http://localhost:3001/evm`） |
| `--forward-read-precompiles` | false | 仅用于 `hyper`：通过 `--upstream-url` 查询 HyperEVM 的 HyperCore 读预编译（`0x800..=0x814`）；关闭时按空账户处理 |
| `--trace-block-rpc` | - | 提供区块体的 writer EVM RPC；配置后，在支持的 Archive 节点上启用 `trace_debankBlock` |

Apertum 主网使用 `--evm-type=apertum --chain-cfg=2786`。Leafage 按 Apertum 的时间戳分叉表选择执行规则，不支持通过 `--spec-id` 固定覆盖分叉。

HyperEVM 使用 `--evm-type=hyper --chain-cfg=999`。加上 `--upstream-url` 和 `--forward-read-precompiles` 后，`eth_call`、`estimateGas`、`simulateTransactions` 和 `pre_*` 追踪会查询该链的 HyperCore 读预编译（`0x800..=0x814`）。这部分状态保存在 HyperCore 中，不会进入 EVM Archive，因此始终按上游的最新区块查询，历史模拟中转发的读取结果是近似值。

读节点 Prometheus 监控使用 `--prometheus-addr=0.0.0.0:9261`，并在容器中发布 `9261` 端口。Prometheus 抓取地址为 `http://<节点主机>:9261/metrics`；指标带有 `chain_id="2786"` 标签。省略 `--prometheus-addr` 时不会启动 metrics 服务。

区块高度指标：`pipeline_block_num` 是已应用的最新高度；已落盘的最新高度，State 节点看 `leafage_storage_latest_commit_block`，v4 Archive 看 `leafage_archive_v4_durable_block`。

Apertum 归档模式的 `trace_debankBlock` 复用共享的历史重放流程，需配置 `--trace-block-rpc=<writer EVM RPC>` 并启用归档存储。它从父区块状态重放区块，支持 NativeMinter、FeeManager、RewardManager 和 Warp 等 stateful precompile。

Cosmos 链可配置额外的原生预编译地址：

```bash
--evm-type=cosmos --evm-custom-config='{"unsupported_precompiles":["0x0000000000000000000000000000000000001000","0x0000000000000000000000000000000000001003"]}'
```

列表默认为空，与内置的不支持地址和原有的 `native_token` 配置共同生效。直接或合约内部调用这些地址时返回 `-39008`（`UnsupportedPrecompile`），由已配置原生节点回退的网关重试；Leafage 自身不转发这些调用。列表对所有区块高度生效，原生节点需支持请求对应的历史状态。

Celo L2 主网使用 `--evm-type=celo --chain-cfg=42220`。执行规则按请求区块选择 Granite / Isthmus / Jovian，包含 CELO 原生转账预编译 `0xfd`，合约代码上限为 64 KiB。费用处理复用 OP；Celo L2 专用的费用分配和 `feeCurrency` / CIP-64 暂不支持。L1 历史执行通过 `--evm-custom-config='{"execution_mode":"l1"}'` 选择，其预编译、历史费用和验证方式见 [Celo L1 execution](docs/celo-l1.md)。不接受固定分叉覆盖参数。

### Kafka + S3 配置

使用 Kafka + S3 模式时，需提供 JSON 配置文件：

```json
{
  "topic": "block-notifications",
  "brokers": "kafka1:9092,kafka2:9092",
  "partition": 0,
  "bucket_name": "state-diffs-bucket",
  "bundle_bucket_name": "compacted-state-diffs-bucket",
  "outer_bucket_name": "block-info-bucket",
  "s3_chain_id": "1",
  "version": "v1",
  "s3_read_timeout_secs": 20
}
```

`bundle_bucket_name` 为可选项；省略或留空时继续使用原有的逐块 S3 读取逻辑。

`standalone` 和 `archive-init` 均支持可选 flag `--statediff-key`，取值为 `state-root` 或 `block-hash`。读取按 block hash 上传的 Arb Classic 数据时，使用 `standalone --statediff-key block-hash`；Archive 初始化使用 `archive-init --statediff-key block-hash`，并配置相同的源 bucket、S3 chain ID 和 version。该参数位于外层 CLI，不放在 Kafka + S3 JSON 配置中。策略覆盖 genesis、实时消费、追赶、重启恢复与 parent hash 回溯；Kafka 消息格式保持不变。

不填写时保留历史行为：S3 chain ID `"999"` 默认使用 block hash，其他链使用 state root；显式配置可覆盖默认值，包括 chain 999。启动日志会输出最终策略。配置需与生产端一致，恢复同一批数据时保持一致；不能通过 42161 区分 Classic 和 Nitro。

block-hash 模式要求每个区块都有真实 diff，包括 genesis、零 root 或 root 未变化的区块。对象缺失或损坏会报错，不会回退到 state root key。若 bundle 中请求范围包含合成的空 diff，会在该范围任何区块写入前报错；可禁用 bundle 读取以使用原始逐块对象，或重新生成包含真实 diff 的 bundle。block-hash 模式下，bundle 中每个 diff 内部的一对哈希必须同为当前和父区块的 state root，或同为当前和父区块的 block hash，混用会报错；state-root 模式仍要求 state root。

`s3_read_timeout_secs` 为正整数，默认 20，设置 AWS SDK 的 GET 和 LIST 操作超时，包括 bundle 的 GET/Range 请求和 SDK 重试。`send()` 返回后读取响应体的时间不计入该超时，由 SDK 自带的 stalled-stream 保护处理。错误交给原有的调用方处理。`archive-init` 使用同样的 20 秒默认值。

`standalone` 和 `archive-init` 均可通过 `--bundle-range-size <MIB>` 调整 compacted StateDiff 的请求大小。该限制只作用于多个 entry 的合并读取；单个 entry 超过配置值时会独立获取。

### etcd 注册

`--etcd-config`：

```json
{
  "endpoints": ["http://etcd:2379"],
  "keep_alive_interval_ms": 5000,
  "meta": "10.0.90.11:8659"
}
```

`meta` 是注册到 etcd 的 `ip:port`，也可以用 `--meta` 单独指定。

### 子命令

| 子命令 | 用途 |
|--------|------|
| `standalone` | 启动节点 |
| `archive-init` | 从 S3 和 RPC 批量初始化 Archive 数据库 |
| `db-migrate` | 把 State 库或 v1/v2/v4 Archive（`--src-is-archive`）的最新状态复制到新的 State 库；`--reencode-inverted` 重编码 legacy Archive |
| `compact` | 压缩 Archive 数据库以回收空间；不能用于 State 库 |
| `force-compact` | 强制 bottommost compaction，重建批量导入 SST 缺失的 prefix bloom / 分区索引 |
| `rewind` | 把已提交的链头移到更早的区块，下次启动时从 S3 补齐。加 `--archive` 时会删除该区块之上的历史；对 State 库只移动链头，已落盘的状态保持原样，见 [ArchiveRewind.md](docs/ArchiveRewind.md) |
| `archive-clear-deleted` | 把 Archive 中已删除账户残留的存储清零（离线修复） |
| `archive-udt` | schema v3 离线工具：`convert`（v2 转 v3）和 `verify` |
| `archive-v4` | schema v4 离线工具：`convert`（v1/v2/v3 转 v4）、`verify`、`compact` 和 `replay-gets` |
| `put-code` | 写入 Archive 中缺失的合约代码（离线修复） |
| `archive-scan` | 只读扫描 Archive 列族（排查用） |

完整参数用 `leafage-evm <子命令> --help` 查看。

```bash
# 初始化 Archive 数据库
RUST_LOG=info ./target/release/leafage-evm archive-init --help

# v3 Archive（默认 schema）先转换为 v4，db-migrate 不读取 v3
RUST_LOG=info ./target/release/leafage-evm archive-v4 convert \
  --src /path/to/v3/archive --dst /path/to/v4/archive

# 把 v1/v2/v4 Archive 迁移为 State 库
# （v2 Archive 需加 --inverted-block-encoding）
RUST_LOG=info ./target/release/leafage-evm db-migrate \
  --src /path/to/archive/db --src-is-archive \
  --dst /path/to/leafage/db
```

## 性能测试

`leafage-bench` 是用于对比 leafage-evm 与 geth 的 `eth_call` 性能的 CLI 工具。

### 构建

```bash
cargo build --release -p leafage-bench
```

### 测试语料库

测试语料库（`bin/leafage-bench/corpus/corpus.json`）通过 **Git LFS** 管理，克隆仓库后执行：

```bash
git lfs pull
```

### 子命令

#### `run bench` — 执行性能测试

```bash
./target/release/leafage-bench run bench \
  --corpus bin/leafage-bench/corpus/corpus.json \
  --target http://leafage-evm:8545 \
  --compare http://geth:8545
```

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `--corpus` / `-c` | - | 语料库 JSON 文件路径（必需） |
| `--target` | - | 主测目标 RPC 地址（leafage-evm）（必需） |
| `--compare` | - | 对比 RPC 地址（geth） |
| `--label` | all | 仅运行指定复杂度的用例：`L1`、`L2`、`L3` |
| `--concurrency` | 10 | 每个端点的并发请求数 |
| `--requests` | 语料库大小 | 每轮每个端点发送的总请求数 |
| `--rounds` | 1 | 测试轮数 |
| `--seed` | - | 语料库随机排序种子 |
| `--output-dir` | - | 输出目录（生成 `summary.json`、`verbose.json`） |
| `--verbose` | false | 将每条请求详情写入 `verbose.json`（需配合 `--output-dir` 使用） |

#### `inspect` — 查看语料库信息

不执行测试，仅输出语料库的统计摘要：

```bash
./target/release/leafage-bench inspect \
  --corpus bin/leafage-bench/corpus/corpus.json
```

## 文档

| 文档 | 说明 |
|------|------|
| [Architecture.md](docs/Architecture.md) | 系统架构、crate 结构、核心 trait |
| [StateManage.md](docs/StateManage.md) | 内存状态树、fork 处理、区块落盘 |
| [StateUpdater.md](docs/StateUpdater.md) | Kafka + S3 和 HTTP 更新模式 |
| [Database.md](docs/Database.md) | RocksDB 存储布局（State/Archive 节点） |
| [DataSpec.md](docs/DataSpec.md) | 状态更新数据格式规范 |
| [ArchiveSchemaV3.md](docs/ArchiveSchemaV3.md)、[ArchiveSchemaV4.md](docs/ArchiveSchemaV4.md) | Archive schema v3（默认）和 v4 |
| [ArchiveRewind.md](docs/ArchiveRewind.md) | 把数据库回退到更早的区块 |
| [Deploy](docs/deploy/) | Docker Compose 部署指南 |

## 架构

### 状态管理

leafage-evm 使用链表结构管理状态：

```
最新区块 (Head)
    ↓
区块 N-1 差异
    ↓
   ...
    ↓
区块 N-63 差异
    ↓
基础状态 (RocksDB)
```

- 最近 64 个区块的差异保存在内存中，提供快速访问
- 状态查询从链表顶部向下搜索，未命中则查询 RocksDB
- 新区块到达时：推入新差异到头部，超过深度限制时将旧差异持久化到 RocksDB

### 状态更新

leafage-evm 支持两种状态更新方式：

- **Kafka + S3（主要方式）**：通过 Kafka 接收区块变更通知，从 S3 获取区块信息和状态差异
- **HTTP（备用方式）**：轮询修改版 Geth 的 `trace_debankBlock` RPC 接口

## 项目结构

```
leafage-evm/
├── bin/leafage-evm/           # CLI 入口
├── crates/
│   ├── leafage-evm-types/     # 类型定义
│   ├── leafage-evm-storage/   # 存储层（RocksDB、StateTree）
│   ├── leafage-evm-rpc/       # JSON-RPC 实现
│   └── leafage-evm-chains/    # 链特定逻辑（BSC/Cosmos 预编译合约）
└── docs/                      # 文档
```

## License

MIT OR Apache-2.0

### Arbitrum Classic

历史 Classic 调用使用 `--evm-type=arbitrum --evm-custom-config='{"execution_mode":"classic"}'`。StateDiff 配置、支持的调用以及仅模拟账户状态的限制见 [Classic execution scope and verification](docs/arbitrum-classic.md)。默认仍为 Nitro。
