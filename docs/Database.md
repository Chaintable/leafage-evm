# Database Storage

This document describes the RocksDB storage layout for State Node and Archive Node modes.

## Overview

State nodes and archives of schema v1 to v3 use RocksDB with these Column Families.
A schema v4 archive keeps its data in files of its own, without RocksDB; see
[ArchiveSchemaV4.md](ArchiveSchemaV4.md).

| Column Family | Description |
|---------------|-------------|
| LatestBlockHash | Stores the latest block hash |
| BlockHashToBlockInfo | Maps block hash → block header |
| BlockNumToBlockHash | Maps block number → block hash |
| AddressToAccount | Maps address → account info |
| AddressToStorage | Maps (address, slot) → storage value |
| HashToCode | Maps code hash → bytecode |

## State Node Storage

State Node only stores the **latest state**. Simple key-value mapping with direct lookup.

### Key Layout

```
AddressToAccount:
  Key:   address (32 bytes)
  Value: RLP(SlimAccount)

AddressToStorage:
  Key:   address (32 bytes) || slot (32 bytes)
  Value: value (32 bytes, big-endian)

HashToCode:
  Key:   code_hash (32 bytes)
  Value: bytecode (variable length)
```

### Lookup

Direct `get()` operation - O(1) for latest state queries.

```
read_account(address):
    return db.get(AddressToAccount, address)

read_storage(address, slot):
    return db.get(AddressToStorage, address || slot)
```

## Archive Node Storage

Archive Node stores **all historical state**: every change of an account or slot is kept as a
version tagged with its block number. The schema decides how:

| Schema | Where the block number is | Historical read |
|--------|---------------------------|-----------------|
| v1 | 32-byte tail of the key, ascending | iterator, `seek_for_prev()` |
| v2 | 32-byte tail of the key, `u64::MAX - block_num`, descending | iterator, `seek()` |
| v3 (default) | RocksDB user-defined timestamp | point `Get` at a timestamp |
| v4 | page files under `<db-path>/v4` | page lookup, no RocksDB |

`--archive-schema` chooses the schema of a new archive; an existing archive keeps its own. See
[ArchiveInvertedBlockEncoding.md](ArchiveInvertedBlockEncoding.md) (v2),
[ArchiveSchemaV3.md](ArchiveSchemaV3.md) and [ArchiveSchemaV4.md](ArchiveSchemaV4.md).

### Key Layout (v1)

```
AddressToAccount:
  Key:   address (32 bytes) || block_num (32 bytes, big-endian)
  Value: RLP(SlimAccount) or empty (for deleted accounts)

AddressToStorage:
  Key:   address (32 bytes) || slot (32 bytes) || block_num (32 bytes, big-endian)
  Value: value (32 bytes, big-endian)

HashToCode:
  Key:   code_hash (32 bytes)
  Value: bytecode (variable length)
```

In v3 the key is `address` or `address || slot` alone, and the block number is the timestamp.
Account values are the same in v1 to v3; v3 stores storage values without leading zeros (zero is
empty).

A write at block N adds one entry. A read of the latest state is a read at the head block and
takes the same path as a historical one. Archives written by early versions can still hold extra
`u64::MAX` entries; reads skip them, and `db-migrate --reencode-inverted` drops them.

### Historical State Lookup with Iterator (v1)

For historical queries, a v1 archive uses RocksDB's `seek_for_prev()`:

```
Query: get account state at block N

Keys in RocksDB (sorted):
  address || block_100 → account_v1
  address || block_200 → account_v2
  address || block_300 → account_v3

seek_for_prev(address || block_250):
  → Returns (address || block_200, account_v2)
  → This is the correct state at block 250
```

#### Why This Works

1. RocksDB keys are sorted lexicographically
2. All versions of same address are grouped together (prefix = address)
3. Within a prefix, entries are sorted by block number
4. `seek_for_prev(key)` finds the largest key ≤ target key
5. Result is the state that was valid at the queried block

### Prefix Extractor Optimization

v1 and v2 archives configure RocksDB prefix extractors for efficient prefix-based operations:

