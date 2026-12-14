use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::{
    ApiCore, CallExecutor, Evm, EvmExecutor, GasFeeHandler, Spec, ToJsonRpcError, Tx, TxSetter,
};
use crate::api_impl::evm2::mainnet::evm::create_mainnet_txn_env;
use crate::error::rpc_error_with_code;
use alloy::consensus::transaction::Recovered;
use alloy::consensus::{BlockHeader, Transaction as _};
use alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS;
use alloy::eips::eip7840::BlobParams;
use alloy::eips::BlobScheduleBlobParams;
use alloy::primitives::{Address, U256};
use alloy_hardforks::ethereum::sepolia::{SEPOLIA_BPO1_TIMESTAMP, SEPOLIA_BPO2_TIMESTAMP};
use alloy_hardforks::{EthereumChainHardforks, EthereumHardforks};
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
use evm2::evm::{DynDatabase, SystemTx};
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerError, HandlerResult, TxRegistry};
use evm2::{
    AccountInfo, BaseEvmTypes, EvmFeatures, EvmTypes, Precompiles, SpecId, TxResult, Version,
};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::eth::mainnet::{
    eth_mainnet_blob_params_at, eth_mainnet_blob_schedule, ETH_MAINNET_CHAIN_ID,
};
use leafage_evm_types::{BlockInfo, CallRequest, DebankErrorCode, H256};
use std::convert::Infallible;

type MainnetApiImpl<DB> = ApiImpl<DB, SpecId, EthereumSchedule>;

const SEPOLIA_CHAIN_ID: u64 = 11_155_111;

/// The fork and blob schedule of an Ethereum network. Like reth, calls on
/// such a network run under the fork of their block and price blob gas with
/// the blob parameters of their block.
#[derive(Clone, Debug)]
pub struct EthereumSchedule {
    forks: EthereumChainHardforks,
    blobs: BlobScheduleBlobParams,
    /// Keep the configured spec, set with an explicit `--spec-id`. Blob gas
    /// is still priced by the schedule.
    fixed_spec: bool,
}

impl EthereumSchedule {
    /// The schedule of Ethereum mainnet or Sepolia, `None` for other chains.
    pub fn for_chain(chain_id: u64, fixed_spec: bool) -> Option<Self> {
        let (forks, blobs) = match chain_id {
            ETH_MAINNET_CHAIN_ID => (
                EthereumChainHardforks::mainnet(),
                eth_mainnet_blob_schedule(),
            ),
            SEPOLIA_CHAIN_ID => (
                EthereumChainHardforks::sepolia(),
                BlobScheduleBlobParams::mainnet().with_scheduled([
                    (SEPOLIA_BPO1_TIMESTAMP, BlobParams::bpo1()),
                    (SEPOLIA_BPO2_TIMESTAMP, BlobParams::bpo2()),
                ]),
            ),
            _ => return None,
        };
        Some(Self {
            forks,
            blobs,
            fixed_spec,
        })
    }

    /// The fork of the block at `number` and `timestamp`, as alloy-evm's
    /// `spec_by_timestamp_and_block_number`.
    fn spec_at(&self, number: u64, timestamp: u64) -> SpecId {
        let forks = &self.forks;
        if forks.is_amsterdam_active_at_timestamp(timestamp) {
            SpecId::AMSTERDAM
        } else if forks.is_osaka_active_at_timestamp(timestamp) {
            SpecId::OSAKA
        } else if forks.is_prague_active_at_timestamp(timestamp) {
            SpecId::PRAGUE
        } else if forks.is_cancun_active_at_timestamp(timestamp) {
            SpecId::CANCUN
        } else if forks.is_shanghai_active_at_timestamp(timestamp) {
            SpecId::SHANGHAI
        } else if forks.is_paris_active_at_block(number) {
            SpecId::MERGE
        } else if forks.is_london_active_at_block(number) {
            SpecId::LONDON
        } else if forks.is_berlin_active_at_block(number) {
            SpecId::BERLIN
        } else if forks.is_istanbul_active_at_block(number) {
            SpecId::ISTANBUL
        } else if forks.is_petersburg_active_at_block(number) {
            SpecId::PETERSBURG
        } else if forks.is_byzantium_active_at_block(number) {
            SpecId::BYZANTIUM
        } else if forks.is_spurious_dragon_active_at_block(number) {
            SpecId::SPURIOUS_DRAGON
        } else if forks.is_tangerine_whistle_active_at_block(number) {
            SpecId::TANGERINE
        } else if forks.is_homestead_active_at_block(number) {
            SpecId::HOMESTEAD
        } else {
            SpecId::FRONTIER
        }
    }
}

