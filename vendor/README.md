# BSC Tendermint dependencies

The BNB Chain Tendermint fork uses the versions below for its BSC precompiles.
These copies use anyhow for error handling and keep the upstream proof and
encoding logic.

- [ics23 0.6.0](https://crates.io/crates/ics23/0.6.0), Apache-2.0.
  The test vectors and license come from the [crate's source revision](https://github.com/cosmos/ics23/tree/fd93fb21342bafe5088e60b897006bafe1f18d08).
- [prost-amino-derive 0.6.1](https://crates.io/crates/prost-amino-derive/0.6.1),
  Apache-2.0.

The Parlia libraries and timestamp regression test are maintained in
[Chaintable/tendermint-rs-parlia](https://github.com/Chaintable/tendermint-rs-parlia).
The chains crate pins the fork by commit. Keep the two patches above when
updating that revision and run the BSC precompile tests.
