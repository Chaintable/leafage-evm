# Tempo T14 configurable account history

Tempo mainnet (4217) activates T14 at Unix time 1796742000. Moderato (42431) activates it at 1795532400. A T14 Leafage node reads the configurable account commitment at the block selected by the request. It needs a writer feed carrying projection v1 and a manifest identifying a trusted baseline. Gas estimation, successive simulated transactions and independent multicall items share the same persistent base view. Their simulated changes live only within the request.

## Baseline and feed

Select a canonical block before activation and obtain the writer's exclusion proof for the already-hashed namespace. Use the following fields in the manifest. The block hash, state root and proof must come from the same block. The stream version must identify the S3/Kafka feed containing the projection from that baseline onward.

| Field | Value |
|---|---|
| `chain_id`, `block_number` | JSON integers for the serving chain and baseline height |
| `block_hash`, `state_root` | 32-byte hex strings |
| `namespace` | `0xde7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8` |
| `projection_version` | `1` |
| `stream_version` | Actual writer object stream version, as a nonempty string |
| `proof` | Pre-T14 baseline account trie exclusion proof, as an array of hex-encoded RLP nodes |

Run `archive-init` with its usual S3 arguments. It stores the writer's projection as ordinary storage. Supply `--tempo-projection-baseline <manifest.json>` to `standalone --evm-type tempo --chain-cfg <chain-id>` when serving the data.

### Serving an imported archive

For a trusted post-T14 baseline, replace `proof` with `commitments`, the complete map from hashed account keys to nonzero commitment words at the pinned block. An empty object denotes a verified empty set. Use the optional `archive` section to serve a contiguous interval beyond the baseline. For example, a range with one changed slot has the following shape (hex strings abbreviated).

```json
{
  "archive": {
    "end_block": 46790534,
    "end_hash": "0x…",
    "changes": { "0x…hashedSlot": [[46790337, "0x…newCommitment"]] }
  }
}
```

Build this section from the complete sequence of canonical writer diffs after the baseline through `end_block`, inclusive. For each row in the reserved storage group, append its height and new 32-byte value under its already-hashed slot. Entries for each slot are ordered by height. Use an independently verified writer stream as the source. Two imports may have identical canonical blocks while only one contains every projection row.

On open the Tempo reader checks the range's canonical ancestry. At query time it compares the actual local slot at the selected block with the value implied by the baseline and the sparse changes. Missing or stale data returns a data-unavailable error. A covered account without a commitment reads as zero. The archive contains the EVM state used for execution.

### Restoring a snapshot and following the live feed

Use the usual `db-migrate` command when copying a snapshot. To populate a legacy snapshot from a trusted complete commitment export, run the following command on the offline snapshot at the pinned block.

```sh
leafage-evm tempo-seed --db-path SNAPSHOT --db-type rocksdb --manifest manifest.json
```

The command checks the local head and existing rows, then writes missing slots in one batch. It also supports MDBX. Start `standalone` with the same manifest. A versioned Kafka/S3 updater checks the chain ID, stream version and each incoming transition. It stores `tempo-projection.key` in the database directory to authenticate its own coverage metadata across restarts. Keep the file with a backup of that database. Unversioned HTTP updates cannot establish coverage.

## Wire format

Within the writer's existing six-field RLP diff, the storage group address is the 32-byte namespace. Each row contains the already-hashed account key and the commitment as a big-endian U256. The writer emits at most one nonempty group per block and one nonzero value per changed account. Account and code rows for the marker belong to the real account. Snapshot copying must preserve storage rows whose group has no corresponding account row.

`standalone --evm-type tempo` attaches a `TempoStorage` view to the existing state tree. Its RPC handler reads the commitment from the block selected by the request. The live updater checks the parent before publishing the block. Snapshot seeding enumerates just the reserved namespace through a Tempo-specific reader.

The projected commitment supports execution and historical queries. Native trie proofs and their account extensions come from the writer. This adapter serves Tempo L1. Independent Zone execution and native Nitro attestation verification are outside its supported scope.
