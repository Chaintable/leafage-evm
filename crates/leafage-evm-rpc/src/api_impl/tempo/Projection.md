# Tempo T14 configurable account history

Tempo mainnet (4217) activates T14 at Unix time 1796742000. Moderato (42431) activates it at 1795532400. To serve configurable account commitments, import the v1.19 writer feed with the usual Leafage importer. Its six-field RLP diffs carry each updated commitment as an ordinary storage row. The group key is the 32-byte namespace below, the slot is `keccak256` of the raw 20-byte account address, and the value is the commitment as a big-endian U256.

Tempo RPC reads the projected slot from the state selected for the request. A missing slot reads as zero. When starting from a post-T14 snapshot, the snapshot must include the projected slots for accounts registered at that height. Subsequent writer diffs carry later updates.
