# State Updater

This document describes how leafage-evm receives and processes state updates.

## Overview

leafage-evm does not perform P2P synchronization. Instead, it receives state updates through two modes:

| Mode | Primary Use | Data Source |
|------|-------------|-------------|
| Kafka + S3 | Production | Kafka notifications + S3 block data |
| HTTP | Development/Fallback | Geth RPC (`trace_debankBlock`) |

## Mode Selection

The updater mode is selected based on CLI parameters:

```
┌─────────────────────────────────────────────────────────────┐
│                    updater_build()                          │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│  kafka_s3_config provided?                                  │
│       │                                                     │
│       ├── Yes ──► KafkaUpdater (primary)                    │
│       │                                                     │
│       └── No ──► rpc_addr provided?                         │
│                      │                                      │
│                      ├── Yes ──► HttpUpdater (fallback)     │
│                      │                                      │
│                      └── No ──► No updater (static state)   │
│                                                             │
└─────────────────────────────────────────────────────────────┘
```

## Kafka + S3 Mode (Primary)

### Architecture

```
┌─────────────────┐     ┌─────────────────┐     ┌─────────────────┐
│     Kafka       │     │       S3        │     │   leafage-evm   │
│                 │     │                 │     │                 │
│  Block change   │     │  - Block info   │     │  KafkaUpdater   │
│  notifications  │────►│  - State diffs  │────►│                 │
│                 │     │                 │     │  StateTree      │
└─────────────────┘     └─────────────────┘     └─────────────────┘
```

### Update Flow

```
┌─────────────────────────────────────────────────────────────┐
│                    Kafka Message Flow                        │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│  1. Receive KafkaBlockChangeNotification                    │
│     └── Contains: new_blocks[] with block hash, parent hash │
│                                                             │
│  2. Fetch block info from S3 (parallel)                     │
│     └── s3://{bucket}/{chain_id}/[{ver}/]{hash}/block       │
│                                                             │
│  3. Fetch state diff from S3 (parallel)                     │
│     └── s3://{bucket}/{chain_id}/[{ver}/]{root}/stateDiff   │
│     └── Skip if state_root unchanged (empty diff)           │
│     └── Chain 999: {hash}/stateDiff, always fetched         │
│                                                             │
│  4. Apply updates to StateTree                              │
│     └── tree.update_block(block_info, block_diff)           │
│                                                             │
│  5. Forget the blocks the database has taken over           │
│                                                             │
└─────────────────────────────────────────────────────────────┘
```

S3 keys are `{chain_id}/[{version}/]{block_hash}/block` for block info and
`{chain_id}/[{version}/]{state_root}/stateDiff` for the state diff. The
`{version}` segment is only present when `version` is set in the config.
State diffs are keyed by state root, so blocks that leave the root unchanged
share one object and are skipped rather than fetched.

HyperEVM (S3 chain `999`) defaults to block-hash addressing: it reports a zero
state root on every block, so its diffs are keyed by `{block_hash}` and fetched
for every block. Use `standalone --statediff-key state-root|block-hash` to
override the chain default, including `block-hash` for Arb Classic. See
`docs/DataSpec.md` for details and `StateDiffKey::resolve()` in
`bin/leafage-evm/src/utils.rs` for default selection.

### Start position

KafkaUpdater keeps no Kafka offset between runs:

```
Startup:
  1. Fetch Kafka watermarks (lowest, latest)
  2. Start consuming at the latest offset
  3. Sync the blocks between the database head and the first
     notification from S3 (bundle/block storage), then follow Kafka
```

The head a node opens on is not always the block it last took from Kafka: a
rewind moves it, a snapshot sets it, and a schema v4 archive opens at its
last flushed block (`docs/ArchiveSchemaV4.md`). An offset that does not
follow the head fails every update, and a valid but old notification can
refer to source objects already deleted by the compactor. Earlier versions
saved the offset of the last persisted block in `offset_dir`; `standalone`
removes that file at start so that a downgraded node does not resume from
it.

For an empty database, initialization follows the same storage preference:
the configured genesis block is read from compacted bundle storage first, with
a fallback to the legacy per-block objects only when the bundle is absent.

### S3 Catch-up

When startup catch-up is required, KafkaUpdater synchronizes from S3:

```
┌─────────────────────────────────────────────────────────────┐
│                    S3 Catch-up Flow                          │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│  Current DB block: N                                        │
│  Target block (from Kafka): M                               │
│                                                             │
│  1. Read compacted bundles in block order                   │
│     ├── Header: read the complete gzip JSON array           │
│     └── StateDiff: grouped Range reads (32 MiB by default)   │
│  2. On the first missing bundle, stop bundle probes         │
│  3. Read that height and all newer blocks from source S3    │
│  4. Apply every block to StateTree                          │
│                                                             │
│  Batch size controlled by: --init-task-queue-size           │
│                                                             │
└─────────────────────────────────────────────────────────────┘
```

Use `--bundle-range-size <MIB>` to tune the grouped Range request size. The
limit applies only to requests containing multiple entries; an oversized
single entry is still read by itself.
After the first missing bundle, retries resume from the in-memory latest block
and use only per-block source reads for the rest of the process.

### Configuration

Kafka + S3 config file (`--kafka-s3-config`):

