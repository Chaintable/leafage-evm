use crate::api_impl::api_impl::NoneEvmCustomConfig;
use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::{
    ApiCore, ChainCfg, Evm, EvmExecutor, GasFeeHandler, Spec, Tx, TxSetter,
};
use crate::api_impl::evm2::mainnet::evm::create_mainnet_txn_env;
use alloy::consensus::transaction::Recovered;
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerResult, TxRegistry};
use evm2::{TxResult, Version};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::bsc::mainnet::{bsc_mainnet_spec_at, BSC_MAINNET_CHAIN_ID};
use leafage_evm_chains::bsc::{
    bsc_tx_registry, header_milli_timestamp, BscEvmTypes, BscHardfork, BscPrecompiles, BscTxEnv,
};
use leafage_evm_types::{BlockInfo, CallRequest};
use std::convert::Infallible;

type BscApiImpl<DB> = ApiImpl<DB, BscHardfork, NoneEvmCustomConfig>;

/// The hardfork of the executing block. On BSC mainnet it follows the fork schedule (as
/// `trace_debankBlock` replay does), so a new fork takes effect at its activation block
/// without a redeploy; any other chain id keeps the configured spec.
fn block_spec(cfg: &ChainCfg<BscHardfork>, block_env: &BlockEnvExt) -> BscHardfork {
    if cfg.chain_id == BSC_MAINNET_CHAIN_ID {
        bsc_mainnet_spec_at(
            block_env.number.saturating_to(),
            block_env.timestamp.saturating_to(),
        )
    } else {
        cfg.spec
    }
}

impl<DB> GasFeeHandler for BscApiImpl<DB> where DB: Sync + Send + 'static {}

impl<DB> EvmExecutor for BscApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Types = BscEvmTypes;
    type TransactionError = Infallible;

    fn evm_config(&self, block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
        let cfg = &self.evm_cfg.cfg;
        let spec = block_spec(cfg, block_env);
        let mut version = Version::new(spec.into());
        cfg.apply(&mut version);
        (spec, ExecutionConfig::for_spec_and_version(spec, version))
    }

    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        bsc_tx_registry(spec.into())
    }

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
        Box::new(BscPrecompiles::new(spec))
    }

    fn create_txn_env(
        &self,
        block: &BlockInfo,
        request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>> {
        let cfg = &self.evm_cfg.cfg;
        let tx = create_mainnet_txn_env(cfg, request, evm, cfg.chain_id)?;
        Ok(tx.map(|tx| {
            let mut tx = BscTxEnv::new(tx);
            tx.milli_timestamp = Some(header_milli_timestamp(
                block.header.timestamp,
                block.header.mix_hash,
            ));
            tx
        }))
    }

    fn transact(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        evm.call_tx(&tx.map(|tx| BscTxEnv {
            read_only: true,
            ..tx
        }))
    }
}

impl TxSetter for BscTxEnv {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.base.set_gas_limit(gas_limit);
    }
}