impl<DB> MainnetApiImpl<DB> {
    /// The spec a call in `block_env` runs under.
    fn spec_at(&self, block_env: &BlockEnvExt) -> SpecId {
        match &self.evm_cfg.custom_cfg {
            Some(schedule) if !schedule.fixed_spec => schedule.spec_at(
                block_env.number.saturating_to(),
                block_env.timestamp.saturating_to(),
            ),
            _ => self.evm_cfg.cfg.spec,
        }
    }
}

/// Native balance lent to a caller for the gas fee of one transaction.
///
/// With the balance check off, evm2 tops a caller's balance up to the most
/// the transaction can cost and keeps it, so a caller that cannot pay the
/// fee ends richer than it started. Leafage lends the fee part instead and
/// takes it back afterwards; the value part stays topped up, so a transfer
/// above the balance still succeeds.
struct FeeLoan {
    caller: Address,
    amount: U256,
    /// The caller's overlay entry before the loan, restored when the
    /// transaction's state is discarded.
    cached: Option<Option<AccountInfo>>,
}

impl FeeLoan {
    /// Lends `tx`'s caller the part of its gas fee it cannot pay.
    fn lend<T: EvmTypes>(
        evm: &mut evm2::Evm<'_, T>,
        tx: &Recovered<TxEnvelope>,
    ) -> HandlerResult<Option<Self>> {
        if evm.feature(EvmFeatures::BALANCE_CHECK) || !evm.feature(EvmFeatures::BALANCE_TOP_UP) {
            return Ok(None);
        }
        let caller = tx.signer();
        let info = evm.read_account_info(&caller)?;
        let balance = info.as_ref().map_or(U256::ZERO, |info| info.balance);
        let fee = U256::from(tx.gas_limit()) * U256::from(tx.max_fee_per_gas())
            + U256::from(tx.blob_gas_used().unwrap_or_default())
                * U256::from(tx.max_fee_per_blob_gas().unwrap_or_default());
        let amount = fee
            .saturating_add(tx.value())
            .saturating_sub(balance.max(tx.value()));
        if amount.is_zero() {
            return Ok(None);
        }
        let overlay = evm.overlay_db_mut();
        let cached = overlay.cache.accounts.get(&caller).cloned();
        let mut info = info.unwrap_or_default();
        info.balance += amount;
        overlay.insert_account_info(&caller, info);
        Ok(Some(Self {
            caller,
            amount,
            cached,
        }))
    }

    /// Takes the loan back: from the committed balance, or by restoring the
    /// caller's entry when the transaction's state was discarded.
    fn repay<T: EvmTypes>(self, evm: &mut evm2::Evm<'_, T>, committed: bool) {
        let overlay = evm.overlay_db_mut();
        if !committed {
            match self.cached {
                Some(entry) => overlay.cache.accounts.insert(self.caller, entry),
                None => overlay.cache.accounts.remove(&self.caller),
            };
            return;
        }
        if let Some(mut info) = overlay.account_info(&self.caller).cloned() {
            info.balance = info.balance.saturating_sub(self.amount);
            overlay.insert_account_info(&self.caller, info);
        }
    }
}