```json
{
  "topic": "block-notifications",
  "brokers": "kafka1:9092,kafka2:9092",
  "partition": 0,
  "bucket_name": "state-diffs-bucket",
  "bundle_bucket_name": "compacted-state-diffs-bucket",
  "outer_bucket_name": "block-info-bucket",
  "offset_dir": "/path/to/offset",
  "s3_chain_id": "1",
  "version": "v1"
}
```

| Field | Description |
|-------|-------------|
| `topic` | Kafka topic for block change notifications |
| `brokers` | Kafka broker addresses |
| `partition` | Kafka partition to consume |
| `bucket_name` | S3 bucket for state diffs |
| `bundle_bucket_name` | Optional S3 bucket for compacted Header and StateDiff bundles; empty disables bundle reads |
| `outer_bucket_name` | S3 bucket for block info |
| `offset_dir` | No longer used (accepted for existing configurations); the offset file of an earlier version there is removed at start |
| `s3_chain_id` | Chain identifier in S3 paths |
| `version` | Data version in S3 paths |
| `kafka_auth_mode` | `none` (default): plaintext without authentication. `iam`: AWS MSK IAM, SASL/OAUTHBEARER over TLS (MSK port 9098) |
| `kafka_aws_region` | Region that signs MSK IAM tokens. Optional when `AWS_REGION` is set or the brokers are MSK hostnames |

### MSK IAM

With `kafka_auth_mode` set to `iam`, the token is a SigV4-presigned
`kafka-cluster:Connect` URL for `kafka.<region>.amazonaws.com`, built like
the official `aws-msk-iam-sasl-signer` libraries build it. It is signed with
credentials from the AWS default chain and lasts 15 minutes. The region and
the first credentials are resolved before the consumer is created, so a
missing region or role stops the start.

rust-rdkafka hands librdkafka's token refresh request to the application
only while the consumer is polled. The updater calls `fetch_watermarks`
before it first polls, and stops polling while it catches up from S3. So the
updater sets the token itself: once when the consumer is created, then every
5 minutes from a background task. That task also fetches new credentials when
the cached ones expire within 20 minutes. A refresh request that arrives
during a poll is answered from the same cached credentials.

The role needs `kafka-cluster:Connect` on the cluster,
`kafka-cluster:DescribeTopic` and `kafka-cluster:ReadData` on the topic, and
`kafka-cluster:DescribeGroup` on the group `leafage-evm-group-<s3_chain_id>`.

## HTTP Mode (Fallback)

### Architecture

```
┌─────────────────┐     ┌─────────────────┐
│   Modified Geth │     │   leafage-evm   │
│                 │     │                 │
│ trace_debank    │     │  HttpUpdater    │
│ Block RPC       │────►│                 │
│                 │     │  StateTree      │
└─────────────────┘     └─────────────────┘
```

### Update Flow

```
┌─────────────────────────────────────────────────────────────┐
│                    HTTP Polling Flow                         │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│  Loop (every update_interval):                              │
│                                                             │
│  1. Get current block from StateTree                        │
│                                                             │
│  2. Query latest block number from Geth                     │
│     └── eth_blockNumber                                     │
│                                                             │
│  3. If new blocks available:                                │
│     a. Fetch block info and state diff via debank_block     │
│        └── trace_debankBlock(block_id)                      │
│     b. Handle reorg if parent not in StateTree              │
│        └── Walk back to find common ancestor                │
│     c. Apply to StateTree                                   │
│        └── tree.update_block(block_info, block_diff)        │
│                                                             │
└─────────────────────────────────────────────────────────────┘
```

### Reorg Handling

HTTP mode handles chain reorganizations:

```
StateTree:  ... ── Block A ── Block B ── Block C (head)
New chain:  ... ── Block A ── Block B' ── Block C' ── Block D'

Detection:
  1. Fetch Block D' from Geth
  2. Check if parent (C') exists in StateTree
  3. If not, fetch C', check its parent (B')
  4. Continue until finding common ancestor (A)
  5. Apply B', C', D' in order
```

### Configuration

| Parameter | Default | Description |
|-----------|---------|-------------|
| `--rpc-addr` | - | Geth RPC endpoint URL |
| `--update-interval` | 100ms | Polling interval |
| `--diff-depth-limit` | 64 | Max reorg depth to handle |

## Comparison

| Aspect | Kafka + S3 | HTTP |
|--------|------------|------|
| Latency | Lower (push-based) | Higher (polling) |
| Throughput | Higher (parallel S3 fetches) | Lower (sequential) |
| Reliability | Offset persistence, catch-up | Simple polling |
| Infrastructure | Kafka + S3 required | Only Geth RPC |
| Use Case | Production | Development/Fallback |

## Related Parameters

| Parameter | Description |
|-----------|-------------|
| `--kafka-s3-config` | Path to Kafka + S3 config JSON |
| `--rpc-addr` | Geth RPC address for HTTP mode |
| `--update-interval` | HTTP polling interval (ms) |
| `--diff-depth-limit` | Max block diffs in memory / reorg depth |
| `--init-task-queue-size` | Batch size for S3 catch-up (default: 256) |
| `--bundle-range-size <MIB>` | Target size for grouping multiple compacted StateDiff entries into one S3 Range request (default: 32 MiB); oversized single entries are read alone |

## Related Documentation

- [Architecture.md](Architecture.md) - Overall system architecture
- [StateManage.md](StateManage.md) - In-memory state tree and fork handling
- [Database.md](Database.md) - Database storage layout
- [DataSpec.md](DataSpec.md) - Data format specification for S3 and HTTP modes
- [Deploy](deploy/) - Deployment guide with Docker Compose
