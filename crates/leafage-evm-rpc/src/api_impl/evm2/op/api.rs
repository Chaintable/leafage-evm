//! `EvmExecutor`, `GasFeeHandler`, `TxSetter`, and `ToJsonRpcError` implementations
//! for OP Stack (`--evm-type=op`, `Bedrock`..`Lagoon`) and OP Mainnet pre-Bedrock
//! (`l2geth` OVM 2.0 Istanbul and Berlin) on `evm2`.

use crate::api_impl::api_impl::NoneEvmCustomConfig;
use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::{
    ApiCore, Evm, EvmExecutor, GasFeeHandler, Spec, ToJsonRpcError, Tx, TxSetter,
};
use crate::api_impl::evm2::mainnet::evm::create_mainnet_txn_env;
use crate::error::{invalid_params_rpc_err, rpc_error_with_code};
use alloy::consensus::transaction::Recovered;
use alloy::primitives::U256;
use evm2::{
    config::ExecutionConfig,
    env::BlockEnvExt,
    evm::DynDatabase,
    precompile::PrecompileProvider,
    registry::{HandlerResult, TxRegistry},
    SpecId, TxResult, Version,
};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::op::{
    evm2::{
        new_op_evm, op_execution_config, op_tx_registry, OpEvm2Precompiles, OpEvm2Spec, OpEvmTypes,
        OpInvalidTransaction, OpTxEnvelope,
    },
    legacy::OVM_FEE_WALLET,
};
use leafage_evm_types::{BlockInfo, CallRequest, DebankErrorCode, OpSpecId};

pub(crate) type OpEvm2ApiImpl<DB> = ApiImpl<DB, OpSpecId, NoneEvmCustomConfig>;

/// Normalizes a `CallRequest` into a `l2geth` 1.9 legacy type-0 request for pre-Bedrock
/// OP Mainnet blocks **before** `create_mainnet_txn_env` runs.
///
/// Validates fee-field combinations identically to `ensure_fees` (so conflicting
/// `gasPrice` + `maxFeePerGas` still return `Invalid fee parameters`), resolves the
/// maximum fee price (`max_fee_per_gas.unwrap_or(block_env.basefee)` for EIP-1559/4844
/// requests, `gas_price.unwrap_or(0)` for legacy requests), and strips typed fields
/// (`access_list`, `blob_*`, `sidecar`, `authorization_list`, `max_*`) so typed contract
/// creation requests reach pre-Bedrock execution / whitelist checks instead of failing
/// typed-envelope construction.
fn normalize_legacy_request(
    mut request: CallRequest,
    block_env: &BlockEnvExt,
) -> RpcResult<CallRequest> {
    let resolved_gas_price: u128 = match (
        request.inner.gas_price,
        request.inner.max_fee_per_gas,
        request.inner.max_priority_fee_per_gas,
        request.inner.max_fee_per_blob_gas,
    ) {
        (gas_price, None, None, None) => gas_price.unwrap_or(0),
        (None, max_fee_per_gas, _max_priority_fee_per_gas, None)
        | (None, max_fee_per_gas, _max_priority_fee_per_gas, Some(_)) => {
            max_fee_per_gas.unwrap_or_else(|| block_env.basefee.saturating_to())
        }
        _ => return Err(invalid_params_rpc_err("Invalid fee parameters")),
    };

    request.inner.transaction_type = None;
    request.inner.gas_price = Some(resolved_gas_price);
    request.inner.max_fee_per_gas = None;
    request.inner.max_priority_fee_per_gas = None;
    request.inner.max_fee_per_blob_gas = None;
    request.inner.access_list = None;
    request.inner.blob_versioned_hashes = None;
    request.inner.sidecar = None;
    request.inner.authorization_list = None;
    Ok(request)
}

impl<DB> OpEvm2ApiImpl<DB> {
    #[inline]
    fn resolve_block_spec(&self, block_env: &BlockEnvExt) -> OpEvm2Spec {
        OpEvm2Spec::resolve(
            self.evm_cfg.cfg.chain_id,
            block_env.number.saturating_to(),
            block_env.timestamp.saturating_to(),
            self.evm_cfg.cfg.spec,
        )
    }

    #[inline]
    fn effective_block_env(spec: OpEvm2Spec, mut block_env: BlockEnvExt) -> BlockEnvExt {
        if spec.is_legacy() {
            block_env.beneficiary = OVM_FEE_WALLET;
            block_env.difficulty = U256::ZERO;
        }
        block_env
    }
}