/// Runs `f` on `tx` with the eth_call settings evm2 has no option for: a
/// transaction with a zero gas price sees a zero base fee, as in reth and
/// geth, and the caller is lent the gas fee it cannot pay ([`FeeLoan`]).
/// `f` returns whether it committed the transaction's state.
fn with_call_settings<T: EvmTypes, R>(
    evm: &mut evm2::Evm<'_, T>,
    tx: &Recovered<TxEnvelope>,
    f: impl FnOnce(&mut evm2::Evm<'_, T>) -> HandlerResult<(R, bool)>,
) -> HandlerResult<R> {
    let block = *evm.block();
    let zero_basefee = tx.max_fee_per_gas() == 0 && !block.basefee.is_zero();
    if zero_basefee {
        let mut zero = block;
        zero.basefee = U256::ZERO;
        evm.set_block(zero);
    }
    let res = FeeLoan::lend(evm, tx).and_then(|loan| {
        let res = f(evm);
        if let Some(loan) = loan {
            loan.repay(evm, matches!(res, Ok((_, true))));
        }
        res
    });
    if zero_basefee {
        evm.set_block(block);
    }
    res.map(|(res, _)| res)
}

/// Applies EIP-2935's parent-hash write before executing a block's transactions.
///
/// Shared with the HyperEVM executor, whose execution rules match mainnet's.
pub(crate) fn apply_blockhashes_contract_call<T: EvmTypes>(
    parent_block_hash: H256,
    evm: &mut evm2::Evm<'_, T>,
) -> RpcResult<()> {
    if !evm.spec_id().enables(SpecId::PRAGUE) {
        return Ok(());
    }

    if evm.block().number.is_zero() {
        return Ok(());
    }

    // Dropping the executed call would discard its write.
    let _result = evm
        .system_call(SystemTx::new(
            HISTORY_STORAGE_ADDRESS,
            parent_block_hash.0.into(),
        ))
        .map_err(|e| {
            let code = match e {
                HandlerError::Database(_) => DebankErrorCode::DataBaseFailed,
                _ => DebankErrorCode::InternalError,
            };
            rpc_error_with_code(
                code as i32,
                format!("EIP-2935 blockhashes contract call failed: {e}"),
            )
        })?
        .commit();
    Ok(())
}

impl<DB> GasFeeHandler for MainnetApiImpl<DB> where DB: Sync + Send + 'static {}

impl<DB> EvmExecutor for MainnetApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Types = BaseEvmTypes;
    type TransactionError = Infallible;

    fn evm_config(&self, block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
        let cfg = &self.evm_cfg.cfg;
        let spec = self.spec_at(block_env);
        let mut version = Version::new(spec);
        cfg.apply(&mut version);
        (spec, ExecutionConfig::for_spec_and_version(spec, version))
    }

    fn blob_params(&self, timestamp: u64) -> BlobParams {
        self.evm_cfg
            .custom_cfg
            .as_ref()
            .and_then(|schedule| {
                eth_mainnet_blob_params_at(&schedule.forks, &schedule.blobs, timestamp)
            })
            .unwrap_or(BlobParams::cancun())
    }

    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        ethereum_tx_registry(spec)
    }

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
        Box::new(Precompiles::base(spec))
    }

    fn create_txn_env(
        &self,
        _block: &BlockInfo,
        request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>> {
        // Like reth's eth_call, a request without a gas limit that pays a gas
        // price may use only the gas its caller can pay, up to the block's.
        let allowance_request = request.gas.is_none().then(|| request.clone());
        let mut tx =
            create_mainnet_txn_env(&self.evm_cfg.cfg, request, evm, self.evm_cfg.cfg.chain_id)?;
        if let Some(request) = allowance_request.filter(|_| tx.max_fee_per_gas() > 0) {
            let cap = self
                .gas_allowance(&request, &tx, evm)?
                .min(evm.block().gas_limit.saturating_to());
            if cap < tx.gas_limit() {
                tx.inner_mut().set_gas_limit(cap);
            }
        }
        Ok(tx)
    }

    fn transact(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        if self.evm_cfg.zksync {
            let caller = tx.signer();
            let to = tx.to();
            let data = tx.input().clone();
            let gas_limit = tx.gas_limit();
            return crate::api_impl::evm2::zksync_era::execute_era_call::<Self::Types, _>(
                evm.overlay_db_mut(),
                caller,
                to,
                data.as_ref(),
                gas_limit,
            );
        }

        with_call_settings(evm, &tx, |evm| evm.call_tx(&tx).map(|res| (res, false)))
    }

    /// Keeps one EVM for the whole run, so its frame stack, instruction table
    /// and precompile set are built once instead of per call. zkSync calls
    /// take their branch in [`Self::transact`].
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

    fn apply_pre_execution_changes(
        &self,
        header: impl BlockHeader,
        evm: &mut Evm<Self>,
    ) -> RpcResult<()> {
        apply_blockhashes_contract_call(header.parent_hash(), evm)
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
        let res = with_call_settings(evm, &tx, |evm| {
            Ok((
                evm.transact_with_inspector(&tx, &mut inspector)?.commit(),
                true,
            ))
        })?;
        Ok((res, inspector_collect(inspector)))
    }
}

// evm2 reports Ethereum's invalid transactions as HandlerError variants.
impl ToJsonRpcError for Infallible {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match *self {}
    }
}

