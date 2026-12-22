use crate::api_impl::evm2::core::{ChainCfg, MultiChainCfgEnv as Evm2MultiChainCfgEnv};
use crate::api_impl::token_collector::TokenCollector;
use alloy::consensus::BlockHeader;
use evm2::EvmFeatures;
use jsonrpsee::core::RpcResult;
use jsonrpsee::http_client::HttpClient;
use leafage_evm_chains::arbitrum::{ArbitrumEvmConfig, ArbitrumHardfork};
use leafage_evm_chains::arc::ArcChainConfig;
use leafage_evm_chains::base::BaseHardfork;
use leafage_evm_chains::bsc::BscHardfork;
use leafage_evm_chains::citrea::CitreaHardfork;
use leafage_evm_chains::conflux::ConfluxHardfork;
use leafage_evm_chains::cosmos::{CosmosEvmConfig, CosmosHardfork};
use leafage_evm_chains::hemi::HemiHardfork;
use leafage_evm_chains::iotex::IotexHardfork;
use leafage_evm_chains::mantle::MantleHardfork;
use leafage_evm_chains::monad::MonadHardfork;
use leafage_evm_chains::moonbeam::MoonbeamHardfork;
use leafage_evm_chains::polygon::PolygonHardfork;
use leafage_evm_chains::rsk::RskHardfork;
use leafage_evm_chains::tempo::hardfork::TempoHardfork;
use leafage_evm_storage::EvmStorageRead;
use leafage_evm_types::{
    BlockEnv, BlockId, BlockInfo, CallRequest, CfgEnv, DebankBlock, MainnetSpecId, OpSpecId, H256,
};
use revm::context::result::{EVMError, InvalidTransaction};
use revm::context::result::{ExecutionResult, HaltReason};
use revm::context::Transaction as TransactionTrait;
use revm::primitives::{eip7825, hardfork::SpecId as EthSpecId};
use revm::{DatabaseCommit, DatabaseRef};
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use std::fmt::Debug;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct EvmCfg<SpecId, CustomCfg> {
    pub is_archive: bool,
    pub normalize_state_key: bool,
    pub zksync: bool,
    pub cfg: CfgEnv<SpecId>,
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

pub(crate) trait ApiCore:
    ApiBase + EvmExecutor + GasFeeHandler<Tx = <Self as EvmExecutor>::Tx>
{
}

pub(crate) trait ApiBase: Sync + Send + 'static {
    type DB;
    type SpecId: Into<revm::primitives::hardfork::SpecId> + Clone;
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

    fn token_collector(&self) -> Option<&TokenCollector>;
}

pub(crate) trait GasFeeHandler: Sync + Send + 'static {
    type Tx: TxSetter + TransactionTrait + Clone;

    /// Resolve the chain's per-transaction gas cap at the requested execution
    /// block. Chains whose forks map to the same Ethereum spec can select their
    /// own schedule from `block_env`.
    fn consensus_tx_gas_limit_cap(&self, spec: EthSpecId, _block_env: &BlockEnv) -> u64 {
        if spec.is_enabled_in(EthSpecId::OSAKA) {
            eip7825::TX_GAS_LIMIT_CAP
        } else {
            u64::MAX
        }
    }

    /// The configured RPC gas cap in the gas unit of `block_env`'s transactions.
    /// Chains that count gas in another unit at some heights convert it from
    /// the state behind `db`.
    fn rpc_tx_gas_limit_cap<StateDB: DatabaseRef>(
        &self,
        configured: Option<u64>,
        _block_env: &BlockEnv,
        _db: StateDB,
    ) -> Option<u64> {
        configured
    }

    fn virtual_balance(&self) -> Option<alloy::primitives::U256> {
        None
    }

    fn gas_allowance<StateDB: DatabaseRef>(
        &self,
        _request: &CallRequest,
        tx: &Self::Tx,
        db: &StateDB,
        _block_env: &BlockEnv,
    ) -> RpcResult<u64> {
        use crate::error::rpc_error_with_code;
        use leafage_evm_types::DebankErrorCode;

        let caller = db.basic_ref(tx.caller()).map_err(|e| {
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
            .checked_div(alloy::primitives::U256::from(tx.gas_price()))
            .unwrap_or_default()
            .saturating_to::<u64>())
    }

    fn estimate_l1_overhead<StateDB>(
        &self,
        _block: &BlockInfo,
        _block_env: &BlockEnv,
        _tx: Self::Tx,
        _state: &StateDB,
    ) -> u64
    where
        StateDB: DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
    {
        0
    }
}