```rust
// AddressToAccount: 32-byte prefix (address)
cf_opts.set_prefix_extractor(SliceTransform::create_fixed_prefix(32));

// AddressToStorage: 64-byte prefix (address + slot)
cf_opts.set_prefix_extractor(SliceTransform::create_fixed_prefix(64));
```

Benefits:
- Bloom filters work at prefix level
- Iterator seeks are optimized within prefix
- Reduces disk I/O for historical queries

## Iterator Tracking

v1 and v2 archives use persistent RocksDB iterators for historical queries. Long-running iterators can block SST file deletion during compaction. v3 and v4 hold no iterators, so this section does not apply to them.

### Iterator Tracker

A background monitor tracks active iterators and enforces timeouts:

```
Environment Variable: ROCKSDB_ITERATOR_TIMEOUT_SECS (default: 0 = disabled)

Timeline:
  0s          → Iterator created, registered with tracker
  timeout     → Iterator marked as timed out, new operations return error
  2x timeout  → Iterator force-released, unregistered from tracker
```

### Lifecycle

```
┌─────────────────────────────────────────────────────────────┐
│                    StateDB Lifecycle                        │
├─────────────────────────────────────────────────────────────┤
│                                                             │
│  db_at(block_id)                                            │
│       │                                                     │
│       ▼                                                     │
│  ┌─────────────────┐                                        │
│  │ Create iterators│ ──► Register with IteratorTracker     │
│  │ (account, storage)                                       │
│  └────────┬────────┘                                        │
│           │                                                 │
│           ▼                                                 │
│  ┌─────────────────┐                                        │
│  │  Query state    │ ◄── Check timeout flag before each op │
│  │  (seek_for_prev)│                                        │
│  └────────┬────────┘                                        │
│           │                                                 │
│           ▼                                                 │
│  ┌─────────────────┐                                        │
│  │    Drop StateDB │ ──► Unregister from tracker           │
│  └─────────────────┘                                        │
│                                                             │
└─────────────────────────────────────────────────────────────┘
```

### Metrics

| Metric | Description |
|--------|-------------|
| `leafage_storage_active_iterators` | Current number of active StateDB instances |
| `leafage_storage_timed_out_iterators` | Iterators marked as timed out |
| `leafage_storage_force_released_iterators` | Cumulative count of force-released iterators |

## Storage Comparison

| Aspect | State Node | Archive Node |
|--------|------------|--------------|
| Storage Size (ETH) | ~120GiB | ~240GiB (schema v4) |
| Historical Queries | Latest only | Any block |
| Key Size (Account) | 32 bytes | 64 bytes (v1/v2); 32 bytes + 8-byte timestamp (v3) |
| Key Size (Storage) | 64 bytes | 96 bytes (v1/v2); 64 bytes + 8-byte timestamp (v3) |
| Lookup Method | Direct get() | seek (v1/v2), get at a timestamp (v3), page lookup (v4) |
| Iterator Usage | No | v1/v2 only |

## RocksDB Configuration

Both modes share optimized RocksDB settings:

```rust
// Write buffer and compaction
opts.set_write_buffer_size(256MB);
opts.set_max_bytes_for_level_base(256MB);
opts.set_max_compaction_bytes(2GB);

// Cache (shared HyperClockCache)
block_opts.set_block_cache(shared_cache);
block_opts.set_cache_index_and_filter_blocks(true);

// Bloom filters
block_opts.set_bloom_filter(10.0, prefix_mode);

// I/O optimization
opts.set_use_direct_io_for_flush_and_compaction(true);
```

### Environment Variables

| Variable | Description |
|----------|-------------|
| `ROCKSDB_MAX_OPEN_FILE` | Max open file descriptors |
| `ROCKSDB_DIRECT_IO` | Enable direct I/O for reads |
| `ROCKSDB_ITERATOR_TIMEOUT_SECS` | Iterator timeout (archive only) |

## Related Documentation

- [Architecture.md](Architecture.md) - Overall system architecture
- [StateManage.md](StateManage.md) - In-memory state tree and fork handling
- [StateUpdater.md](StateUpdater.md) - Kafka + S3 and HTTP update modes
- [DataSpec.md](DataSpec.md) - Data format specification
- [Deploy](deploy/) - Deployment guide with Docker Compose