impl TxSetter for TxEnvelope {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        match self {
            TxEnvelope::Legacy(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip2930(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip1559(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip4844(tx) => {
                AsMut::<alloy::consensus::TxEip4844>::as_mut(tx).gas_limit = gas_limit
            }
            TxEnvelope::Eip7702(tx) => tx.gas_limit = gas_limit,
        }
    }
}

impl<DB> ApiCore for MainnetApiImpl<DB> where DB: Sync + Send + 'static {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::evm2::core::call_executor_test::assert_matches_transact;
    use crate::api_impl::evm2::core::ChainCfg;

    #[test]
    fn mainnet_schedule_selects_the_fork_and_blob_parameters_of_the_block() {
        use alloy_hardforks::ethereum::mainnet::{
            MAINNET_BPO2_TIMESTAMP, MAINNET_CANCUN_TIMESTAMP, MAINNET_LONDON_BLOCK,
            MAINNET_OSAKA_TIMESTAMP, MAINNET_PARIS_BLOCK, MAINNET_PRAGUE_TIMESTAMP,
        };
        let schedule = EthereumSchedule::for_chain(ETH_MAINNET_CHAIN_ID, false).unwrap();
        assert_eq!(schedule.spec_at(0, 0), SpecId::FRONTIER);
        assert_eq!(schedule.spec_at(MAINNET_LONDON_BLOCK, 0), SpecId::LONDON);
        assert_eq!(schedule.spec_at(MAINNET_PARIS_BLOCK, 0), SpecId::MERGE);
        assert_eq!(
            schedule.spec_at(0, MAINNET_CANCUN_TIMESTAMP),
            SpecId::CANCUN
        );
        assert_eq!(
            schedule.spec_at(0, MAINNET_PRAGUE_TIMESTAMP - 1),
            SpecId::CANCUN
        );
        assert_eq!(schedule.spec_at(0, MAINNET_OSAKA_TIMESTAMP), SpecId::OSAKA);
        assert!(EthereumSchedule::for_chain(SEPOLIA_CHAIN_ID, false).is_some());
        assert!(EthereumSchedule::for_chain(56, false).is_none());

        // Block 26,612,082 is past BPO2; Cancun's parameters overprice its blob gas.
        let api = |schedule| {
            ApiImpl::<(), SpecId, EthereumSchedule>::new(
                (),
                ChainCfg {
                    spec: SpecId::OSAKA,
                    chain_id: ETH_MAINNET_CHAIN_ID,
                    tx_gas_limit_cap: None,
                    enabled_features: EvmFeatures::empty(),
                    disabled_features: EvmFeatures::empty(),
                    max_code_size: None,
                    max_initcode_size: None,
                    max_blobs_per_tx: None,
                },
                schedule,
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
        };
        let mut block = BlockInfo {
            inner: leafage_evm_types::Block::empty(Default::default()),
            other: Default::default(),
        };
        block.inner.header.inner.timestamp = MAINNET_BPO2_TIMESTAMP + 1;
        block.inner.header.inner.excess_blob_gas = Some(0xa694f8b);
        let blob_fee = |api: &ApiImpl<(), SpecId, EthereumSchedule>| {
            api.block_env(&block).blob_basefee.saturating_to::<u128>()
        };
        assert_eq!(
            blob_fee(&api(Some(schedule))),
            BlobParams::bpo2().calc_blob_fee(0xa694f8b)
        );
        assert_eq!(
            blob_fee(&api(None)),
            BlobParams::cancun().calc_blob_fee(0xa694f8b)
        );
        assert!(BlobParams::bpo2().calc_blob_fee(0xa694f8b) < 10_000_000);
        // An explicit spec keeps the spec but not Cancun's blob parameters.
        let fixed = EthereumSchedule::for_chain(ETH_MAINNET_CHAIN_ID, true);
        assert_eq!(
            blob_fee(&api(fixed)),
            BlobParams::bpo2().calc_blob_fee(0xa694f8b)
        );
    }

    /// A multicall's calls run on one EVM give the same results as a fresh
    /// EVM per call.
    #[test]
    fn call_executor_matches_per_call_transact() {
        let api = ApiImpl::<(), SpecId, EthereumSchedule>::new(
            (),
            ChainCfg {
                spec: SpecId::OSAKA,
                chain_id: 1,
                tx_gas_limit_cap: None,
                enabled_features: EvmFeatures::empty(),
                disabled_features: EvmFeatures::empty(),
                max_code_size: None,
                max_initcode_size: None,
                max_blobs_per_tx: None,
            },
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
        let block_env = BlockEnvExt {
            basefee: U256::from(3),
            beneficiary: Address::repeat_byte(0xbb),
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        };
        assert_matches_transact(&api, &block_env, |tx| tx);
    }
}