impl<DB: Sync + Send + 'static> GasFeeHandler for OpEvm2ApiImpl<DB> {}

impl<DB> EvmExecutor for OpEvm2ApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Types = OpEvmTypes;
    type TransactionError = OpInvalidTransaction;

    fn evm_config(&self, block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
        let spec = self.resolve_block_spec(block_env);
        let mut version = Version::new(SpecId::from(spec));
        self.evm_cfg.cfg.apply(&mut version);
        (spec, op_execution_config(spec, version))
    }

    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        op_tx_registry(spec)
    }

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
        Box::new(OpEvm2Precompiles::new(spec))
    }

    fn new_evm(&self, block_env: BlockEnvExt, db: impl DynDatabase + 'static) -> Evm<Self> {
        let (spec, config) = self.evm_config(&block_env);
        let block_env = Self::effective_block_env(spec, block_env);
        new_op_evm(
            spec,
            config,
            block_env,
            self.tx_registry(spec),
            db,
            OpEvm2Precompiles::new(spec),
        )
    }

    fn create_txn_env(
        &self,
        _block: &BlockInfo,
        mut request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>> {
        if evm.config_spec_id().is_legacy() {
            request = normalize_legacy_request(request, evm.block())?;
        }
        let cfg = &self.evm_cfg.cfg;
        let base = create_mainnet_txn_env(cfg, request, evm, cfg.chain_id)?;
        let (inner, caller) = base.into_parts();
        Ok(Recovered::new_unchecked(
            OpTxEnvelope::from_ethereum(inner),
            caller,
        ))
    }

    fn transact(
        &self,
        evm: &mut Evm<Self>,
        mut tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        tx.inner_mut().set_read_only(true);
        evm.call_tx(&tx)
    }
}

impl TxSetter for OpTxEnvelope {
    #[inline]
    fn set_gas_limit(&mut self, gas_limit: u64) {
        OpTxEnvelope::set_gas_limit(self, gas_limit);
    }
}

impl ToJsonRpcError for OpInvalidTransaction {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        rpc_error_with_code(DebankErrorCode::EvmFailed as i32, self.to_string())
    }
}