pub(crate) trait EvmExecutor: Sync + Send + 'static {
    type Tx: TxSetter + TransactionTrait + Clone;

    type TransactionError: ToJsonRpcError + GetTransactionError;

    type EvmHaltReason: std::fmt::Debug + Clone;

    fn create_txn_env<StateDB: DatabaseRef>(
        &self,
        block: &BlockInfo,
        block_env: &BlockEnv,
        request: CallRequest,
        db: StateDB,
        chain_id: u64,
    ) -> RpcResult<Self::Tx>;

    fn apply_pre_execution_changes<StateDB>(
        &self,
        _header: impl BlockHeader,
        _block_env: &BlockEnv,
        _state: &mut StateDB,
    ) -> RpcResult<()>
    where
        StateDB: DatabaseCommit + DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
    {
        Ok(())
    }

    fn transact<StateDB>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        tx: Self::Tx,
    ) -> Result<
        ExecutionResult<Self::EvmHaltReason>,
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB: DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static;

    /// Execute an isolated gas-estimation probe. Chains may override execution
    /// settings without changing ordinary calls or committed simulations.
    fn transact_for_estimation<StateDB>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        tx: Self::Tx,
    ) -> Result<
        ExecutionResult<Self::EvmHaltReason>,
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB: DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
    {
        self.transact(block_env, state, tx)
    }

    /// Runs `f` with an executor for a run of independent read-only calls that
    /// share `block_env` and `state`, such as the calls of one multicall. Each
    /// call behaves exactly like [`Self::transact`] and never sees another
    /// call's state changes. The default builds a fresh EVM for every call;
    /// chains whose EVM is costly to set up per call override it to keep one
    /// EVM for the whole run. A call that panics may leave that EVM
    /// mid-transaction, so the executor must not be called again after a
    /// panic.
    fn with_call_executor<StateDB, R>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        f: impl FnOnce(&mut CallExecutor<'_, Self, StateDB>) -> R,
    ) -> R
    where
        StateDB: DatabaseRef + Debug + Clone,
        StateDB::Error: Sync + Send + 'static,
    {
        f(&mut |tx| self.transact(block_env, state.clone(), tx))
    }

    fn inspect_tx_commit<StateDB, R, F>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Self::Tx,
    ) -> Result<
        (ExecutionResult<Self::EvmHaltReason>, R),
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB: DatabaseCommit + DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
        F: FnOnce(TracingInspector) -> R;
}

/// One read-only call of a [`EvmExecutor::with_call_executor`] run.
pub(crate) type CallExecutor<'a, E, StateDB> = dyn FnMut(
        <E as EvmExecutor>::Tx,
    ) -> Result<
        ExecutionResult<<E as EvmExecutor>::EvmHaltReason>,
        EVMError<<StateDB as DatabaseRef>::Error, <E as EvmExecutor>::TransactionError>,
    > + 'a;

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

pub(crate) trait GetTransactionError {
    fn get_transaction_error(&self) -> Option<InvalidTransaction>;
}

pub(crate) trait GetHaltReason {
    fn get_halt_reason(&self) -> Option<HaltReason>;
}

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
    C::DB: EvmStorageRead,
{
    /// State at `block_id`, failing with [`block_lookup_err`] or
    /// [`Self::block_unavailable_err`].
    ///
    /// [`block_lookup_err`]: crate::error::block_lookup_err
    pub(crate) fn resolve_state(
        &self,
        block_id: BlockId,
    ) -> RpcResult<<C::DB as EvmStorageRead>::StateDB> {
        self.inner
            .db()
            .state_at(block_id)
            .map_err(|e| crate::error::block_lookup_err(block_id, e))?
            .ok_or_else(|| self.block_unavailable_err(block_id))
    }
}

