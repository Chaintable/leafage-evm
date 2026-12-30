# Migrating chains from revm to evm2

This guide explains how Leafage moves from revm to evm2 and how to migrate one
more chain. Paths are relative to `crates/leafage-evm-rpc/src/api_impl/` unless
stated otherwise.

Every chain moves to evm2, and then revm is removed. Until then both engines
live side by side, and each chain switches when its evm2 executor is ready.
Anything added on the evm2 side must therefore work for every chain.

## The core change: what the executor does

The RPC code has two layers. The RPC flow (`impl<C: ApiCore> Api<C>`) fetches
state, applies overrides, runs calls and builds results for all chains. Each
chain implements `EvmExecutor` and related traits on the shared `ApiImpl`. The
migration changes what the chain is responsible for.

In revm, each chain has its own EVM type (`MainnetEvm`, op-revm, the Tempo
EVM, ...). The revm `EvmExecutor` means "execute this transaction for me":
the chain builds its EVM inside `transact` and `inspect_tx_commit`.

evm2 has one EVM type, `evm2::Evm<Types>`. A chain plugs in its parts when the
EVM is built. The evm2 `EvmExecutor` (`evm2/core.rs`) means "describe your
chain":

| Part | Decides | Method |
|---|---|---|
| `Types` | transaction, spec, EVM and block env extensions, result extension | `type Types` |
| `ExecutionConfig` / `Version` | EIPs and checks (`EvmFeatures`), chain id, gas caps, instruction table | `evm_config` |
| `TxRegistry` | the handler of each transaction type and its hooks | `tx_registry` |
| `PrecompileProvider` | precompiles | `precompiles` |

A chain must implement these four, plus `create_txn_env`, which turns an RPC
request into the chain's transaction. Building the EVM (`new_evm`) and
executing (`transact`, `inspect_tx_commit`, ...) are shared defaults. A chain
overrides them only when its execution path really differs, as zkSync does.

Each revm customization moves into a part. Do not write another EVM:

| Customization | revm | evm2 |
|---|---|---|
| Hardforks, EIP switches | spec + `CfgEnv` | `evm_config` |
| Validation, fees, refunds (Tempo fee tokens, OP deposits, Arbitrum) | custom handler | own handler in `tx_registry`, or `TxHandlerHooks` |
| Precompiles | EVM precompile set | `precompiles` |
| Transaction types and fields | chain `Tx` | `Types::Tx` |
| Opcodes | instruction table | instruction table in `ExecutionConfig` |
| Different execution path (zkSync Era) | branch in `transact` | override `transact` |

The rest of the design follows from this split.

### One EVM per request

Execution is now shared code, so the RPC flow owns the EVM. It calls `new_evm`
once per request and passes `&mut Evm<Self>` to every chain method. A
multicall, a simulation or an estimateGas search builds the EVM once, and its
overlay database serves as the request's read cache.

State overrides and block overrides are applied before `new_evm`, in a
`CacheDB` under the EVM. Whether a transaction's writes persist depends on the
operation:

- `call_tx` (`transact`): writes are discarded. It is used for independent
  calls: eth_call, multicall items and estimateGas probes.
- `transact...commit()` (`inspect_tx_commit`, `apply_pre_execution_changes`):
  writes are kept. It is used for dependent transactions: simulateTransactions
  and pre_traceMany.

`with_call_executor` runs many independent calls on one EVM. Each call must
equal a fresh `transact`, which `call_executor_test::assert_matches_transact`
checks.

### RPC rules are configuration

Simulation rules (skipping the balance, base fee and nonce checks, the RPC gas
cap) are `EvmFeatures` switches, not branches. `ChainCfg` holds them, and
`From<CfgEnv> for ChainCfg` (`core.rs`) converts the node's revm settings for
all chains. With the balance check off, evm2 tops the caller up, so a
simulation never fails on the upfront charge. With fee charging off, the
balance check and the top-up are off as well.

