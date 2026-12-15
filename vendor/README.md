# BSC Tendermint dependencies

The BNB Chain Tendermint fork uses the versions below for its BSC precompiles.
These copies use anyhow for error handling and keep the upstream proof and
encoding logic.

- [ics23 0.6.0](https://crates.io/crates/ics23/0.6.0), Apache-2.0.
  The test vectors and license come from the [crate's source revision](https://github.com/cosmos/ics23/tree/fd93fb21342bafe5088e60b897006bafe1f18d08).
- [prost-amino-derive 0.6.1](https://crates.io/crates/prost-amino-derive/0.6.1),
  Apache-2.0.

## Parlia timestamps

The `tendermint-rs-parlia` directory contains the two library crates from
[BNB Chain revision 8c21ccbd](https://github.com/bnb-chain/tendermint-rs-parlia/tree/8c21ccbd58a174e07eed2c9343e63ccd00f0fbd5)
under Apache-2.0. This is the same revision previously used through Git.
Only the library sources, manifests, READMEs, license and serialization fixtures
are included.

The fork pins prost-types 0.6 for timestamp conversion. The proto crate uses
its own timestamp type, so its unused dependency is removed. The Tendermint
crate normalizes with prost-types 0.12.6, rejects pre-epoch values as before,
and checks the Chrono range. The wire codec remains prost 0.6 for ICS23 and
Amino compatibility. The remaining edits update num-derive, fix the README
path and remove two redundant enum qualifications for Rust 1.100.

When the fork supports fixed timestamp handling, switch back to the Git
dependency and run the BSC precompile tests before dropping these copies.