#[derive(Clone, Debug)]
pub enum MultiChainCfgEnv {
    Mainnet(CfgEnv<MainnetSpecId>),
    /// HyperEVM: mainnet execution rules with HyperCore-backed read precompiles.
    Hyper(CfgEnv<MainnetSpecId>),
    Zksync(CfgEnv<MainnetSpecId>),
    Arc((CfgEnv<MainnetSpecId>, ArcChainConfig)),
    Arbitrum((CfgEnv<ArbitrumHardfork>, Option<ArbitrumEvmConfig>)),
    Op(CfgEnv<OpSpecId>),
    Celo(leafage_evm_chains::celo::CeloCfgEnv),
    Base(CfgEnv<BaseHardfork>),
    Bsc(CfgEnv<BscHardfork>),
    Cosmos((CfgEnv<CosmosHardfork>, Option<CosmosEvmConfig>)),
    Iotex(CfgEnv<IotexHardfork>),
    Mantle(CfgEnv<MantleHardfork>),
    Monad(CfgEnv<MonadHardfork>),
    Moonbeam(CfgEnv<MoonbeamHardfork>),
    Polygon(CfgEnv<PolygonHardfork>),
    Rsk(CfgEnv<RskHardfork>),
    Hemi(CfgEnv<HemiHardfork>),
    Tempo(CfgEnv<TempoHardfork>),
    Citrea(CfgEnv<CitreaHardfork>),
    Conflux(CfgEnv<ConfluxHardfork>),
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
            MultiChainCfgEnv::Celo(cfg) => cfg.chain_id(),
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
            MultiChainCfgEnv::Conflux(cfg) => cfg.chain_id,
        }
    }

    pub fn is_zksync(&self) -> bool {
        matches!(self, MultiChainCfgEnv::Zksync(_))
    }
}

/// Whether `cfg`'s chain is served by the evm2 entry. A chain's migration
/// adds it here.
///
/// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
pub fn runs_on_evm2(cfg: &MultiChainCfgEnv) -> bool {
    matches!(cfg, MultiChainCfgEnv::Tempo(_))
}

// The node builds revm settings; the evm2 entry takes them converted.
// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
impl<SpecId> From<CfgEnv<SpecId>> for ChainCfg<SpecId> {
    fn from(cfg: CfgEnv<SpecId>) -> Self {
        let mut disabled_features = EvmFeatures::empty();
        // With the balance check off, evm2 tops the caller up to the most the
        // tx can cost, so the upfront charge never fails. Without fee charging
        // there is nothing to pay, so no top-up either.
        disabled_features.set(
            EvmFeatures::BALANCE_CHECK,
            cfg.disable_balance_check || cfg.disable_fee_charge,
        );
        disabled_features.set(EvmFeatures::BALANCE_TOP_UP, cfg.disable_fee_charge);
        disabled_features.set(EvmFeatures::FEE_CHARGE, cfg.disable_fee_charge);
        disabled_features.set(EvmFeatures::EIP3607, cfg.disable_eip3607);
        disabled_features.set(
            EvmFeatures::BLOCK_GAS_LIMIT_CHECK,
            cfg.disable_block_gas_limit,
        );
        disabled_features.set(EvmFeatures::BASE_FEE_CHECK, cfg.disable_base_fee);
        // revm is built without `optional_priority_fee_check`, so both keep
        // the priority fee check.
        disabled_features.set(EvmFeatures::TX_CHAIN_ID_CHECK, !cfg.tx_chain_id_check);
        disabled_features.set(EvmFeatures::NONCE_CHECK, cfg.disable_nonce_check);
        disabled_features.set(EvmFeatures::EIP3541, cfg.disable_eip3541);
        disabled_features.set(EvmFeatures::EIP7623, cfg.disable_eip7623);
        disabled_features.set(EvmFeatures::EIP7708, cfg.amsterdam_eip7708_disabled);
        disabled_features.set(
            EvmFeatures::EIP8246,
            cfg.amsterdam_eip8246_delayed_clear_disabled,
        );
        // revm switches these two on or off by setting, not only by spec.
        let mut enabled_features = EvmFeatures::empty();
        for (feature, enabled) in [
            (EvmFeatures::EIP8037, cfg.enable_amsterdam_eip8037),
            (EvmFeatures::EIP2780, cfg.enable_amsterdam_eip2780),
        ] {
            enabled_features.set(feature, enabled);
            disabled_features.set(feature, !enabled);
        }
        Self {
            spec: cfg.spec,
            chain_id: cfg.chain_id,
            tx_gas_limit_cap: cfg.tx_gas_limit_cap,
            enabled_features,
            disabled_features,
            max_code_size: cfg.limit_contract_code_size,
            // revm doubles the code size limit when no initcode limit is set.
            max_initcode_size: cfg.limit_contract_initcode_size.or_else(|| {
                cfg.limit_contract_code_size
                    .map(|size| size.saturating_mul(2))
            }),
            max_blobs_per_tx: cfg.max_blobs_per_tx.map(|max| max as usize),
        }
    }
}

