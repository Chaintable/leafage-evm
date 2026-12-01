# Tempo T14 configurable account history

Tempo mainnet (4217) activates T14 at Unix time 1796742000. Moderato (42431) activates it at 1795532400. To serve configurable account commitments, import the v1.19 writer feed with the usual Leafage importer. Its six-field RLP diffs carry each updated commitment as an ordinary storage row. The group key is the 32-byte namespace below, the slot is `keccak256` of the raw 20-byte account address, and the value is the commitment as a big-endian U256.

## Serving a block or interval

Set `LEAFAGE_TEMPO_PROJECTION_MANIFEST` to the path of a trusted local JSON file when starting the Tempo RPC. For a single block, provide these fields.

| Field | Value |
|---|---|
| `chain_id`, `block_number` | Chain ID and baseline height as JSON integers |
| `block_hash`, `state_root` | Hash and native state root of that block |
| `namespace` | `0xde7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8` |
| `projection_version` | `1` |
| `stream_version` | Nonempty identifier for the source writer stream |
| `proof` (before T14) | Native account trie exclusion proof for the already-hashed namespace, as hex-encoded RLP nodes |
| `commitments` (from T14) | Complete map of hashed account keys to nonzero commitment words at the baseline. An empty object certifies an empty set. |

To cover subsequent blocks, add an `archive` object. Obtain every commitment change after the baseline through `end_block` from a trusted canonical writer stream independent of the Leafage database being checked. Group them by hashed slot in ascending height order. For example, this interval has one changed slot (hex strings abbreviated).

```json
{
  "archive": {
    "end_block": 46790534,
    "end_hash": "0x…",
    "changes": { "0x…hashedSlot": [[46790337, "0x…newCommitment"]] }
  }
}
```

Tempo RPC binds each request to its selected block hash and a single manifest version. It checks the canonical hash and reads the actual slot from that block's state. A certified absent commitment reads as zero. An uncovered block, missing registration or stale rotation fails the RPC with code `-39004` and the diagnostic `TEMPO_PROJECTION_DATA_UNAVAILABLE`. Two imports can contain identical block headers even when one omitted a projection row.

For a live feed, extend the interval from trusted writer data and atomically rename the new manifest over the configured path. New requests can then read the newly certified blocks. After a reorg, publish an interval for the new canonical branch. While coverage lags, requests that need a commitment beyond the certified range return `-39004`. The ordinary updater continues to import blocks.

Keep the manifest with the corresponding database backup. Historical reads within an interval also require the canonical block history for that range. Native account trie proofs come from the writer.