impl<DB> ApiCore for BscApiImpl<DB> where DB: Sync + Send + 'static {}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::{interpreter::InstrStop, SpecId};
    use leafage_evm_types::{CfgEnv, U256};

    fn block(number: u64, timestamp: u64) -> BlockEnvExt {
        BlockEnvExt {
            number: U256::from(number),
            timestamp: U256::from(timestamp),
            gas_limit: U256::from(30_000_000),
            ..Default::default()
        }
    }

    fn api(cfg: CfgEnv<BscHardfork>) -> BscApiImpl<()> {
        ApiImpl::new(
            (),
            cfg.into(),
            None,
            None,
            None,
            None,
            false,
            false,
            String::new(),
            100,
            None,
            None,
            None,
        )
    }

    /// A multicall's calls run on one EVM give the same results as a fresh
    /// EVM per call.
    #[test]
    fn call_executor_matches_per_call_transact() {
        use crate::api_impl::evm2::core::call_executor_test::assert_matches_transact;

        let block_env = BlockEnvExt {
            basefee: U256::from(3),
            beneficiary: leafage_evm_types::Address::repeat_byte(0xbb),
            ..block(0, 0)
        };
        assert_matches_transact(&api(CfgEnv::default()), &block_env, |tx| {
            tx.map(BscTxEnv::new)
        });
    }

    #[test]
    fn mainnet_spec_follows_the_block() {
        let mut cfg = CfgEnv::<BscHardfork>::default();
        cfg.chain_id = BSC_MAINNET_CHAIN_ID;
        // The default spec is Maxwell; the block decides.
        assert_eq!(cfg.spec, BscHardfork::Maxwell);
        let cfg = cfg.into();
        assert_eq!(
            block_spec(&cfg, &block(100_000_000, 1_796_697_000)),
            BscHardfork::Jenner
        );
        assert_eq!(
            block_spec(&cfg, &block(70_000_000, 1_787_625_000)),
            BscHardfork::Pasteur
        );
        assert_eq!(
            block_spec(&cfg, &block(60_000_000, 1_777_343_399)),
            BscHardfork::Fermi
        );
        assert_eq!(block_spec(&cfg, &block(1, 0)), BscHardfork::Niels);
    }

    /// The gas table is the block's fork's, not the configured fork's: Niels runs
    /// Istanbul rules, without the cold access costs of the default Maxwell (Prague).
    #[test]
    fn mainnet_gas_params_follow_the_block() {
        let mut cfg = CfgEnv::<BscHardfork>::default();
        cfg.chain_id = BSC_MAINNET_CHAIN_ID;
        let (spec, config) = api(cfg).evm_config(&block(1, 0));
        assert_eq!(spec, BscHardfork::Niels);
        let gas_params = &config.version().gas_params;
        assert_eq!(gas_params, &Version::new(SpecId::ISTANBUL).gas_params);
        assert_ne!(gas_params, &Version::new(SpecId::PRAGUE).gas_params);
    }

    #[test]
    fn other_chains_keep_the_configured_spec() {
        let mut cfg = CfgEnv::new_with_spec(BscHardfork::Mendel);
        cfg.chain_id = 97;
        assert_eq!(
            block_spec(&cfg.into(), &block(70_000_000, 1_787_625_000)),
            BscHardfork::Mendel
        );
    }

    /// End to end: a contract using Osaka's CLZ, run through the live executor with the
    /// default (Maxwell) config, follows the block's fork.
    #[test]
    fn executor_runs_the_block_fork() {
        use alloy::consensus::TxLegacy;
        use alloy::primitives::{Address, Bytes, TxKind};
        use evm2::{bytecode::Bytecode, ethereum::TxEnvelope, evm::InMemoryDB, AccountInfo};

        let mut cfg = CfgEnv::<BscHardfork>::default();
        cfg.chain_id = BSC_MAINNET_CHAIN_ID;
        cfg.disable_base_fee = true;
        let api = api(cfg);
        let caller = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0x22);
        let mut state = InMemoryDB::default();
        // PUSH1 1, CLZ, PUSH0, MSTORE, PUSH1 32, PUSH0, RETURN
        let code = Bytecode::new_raw(Bytes::from_static(&[
            0x60, 0x01, 0x1e, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
        ]));
        state.insert_account_info(
            &target,
            AccountInfo::default().with_nonce(1).with_code(code),
        );
        let tx = Recovered::new_unchecked(
            BscTxEnv::new(TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(BSC_MAINNET_CHAIN_ID),
                gas_limit: 100_000,
                to: TxKind::Call(target),
                ..Default::default()
            })),
            caller,
        );

        let mut evm = api.new_evm(block(70_000_000, 1_787_625_000), state.clone());
        let pasteur = api.transact(&mut evm, tx.clone()).unwrap();
        assert_eq!(
            pasteur.output.as_ref(),
            U256::from(255).to_be_bytes::<32>(),
            "{pasteur:?}"
        );
        let mut evm = api.new_evm(block(60_000_000, 1_777_343_399), state);
        let fermi = api.transact(&mut evm, tx).unwrap();
        assert_eq!(fermi.stop, InstrStop::NotActivated, "{fermi:?}");
    }

    /// A read-only call returns the same result as a committed one without reading the
    /// system address, which only receives the fee.
    #[test]
    fn read_only_call_skips_the_system_address() {
        use alloy::consensus::TxLegacy;
        use alloy::primitives::{address, Address, TxKind, B256};
        use evm2::bytecode::Bytecode;
        use evm2::ethereum::TxEnvelope;
        use evm2::evm::{DbResult, DynDatabase, InMemoryDB};
        use evm2::AccountInfo;
        use std::sync::{Arc, Mutex};

        const SYSTEM_ADDRESS: Address = address!("fffffffffffffffffffffffffffffffffffffffe");

        struct RecordingDb(InMemoryDB, Arc<Mutex<Vec<Address>>>);
        impl DynDatabase for RecordingDb {
            fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
                self.1.lock().unwrap().push(*address);
                DynDatabase::get_account(&mut self.0, address)
            }
            fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
                DynDatabase::get_code_by_hash(&mut self.0, code_hash)
            }
            fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
                DynDatabase::get_storage(&mut self.0, address, key)
            }
            fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
                DynDatabase::get_block_hash(&mut self.0, number)
            }
        }

        let api = api(CfgEnv::default());
        let caller = Address::repeat_byte(0x11);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            &caller,
            AccountInfo {
                balance: U256::from(10u128.pow(18)),
                ..Default::default()
            },
        );
        let tx = Recovered::new_unchecked(
            BscTxEnv::new(TxEnvelope::Legacy(TxLegacy {
                gas_limit: 100_000,
                gas_price: 5,
                to: TxKind::Call(Address::repeat_byte(0x22)),
                ..Default::default()
            })),
            caller,
        );

        let reads = Arc::new(Mutex::new(Vec::new()));
        let new_evm = || api.new_evm(block(0, 0), RecordingDb(state.clone(), reads.clone()));
        let read_only = api.transact(&mut new_evm(), tx.clone()).unwrap();
        let addresses = std::mem::take(&mut *reads.lock().unwrap());
        assert!(addresses.contains(&caller), "{addresses:?}");
        assert!(!addresses.contains(&SYSTEM_ADDRESS), "{addresses:?}");

        let mut evm = new_evm();
        let (committed, ()) = api
            .inspect_tx_commit(&mut evm, Default::default(), |_| (), tx)
            .unwrap();
        assert_eq!(read_only, committed);
        let fee = U256::from(committed.tx_gas_used() * 5);
        let system = evm.overlay_db_mut().get_account(&SYSTEM_ADDRESS).unwrap();
        assert_eq!(system.unwrap().balance, fee);
    }
}
