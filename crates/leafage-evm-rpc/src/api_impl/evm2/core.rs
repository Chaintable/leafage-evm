use crate::api_impl::hotspot_collector::HotspotCollector;
use alloy::consensus::transaction::Recovered;
use alloy::consensus::BlockHeader;
use alloy::eips::eip2718::Typed2718;
use alloy::eips::eip7825;
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::evm::DynDatabase;
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerError, HandlerResult, TxRegistry};
use evm2::{EvmFeatures, Version};
use evm2::{EvmTypes, EvmTypesHost, TxResult};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use jsonrpsee::http_client::HttpClient;
use leafage_evm_chains::arbitrum::{ArbitrumEvmConfig, ArbitrumHardfork};
use leafage_evm_chains::arc::ArcChainConfig;
use leafage_evm_chains::base::BaseHardfork;
use leafage_evm_chains::bsc::BscHardfork;
use leafage_evm_chains::citrea::CitreaHardfork;
use leafage_evm_chains::cosmos::{CosmosEvmConfig, CosmosHardfork};
use leafage_evm_chains::hemi::HemiHardfork;
use leafage_evm_chains::iotex::IotexHardfork;
use leafage_evm_chains::mantle::MantleHardfork;
use leafage_evm_chains::monad::MonadHardfork;
use leafage_evm_chains::moonbeam::MoonbeamHardfork;
use leafage_evm_chains::polygon::PolygonHardfork;
use leafage_evm_chains::rsk::RskHardfork;
use leafage_evm_chains::tempo::hardfork::TempoHardfork;
use leafage_evm_storage::{Evm2State, EvmStorageRead};
use leafage_evm_types::evm2::RpcHalt;
use leafage_evm_types::{
    BlockId, BlockInfo, CallRequest, DebankBlock, MainnetSpecId, OpSpecId, H256,
};
use std::fmt::Debug;
use std::sync::Arc;

/// A chain's spec and the changes Leafage makes to that spec's evm2
/// [`Version`] for RPC execution.
#[derive(Clone, Debug)]
pub struct ChainCfg<SpecId> {
    pub spec: SpecId,
    pub chain_id: u64,
    /// The RPC gas cap, which also caps a transaction's gas limit.
    pub tx_gas_limit_cap: Option<u64>,
    /// Features turned on beyond the spec's own, such as EIP-8037 before Amsterdam.
    pub enabled_features: EvmFeatures,
    /// Checks RPC execution skips, such as the balance and base fee checks.
    pub disabled_features: EvmFeatures,
    pub max_code_size: Option<usize>,
    pub max_initcode_size: Option<usize>,
    /// `None` leaves a transaction's blob count unchecked, as revm does.
    pub max_blobs_per_tx: Option<usize>,
}

impl<SpecId> ChainCfg<SpecId> {
    /// Applies these settings to `version`, the base version of the spec.
    pub fn apply(&self, version: &mut Version) {
        version.features.insert(self.enabled_features);
        version.features.remove(self.disabled_features);
        version.chain_id = self.chain_id;
        // With EIP-8037 this field caps execution gas. The RPC cap applies to the transaction.
        if !version.feature(EvmFeatures::EIP8037) {
            version.tx_gas_limit_cap = self.tx_gas_limit_cap.unwrap_or(version.tx_gas_limit_cap);
        }
        if let Some(size) = self.max_code_size {
            version.max_code_size = size;
        }
        if let Some(size) = self.max_initcode_size {
            version.max_initcode_size = size;
        }
        version.max_blobs_per_tx = self.max_blobs_per_tx.unwrap_or(usize::MAX);
    }

    /// These settings with the spec converted by `f`.
    ///
    /// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
    pub fn map_spec<S>(self, f: impl FnOnce(SpecId) -> S) -> ChainCfg<S> {
        ChainCfg {
            spec: f(self.spec),
            chain_id: self.chain_id,
            tx_gas_limit_cap: self.tx_gas_limit_cap,
            enabled_features: self.enabled_features,
            disabled_features: self.disabled_features,
            max_code_size: self.max_code_size,
            max_initcode_size: self.max_initcode_size,
            max_blobs_per_tx: self.max_blobs_per_tx,
        }
    }
}