// Chains with no evm2 settings yet fail to convert.
// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
impl TryFrom<MultiChainCfgEnv> for Evm2MultiChainCfgEnv {
    type Error = std::io::Error;

    fn try_from(cfg: MultiChainCfgEnv) -> Result<Self, Self::Error> {
        use MultiChainCfgEnv as Revm;
        Ok(match cfg {
            Revm::Mainnet(cfg) => Self::Mainnet(ChainCfg::from(cfg).map_spec(evm2_spec)),
            Revm::Hyper(cfg) => Self::Hyper(cfg.into()),
            Revm::Zksync(cfg) => Self::Zksync(cfg.into()),
            Revm::Arc((cfg, custom)) => Self::Arc((cfg.into(), custom)),
            Revm::Arbitrum((cfg, custom)) => Self::Arbitrum((cfg.into(), custom)),
            Revm::Op(cfg) => Self::Op(cfg.into()),
            Revm::Celo(cfg) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!("chain {} is not served by the evm2 entry", cfg.chain_id()),
                ))
            }
            Revm::Base(cfg) => Self::Base(cfg.into()),
            Revm::Bsc(cfg) => Self::Bsc(cfg.into()),
            Revm::Cosmos((cfg, custom)) => Self::Cosmos((cfg.into(), custom)),
            Revm::Iotex(cfg) => Self::Iotex(cfg.into()),
            Revm::Mantle(cfg) => Self::Mantle(cfg.into()),
            Revm::Monad(cfg) => Self::Monad(cfg.into()),
            Revm::Moonbeam(cfg) => Self::Moonbeam(cfg.into()),
            Revm::Polygon(cfg) => Self::Polygon(cfg.into()),
            Revm::Rsk(cfg) => Self::Rsk(cfg.into()),
            Revm::Hemi(cfg) => Self::Hemi(cfg.into()),
            Revm::Tempo(cfg) => Self::Tempo(cfg.into()),
            Revm::Citrea(cfg) => Self::Citrea(cfg.into()),
            Revm::Conflux(cfg) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!("chain {} is not served by the evm2 entry", cfg.chain_id),
                ))
            }
        })
    }
}

/// revm and evm2 name the same Ethereum forks.
///
/// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
fn evm2_spec(spec: MainnetSpecId) -> evm2::SpecId {
    use evm2::SpecId as Evm2;
    use MainnetSpecId as Revm;
    match spec {
        Revm::FRONTIER => Evm2::FRONTIER,
        Revm::HOMESTEAD => Evm2::HOMESTEAD,
        Revm::TANGERINE => Evm2::TANGERINE,
        Revm::SPURIOUS_DRAGON => Evm2::SPURIOUS_DRAGON,
        Revm::BYZANTIUM => Evm2::BYZANTIUM,
        Revm::PETERSBURG => Evm2::PETERSBURG,
        Revm::ISTANBUL => Evm2::ISTANBUL,
        Revm::BERLIN => Evm2::BERLIN,
        Revm::LONDON => Evm2::LONDON,
        Revm::MERGE => Evm2::MERGE,
        Revm::SHANGHAI => Evm2::SHANGHAI,
        Revm::CANCUN => Evm2::CANCUN,
        Revm::PRAGUE => Evm2::PRAGUE,
        Revm::OSAKA => Evm2::OSAKA,
        Revm::AMSTERDAM => Evm2::AMSTERDAM,
    }
}