For gas in detail (Leafage's gas logic, revm vs evm2 gas settings and
execution extension points, and each chain's gas rules and how they move to
evm2), see
[Leafage Gas 逻辑梳理 & evm2 迁移](https://debankglobal.sg.larksuite.com/wiki/IZb4w5MjsiBzWJkC3velW5LCgTd).

### Errors are classified, then mapped

`HandlerError` falls into one of three classes:

- an Ethereum invalid transaction (`is_invalid_transaction`);
- the chain's own error (`HandlerError::External` holding `TransactionError`);
- anything else (database, fatal).

The class decides RPC behavior: a contractMultiCall item fails or the whole
request fails, and estimateGas moves its search bounds. Mapping Ethereum
errors is shared code. A chain maps only its own errors, and its halts through
`RpcHalt` (`crates/leafage-evm-types/src/evm2.rs`). Error codes and the
classification are preserved. Texts may differ from revm.

### Coexistence

Both engines read the same database. `StateTypes` (`RevmState` /
`Evm2State`) only chooses the in-memory types. At startup, `runs_on_evm2`
(`core.rs`) picks the evm2 or the revm `ApiBuilder`. `--use-evm2-engine`
forces evm2 on one node. On evm2, `trace_debankBlock` is served for Ethereum
mainnet, Arc and BSC. Another chain whose pipeline uses it must move its
replay to evm2 before it switches: implement `ReplayChain` (its block rules) and
`OutputFormat` (how its Writer writes traces and state diffs) from
`crates/leafage-evm-rpc/src/pipeline/replay.rs`, which does the rest. A chain
whose Writer is a go-ethereum takes `GethFormat` (`pipeline/evm2/`) for the
latter. `pipeline-export` replays Arc and BSC on evm2 and Ethereum on revm.

## Migrating a chain

1. Use the chain's official client, at the release the writer runs, as the
   semantic reference. Port its rules, and do not depend on its execution
   crates.
2. Change the code in place. Keep names, order and control flow, and change
   only what evm2 needs. Code that chains still on revm also use is first
   copied unchanged into `evm2/` in its own commit (see
   [Removing revm](#removing-revm)). Code shared by several chains goes to
   `feat/evm2`, not into a chain PR.
3. Define `Types`. The result extension implements `RpcHalt`. Handler state
   that revm kept in EVM fields or thread-locals moves to the EVM extension.
4. Put the customizations into `evm_config`, `tx_registry` and
   `precompiles`.
5. Classify the chain's errors into `HandlerError` variants or
   `TransactionError`.
6. Implement `EvmExecutor`, `GasFeeHandler`, `TxSetter` and
   `ToJsonRpcError`, and `StateDB<Evm2State>` if the chain has its own
   storage wrapper.
7. Add the chain to `evm2::ApiBuilder` and `runs_on_evm2`.

## Where the risk is

Filling in the trait is mechanical. The risk is matching the execution
semantics of the writer. Every problem the Tempo regression found was of this
kind:

- **Cold access in precompiles.** evm2 precompiles charge cold account access,
  which revm never charged for the top-level frame. Warm accounts exactly as
  the official handler does.
- **Absent accounts read storage as zero.** A precompile account with storage
  but no code must still exist. Give it its marker code in the storage layer,
  below the request cache.
- **Handler order and fee checks.** Keep the reference's step order and fee
  checks, even where evm2's standard hooks differ.
- **Input gas.** Check the available gas before copying precompile input.
- **Request shapes evm2 cannot express**, such as a blob or set-code request
  without `to`. Decide and record each one.

## Verification

- Unit test expectations stay unchanged. Change one only where a type
  changed, and keep the value.
- If the revm version is kept, the builder comparison tests in
  `evm2/build.rs` send the same requests to both entries and compare the full
  JSON responses.
- Dual RPC comparison, for every chain: run two RPCs on real data, one on
  revm (the main image) and one on evm2 (the PR image). Each RPC serves its
  own copy of the same archive, pinned at the same block. Send both the same
  requests: simulateTransactions, contractMultiCall, estimateGas, eth_call
  and pre_traceMany, built from real transactions across every fork boundary,
  each fork phase and a recent run of blocks. Compare the results, gas,
  traces, events and errors.
- Run the chain's regression suite, if it has one, on both images.
- A difference between revm and evm2 is decided by the owner (fix or accept).
  A problem that main already has is recorded, not fixed in the migration.
  The differences and shared bugs of the shared evm2 code are listed in
  [Evm2KnownDifferences.md](Evm2KnownDifferences.md).

## Removing revm

The copies in `evm2/` exist so that revm can later be removed without losing
the history of the original files. A copy is committed unchanged, then
changed in place. The diff of a copy since its copy commit is therefore
exactly the evm2 change to the original file.

While both engines coexist:

- Keep each copy complete and file-for-file with its original, even though
  the code is duplicated. Do not move functions out of a copy to remove the
  duplication.
- A fix made to an original file after the copy must also be made to the
  copy.

When the last chain has moved, for each copied file:

1. Take `git diff <copy commit> HEAD -- evm2/<file>`, rewrite its paths to the
   original file, and check it with `git apply --check`. If an original file
   also gained changes of its own after the copy (for example the
   `runs_on_evm2` switch or the settings conversion), diff the original
   against the copy directly instead.
2. Check that the original has no fix the copy lacks, then `git apply` the
   patch to the original file.
3. Delete the copy.

## Transitional code

Code that exists only while both engines coexist is tagged:

```rust
// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
```

After the copies are applied back, delete the revm-only code (the revm
traits, `RevmState`) and every tagged item.

## Further optimizations

### Already in effect

- evm2 itself: instruction dispatch as one inlined `match` loop per spec
  (selected on stable Rust for x86_64 and aarch64), SIMD jump destination
  analysis, a cache-line aligned stack, pooled interpreter frames and
  transaction slot maps, a pre-warm set that looks up low addresses in a
  bitmap, inspectors that step only the opcodes they ask for, and
  `asm-keccak`.
- Leafage: one EVM per request, whose overlay is also the request's read
  cache, and evm2 bytecode cached by code hash.
- Build: thin LTO with 16 codegen units (reth's `release` profile);
  `x86-64-v3` with `pclmulqdq` on amd64, as in reth's release images; `neoverse-n1` on arm64
  (runs on Graviton2 and later), which reth leaves at the default CPU; and the evm2
  precompile backends `gmp` (modexp) and `p256-aws-lc-rs` (P256VERIFY).
  `c-kzg`, which reth enables, is left off: evm2's own blst code for KZG
  point evaluation precomputes the fixed pairing input and measured about
  twice as fast. A test checks these precompiles against revm's on valid
  and invalid inputs.

### Available through build configuration

| Option | Now | Gain | Cost and risk |
|---|---|---|---|
| `bn254-mcl` (BN254 add, mul and pairing) | off, as in reth | faster BN254 only; matters for chains heavy on zk verifiers | a C++ toolchain in the build image; must give identical results; fastest on x86 with AVX, BMI2 and ADX |
| Turning off `portable` | on, as in reth | CPU-specific code in blst (BLS12-381, KZG) | the gain and the CPU requirement are not verified yet |
| fat LTO, `codegen-units = 1` (reth's `maxperf`, used for its images) | thin LTO, 16 codegen units | on the ETH archive benchmark: `eth_call` CPU −5.6% against thin, the mixed workload the same | cold build 20 → 38 min on 12 cores; the single-threaded LTO step reruns on every build, even with dependencies cached |
| PGO (profile-guided optimization) | off; reth's release images do not use it either | on an ETH archive benchmark (x86), on top of the settings above with fat LTO: `eth_call` CPU −15%, a mixed RPC workload −11%; reth #28646 measured −5% to −16%, the most on Graviton4 | a two-pass build (about one more hour in CI) and a training load that matches production traffic; add once production traffic can be captured for training |
| JIT (`evm2-jit`) | off; reth builds it in by default and turns it on at runtime with `--jit` (off by default) | on the same benchmark, once compilation has caught up: CPU about −10% on top of the stable settings and PGO | LLVM 23 in the build image and a compiler helper process; while the server is saturated, compilation falls behind and competes for CPU; the helper timed out and restarted once per benchmark run; must run with `single_error = false`, otherwise every halt is reported as `OutOfGas` |
| `async` host | off | an execution waiting on a state read suspends instead of holding a thread; pays off only when state is read remotely | none for now: Leafage reads state from a local database, synchronously |

### Aggressive for now, usable once mature

- Tail-call dispatch (`nightly` feature): needs a nightly toolchain for the
  production build.