#[derive(Clone, Debug)]
pub struct EvmCfg<SpecId, CustomCfg> {
    pub is_archive: bool,
    pub normalize_state_key: bool,
    pub zksync: bool,
    pub cfg: ChainCfg<SpecId>,
    pub ovm_address: Option<H256>,
    pub version: String,
    pub estimate_gas_buffer: u64,
    pub custom_cfg: Option<CustomCfg>,
    /// Per-server limiter for CPU-bound EVM execution (call / multicall /
    /// estimateGas / simulate / trace). `None` keeps execution unbounded.
    pub exec_limiter: Option<Arc<tokio::sync::Semaphore>>,
    /// Per-server limiter for plain state reads (getAddressCode /
    /// getStorageAt / nonce / balance and blockx_stateReadBatch), kept
    /// separate from the EVM limiter: reads are disk-bound and must not
    /// starve — or be starved by — CPU-bound execution. `None` keeps
    /// reads unbounded.
    pub state_read_limiter: Option<Arc<tokio::sync::Semaphore>>,
    /// Worker threads executing the calls of one contractMultiCall in
    /// parallel; `0`/`1` keeps the serial loop. A parallel multicall
    /// holds `workers` exec-limiter permits for its whole duration, so
    /// the builder clamps this to the exec concurrency (acquiring more
    /// permits than exist would deadlock).
    pub multicall_parallelism: usize,
}

impl<SpecId, CustomCfg> EvmCfg<SpecId, CustomCfg> {
    pub fn wrap_storage<T>(&self, db: T) -> leafage_evm_storage::EvmStorageWrapper<T> {
        leafage_evm_storage::EvmStorageWrapper {
            db,
            ovm_address: self.ovm_address,
            normalize_state_key: self.normalize_state_key,
            zksync: self.zksync,
        }
    }
}

pub(crate) type Evm<C> = evm2::Evm<'static, <C as EvmExecutor>::Types>;
pub(crate) type Tx<C> = <<C as EvmExecutor>::Types as EvmTypesHost>::Tx;
pub(crate) type Spec<C> = <<C as EvmExecutor>::Types as EvmTypesHost>::SpecId;

pub(crate) trait ApiCore: ApiBase + EvmExecutor + GasFeeHandler {}

pub(crate) trait ApiBase: Sync + Send + 'static {
    type DB;
    type SpecId: Clone;
    type CustomCfg;

    fn db(&self) -> &Self::DB;

    fn evm_cfg(&self) -> &EvmCfg<Self::SpecId, Self::CustomCfg>;

    fn wrap_storage<T>(&self, db: T) -> leafage_evm_storage::EvmStorageWrapper<T> {
        self.evm_cfg().wrap_storage(db)
    }

    fn historical_client(&self) -> Option<&HttpClient>;

    fn historical_height(&self) -> Option<u64>;

    fn block_zero_at(&self, height: u64) -> Option<&DebankBlock>;

    fn upstream_client(&self) -> Option<&HttpClient>;

    fn forward_simulate(&self) -> bool;

    fn forward_estimategas(&self) -> bool;

    fn hotspot_collector(&self) -> Option<&HotspotCollector>;
}

pub(crate) trait GasFeeHandler: EvmExecutor {
    /// Consensus limit for the active block, separate from the configured RPC cap.
    fn consensus_tx_gas_limit_cap(&self, evm: &Evm<Self>) -> u64 {
        if evm.version().feature(EvmFeatures::EIP8037) {
            evm.version().tx_total_gas_cap
        } else if evm.config_spec_id().into() >= evm2::SpecId::OSAKA {
            eip7825::MAX_TX_GAS_LIMIT_OSAKA
        } else {
            u64::MAX
        }
    }

    fn virtual_balance(&self) -> Option<alloy::primitives::U256> {
        None
    }

    fn gas_allowance(
        &self,
        _request: &CallRequest,
        tx: &Recovered<Tx<Self>>,
        evm: &mut Evm<Self>,
    ) -> RpcResult<u64> {
        use crate::error::rpc_error_with_code;
        use alloy::consensus::Transaction as _;
        use leafage_evm_types::DebankErrorCode;

        let caller = evm.read_account_info(&tx.signer()).map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        let balance = caller
            .map(|acc| acc.balance)
            .unwrap_or_default()
            .checked_sub(tx.value())
            .ok_or_else(|| {
                rpc_error_with_code(
                    DebankErrorCode::BalanceExhausted as i32,
                    "Insufficient funds".to_string(),
                )
            })?;
        Ok(balance
            .checked_div(alloy::primitives::U256::from(tx.max_fee_per_gas()))
            .unwrap_or_default()
            .saturating_to::<u64>())
    }