/// Shared checks for [`EvmExecutor::with_call_executor`] overrides.
#[cfg(test)]
pub(crate) mod call_executor_test {
    use super::EvmExecutor;
    use alloy::primitives::{Address, Bytes, U256};
    use revm::context::result::ExecutionResult;
    use revm::context::{BlockEnv, TxEnv};
    use revm::{bytecode::Bytecode, database::InMemoryDB, state::AccountInfo};

    /// Runs the same calls through `with_call_executor` (one EVM for the run)
    /// and through `transact` (a fresh EVM per call) and asserts the results are
    /// equal: a counter that writes storage (each call must see the stored 0),
    /// a value transfer, a revert, a tx rejected for its nonce and the counter
    /// again, so no call may see another's writes, transfers or fee payments
    /// and a rejected call must not leak into the next one.
    pub(crate) fn assert_matches_transact<E>(
        api: &E,
        block_env: &BlockEnv,
        to_tx: impl Fn(TxEnv) -> E::Tx,
    ) where
        E: EvmExecutor,
        E::EvmHaltReason: PartialEq,
    {
        let caller = Address::repeat_byte(0x11);
        let counter = Address::repeat_byte(0x21);
        let reverter = Address::repeat_byte(0x22);
        let payee = Address::repeat_byte(0x23);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            caller,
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
        state.insert_account_info(counter, AccountInfo::from_bytecode(counter_code));
        // revert(0, 0)
        let reverter_code = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd]));
        state.insert_account_info(reverter, AccountInfo::from_bytecode(reverter_code));
        let tx = |to: Address, value: u64, nonce: u64| {
            to_tx(
                TxEnv::builder()
                    .caller(caller)
                    .to(to)
                    .nonce(nonce)
                    .gas_limit(100_000)
                    .gas_price(5)
                    .value(U256::from(value))
                    .build()
                    .unwrap(),
            )
        };
        let txs = [
            tx(counter, 0, 0),
            tx(counter, 0, 0),
            tx(payee, 1_000, 0),
            tx(reverter, 0, 0),
            tx(counter, 0, 7),
            tx(counter, 0, 0),
        ];

        let mut block_env = block_env.clone();
        let beneficiary = Address::repeat_byte(0xbe);
        if block_env.beneficiary.is_zero() {
            block_env.beneficiary = beneficiary;
        }

        #[derive(Clone, Debug)]
        struct TrackingDb {
            inner: InMemoryDB,
            basic_reads: std::sync::Arc<std::sync::Mutex<Vec<Address>>>,
        }

        impl revm::DatabaseRef for TrackingDb {
            type Error = <InMemoryDB as revm::DatabaseRef>::Error;

            fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
                self.basic_reads.lock().unwrap().push(address);
                self.inner.basic_ref(address)
            }

            fn code_by_hash_ref(
                &self,
                code_hash: alloy::primitives::B256,
            ) -> Result<Bytecode, Self::Error> {
                self.inner.code_by_hash_ref(code_hash)
            }

            fn storage_ref(
                &self,
                address: Address,
                index: U256,
            ) -> Result<U256, Self::Error> {
                self.inner.storage_ref(address, index)
            }

            fn block_hash_ref(&self, number: u64) -> Result<alloy::primitives::B256, Self::Error> {
                self.inner.block_hash_ref(number)
            }
        }

        let tracking = TrackingDb {
            inner: state,
            basic_reads: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        let per_call: Vec<Result<ExecutionResult<E::EvmHaltReason>, String>> = txs
            .iter()
            .map(|tx| {
                api.transact(&block_env, &tracking, tx.clone())
                    .map_err(|e| e.to_string())
            })
            .collect();
        let reused: Vec<Result<ExecutionResult<E::EvmHaltReason>, String>> = api
            .with_call_executor(&block_env, &tracking, |exec| {
                txs.iter()
                    .map(|tx| exec(tx.clone()).map_err(|e| e.to_string()))
                    .collect()
            });

        assert_eq!(reused, per_call);
        let reads = tracking.basic_reads.lock().unwrap();
        assert!(
            !reads.contains(&block_env.beneficiary),
            "read-only call paths must not load block.beneficiary from DB, got reads: {reads:?}"
        );
        let one = Bytes::from(U256::from(1).to_be_bytes::<32>().to_vec());
        for i in [0, 1, 5] {
            assert_eq!(reused[i].as_ref().unwrap().output(), Some(&one), "call {i}");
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use revm::context::TxEnv;

    struct DefaultGasFeeHandler;

    impl GasFeeHandler for DefaultGasFeeHandler {
        type Tx = TxEnv;
    }

    /// The node's revm settings carry over to the evm2 version: skipped
    /// checks, chain id, gas cap, and revm's initcode limit of twice the
    /// code size limit.
    ///
    /// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
    #[test]
    fn chain_cfg_applies_revm_settings() {
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
        cfg.disable_balance_check = true;
        cfg.disable_base_fee = true;
        cfg.chain_id = 10;
        cfg.tx_gas_limit_cap = Some(50_000_000);
        cfg.limit_contract_code_size = Some(0xc000);
        let mut version = evm2::Version::new(evm2::SpecId::OSAKA);
        ChainCfg::from(cfg).apply(&mut version);

        assert!(!version.features.contains(EvmFeatures::BALANCE_CHECK));
        assert!(version.features.contains(EvmFeatures::BALANCE_TOP_UP));
        assert!(version.features.contains(EvmFeatures::FEE_CHARGE));
        assert!(!version.features.contains(EvmFeatures::BASE_FEE_CHECK));
        assert!(version.features.contains(EvmFeatures::EIP3607));
        assert!(version
            .features
            .contains(EvmFeatures::BLOCK_GAS_LIMIT_CHECK));
        assert_eq!(version.chain_id, 10);
        assert_eq!(version.tx_gas_limit_cap, 50_000_000);
        assert_eq!(version.max_code_size, 0xc000);
        assert_eq!(version.max_initcode_size, 0x18000);
        assert_eq!(version.max_blobs_per_tx, usize::MAX);

        // With fee charging off revm also skips the balance check.
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
        cfg.disable_fee_charge = true;
        let mut version = evm2::Version::new(evm2::SpecId::OSAKA);
        ChainCfg::from(cfg).apply(&mut version);
        assert!(!version.features.contains(EvmFeatures::FEE_CHARGE));
        assert!(!version.features.contains(EvmFeatures::BALANCE_CHECK));
        assert!(!version.features.contains(EvmFeatures::BALANCE_TOP_UP));

        // The other checks and EIP switches.
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
        cfg.tx_chain_id_check = false;
        cfg.disable_nonce_check = true;
        cfg.disable_eip3541 = true;
        cfg.disable_eip7623 = true;
        cfg.enable_amsterdam_eip8037 = true;
        cfg.enable_amsterdam_eip2780 = true;
        let mut version = evm2::Version::new(evm2::SpecId::OSAKA);
        ChainCfg::from(cfg).apply(&mut version);
        for feature in [
            EvmFeatures::TX_CHAIN_ID_CHECK,
            EvmFeatures::NONCE_CHECK,
            EvmFeatures::EIP3541,
            EvmFeatures::EIP7623,
        ] {
            assert!(!version.features.contains(feature), "{feature:?}");
        }
        assert!(version.features.contains(EvmFeatures::EIP8037));
        assert!(version.features.contains(EvmFeatures::EIP2780));

        // Amsterdam with its switchable EIPs off.
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::AMSTERDAM);
        cfg.enable_amsterdam_eip8037 = false;
        cfg.enable_amsterdam_eip2780 = false;
        cfg.amsterdam_eip7708_disabled = true;
        cfg.amsterdam_eip8246_delayed_clear_disabled = true;
        let mut version = evm2::Version::new(evm2::SpecId::AMSTERDAM);
        ChainCfg::from(cfg).apply(&mut version);
        for feature in [
            EvmFeatures::EIP8037,
            EvmFeatures::EIP2780,
            EvmFeatures::EIP7708,
            EvmFeatures::EIP8246,
        ] {
            assert!(!version.features.contains(feature), "{feature:?}");
        }

        // Default settings keep the spec's features.
        for (revm, evm2) in [
            (MainnetSpecId::OSAKA, evm2::SpecId::OSAKA),
            (MainnetSpecId::AMSTERDAM, evm2::SpecId::AMSTERDAM),
        ] {
            let mut version = evm2::Version::new(evm2);
            ChainCfg::from(CfgEnv::new_with_spec(revm)).apply(&mut version);
            assert_eq!(version.features, evm2::Version::new(evm2).features);
        }

        // Without size limits the spec's own limits stay.
        let mut version = evm2::Version::new(evm2::SpecId::OSAKA);
        let spec_version = version;
        ChainCfg::from(CfgEnv::new_with_spec(MainnetSpecId::OSAKA)).apply(&mut version);
        assert_eq!(version.max_code_size, spec_version.max_code_size);
        assert_eq!(version.max_initcode_size, spec_version.max_initcode_size);
    }

    /// Celo has no evm2 settings yet, so its settings do not convert.
    #[test]
    fn celo_settings_do_not_convert_to_evm2() {
        let cfg = MultiChainCfgEnv::Celo(leafage_evm_chains::celo::CeloCfgEnv::L2(
            CfgEnv::new_with_spec(OpSpecId::JOVIAN),
        ));
        let err = Evm2MultiChainCfgEnv::try_from(cfg).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        let mainnet = MultiChainCfgEnv::Mainnet(CfgEnv::new_with_spec(MainnetSpecId::OSAKA));
        assert!(Evm2MultiChainCfgEnv::try_from(mainnet).is_ok());
    }

    #[test]
    fn test_multichain_cfg_env_zksync() {
        let env = MultiChainCfgEnv::Zksync(CfgEnv::new_with_spec(MainnetSpecId::OSAKA));
        assert!(env.is_zksync());
        let mainnet_env = MultiChainCfgEnv::Mainnet(CfgEnv::new_with_spec(MainnetSpecId::OSAKA));
        assert!(!mainnet_env.is_zksync());
    }

    #[test]
    fn default_consensus_cap_keeps_mainnet_eip7825_boundary() {
        let handler = DefaultGasFeeHandler;
        assert_eq!(
            handler.consensus_tx_gas_limit_cap(EthSpecId::PRAGUE, &BlockEnv::default()),
            u64::MAX
        );
        assert_eq!(
            handler.consensus_tx_gas_limit_cap(EthSpecId::OSAKA, &BlockEnv::default()),
            eip7825::TX_GAS_LIMIT_CAP
        );
    }

    #[test]
    fn default_estimation_execution_keeps_mainnet_fee_charging() {
        use crate::api_impl::{api_impl::NoneEvmCustomConfig, ApiImpl};
        use alloy::primitives::{Address, Bytes, U256};
        use revm::{bytecode::Bytecode, database::InMemoryDB, state::AccountInfo};

        let api = ApiImpl::<(), MainnetSpecId, NoneEvmCustomConfig>::new(
            (),
            CfgEnv::new_with_spec(EthSpecId::OSAKA),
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
        );
        let caller = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0x22);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            caller,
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
            target,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                nonce: 1,
                ..Default::default()
            },
        );
        let block_env = BlockEnv {
            basefee: 3,
            ..Default::default()
        };
        let tx = TxEnv::builder()
            .caller(caller)
            .to(target)
            .nonce(7)
            .gas_limit(50_000)
            .gas_price(5)
            .value(U256::from(7))
            .build()
            .unwrap();
        let normal = api.transact(&block_env, &state, tx.clone()).unwrap();
        let estimated = api.transact_for_estimation(&block_env, &state, tx).unwrap();
        assert_eq!(estimated, normal);
        assert_eq!(
            estimated.output().unwrap().as_ref(),
            U256::from(749_993).to_be_bytes::<32>()
        );
        assert!(!api.evm_cfg.cfg.disable_fee_charge);
    }

    #[test]
    fn default_gas_allowance_saturates_at_u64_max() {
        use alloy::primitives::{Address, U256};
        use revm::{database::InMemoryDB, state::AccountInfo};

        let caller = Address::repeat_byte(0x11);
        for (balance, gas_price, expected) in [
            (U256::from(1_000_000), 5, 200_000),
            // A tiny gas price with a large balance must not overflow u64.
            (U256::MAX, 1, u64::MAX),
        ] {
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                caller,
                AccountInfo {
                    balance,
                    ..Default::default()
                },
            );
            let tx = TxEnv::builder()
                .caller(caller)
                .gas_price(gas_price)
                .build()
                .unwrap();
            let allowance = DefaultGasFeeHandler
                .gas_allowance(&CallRequest::default(), &tx, &db, &BlockEnv::default())
                .unwrap();
            assert_eq!(allowance, expected);
        }
    }

    #[test]
    fn custom_chains_skip_beneficiary_on_calls_but_commit_on_inspect() {
        use crate::api_impl::{api_impl::NoneEvmCustomConfig, ApiImpl};
        use alloy::primitives::{Address, U256};
        use leafage_evm_chains::{
            arc::{ArcChainConfig, ARC_MAINNET_CHAIN_ID},
            cosmos::{CosmosEvmConfig, CosmosHardfork},
            monad::MonadHardfork,
            rsk::RskHardfork,
        };
        use revm::{database::InMemoryDB, state::AccountInfo};
        use revm_inspectors::tracing::TracingInspectorConfig;

        let mk_api = |chain_id| {
            let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
            cfg.chain_id = chain_id;
            cfg
        };

        let monad = ApiImpl::<(), MonadHardfork, NoneEvmCustomConfig>::new(
            (),
            CfgEnv::<MonadHardfork>::default(),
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
        );
        call_executor_test::assert_matches_transact(&monad, &BlockEnv::default(), |tx| tx);

        let rsk = ApiImpl::<(), RskHardfork, NoneEvmCustomConfig>::new(
            (),
            CfgEnv::<RskHardfork>::default(),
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
        );
        call_executor_test::assert_matches_transact(&rsk, &BlockEnv::default(), |tx| tx);

        let cosmos = ApiImpl::<(), CosmosHardfork, CosmosEvmConfig>::new(
            (),
            CfgEnv::<CosmosHardfork>::default(),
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
        );
        call_executor_test::assert_matches_transact(&cosmos, &BlockEnv::default(), |tx| tx);

        let arc = ApiImpl::<(), MainnetSpecId, ArcChainConfig>::new(
            (),
            mk_api(ARC_MAINNET_CHAIN_ID),
            Some(ArcChainConfig::mainnet()),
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
        );
        call_executor_test::assert_matches_transact(
            &arc,
            &BlockEnv {
                number: U256::ONE,
                timestamp: U256::ONE,
                gas_limit: 30_000_000,
                basefee: 1,
                ..Default::default()
            },
            |mut tx| {
                tx.chain_id = Some(ARC_MAINNET_CHAIN_ID);
                tx
            },
        );

        // Meanwhile `inspect_tx_commit` (used by simulateTransactions / pre_traceCall)
        // still credits `block.beneficiary`.
        let mainnet = ApiImpl::<(), MainnetSpecId, NoneEvmCustomConfig>::new(
            (),
            mk_api(1),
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
        );
        let caller = Address::repeat_byte(0x11);
        let beneficiary = Address::repeat_byte(0xbe);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(1_000_000),
                ..Default::default()
            },
        );
        let block_env = BlockEnv {
            beneficiary,
            basefee: 2,
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let tx = TxEnv::builder()
            .caller(caller)
            .to(Address::repeat_byte(0x22))
            .gas_limit(21_000)
            .gas_price(5)
            .build()
            .unwrap();
        let (res, ()) = mainnet
            .inspect_tx_commit(
                &block_env,
                &mut state,
                TracingInspectorConfig::default_parity(),
                |_| (),
                tx,
            )
            .unwrap();
        assert!(res.is_success());
        let credited = state
            .cache
            .accounts
            .get(&beneficiary)
            .expect("inspect_tx_commit must still credit beneficiary")
            .info
            .balance;
        assert_eq!(credited, U256::from((5 - 2) * 21_000));
    }
}