impl<DB> ApiCore for OpEvm2ApiImpl<DB> where DB: Sync + Send + 'static {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::evm2::core::{call_executor_test::assert_matches_transact, ChainCfg};
    use crate::api_impl::op::build_op_custom_config;
    use alloy::eips::eip7825::MAX_TX_GAS_LIMIT_OSAKA;
    use alloy::primitives::Address;
    use alloy::rpc::types::{TransactionInput, TransactionRequest};
    use evm2::{
        bytecode::Bytecode,
        evm::{DatabaseRef, DbRef, InMemoryDB},
        interpreter::InstrStop,
        registry::HandlerError,
        AccountInfo, EvmFeatures,
    };
    use evm2_inspectors::tracing::TracingInspectorConfig;
    use leafage_evm_chains::op::{
        legacy::{not_whitelisted_output, whitelist_key, OVM_DEPLOYER_WHITELIST},
        mainnet::OP_MAINNET_CHAIN_ID,
        schedule::{
            BOB_CHAIN_ID, CYBER_CHAIN_ID, FRAXTAL_CHAIN_ID, KATANA_CHAIN_ID, MANTA_CHAIN_ID,
            MODE_CHAIN_ID, SONEIUM_CHAIN_ID, UNICHAIN_CHAIN_ID, WORLD_CHAIN_ID,
        },
    };
    use leafage_evm_types::{Bytes, CfgEnv};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    const RISE: &str = r#"{"op_spec_id":"Jovian","limit_contract_code_size":262144,"limit_contract_initcode_size":524288}"#;
    const METIS: &str =
        r#"{"limit_contract_code_size":2457600,"limit_contract_initcode_size":"unlimited"}"#;

    fn block(number: u64, timestamp: u64) -> BlockEnvExt {
        BlockEnvExt {
            number: U256::from(number),
            timestamp: U256::from(timestamp),
            gas_limit: U256::from(1_000_000_000u64),
            ..Default::default()
        }
    }

    fn chain_cfg(json: &str) -> ChainCfg<OpSpecId> {
        let mut cfg: CfgEnv<OpSpecId> = build_op_custom_config(Some(json)).unwrap();
        cfg.disable_balance_check = true;
        cfg.disable_eip3607 = true;
        cfg.disable_base_fee = true;
        cfg.disable_block_gas_limit = true;
        cfg.tx_gas_limit_cap = Some(1_000_000_000);
        cfg.into()
    }

    fn op_mainnet_cfg() -> ChainCfg<OpSpecId> {
        let mut cfg = CfgEnv::new_with_spec(OpSpecId::KARST);
        cfg.chain_id = OP_MAINNET_CHAIN_ID;
        cfg.disable_base_fee = true;
        cfg.tx_gas_limit_cap = Some(50_000_000);
        cfg.into()
    }

    fn api(cfg: ChainCfg<OpSpecId>) -> OpEvm2ApiImpl<()> {
        OpEvm2ApiImpl::<()>::new(
            (),
            cfg,
            None,
            None,
            None,
            None,
            false,
            false,
            String::new(),
            0,
            None,
            None,
            None,
        )
    }

    #[test]
    fn mainnet_spec_and_legacy_dispatch_follow_the_block() {
        let op = api(op_mainnet_cfg());
        for (block_env, expected) in [
            (block(1_000_000, 1_630_000_000), OpEvm2Spec::LegacyIstanbul),
            (block(3_950_000, 1_640_000_000), OpEvm2Spec::LegacyBerlin),
            (block(105_235_062, 1_686_068_901), OpEvm2Spec::LegacyBerlin),
            (
                block(105_235_063, 1_686_068_903),
                OpEvm2Spec::Op(OpSpecId::REGOLITH),
            ),
            (
                block(114_696_812, 1_704_992_401),
                OpEvm2Spec::Op(OpSpecId::CANYON),
            ),
            (
                block(135_603_811, 1_746_806_399),
                OpEvm2Spec::Op(OpSpecId::HOLOCENE),
            ),
            (
                block(135_603_812, 1_746_806_401),
                OpEvm2Spec::Op(OpSpecId::ISTHMUS),
            ),
            (
                block(153_963_812, 1_783_526_401),
                OpEvm2Spec::Op(OpSpecId::KARST),
            ),
        ] {
            let (spec, exec_cfg) = op.evm_config(&block_env);
            assert_eq!(spec, expected);
            assert_eq!(exec_cfg.version().tx_gas_limit_cap, 50_000_000);
            assert!(!exec_cfg.version().feature(EvmFeatures::BALANCE_TOP_UP));
        }
    }

    #[test]
    fn scheduled_and_unscheduled_chains_follow_forks_and_consensus_gas_cap() {
        let head = block(60_000_000, 1_794_801_723);
        for (chain_id, block_env, expected_spec, expected_cap) in [
            (
                SONEIUM_CHAIN_ID,
                block(1_932_625, 1_737_000_001),
                OpSpecId::GRANITE,
                u64::MAX,
            ),
            (
                SONEIUM_CHAIN_ID,
                block(25_195_825, 1_783_526_401),
                OpSpecId::KARST,
                MAX_TX_GAS_LIMIT_OSAKA,
            ),
            (
                UNICHAIN_CHAIN_ID,
                block(6_251_642, 1_737_000_001),
                OpSpecId::HOLOCENE,
                u64::MAX,
            ),
            (
                UNICHAIN_CHAIN_ID,
                block(52_778_042, 1_783_526_401),
                OpSpecId::KARST,
                MAX_TX_GAS_LIMIT_OSAKA,
            ),
            (CYBER_CHAIN_ID, head, OpSpecId::HOLOCENE, u64::MAX),
            (FRAXTAL_CHAIN_ID, head, OpSpecId::ISTHMUS, u64::MAX),
            (
                MODE_CHAIN_ID,
                block(30_000_000, 1_770_000_001),
                OpSpecId::JOVIAN,
                u64::MAX,
            ),
            (
                MODE_CHAIN_ID,
                block(30_000_000, 1_785_000_001),
                OpSpecId::KARST,
                MAX_TX_GAS_LIMIT_OSAKA,
            ),
            (
                BOB_CHAIN_ID,
                block(30_000_000, 1_790_000_001),
                OpSpecId::JOVIAN,
                u64::MAX,
            ),
            (
                WORLD_CHAIN_ID,
                block(30_000_000, 1_790_000_001),
                OpSpecId::KARST,
                MAX_TX_GAS_LIMIT_OSAKA,
            ),
            (
                MANTA_CHAIN_ID,
                block(10_059_354, 1_794_817_499),
                OpSpecId::ISTHMUS,
                u64::MAX,
            ),
            (
                KATANA_CHAIN_ID,
                block(43_436_389, 1_790_179_200),
                OpSpecId::JOVIAN,
                u64::MAX,
            ),
            (
                KATANA_CHAIN_ID,
                block(43_436_390, 1_790_179_201),
                OpSpecId::KARST,
                MAX_TX_GAS_LIMIT_OSAKA,
            ),
            // Unscheduled chain keeps configured Karst spec & cap at every height.
            (
                8453,
                block(153_963_811, 1_783_526_399),
                OpSpecId::KARST,
                MAX_TX_GAS_LIMIT_OSAKA,
            ),
        ] {
            let mut cfg = op_mainnet_cfg();
            cfg.chain_id = chain_id;
            let op = api(cfg);
            let (spec, _) = op.evm_config(&block_env);
            assert_eq!(spec, OpEvm2Spec::Op(expected_spec), "chain {chain_id}");
            let evm = op.new_evm(block_env, InMemoryDB::default());
            assert_eq!(
                op.consensus_tx_gas_limit_cap(&evm),
                expected_cap,
                "chain {chain_id}"
            );
        }

        // Unscheduled explicit Bedrock and Lagoon forks also resolve cleanly.
        for (explicit, expected_cap) in [
            (OpSpecId::BEDROCK, u64::MAX),
            (OpSpecId::LAGOON, MAX_TX_GAS_LIMIT_OSAKA),
        ] {
            let mut cfg: ChainCfg<OpSpecId> = CfgEnv::new_with_spec(explicit).into();
            cfg.chain_id = 4153;
            let op = api(cfg);
            let evm = op.new_evm(block(1, 0), InMemoryDB::default());
            assert_eq!(evm.config_spec_id(), OpEvm2Spec::Op(explicit));
            assert_eq!(op.consensus_tx_gas_limit_cap(&evm), expected_cap);
        }
    }

    #[test]
    fn call_executor_matches_per_call_transact_across_op_and_pre_bedrock() {
        for (chain_id, number, timestamp) in [
            (10, 155_000_000, 1_790_000_000), // Karst
            (10, 1_000_000, 1_630_000_000),   // Pre-Bedrock Istanbul
            (10, 50_000_000, 1_660_000_000),  // Pre-Bedrock Berlin
        ] {
            let op = api(ChainCfg {
                spec: OpSpecId::KARST,
                chain_id,
                tx_gas_limit_cap: None,
                enabled_features: EvmFeatures::empty(),
                disabled_features: EvmFeatures::empty(),
                max_code_size: None,
                max_initcode_size: None,
                max_blobs_per_tx: None,
            });
            let block_env = BlockEnvExt {
                number: U256::from(number),
                timestamp: U256::from(timestamp),
                basefee: U256::from(3),
                beneficiary: Address::repeat_byte(0xbb),
                gas_limit: U256::from(30_000_000u64),
                ..Default::default()
            };
            assert_matches_transact(&op, &block_env, |tx| {
                let (mut inner, signer) = tx.into_parts();
                if let evm2::ethereum::TxEnvelope::Legacy(ref mut leg) = inner {
                    leg.chain_id = Some(chain_id);
                }
                Recovered::new_unchecked(OpTxEnvelope::from_ethereum(inner), signer)
            });
        }
    }

    #[test]
    fn call_executor_fetches_l1_block_info_once_per_multicall() {
        #[derive(Clone)]
        struct CountingDb {
            inner: Arc<InMemoryDB>,
            l1_reads: Arc<AtomicUsize>,
        }

        impl DatabaseRef for CountingDb {
            type Error = evm2::DatabaseError;

            fn get_account(&self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
                Ok(self.inner.account_info(address).cloned())
            }

            fn get_code_by_hash(
                &self,
                code_hash: &alloy::primitives::B256,
            ) -> Result<Bytecode, Self::Error> {
                Ok(self
                    .inner
                    .cache
                    .contracts
                    .get(code_hash)
                    .cloned()
                    .unwrap_or_default())
            }

            fn get_storage(&self, address: &Address, key: &U256) -> Result<U256, Self::Error> {
                if *address == op_revm::constants::L1_BLOCK_CONTRACT {
                    self.l1_reads.fetch_add(1, Ordering::SeqCst);
                }
                Ok(self
                    .inner
                    .cache
                    .storage
                    .get(address)
                    .and_then(|s| s.slots.get(key).copied())
                    .unwrap_or_default())
            }

            fn get_block_hash(
                &self,
                number: &U256,
            ) -> Result<alloy::primitives::B256, Self::Error> {
                Ok(self
                    .inner
                    .cache
                    .block_hashes
                    .get(number)
                    .copied()
                    .unwrap_or_default())
            }
        }

        let op = api(chain_cfg(RISE));
        let counter = Address::repeat_byte(0x31);
        let reverter = Address::repeat_byte(0x32);
        let mut inner = InMemoryDB::default();
        let counter_bc = Bytecode::new_raw(
            alloy::hex::decode("6000546001018060005560005260206000f3")
                .unwrap()
                .into(),
        );
        inner.insert_account_info(
            &counter,
            AccountInfo {
                code_hash: counter_bc.hash_slow(),
                code: Some(counter_bc),
                ..Default::default()
            },
        );
        let rev_bc = Bytecode::new_raw(alloy::hex::decode("60006000fd").unwrap().into());
        inner.insert_account_info(
            &reverter,
            AccountInfo {
                code_hash: rev_bc.hash_slow(),
                code: Some(rev_bc),
                ..Default::default()
            },
        );

        let l1_reads = Arc::new(AtomicUsize::new(0));
        let db = CountingDb {
            inner: Arc::new(inner),
            l1_reads: Arc::clone(&l1_reads),
        };
        let block_env = block(1_000, 1_770_000_000);
        let mut tmp_evm = op.new_evm(block_env, DbRef::new(db.clone()));
        let txs: Vec<_> = [counter, reverter, counter, counter]
            .into_iter()
            .map(|to| {
                let req = CallRequest {
                    inner: TransactionRequest::default()
                        .from(Address::repeat_byte(0x11))
                        .to(to)
                        .gas_limit(1_000_000),
                    other: Default::default(),
                };
                op.create_txn_env(&BlockInfo::default(), req, &mut tmp_evm)
                    .unwrap()
            })
            .collect();
        l1_reads.store(0, Ordering::SeqCst);

        let per_call: Vec<_> = txs
            .iter()
            .map(|tx| {
                let mut evm = op.new_evm(block_env, DbRef::new(db.clone()));
                op.transact(&mut evm, tx.clone()).unwrap()
            })
            .collect();
        let per_call_reads = l1_reads.swap(0, Ordering::SeqCst);

        let reused: Vec<_> = op.with_call_executor(&block_env, DbRef::new(db), |exec| {
            txs.iter()
                .map(|tx| op.transact(exec, tx.clone()).unwrap())
                .collect()
        });
        let reused_reads = l1_reads.load(Ordering::SeqCst);

        assert_eq!(reused, per_call);
        assert_eq!(reused[0].output, reused[3].output);
        assert!(!reused[1].is_success());
        assert!(reused_reads > 0);
        assert_eq!(per_call_reads, reused_reads * txs.len());
    }

    fn execute_evm2(
        mut cfg: ChainCfg<OpSpecId>,
        block_env: BlockEnvExt,
        mut db: InMemoryDB,
        data: Vec<u8>,
        contract: Option<Vec<u8>>,
        inspect: bool,
    ) -> HandlerResult<TxResult<OpEvmTypes>> {
        if cfg.chain_id == 0 {
            cfg.chain_id = 1;
        }
        let op = api(cfg);
        let mut req = TransactionRequest::default()
            .from(Address::repeat_byte(0x11))
            .gas_limit(1_000_000_000)
            .input(TransactionInput::new(Bytes::from(data)));
        if let Some(code) = contract {
            let address = Address::repeat_byte(0x22);
            let bc = Bytecode::new_raw(code.into());
            db.insert_account_info(
                &address,
                AccountInfo {
                    code_hash: bc.hash_slow(),
                    code: Some(bc),
                    ..Default::default()
                },
            );
            req = req.to(address);
        }
        let mut evm = op.new_evm(block_env, db);
        let tx = op
            .create_txn_env(
                &BlockInfo::default(),
                CallRequest {
                    inner: req,
                    other: Default::default(),
                },
                &mut evm,
            )
            .unwrap();
        if inspect {
            op.inspect_tx_commit(
                &mut evm,
                TracingInspectorConfig::default_parity(),
                |_| (),
                tx,
            )
            .map(|(res, _)| res)
        } else {
            op.transact(&mut evm, tx)
        }
    }

    fn runtime(size: usize) -> Vec<u8> {
        vec![
            0x62,
            (size >> 16) as u8,
            (size >> 8) as u8,
            size as u8,
            0x60,
            0,
            0xf3,
        ]
    }

    fn factory(create2: bool) -> Vec<u8> {
        let mut code = vec![0x36, 0x60, 0, 0x60, 0, 0x37];
        if create2 {
            code.extend([0x60, 0]);
        }
        code.extend([
            0x36,
            0x60,
            0,
            0x60,
            0,
            if create2 { 0xf5 } else { 0xf0 },
            0x60,
            0,
            0x52,
            0x60,
            32,
            0x60,
            0,
            0xf3,
        ]);
        code
    }

    #[test]
    fn code_and_initcode_limits_and_clz_and_p256_match_revm() {
        for (limit, json) in [
            (24576, r#"{"op_spec_id":"Jovian"}"#),
            (262144, RISE),
            (2457600, METIS),
        ] {
            for inspect in [false, true] {
                for size in [limit, limit + 1] {
                    let res = execute_evm2(
                        chain_cfg(json),
                        BlockEnvExt {
                            gas_limit: U256::from(1_000_000_000u64),
                            ..Default::default()
                        },
                        InMemoryDB::default(),
                        runtime(size),
                        None,
                        inspect,
                    )
                    .unwrap();
                    if size == limit {
                        assert!(res.is_success(), "{res:?}");
                        assert_eq!(res.output.len(), size);
                    } else {
                        assert_eq!(res.stop, InstrStop::CreateContractSizeLimit);
                    }
                    for create2 in [false, true] {
                        let res = execute_evm2(
                            chain_cfg(json),
                            BlockEnvExt {
                                gas_limit: U256::from(1_000_000_000u64),
                                ..Default::default()
                            },
                            InMemoryDB::default(),
                            runtime(size),
                            Some(factory(create2)),
                            inspect,
                        )
                        .unwrap();
                        assert!(res.is_success());
                        assert_eq!(
                            U256::from_be_slice(&res.output) != U256::ZERO,
                            size == limit
                        );
                    }
                }
            }
        }

        // Initcode limits (including 2 * code_size fallback and unlimited / pre-Canyon 0).
        for (limit, json) in [
            (49152, r#"{"op_spec_id":"Jovian"}"#),
            (
                524288,
                r#"{"op_spec_id":"Jovian","limit_contract_initcode_size":524288}"#,
            ),
            (
                524288,
                r#"{"op_spec_id":"Jovian","limit_contract_code_size":262144}"#,
            ),
        ] {
            for inspect in [false, true] {
                let b = BlockEnvExt {
                    gas_limit: U256::from(1_000_000_000u64),
                    ..Default::default()
                };
                assert!(execute_evm2(
                    chain_cfg(json),
                    b,
                    InMemoryDB::default(),
                    vec![0; limit],
                    None,
                    inspect
                )
                .unwrap()
                .is_success());
                let err = execute_evm2(
                    chain_cfg(json),
                    b,
                    InMemoryDB::default(),
                    vec![0; limit + 1],
                    None,
                    inspect,
                )
                .unwrap_err();
                assert!(
                    matches!(err, HandlerError::CreateInitCodeSizeLimit { .. }),
                    "{err:?}"
                );
                for create2 in [false, true] {
                    let bad = execute_evm2(
                        chain_cfg(json),
                        b,
                        InMemoryDB::default(),
                        vec![0; limit + 1],
                        Some(factory(create2)),
                        inspect,
                    )
                    .unwrap();
                    assert_eq!(bad.stop, InstrStop::CreateInitCodeSizeLimit);
                }
            }
        }

        for inspect in [false, true] {
            let b = BlockEnvExt {
                gas_limit: U256::from(1_000_000_000u64),
                ..Default::default()
            };
            assert!(execute_evm2(
                chain_cfg(METIS),
                b,
                InMemoryDB::default(),
                vec![0; 4_915_201],
                None,
                inspect
            )
            .unwrap()
            .is_success());
            for spec in ["Bedrock", "Regolith"] {
                let early = chain_cfg(&format!(
                    r#"{{"op_spec_id":"{spec}","limit_contract_initcode_size":0}}"#
                ));
                assert!(execute_evm2(
                    early,
                    b,
                    InMemoryDB::default(),
                    vec![0; 49_153],
                    None,
                    inspect
                )
                .unwrap()
                .is_success());
            }

            // CLZ halts on Jovian (RISE), runs on Karst ({}).
            let clz_code = vec![0x60, 1, 0x1e, 0x60, 0, 0x52, 0x60, 32, 0x60, 0, 0xf3];
            let rise = execute_evm2(
                chain_cfg(RISE),
                b,
                InMemoryDB::default(),
                vec![],
                Some(clz_code.clone()),
                inspect,
            )
            .unwrap();
            assert_eq!(rise.stop, InstrStop::NotActivated);
            let karst = execute_evm2(
                chain_cfg("{}"),
                b,
                InMemoryDB::default(),
                vec![],
                Some(clz_code),
                inspect,
            )
            .unwrap();
            assert_eq!(U256::from_be_slice(&karst.output), U256::from(255));
        }
    }

    #[test]
    fn pre_bedrock_rules_and_typed_create_normalization_match_l2geth() {
        const ISTANBUL_BLOCK: u64 = 1_000_000;
        const BERLIN_BLOCK: u64 = 3_950_000;
        const CALLER: Address = Address::repeat_byte(0x11);
        const TARGET: Address = Address::repeat_byte(0x22);
        const RET: [u8; 8] = [0x60, 0, 0x52, 0x60, 0x20, 0x60, 0, 0xf3];

        let mut cfg = chain_cfg("{}");
        cfg.chain_id = 10;
        let op = api(cfg);

        let pre_block = |number: u64| BlockEnvExt {
            number: U256::from(number),
            timestamp: U256::from(1_639_128_595u64),
            difficulty: U256::from(2),
            gas_limit: U256::from(15_000_000u64),
            ..Default::default()
        };

        let probe = |code_prefix: &[u8], number: u64, inspect: bool| {
            let mut full = code_prefix.to_vec();
            full.extend(RET);
            let bc = Bytecode::new_raw(Bytes::from(full));
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                &TARGET,
                AccountInfo {
                    code_hash: bc.hash_slow(),
                    code: Some(bc),
                    ..Default::default()
                },
            );
            let mut evm = op.new_evm(pre_block(number), db);
            let tx = op
                .create_txn_env(
                    &BlockInfo::default(),
                    CallRequest {
                        inner: TransactionRequest::default()
                            .from(CALLER)
                            .to(TARGET)
                            .gas_limit(1_000_000),
                        other: Default::default(),
                    },
                    &mut evm,
                )
                .unwrap();
            if inspect {
                op.inspect_tx_commit(
                    &mut evm,
                    TracingInspectorConfig::default_parity(),
                    |_| (),
                    tx,
                )
                .unwrap()
                .0
            } else {
                op.transact(&mut evm, tx).unwrap()
            }
        };

        for inspect in [false, true] {
            for number in [ISTANBUL_BLOCK, BERLIN_BLOCK] {
                assert_eq!(
                    U256::from_be_slice(&probe(&[0x41], number, inspect).output),
                    U256::from_be_slice(OVM_FEE_WALLET.as_slice())
                );
                assert_eq!(
                    U256::from_be_slice(&probe(&[0x44], number, inspect).output),
                    U256::ZERO
                );
                assert_eq!(
                    probe(&[0x48], number, inspect).stop,
                    InstrStop::NotActivated
                );
            }

            let sload_twice = [
                0x5a, 0x60, 0, 0x54, 0x50, 0x60, 0, 0x54, 0x50, 0x5a, 0x90, 0x03,
            ];
            let balance_self = [0x5a, 0x30, 0x31, 0x50, 0x5a, 0x90, 0x03];
            assert_eq!(
                U256::from_be_slice(&probe(&sload_twice, ISTANBUL_BLOCK, inspect).output),
                U256::from(4212)
            );
            assert_eq!(
                U256::from_be_slice(&probe(&sload_twice, BERLIN_BLOCK, inspect).output),
                U256::from(2212)
            );
            assert_eq!(
                U256::from_be_slice(&probe(&balance_self, ISTANBUL_BLOCK, inspect).output),
                U256::from(2606)
            );
            assert_eq!(
                U256::from_be_slice(&probe(&balance_self, BERLIN_BLOCK, inspect).output),
                U256::from(106)
            );
        }

        // SSTORE clear refunds: 18,009 on Istanbul vs 21,618 on l2geth Berlin.
        let mut clear_code = Vec::new();
        for slot in 0..3u8 {
            clear_code.extend([0x60, 0, 0x60, slot, 0x55]);
        }
        clear_code.push(0x00);
        for (number, expected_gas) in [(ISTANBUL_BLOCK, 18_009), (BERLIN_BLOCK, 21_618)] {
            for inspect in [false, true] {
                let mut db = InMemoryDB::default();
                let bc = Bytecode::new_raw(Bytes::from(clear_code.clone()));
                db.insert_account_info(
                    &TARGET,
                    AccountInfo {
                        code_hash: bc.hash_slow(),
                        code: Some(bc),
                        ..Default::default()
                    },
                );
                for slot in 0..3u64 {
                    db.insert_account_storage(&TARGET, &U256::from(slot), &U256::ONE);
                }
                let mut evm = op.new_evm(pre_block(number), db);
                let tx = op
                    .create_txn_env(
                        &BlockInfo::default(),
                        CallRequest {
                            inner: TransactionRequest::default()
                                .from(CALLER)
                                .to(TARGET)
                                .gas_limit(1_000_000),
                            other: Default::default(),
                        },
                        &mut evm,
                    )
                    .unwrap();
                let res = if inspect {
                    op.inspect_tx_commit(
                        &mut evm,
                        TracingInspectorConfig::default_parity(),
                        |_| (),
                        tx,
                    )
                    .unwrap()
                    .0
                } else {
                    op.transact(&mut evm, tx).unwrap()
                };
                assert!(res.is_success());
                assert_eq!(res.tx_gas_used(), expected_gas, "block {number}");
            }
        }

        // Top-level typed CREATE (`authorization_list: Some(vec![])`, no `to`) normalizes to
        // legacy type-0 on pre-Bedrock Istanbul, checks the whitelist BEFORE inspector entry
        // (leaving `inspector.traces().nodes()` empty!), and deploys `0xEF` cleanly on Berlin!
        let init_ef = Bytes::from_static(&[0x60, 0xef, 0x60, 0, 0x53, 0x60, 1, 0x60, 0, 0xf3]);
        let mut wl_db = InMemoryDB::default();
        wl_db.insert_account_storage(&OVM_DEPLOYER_WHITELIST, &U256::ZERO, &U256::from(0xabcu64));
        let mut ist_evm = op.new_evm(pre_block(ISTANBUL_BLOCK), wl_db.clone());
        let typed_create_req = CallRequest {
            inner: TransactionRequest {
                from: Some(CALLER),
                gas: Some(1_000_000),
                input: TransactionInput::new(init_ef.clone()),
                authorization_list: Some(Vec::new()),
                ..Default::default()
            },
            other: Default::default(),
        };
        let tx = op
            .create_txn_env(
                &BlockInfo::default(),
                typed_create_req.clone(),
                &mut ist_evm,
            )
            .unwrap();
        let (rejected, traces) = op
            .inspect_tx_commit(
                &mut ist_evm,
                TracingInspectorConfig::default_parity(),
                |insp| insp.into_traces(),
                tx,
            )
            .unwrap();
        assert!(rejected.is_revert());
        assert_eq!(rejected.output, not_whitelisted_output(CALLER));
        assert_eq!(rejected.tx_gas_used(), 53_136);
        assert_eq!(
            traces,
            evm2_inspectors::tracing::TracingInspector::new(
                TracingInspectorConfig::default_parity()
            )
            .into_traces(),
            "rejected top-level Istanbul deployment must leave TracingInspector untouched"
        );

        // Whitelist CALLER and verify allowed deployment, plus `0xEF` allowed on Berlin.
        wl_db.insert_account_storage(&OVM_DEPLOYER_WHITELIST, &whitelist_key(CALLER), &U256::ONE);
        let mut berlin_evm = op.new_evm(pre_block(BERLIN_BLOCK), InMemoryDB::default());
        let tx_berlin = op
            .create_txn_env(&BlockInfo::default(), typed_create_req, &mut berlin_evm)
            .unwrap();
        let deployed = op.transact(&mut berlin_evm, tx_berlin).unwrap();
        assert!(deployed.is_success());
        assert_eq!(deployed.output.as_ref(), &[0xef]);
    }
}