    fn estimate_l1_overhead(
        &self,
        _block: &BlockInfo,
        _tx: Recovered<Tx<Self>>,
        _evm: &mut Evm<Self>,
    ) -> u64 {
        0
    }
}

pub(crate) trait EvmExecutor: Sync + Send + 'static {
    type Types: EvmTypes<
            Tx: TxSetter + Typed2718 + alloy::consensus::Transaction + Clone,
            EvmExt: Default,
            BlockEnvExt: Default + Send + Sync,
        > + EvmTypesHost<TxResultExt: RpcHalt>;

    /// The chain's own transaction errors, which its handlers return in
    /// `HandlerError::External`.
    type TransactionError: ToJsonRpcError + std::error::Error + 'static;

    /// The spec of a block, and the execution config holding the feature
    /// flags and the instruction table.
    fn evm_config(&self, block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>);

    /// The handlers of the transaction types the chain accepts.
    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>>;

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>>;

    /// One EVM serves every transaction of a request.
    fn new_evm(&self, block_env: BlockEnvExt, db: impl DynDatabase + 'static) -> Evm<Self> {
        let (spec, config) = self.evm_config(&block_env);
        evm2::Evm::new_with_execution_config(
            config,
            spec,
            block_env.with_ext(Default::default()),
            self.tx_registry(spec),
            db,
            self.precompiles(spec),
        )
    }

    fn create_txn_env(
        &self,
        block: &BlockInfo,
        request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>>;

    fn apply_pre_execution_changes(
        &self,
        _header: impl BlockHeader,
        _evm: &mut Evm<Self>,
    ) -> RpcResult<()> {
        Ok(())
    }

    /// Executes `tx` and discards its state changes; reads stay cached.
    fn transact(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        evm.call_tx(&tx)
    }

    /// Execute an isolated gas-estimation probe. Chains may override execution
    /// settings without changing ordinary calls or committed simulations.
    fn transact_for_estimation(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        self.transact(evm, tx)
    }

    /// Runs `f` with an executor for a run of independent read-only calls that
    /// share `block_env` and `state`, such as the calls of one multicall. Each
    /// call behaves exactly like [`Self::transact`] and never sees another
    /// call's state changes. The executor is one EVM for the whole run. A call
    /// that panics may leave that EVM mid-transaction, so the executor must not
    /// be called again after a panic.
    fn with_call_executor<StateDB, R>(
        &self,
        block_env: &BlockEnvExt,
        state: StateDB,
        f: impl FnOnce(&mut CallExecutor<Self>) -> R,
    ) -> R
    where
        StateDB: DynDatabase + 'static,
    {
        f(&mut self.new_evm(*block_env, state))
    }

    fn inspect_tx_commit<R, F>(
        &self,
        evm: &mut Evm<Self>,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<(TxResult<Self::Types>, R)>
    where
        F: FnOnce(TracingInspector) -> R,
    {
        let mut inspector = TracingInspector::new(inspector_cfg);
        let res = evm.transact_with_inspector(&tx, &mut inspector)?.commit();
        Ok((res, inspector_collect(inspector)))
    }

    /// The RPC error of a transaction evm2 did not execute; the chain's own
    /// transaction errors are read from `HandlerError::External`.
    fn rpc_error(&self, err: &HandlerError) -> jsonrpsee::types::ErrorObjectOwned {
        super::api_impl::rpc_error::<Self::TransactionError>(err)
    }
}

/// The executor of a [`EvmExecutor::with_call_executor`] run.
pub(crate) type CallExecutor<E> = Evm<E>;

/// Whether evm2 classifies `err` as an invalid transaction. External is the
/// chain's own error and is handled separately.
pub(crate) fn is_invalid_transaction(err: &HandlerError) -> bool {
    !matches!(err, HandlerError::External(_))
        && evm2::block::map_handler_error(err.clone())
            .as_validation()
            .is_some()
}

pub(crate) trait TxSetter {
    fn set_gas_limit(&mut self, gas_limit: u64);

    /// Assign chain-specific replay context to one entry in a stateful RPC batch.
    fn set_stateful_simulation_context(&mut self, _block_hash: H256, _index: u64) {}

    /// Mark this transaction as a gas-estimation run. Chains whose gas
    /// accounting depends on the run mode (Arbitrum's L1 poster padding)
    /// override this; the default is a no-op.
    fn set_gas_estimation(&mut self) {}
}

pub(crate) trait ToJsonRpcError: std::fmt::Display {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned;
}

// No GetTransactionError: it took revm's InvalidTransaction out of each
// chain's error type, but evm2's Ethereum transaction errors are already
// HandlerError variants (see is_invalid_transaction).

pub(crate) struct Api<C> {
    pub inner: Arc<C>,
}

impl<C> Clone for Api<C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<C: ApiBase> Api<C> {
    /// Error for a block this node has no state for: `-39007 InvalidBlockID`
    /// on archive, `-39006 BlockNotFound` on a state node, where nodex-proxy
    /// retries the request against archive. leafage-py parses these
    /// messages, so the text must not change.
    pub(crate) fn block_unavailable_err(
        &self,
        block_id: impl Debug,
    ) -> jsonrpsee::types::ErrorObjectOwned {
        use crate::error::rpc_error_with_code;
        use leafage_evm_types::DebankErrorCode;

        if self.inner.evm_cfg().is_archive {
            rpc_error_with_code(
                DebankErrorCode::InvalidBlockID as i32,
                format!("block block_id {:?} is invalid", block_id),
            )
        } else {
            rpc_error_with_code(
                DebankErrorCode::BlockNotFound as i32,
                format!("block block_id {:?} not found for state node", block_id),
            )
        }
    }
}

impl<C: ApiBase> Api<C>
where
    C::DB: EvmStorageRead<Evm2State>,
{
    /// State at `block_id`, failing with [`block_lookup_err`] or
    /// [`Self::block_unavailable_err`].
    ///
    /// [`block_lookup_err`]: crate::error::block_lookup_err
    pub(crate) fn resolve_state(
        &self,
        block_id: BlockId,
    ) -> RpcResult<<C::DB as EvmStorageRead<Evm2State>>::StateDB> {
        self.inner
            .db()
            .state_at(block_id)
            .map_err(|e| crate::error::block_lookup_err(block_id, e))?
            .ok_or_else(|| self.block_unavailable_err(block_id))
    }
}

#[derive(Clone, Debug)]
pub enum MultiChainCfgEnv {
    Mainnet(ChainCfg<evm2::SpecId>),
    /// HyperEVM: mainnet execution rules with HyperCore-backed read precompiles.
    Hyper(ChainCfg<MainnetSpecId>),
    Zksync(ChainCfg<MainnetSpecId>),
    Arc((ChainCfg<MainnetSpecId>, ArcChainConfig)),
    Arbitrum((ChainCfg<ArbitrumHardfork>, Option<ArbitrumEvmConfig>)),
    Op(ChainCfg<OpSpecId>),
    Base(ChainCfg<BaseHardfork>),
    Bsc(ChainCfg<BscHardfork>),
    Cosmos((ChainCfg<CosmosHardfork>, Option<CosmosEvmConfig>)),
    Iotex(ChainCfg<IotexHardfork>),
    Mantle(ChainCfg<MantleHardfork>),
    Monad(ChainCfg<MonadHardfork>),
    Moonbeam(ChainCfg<MoonbeamHardfork>),
    Polygon(ChainCfg<PolygonHardfork>),
    Rsk(ChainCfg<RskHardfork>),
    Hemi(ChainCfg<HemiHardfork>),
    Tempo(ChainCfg<TempoHardfork>),
    Citrea(ChainCfg<CitreaHardfork>),
}

impl MultiChainCfgEnv {
    pub fn chain_id(&self) -> u64 {
        match self {
            MultiChainCfgEnv::Mainnet(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Hyper(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Zksync(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Arc(cfg) => cfg.0.chain_id,
            MultiChainCfgEnv::Arbitrum(cfg) => cfg.0.chain_id,
            MultiChainCfgEnv::Op(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Base(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Bsc(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Cosmos(cfg) => cfg.0.chain_id,
            MultiChainCfgEnv::Iotex(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Mantle(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Monad(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Moonbeam(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Polygon(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Rsk(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Hemi(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Tempo(cfg) => cfg.chain_id,
            MultiChainCfgEnv::Citrea(cfg) => cfg.chain_id,
        }
    }

    pub fn is_zksync(&self) -> bool {
        matches!(self, MultiChainCfgEnv::Zksync(_))
    }
}

/// Shared checks for [`EvmExecutor::with_call_executor`] overrides.
#[cfg(test)]
pub(crate) mod call_executor_test {
    use super::test_executor::legacy_tx;
    use super::{EvmExecutor, Tx};
    use alloy::consensus::transaction::Recovered;
    use alloy::primitives::{Address, Bytes, U256};
    use evm2::bytecode::Bytecode;
    use evm2::env::BlockEnvExt;
    use evm2::ethereum::TxEnvelope;
    use evm2::evm::InMemoryDB;
    use evm2::AccountInfo;
    use evm2::TxResult;

    /// Runs the same calls through `with_call_executor` (one EVM for the run)
    /// and through `transact` (a fresh EVM per call) and asserts the results are
    /// equal: a counter that writes storage (each call must see the stored 0),
    /// a value transfer, a revert, a tx rejected for its nonce and the counter
    /// again, so no call may see another's writes, transfers or fee payments
    /// and a rejected call must not leak into the next one.
    pub(crate) fn assert_matches_transact<E>(
        api: &E,
        block_env: &BlockEnvExt,
        to_tx: impl Fn(Recovered<TxEnvelope>) -> Recovered<Tx<E>>,
    ) where
        E: EvmExecutor,
        <E::Types as evm2::EvmTypesHost>::TxResultExt: PartialEq,
    {
        let caller = Address::repeat_byte(0x11);
        let counter = Address::repeat_byte(0x21);
        let reverter = Address::repeat_byte(0x22);
        let payee = Address::repeat_byte(0x23);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            &caller,
            AccountInfo {
                balance: U256::from(10u128.pow(18)),
                ..Default::default()
            },
        );
        // slot0 += 1; return slot0
        let counter_code = Bytecode::new_raw(Bytes::from_static(&[
            0x60, 0x00, 0x54, 0x60, 0x01, 0x01, 0x80, 0x60, 0x00, 0x55, 0x60, 0x00, 0x52, 0x60,
            0x20, 0x60, 0x00, 0xf3,
        ]));
        state.insert_account_info(&counter, account_with_code(counter_code));
        // revert(0, 0)
        let reverter_code = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd]));
        state.insert_account_info(&reverter, account_with_code(reverter_code));
        let tx = |to: Address, value: u64, nonce: u64| {
            to_tx(legacy_tx(caller, to, nonce, 100_000, 5, U256::from(value)))
        };
        let txs = [
            tx(counter, 0, 0),
            tx(counter, 0, 0),
            tx(payee, 1_000, 0),
            tx(reverter, 0, 0),
            tx(counter, 0, 7),
            tx(counter, 0, 0),
        ];

        let per_call: Vec<Result<TxResult<E::Types>, String>> = txs
            .iter()
            .map(|tx| {
                let mut evm = api.new_evm(block_env.clone(), state.clone());
                api.transact(&mut evm, tx.clone())
                    .map_err(|e| e.to_string())
            })
            .collect();
        let reused: Vec<Result<TxResult<E::Types>, String>> =
            api.with_call_executor(block_env, state.clone(), |evm| {
                txs.iter()
                    .map(|tx| api.transact(evm, tx.clone()).map_err(|e| e.to_string()))
                    .collect()
            });

        assert_eq!(reused, per_call);
        let one = Bytes::from(U256::from(1).to_be_bytes::<32>().to_vec());
        for i in [0, 1, 5] {
            assert_eq!(reused[i].as_ref().unwrap().output, one, "call {i}");
        }
        assert!(
            reused[2].as_ref().unwrap().is_success(),
            "the transfer succeeds"
        );
        assert!(
            !reused[3].as_ref().unwrap().is_success(),
            "the revert stays a revert"
        );
        assert!(reused[4].is_err(), "a wrong nonce is rejected");
    }

    pub(crate) fn account_with_code(code: Bytecode) -> AccountInfo {
        AccountInfo {
            code_hash: code.hash_slow(),
            code: Some(code),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::call_executor_test::{account_with_code, assert_matches_transact};
    use super::test_executor::{block_env, legacy_tx, EthExecutor};
    use super::*;
    use evm2::evm::InMemoryDB;
    use evm2::{AccountInfo, EvmFeatures, SpecId};

    #[test]
    fn test_multichain_cfg_env_zksync() {
        let cfg = ChainCfg {
            spec: MainnetSpecId::OSAKA,
            chain_id: 1,
            tx_gas_limit_cap: None,
            enabled_features: EvmFeatures::empty(),
            disabled_features: EvmFeatures::empty(),
            max_code_size: None,
            max_initcode_size: None,
            max_blobs_per_tx: None,
        };
        let env = MultiChainCfgEnv::Zksync(cfg.clone());
        assert!(env.is_zksync());
        let mainnet_env = MultiChainCfgEnv::Mainnet(cfg.map_spec(|_| SpecId::OSAKA));
        assert!(!mainnet_env.is_zksync());
    }

    #[test]
    fn call_executor_matches_per_call_transact() {
        assert_matches_transact(&EthExecutor::default(), &block_env(), |tx| tx);
    }

    #[test]
    fn default_consensus_cap_follows_the_execution_fork() {
        for spec in [SpecId::PRAGUE, SpecId::OSAKA, SpecId::AMSTERDAM] {
            let handler = EthExecutor { spec };
            let evm = handler.new_evm(block_env(), InMemoryDB::default());
            assert_eq!(
                handler.consensus_tx_gas_limit_cap(&evm),
                Version::base(spec).tx_gas_caps().0
            );
        }
    }

    #[test]
    fn default_estimation_execution_keeps_mainnet_fee_charging() {
        use alloy::primitives::{Address, Bytes, U256};
        use evm2::bytecode::Bytecode;

        let api = EthExecutor::default();
        let caller = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0x22);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            &caller,
            AccountInfo {
                balance: U256::from(1_000_000),
                nonce: 7,
                ..Default::default()
            },
        );
        // Return the caller's balance during execution, after reserving fees.
        let code = Bytecode::new_raw(Bytes::from_static(&[
            0x33, 0x31, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
        ]));
        state.insert_account_info(
            &target,
            AccountInfo {
                nonce: 1,
                ..account_with_code(code)
            },
        );
        let block_env = BlockEnvExt {
            basefee: U256::from(3),
            ..block_env()
        };
        let tx = legacy_tx(caller, target, 7, 50_000, 5, U256::from(7));
        let normal = api
            .transact(
                &mut api.new_evm(block_env.clone(), state.clone()),
                tx.clone(),
            )
            .unwrap();
        let estimated = api
            .transact_for_estimation(&mut api.new_evm(block_env.clone(), state), tx)
            .unwrap();
        assert_eq!(estimated, normal);
        assert_eq!(
            estimated.output.as_ref(),
            U256::from(749_993).to_be_bytes::<32>()
        );
        let (_, config) = api.evm_config(&block_env);
        assert!(config.version().features.contains(EvmFeatures::FEE_CHARGE));
    }

    #[test]
    fn default_gas_allowance_saturates_at_u64_max() {
        use alloy::primitives::{Address, U256};

        let caller = Address::repeat_byte(0x11);
        for (balance, gas_price, expected) in [
            (U256::from(1_000_000), 5, 200_000),
            // A tiny gas price with a large balance must not overflow u64.
            (U256::MAX, 1, u64::MAX),
        ] {
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                &caller,
                AccountInfo {
                    balance,
                    ..Default::default()
                },
            );
            let api = EthExecutor::default();
            let tx = legacy_tx(caller, Address::ZERO, 0, 0, gas_price, U256::ZERO);
            let allowance = api
                .gas_allowance(
                    &CallRequest::default(),
                    &tx,
                    &mut api.new_evm(BlockEnvExt::default(), db),
                )
                .unwrap();
            assert_eq!(allowance, expected);
        }
    }

    /// The evm2 build runs modexp on GMP, P256VERIFY on AWS-LC and KZG point
    /// evaluation on evm2's own blst code, while revm keeps its own backends.
    /// Every input, valid or not, must give the same success and output on both.
    #[test]
    fn accelerated_precompiles_match_revm() {
        use alloy::consensus::TxLegacy;
        use alloy::primitives::{hex, keccak256, Address, Bytes, TxKind, U256};
        use evm2::ethereum::TxEnvelope;
        use revm::precompile::Precompiles as RevmPrecompiles;

        const GAS_LIMIT: u64 = 10_000_000;
        let modexp = Address::with_last_byte(0x05);
        let point_evaluation = Address::with_last_byte(0x0a);
        let p256 = Address::left_padding_from(&[0x01, 0x00]);

        // Deterministic filler bytes, so the operands cover odd, even and
        // multi-limb values.
        let bytes = |seed: u8, len: usize| -> Vec<u8> {
            let mut out = Vec::with_capacity(len);
            let mut word = keccak256([seed]);
            while out.len() < len {
                out.extend_from_slice(word.as_slice());
                word = keccak256(word);
            }
            out.truncate(len);
            out
        };
        let modexp_input = |base: &[u8], exp: &[u8], modulus: &[u8]| -> Vec<u8> {
            [
                U256::from(base.len()).to_be_bytes::<32>().as_slice(),
                U256::from(exp.len()).to_be_bytes::<32>().as_slice(),
                U256::from(modulus.len()).to_be_bytes::<32>().as_slice(),
                base,
                exp,
                modulus,
            ]
            .concat()
        };

        let mut cases: Vec<(String, Address, Vec<u8>)> = Vec::new();
        let mut seed = 0u8;
        for (base_len, exp_len, mod_len) in [
            (1, 1, 1),
            (32, 32, 32),
            (33, 3, 33),
            (64, 32, 64),
            (128, 8, 128),
            (256, 4, 256),
            (512, 2, 512),
            (100, 1, 7),
        ] {
            seed += 3;
            let base = bytes(seed, base_len);
            let exp = bytes(seed + 1, exp_len);
            let mut odd = bytes(seed + 2, mod_len);
            *odd.last_mut().unwrap() |= 1;
            let mut even = odd.clone();
            *even.last_mut().unwrap() &= !1;
            for (kind, modulus) in [("odd", odd), ("even", even)] {
                cases.push((
                    format!("modexp {base_len}/{exp_len}/{mod_len} {kind}"),
                    modexp,
                    modexp_input(&base, &exp, &modulus),
                ));
            }
        }
        cases.push((
            "modexp zero modulus".into(),
            modexp,
            modexp_input(&[7], &[3], &[0; 32]),
        ));
        cases.push((
            "modexp modulus one".into(),
            modexp,
            modexp_input(&[7], &[3], &[1]),
        ));
        cases.push((
            "modexp zero exponent".into(),
            modexp,
            modexp_input(&[7], &[0], &[13]),
        ));
        cases.push(("modexp empty".into(), modexp, Vec::new()));

        // Daimo P256 verifier vector, also used by the revm-precompile tests.
        let p256_valid = hex!("4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4da73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d604aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff37618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e").to_vec();
        let mut p256_bad_sig = p256_valid.clone();
        p256_bad_sig[40] ^= 1;
        let mut p256_off_curve = p256_valid.clone();
        p256_off_curve[159] ^= 1;
        cases.push(("p256 valid".into(), p256, p256_valid.clone()));
        cases.push(("p256 bad signature".into(), p256, p256_bad_sig));
        cases.push(("p256 key off the curve".into(), p256, p256_off_curve));
        cases.push(("p256 short".into(), p256, p256_valid[..159].to_vec()));
        cases.push(("p256 zeros".into(), p256, vec![0; 160]));

        // c-kzg-4844 verify_kzg_proof_case_correct_proof_4_4, also used by the
        // revm-precompile tests.
        let commitment = hex!("8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7");
        // 0x01 ++ sha256(commitment)[1..]
        let versioned_hash =
            hex!("01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b");
        let z = hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000");
        let y = hex!("1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9");
        let proof = hex!("a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c");
        let kzg_valid = [
            &versioned_hash[..],
            &z[..],
            &y[..],
            &commitment[..],
            &proof[..],
        ]
        .concat();
        let mut kzg_bad_proof = kzg_valid.clone();
        kzg_bad_proof[192 - 1] ^= 1;
        let mut kzg_wrong_y = kzg_valid.clone();
        kzg_wrong_y[95] ^= 1;
        let mut kzg_wrong_hash = kzg_valid.clone();
        kzg_wrong_hash[31] ^= 1;
        cases.push(("kzg valid".into(), point_evaluation, kzg_valid.clone()));
        cases.push(("kzg bad proof".into(), point_evaluation, kzg_bad_proof));
        cases.push(("kzg wrong y".into(), point_evaluation, kzg_wrong_y));
        cases.push((
            "kzg wrong versioned hash".into(),
            point_evaluation,
            kzg_wrong_hash,
        ));
        cases.push((
            "kzg short".into(),
            point_evaluation,
            kzg_valid[..191].to_vec(),
        ));

        let caller = Address::repeat_byte(0x11);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            &caller,
            AccountInfo {
                balance: U256::from(10u128.pow(18)),
                ..Default::default()
            },
        );
        let api = EthExecutor::default();
        let revm = RevmPrecompiles::osaka();
        let mut valid_vectors = 0;
        for (name, to, input) in cases {
            let tx = alloy::consensus::transaction::Recovered::new_unchecked(
                TxEnvelope::Legacy(TxLegacy {
                    gas_limit: GAS_LIMIT,
                    to: TxKind::Call(to),
                    input: Bytes::from(input.clone()),
                    ..Default::default()
                }),
                caller,
            );
            let evm2_result = api
                .transact(&mut api.new_evm(block_env(), state.clone()), tx)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            let revm_result = revm
                .get(&to)
                .unwrap()
                .execute(&input, GAS_LIMIT, 0)
                .unwrap_or_else(|e| panic!("{name}: revm {e:?}"));
            let revm_success = revm_result.status.is_success();
            assert_eq!(evm2_result.is_success(), revm_success, "{name}: success");
            if revm_success {
                assert_eq!(evm2_result.output, revm_result.bytes, "{name}: output");
            }
            // The valid vectors really pass verification, so a broken vector
            // cannot make both sides fail the same way unnoticed.
            match name.as_str() {
                "p256 valid" => {
                    assert_eq!(
                        evm2_result.output.as_ref(),
                        U256::from(1).to_be_bytes::<32>().as_slice(),
                        "{name}: output"
                    );
                    valid_vectors += 1;
                }
                "kzg valid" => {
                    // FIELD_ELEMENTS_PER_BLOB ++ BLS_MODULUS
                    assert!(evm2_result.is_success(), "{name}: success");
                    assert_eq!(evm2_result.output.len(), 64, "{name}: output");
                    assert_eq!(
                        &evm2_result.output[..32],
                        U256::from(4096).to_be_bytes::<32>().as_slice(),
                        "{name}: output"
                    );
                    valid_vectors += 1;
                }
                _ => {}
            }
        }
        assert_eq!(valid_vectors, 2, "valid P256 and KZG vectors ran");
    }
}

/// A minimal Ethereum executor on evm2's base types, for the evm2 entry's tests.
#[cfg(test)]
pub(crate) mod test_executor {
    use super::{EvmExecutor, GasFeeHandler, Spec, ToJsonRpcError, Tx};
    use alloy::consensus::transaction::Recovered;
    use alloy::consensus::TxLegacy;
    use alloy::primitives::{Address, TxKind, U256};
    use evm2::config::ExecutionConfig;
    use evm2::env::BlockEnvExt;
    use evm2::ethereum::TxEnvelope;
    use evm2::precompile::PrecompileProvider;
    use evm2::registry::TxRegistry;
    use evm2::{BaseEvmTypes, Precompiles, SpecId, TxResult, Version};
    use jsonrpsee::core::RpcResult;
    use leafage_evm_types::{BlockInfo, CallRequest};

    pub(crate) struct EthExecutor {
        pub spec: SpecId,
    }

    impl Default for EthExecutor {
        fn default() -> Self {
            Self {
                spec: SpecId::OSAKA,
            }
        }
    }

    #[derive(Debug, thiserror::Error)]
    #[error("unreachable")]
    pub(crate) enum NoTransactionError {}

    impl ToJsonRpcError for NoTransactionError {
        fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
            match *self {}
        }
    }

    impl EvmExecutor for EthExecutor {
        type Types = BaseEvmTypes;
        type TransactionError = NoTransactionError;

        fn evm_config(
            &self,
            _block_env: &BlockEnvExt,
        ) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
            (
                self.spec,
                ExecutionConfig::for_spec_and_version(self.spec, Version::new(self.spec)),
            )
        }

        fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
            evm2::ethereum::ethereum_tx_registry(spec)
        }

        fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
            Box::new(Precompiles::base(spec))
        }

        fn create_txn_env(
            &self,
            _block: &BlockInfo,
            _request: CallRequest,
            _evm: &mut super::Evm<Self>,
        ) -> RpcResult<Recovered<Tx<Self>>> {
            unreachable!("tests build their transactions")
        }
    }

    impl GasFeeHandler for EthExecutor {}

    /// A block env whose gas limit admits every test transaction.
    pub(crate) fn block_env() -> BlockEnvExt {
        BlockEnvExt {
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        }
    }

    /// A legacy transaction from `caller`.
    pub(crate) fn legacy_tx(
        caller: Address,
        to: Address,
        nonce: u64,
        gas_limit: u64,
        gas_price: u128,
        value: U256,
    ) -> Recovered<TxEnvelope> {
        let tx = TxLegacy {
            nonce,
            gas_price,
            gas_limit,
            to: TxKind::Call(to),
            value,
            ..Default::default()
        };
        Recovered::new_unchecked(TxEnvelope::Legacy(tx), caller)
    }
}
