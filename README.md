# leafage-evm

[中文文档](README_cn.md)

leafage-evm is a lightweight EVM executor built with [alloy](https://github.com/alloy-rs/alloy), [revm](https://github.com/bluealloy/revm) and [evm2](https://github.com/alloy-rs/evm2). It focuses on **state queries** (`eth_call`, `estimateGas`, etc.) and does **not store transaction data**. State updates are received via Kafka + S3, rather than P2P synchronization.

## Features

- **Two Node Modes**:
  - **State Node**: Only retains recent block states (default 64 blocks), ~120GiB for ETH mainnet (as of 2026.12)
  - **Archive Node**: Retains complete historical state, ~240GiB for ETH mainnet (as of 2026.12, schema v4)
- **Multi-chain Support**: Ethereum, OP Stack, Arbitrum Orbit, ZKsync, BSC, Cosmos EVM and others; see `--evm-type` below
- **Storage**: RocksDB
- **Database Tooling**: Bulk archive initialization, archive → state migration, compaction and rewind

## Supported Write Node Repositories

Any EVM-compatible chain can potentially be supported. The following chains are currently supported:

| Chain                                         | Repository                                                                                       |
|-----------------------------------------------|--------------------------------------------------------------------------------------------------|
| ETH, Linea                                    | [Chaintable/go-ethereum](https://github.com/Chaintable/go-ethereum)                              |
| AVAX                                          | [Chaintable/avalanchego-x](https://github.com/Chaintable/avalanchego-x)                          |
| OP Stack op-geth: OP, opBNB, Celo, B2, BOB, DBK, Hemi, Katana, Manta, Mantle, Mode, Orderly, Soneium, Unichain, X Layer, Swell | [Chaintable/op-geth](https://github.com/Chaintable/op-geth)                                      |
| Base                                          | [Chaintable/base-reth](https://github.com/Chaintable/base-reth)                                  |
| OP Stack op-reth: HSK, Ink, Lisk, Zora, Cyber | [Chaintable/optimism](https://github.com/Chaintable/optimism)                                    |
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

## Supported JSON-RPC Methods

### eth_*

| Method | Description |
|--------|-------------|
| `eth_call` | Execute a contract call |
| `eth_multiCall` | Batch contract calls, run in sequence |
| `eth_blockNumber` | Get current block number |
| `eth_getBalance` | Get account balance |
| `eth_getBlockByNumber` | Get block by number |
| `eth_getBlockByHash` | Get block by hash |
| `eth_getCode` | Get contract code |
| `eth_getStorageAt` | Get storage slot data |
| `eth_getTransactionCount` | Get account nonce |
| `eth_chainId` | Get chain ID |
| `eth_baseFee` | Get base fee |

### DeBankApi (no namespace prefix)

| Method | Description |
|--------|-------------|
| `version` | Get version info |
| `getAddressNonce` | Get account nonce |
| `getAddressBalance` | Get account balance |
| `getAddressCode` | Get contract code |
| `getStorageAt` | Get storage slot data |
| `contractMultiCall` | Batch contract calls; can run in parallel with `--multicall-parallelism` |
| `simulateTransactions` | Simulate transaction execution |
| `estimateGas` | Estimate gas |
| `getLatestBlock` | Get latest block |
| `getBlockByHeight` | Get block by height |
| `getBlockById` | Get block by hash |
| `blockIsValid` | Validate block |

> **Note**: `eth_getBlockByNumber` and `eth_getBlockByHash` return the block header fields; `transactions` is normally empty. Their `full` argument is ignored. Leafage does not store signed transaction bodies. DeBank block query methods return the block header only.

### pre_*

| Method | Description |
|--------|-------------|
| `pre_traceCall` | Pre-execute call trace |
| `pre_traceMany` | Batch pre-execute traces |

### trace_*

| Method | Description |
|--------|-------------|
| `trace_debankBlock` | Replay a block and return its execution data. Available only on archive nodes of some chains |

## Build

**Requirements**: Rust 1.100+, plus clang/libclang, `protoc` and lld (the packages the [Dockerfile](Dockerfile) installs)

```bash
cargo build --release
```

Docker build:

```bash
docker build -t leafage-evm .
```

## Usage

### Start Server

```bash
RUST_LOG=info ./target/release/leafage-evm standalone \
  --db-path /path/to/db \
  --listen-addr 0.0.0.0:8545 \
  --rpc-addr http://geth:8545 \
  --evm-type mainnet \
  --chain-cfg 1
```

### Main Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `--db-path` | - | Database path (required) |
| `--listen-addr` | 0.0.0.0:8545 | RPC listen address |
| `--rpc-addr` | - | Geth RPC address (for HTTP mode state updates) |
| `--evm-type` | mainnet | EVM type: mainnet/apertum/hyper/zksync/arc/arbitrum/ape/op/base/bsc/cosmos/mantlev2/tempo/citrea/celo/polygon/rsk/hemi/monad/conflux |
| `--evm-custom-config` | - | Extra settings of the chosen EVM type, as JSON (examples below) |
| `--chain-cfg` | 1 | Chain ID |
| `--spec-id` | `255` (automatic) | For Ethereum mainnet and Sepolia, RPC calls follow the block number and timestamp. Mainnet Amsterdam activates at timestamp `1800974423`. An explicit fork ID pins calls at every height to one fork (19 for Osaka, 20 for Amsterdam). |
| `--db-cache` | 2048 | Database cache size (MB) |
| `--diff-depth-limit` | 64 | Block diff depth retained in memory. A deeper reorg needs manual recovery; see [StateManage.md](docs/StateManage.md#reorgs-deeper-than-the-limit) |
| `--catchup-safe-depth` | 0 | S3 catch-up reorg buffer: blocks below the Kafka head backfilled via the exact parent-hash chain instead of the by-number index. 0 disables it (legacy behavior); set above the chain's max reorg depth |
| `--bundle-range-size` | 32 MiB | Target size for combining multiple StateDiff entries into one S3 Range request. A larger single entry is still read alone. Also available on `archive-init` |
| `--catchup-max-lag-secs` | 10 | The node counts as caught up once its newest block is younger than this, or once it has read to the end of the topic. Warm-up and etcd registration wait for it |
| `--archive` | false | Enable archive mode |
| `--archive-schema` | v3 | Schema of a new archive: v1/v2/v3/v4. An existing archive keeps its own schema. `archive-init` accepts it too |
| `--prometheus-addr` | - | Prometheus metrics address |
| `--kafka-s3-config` | - | Path to Kafka + S3 config JSON file |
| `--statediff-key` | by chain | Address state diffs by `state-root` or `block-hash`; see below |
| `--etcd-config` | - | etcd registration config: absolute path of a JSON file, or inline JSON |
| `--meta` | - | `ip:port` that the node registers in etcd |
| `--multicall-parallelism` | 0 | Parallel calls inside one `contractMultiCall` (0 = in sequence) |
| `--evm-exec-concurrency` | 0 | Maximum EVM requests executed at once (0 = unlimited); 2-4 times the core count is recommended |
| `--state-read-concurrency` | 0 | Maximum concurrent state reads (0 = unlimited) |
| `--disable-warmup` | false | Disable the cache warm-up that runs before etcd registration |
| `--max-connections` | 5000 | Maximum concurrent RPC connections |
| `--rpc-timeout` | 10000 | RPC request timeout (ms) |
| `--iterator-timeout-secs` | 0 | Iterator timeout for archive mode (0 = disabled) |
| `--historical-rpc` | - | Historical RPC endpoint for pre-fork queries (e.g., OP pre-bedrock) |
| `--historical-height` | - | Fork height threshold for historical RPC forwarding |
| `--trace-block-rpc` | - | Writer EVM RPC that supplies block bodies; enables `trace_debankBlock` on supported archive nodes |
| `--upstream-url` | - | Upstream RPC. With `--forward-read-precompiles`, the HyperCore node (e.g. `http://localhost:3001/evm`) that answers HyperEVM read precompiles |
| `--forward-read-precompiles` | false | `hyper` only: resolve HyperEVM's HyperCore read precompiles (`0x800..=0x814`) through `--upstream-url` instead of treating them as empty accounts |

For HyperEVM, use `--evm-type=hyper --chain-cfg=999`. Add `--upstream-url` and `--forward-read-precompiles` to resolve the chain's HyperCore read precompiles (`0x800..=0x814`) during `eth_call`, `estimateGas`, `simulateTransactions` and the `pre_*` traces; the state behind them lives in HyperCore and never reaches the EVM archive, so the upstream is always queried at its latest block and forwarded reads in historical simulations are approximate.

For Apertum mainnet, use `--evm-type=apertum --chain-cfg=2786`. Leafage follows Apertum's timestamp-based hardfork schedule; `--spec-id` overrides are not supported.

To expose Prometheus metrics for the read node, set `--prometheus-addr=0.0.0.0:9261` and publish port `9261` from the container. Prometheus scrapes `http://<node-host>:9261/metrics`; metrics include the `chain_id="2786"` label. Metrics are disabled when `--prometheus-addr` is omitted.

Block height metrics: `pipeline_block_num` is the latest applied block; the latest block on disk is `leafage_storage_latest_commit_block` on a State node and `leafage_archive_v4_durable_block` on a v4 archive.

Apertum archive `trace_debankBlock` uses the shared historical replay flow with `--trace-block-rpc=<writer EVM RPC>` and archive storage. It regenerates outputs from the parent state instead of returning stored S3 artifacts. The Apertum replay path implements NativeMinter, FeeManager, RewardManager, and Warp stateful precompiles, including their activation, gas, storage, event, and Warp predicate behavior.

For Cosmos chains, configure additional native precompile addresses with:

```bash
--evm-type=cosmos --evm-custom-config='{"unsupported_precompiles":["0x0000000000000000000000000000000000001000","0x0000000000000000000000000000000000001003"]}'
```

The list defaults to empty and adds to the built-in unsupported addresses and the existing `native_token` option. Direct and nested calls to these addresses return `-39008` (`UnsupportedPrecompile`) so a gateway configured for native fallback can retry the request. Leafage itself does not forward these calls. The list applies at all block heights; the native endpoint must support the requested historical state.

For Celo L2 mainnet, use `--evm-type=celo --chain-cfg=42220`. Execution selects Granite / Isthmus / Jovian at the requested block and includes the CELO native transfer precompile (`0xfd`) and the 64 KiB code limit. This mode reuses OP fee handling; Celo-specific L2 fee distribution and `feeCurrency` / CIP-64 are not yet supported. Select historical L1 execution with `--evm-custom-config='{"execution_mode":"l1"}'`; see [Celo L1 execution](docs/celo-l1.md) for its precompiles, historical fees and verification. Fixed-fork overrides are not accepted.

### Kafka + S3 Configuration

When using Kafka + S3 mode, provide a JSON config file:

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

`bundle_bucket_name` is optional; omit it or leave it empty to keep the legacy per-block S3 path.

Both `standalone` and `archive-init` accept the optional `--statediff-key` flag with values `state-root` or `block-hash`. For example, use `standalone --statediff-key block-hash` when consuming Arb Classic data produced with block-hash keys, or `archive-init --statediff-key block-hash` for archive initialization with the same source bucket, S3 chain ID and version. This is a top-level CLI option, outside the Kafka + S3 JSON configuration. The choice applies to genesis, live consumption, catch-up, restart and parent-hash backfill. Kafka messages are unchanged.

When omitted, the historical default is preserved: S3 chain ID `"999"` uses block hashes; all others use state roots. Explicit values override this default, including on chain 999. The resolved strategy is logged at startup. Match the producer's setting and keep it consistent when resuming the same dataset; chain ID 42161 does not distinguish Classic from Nitro.

Block-hash mode requires a source diff for every block, including genesis and blocks with unchanged/zero state roots. Missing or malformed objects fail the read without falling back to a state-root key. Bundle entries marked as synthesized are rejected before applying any block in the requested range; disable bundle reads to read the original per-block objects, or regenerate the bundle with real diffs. In block-hash mode, each bundled diff must contain either the current and parent state roots or the current and parent block hashes. Mixed pairs are rejected. State-root mode continues to require state roots.

`s3_read_timeout_secs` is a positive integer, defaulting to 20. It sets the AWS SDK operation timeout for GET and LIST calls, including bundle GET/range requests and SDK retries. Response body consumption after `send()` returns is outside this timeout; the SDK's existing stalled-stream protection remains unchanged. Errors propagate to the existing caller handling. `archive-init` uses the same default 20-second operation timeout.

Both `standalone` and `archive-init` accept `--bundle-range-size <MIB>` to tune the compacted StateDiff request size. The limit applies only when grouping multiple entries; a single entry larger than the configured value is fetched by itself.

### etcd registration

`--etcd-config`:

```json
{
  "endpoints": ["http://etcd:2379"],
  "keep_alive_interval_ms": 5000,
  "meta": "10.0.90.11:8659"
}
```

`meta` is the `ip:port` registered in etcd; `--meta` can set it instead.

### CLI Subcommands

| Subcommand | Purpose |
|------------|---------|
| `standalone` | Start the node |
| `archive-init` | Initialize an archive database in bulk from S3 and RPC |
| `db-migrate` | Copy the latest state of a state DB or a v1/v2/v4 archive (`--src-is-archive`) into a new state DB; `--reencode-inverted` re-encodes a legacy archive |
| `compact` | Compact an archive database to reclaim space; not for a state DB |
| `force-compact` | Force bottommost compaction so bulk-loaded SSTs regenerate the prefix bloom / partitioned index |
| `rewind` | Move the committed head to an earlier block; the next start catches up from S3. With `--archive` it also deletes the history above that block. On a state DB it moves the head only and leaves the state on disk as it is; see [ArchiveRewind.md](docs/ArchiveRewind.md) |
| `archive-clear-deleted` | Zero the storage an archive kept for deleted accounts (offline repair) |
| `archive-udt` | Offline tools for schema v3: `convert` (v2 to v3) and `verify` |
| `archive-v4` | Offline tools for schema v4: `convert` (v1/v2/v3 to v4), `verify`, `compact` and `replay-gets` |
| `put-code` | Write contract code missing from an archive (offline repair) |
| `archive-scan` | Read-only scan of an archive column family (forensics/debugging) |

Run `leafage-evm <subcommand> --help` for the full parameter list.

```bash
# Initialize an archive database
RUST_LOG=info ./target/release/leafage-evm archive-init --help

# Convert a v3 archive (the default schema) to v4 first; db-migrate does not read v3
RUST_LOG=info ./target/release/leafage-evm archive-v4 convert \
  --src /path/to/v3/archive --dst /path/to/v4/archive

# Migrate a v1/v2/v4 archive to a state database
# (add --inverted-block-encoding for a v2 archive)
RUST_LOG=info ./target/release/leafage-evm db-migrate \
  --src /path/to/archive/db --src-is-archive \
  --dst /path/to/leafage/db
```

## Benchmark

`leafage-bench` is a CLI tool for benchmarking `eth_call` performance between leafage-evm and geth.

### Build

```bash
cargo build --release -p leafage-bench
```

### Corpus

The benchmark corpus (`bin/leafage-bench/corpus/corpus.json`) is tracked via **Git LFS**. Pull it after cloning:

```bash
git lfs pull
```

### Subcommands

#### `run bench` — Run the benchmark

```bash
./target/release/leafage-bench run bench \
  --corpus bin/leafage-bench/corpus/corpus.json \
  --target http://leafage-evm:8545 \
  --compare http://geth:8545
```

| Parameter | Default | Description |
|-----------|---------|-------------|
| `--corpus` / `-c` | - | Path to the corpus JSON file (required) |
| `--target` | - | Primary RPC endpoint URL (leafage-evm) (required) |
| `--compare` | - | Comparison RPC endpoint URL (geth) |
| `--label` | all | Only run cases with this complexity label: `L1`, `L2`, `L3` |
| `--concurrency` | 10 | Number of concurrent requests per endpoint |
| `--requests` | corpus size | Total requests per endpoint per round |
| `--rounds` | 1 | Number of benchmark rounds |
| `--seed` | - | Shuffle seed for corpus ordering |
| `--output-dir` | - | Directory for export files (`summary.json`, `verbose.json`) |
| `--verbose` | false | Write per-request details to `verbose.json` (requires `--output-dir`) |

#### `inspect` — Inspect the corpus

Print summary statistics of the corpus without running any benchmark:

```bash
./target/release/leafage-bench inspect \
  --corpus bin/leafage-bench/corpus/corpus.json
```

## Documentation

| Document | Description |
|----------|-------------|
| [Architecture.md](docs/Architecture.md) | System architecture, crate structure, key traits |
| [StateManage.md](docs/StateManage.md) | In-memory state tree, fork handling, finalization |
| [StateUpdater.md](docs/StateUpdater.md) | Kafka + S3 and HTTP update modes |
| [Database.md](docs/Database.md) | RocksDB storage layout for state and archive nodes |
| [DataSpec.md](docs/DataSpec.md) | Data format specification for state updates |
| [ArchiveSchemaV3.md](docs/ArchiveSchemaV3.md), [ArchiveSchemaV4.md](docs/ArchiveSchemaV4.md) | Archive schemas v3 (default) and v4 |
| [ArchiveRewind.md](docs/ArchiveRewind.md) | Moving a database back to an earlier block |
| [Deploy](docs/deploy/) | Deployment guide with Docker Compose |

## Architecture

### State Management

leafage-evm manages state using a linked-list structure:

```
Latest Block (Head)
    ↓
Block N-1 diff
    ↓
   ...
    ↓
Block N-63 diff
    ↓
Base State (RocksDB)
```

- Recent 64 block diffs are kept in memory for fast access
- State queries search from top to bottom, falling back to RocksDB
- On new block: push new diff to head, persist oldest diff to RocksDB when exceeding depth limit

### State Update

leafage-evm supports two modes for receiving state updates:

- **Kafka + S3 (Primary)**: Receives block change notifications via Kafka, fetches block info and state diffs from S3
- **HTTP (Fallback)**: Polls `trace_debankBlock` RPC from a modified Geth instance

## Project Structure

```
leafage-evm/
├── bin/leafage-evm/           # CLI entry point
├── crates/
│   ├── leafage-evm-types/     # Type definitions
│   ├── leafage-evm-storage/   # Storage layer (RocksDB, StateTree)
│   ├── leafage-evm-rpc/       # JSON-RPC implementation
│   └── leafage-evm-chains/    # Chain-specific logic (BSC/Cosmos precompiles)
└── docs/                      # Documentation
```

## License

MIT OR Apache-2.0

### Arbitrum Classic

For historical Classic calls, use `--evm-type=arbitrum --evm-custom-config='{"execution_mode":"classic"}'`. See [Classic execution scope and verification](docs/arbitrum-classic.md) for StateDiff configuration, supported calls and the limits of account-state-only simulation. Nitro remains the default.
