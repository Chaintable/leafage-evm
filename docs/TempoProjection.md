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

Pass `--tempo-projection-baseline <manifest.json>` to `archive-init` alongside its usual S3 arguments. Use the same manifest with `standalone --evm-type tempo --chain-cfg <chain-id>` on the resulting archive. A live Kafka/S3 updater checks the feed's chain ID and version. An offline standalone can serve the certified archive directly. The HTTP updater has no versioned projection feed.

An existing post-T14 snapshot can be seeded from a complete trusted commitment export pinned to its tip. Use `commitments` in place of `proof`, containing a JSON object mapping `keccak256(raw20(account))` to its nonzero 32-byte commitment. Completeness is an assertion of the trusted export. The importer checks the pinned header and reconciles existing rows.

```sh
leafage-evm db-migrate --src OLD --dst NEW --tempo-projection-baseline manifest.json
```

Supply the usual source mode and storage engine flags when migrating an archive or an MDBX database. Serve the resulting snapshot with the same manifest. Certified history begins at the baseline. Subsequent blocks must connect by parent hash and match the writer diff's state roots. If a T14 request needs a commitment at an uncovered block, it returns a data-unavailable error. A covered account with no projection row reads as zero.

## Wire format

Within the writer's existing six-field RLP diff, the storage group address is the 32-byte namespace. Each row contains the already-hashed account key and the commitment as a big-endian U256. The writer emits at most one nonempty group per block and one nonzero value per changed account. Account and code rows for the marker belong to the real account. Snapshot copying must preserve storage rows whose group has no corresponding account row.

`standalone --evm-type tempo` attaches a `TempoStorage` view to the existing state tree. Its RPC handler reads the commitment from the block selected by the request. The live updater checks the parent before publishing the block, and `archive-init` performs the same check during ordered import. Snapshot seeding enumerates just the reserved namespace through a Tempo-specific reader.

The projected commitment supports execution and historical queries. Native trie proofs and their account extensions come from the writer. This adapter serves Tempo L1. Independent Zone execution and native Nitro attestation verification are outside its supported scope.
