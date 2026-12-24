use super::{APERTUM_CHAIN_ID, APERTUM_GRANITE_TIMESTAMP, TX_MAX_TOTAL_GAS_LIMIT};
use crate::error::{database_rpc_err, invalid_params_rpc_err};
use alloy::consensus::TxType;
use alloy::rpc::types::TransactionRequest;
use alloy::signers::Either;
use jsonrpsee::core::RpcResult;
use leafage_evm_types::{BlockEnv, CallRequest, CfgEnv, MainnetSpecId, H256, U256};
use revm::context::{Evm, TxEnv};
use revm::context_interface::{cfg::gas_params::GasId, Block, Cfg, ContextTr};
use revm::database::{DatabaseRef, WrapDatabaseRef};
use revm::handler::{instructions::EthInstructions, EthPrecompiles, PrecompileProvider};
use revm::interpreter::{interpreter::EthInterpreter, CallInputs, InterpreterResult};
use revm::precompile::{secp256r1::P256VERIFY_OSAKA, Precompiles};
use revm::primitives::{Address, AddressSet, TxKind};
use revm::{Context, MainBuilder, MainContext};
use std::sync::OnceLock;

/// Helper type for representing the fees of a [CallRequest]
pub(crate) struct CallFees {
    /// EIP-1559 priority fee
    max_priority_fee_per_gas: Option<U256>,
    /// Unified gas price setting
    ///
    /// Will be the configured `basefee` if unset in the request
    ///
    /// `gasPrice` for legacy,
    /// `maxFeePerGas` for EIP-1559
    gas_price: U256,
    /// Max Fee per Blob gas for EIP-4844 transactions
    max_fee_per_blob_gas: Option<U256>,
}

pub(crate) fn ensure_fees(
    call_gas_price: Option<U256>,
    call_max_fee: Option<U256>,
    call_priority_fee: Option<U256>,
    block_base_fee: U256,
    blob_versioned_hashes: Option<&[H256]>,
    max_fee_per_blob_gas: Option<U256>,
    block_blob_fee: Option<U256>,
) -> Option<CallFees> {
    let has_blob_hashes = blob_versioned_hashes
        .as_ref()
        .map(|blobs| !blobs.is_empty())
        .unwrap_or(false);

    match (
        call_gas_price,
        call_max_fee,
        call_priority_fee,
        max_fee_per_blob_gas,
    ) {
        (gas_price, None, None, None) => {
            // either legacy transaction or no fee fields are specified
            // when no fields are specified, set gas price to zero
            let gas_price = gas_price.unwrap_or(U256::ZERO);
            Some(CallFees {
                gas_price,
                max_priority_fee_per_gas: None,
                max_fee_per_blob_gas: has_blob_hashes.then_some(block_blob_fee).flatten(),
            })
        }
        (None, max_fee_per_gas, max_priority_fee_per_gas, None) => {
            // request for eip-1559 transaction
            let max_fee = max_fee_per_gas.unwrap_or(block_base_fee);

            let max_fee_per_blob_gas = has_blob_hashes.then_some(block_blob_fee).flatten();

            Some(CallFees {
                gas_price: max_fee,
                max_priority_fee_per_gas,
                max_fee_per_blob_gas,
            })
        }
        (None, max_fee_per_gas, max_priority_fee_per_gas, Some(max_fee_per_blob_gas)) => {
            // request for eip-4844 transaction
            let max_fee = max_fee_per_gas.unwrap_or(block_base_fee);

            Some(CallFees {
                gas_price: max_fee,
                max_priority_fee_per_gas,
                max_fee_per_blob_gas: Some(max_fee_per_blob_gas),
            })
        }
        _ => None,
    }
}

pub(crate) fn create_mainnet_txn_env<ODB: DatabaseRef, SpecId>(
    block_env: &BlockEnv,
    cfg_env: CfgEnv<SpecId>,
    request: CallRequest,
    db: ODB,
    origin_chain_id: u64,
) -> RpcResult<TxEnv> {
    let tx_type = if request.authorization_list.is_some() {
        TxType::Eip7702
    } else if request.sidecar.is_some() || request.max_fee_per_blob_gas.is_some() {
        TxType::Eip4844
    } else if request.max_fee_per_gas.is_some() || request.max_priority_fee_per_gas.is_some() {
        TxType::Eip1559
    } else if request.access_list.is_some() {
        TxType::Eip2930
    } else {
        TxType::Legacy
    } as u8;

    let TransactionRequest {
        from,
        to,
        gas_price,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        max_fee_per_blob_gas,
        gas,
        value,
        input,
        mut chain_id,
        access_list,
        blob_versioned_hashes,
        authorization_list,
        ..
    } = request.inner;

    let CallFees {
        max_priority_fee_per_gas,
        gas_price,
        max_fee_per_blob_gas,
    } = ensure_fees(
        gas_price.map(U256::from),
        max_fee_per_gas.map(U256::from),
        max_priority_fee_per_gas.map(U256::from),
        U256::from(block_env.basefee),
        blob_versioned_hashes.as_deref(),
        max_fee_per_blob_gas.map(U256::from),
        block_env.blob_gasprice().map(U256::from),
    )
    .ok_or_else(|| invalid_params_rpc_err("Invalid fee parameters"))?;

    let mut max_gas_limit = cfg_env
        .tx_gas_limit_cap
        .filter(|&cap| cap != 0)
        .unwrap_or(block_env.gas_limit);
    if cfg_env.enable_amsterdam_eip8037 {
        max_gas_limit = max_gas_limit.min(TX_MAX_TOTAL_GAS_LIMIT);
    }

    let gas_limit = gas.map_or(max_gas_limit, |g| g.min(max_gas_limit));

    let caller = from.unwrap_or_default();

    if chain_id.is_none() {
        chain_id = Some(origin_chain_id);
    }

    let nonce = db
        .basic_ref(caller)
        .map_err(|e| database_rpc_err(format!("get nonce failed: {e}")))?
        .map(|acc| acc.nonce)
        .unwrap_or_default();

    let env = TxEnv {
        tx_type,
        gas_limit: gas_limit
            .try_into()
            .map_err(|_| invalid_params_rpc_err("Invalid gas parameters"))?,
        nonce,
        caller,
        gas_price: gas_price.saturating_to(),
        gas_priority_fee: max_priority_fee_per_gas.map(|v| v.saturating_to()),
        kind: to.unwrap_or(TxKind::Create),
        value: value.unwrap_or_default(),
        data: input.into_input().unwrap_or_default(),
        chain_id,
        access_list: access_list.unwrap_or_default(),
        // EIP-4844 fields
        blob_hashes: blob_versioned_hashes.unwrap_or_default(),
        max_fee_per_blob_gas: max_fee_per_blob_gas
            .map(|v| v.saturating_to())
            .unwrap_or_default(),
        // EIP-7702 fields
        authorization_list: authorization_list
            .unwrap_or_default()
            .into_iter()
            .map(Either::Left)
            .collect(),
        ..Default::default()
    };

    Ok(env)
}

pub(crate) type MainnetEvm<StateDB, INSP, P> = Evm<
    Context<BlockEnv, TxEnv, CfgEnv<MainnetSpecId>, WrapDatabaseRef<StateDB>>,
    INSP,
    EthInstructions<
        EthInterpreter,
        Context<BlockEnv, TxEnv, CfgEnv<MainnetSpecId>, WrapDatabaseRef<StateDB>>,
    >,
    P,
    revm::handler::EthFrame,
>;

pub(crate) fn create_main_evm_from_state<StateDB, INSP>(
    block_env: BlockEnv,
    cfg: CfgEnv<MainnetSpecId>,
    state: StateDB,
    inspector: INSP,
) -> MainnetEvm<StateDB, INSP, MainnetPrecompiles>
where
    StateDB: DatabaseRef,
{
    let spec: revm::primitives::hardfork::SpecId = cfg.spec.into();
    let mut precompiles = EthPrecompiles::new(spec);
    if cfg.chain_id == APERTUM_CHAIN_ID
        && block_env.timestamp >= U256::from(APERTUM_GRANITE_TIMESTAMP)
    {
        static GRANITE_PRECOMPILES: OnceLock<Precompiles> = OnceLock::new();
        precompiles.precompiles = GRANITE_PRECOMPILES.get_or_init(|| {
            let mut precompiles = Precompiles::cancun().clone();
            // Subnet-EVM's P256Verify costs 6900 gas. Reuse this implementation
            // without enabling Ethereum Osaka opcodes or transaction gas rules.
            precompiles.extend([P256VERIFY_OSAKA]);
            precompiles
        });
    }
    let precompiles = MainnetPrecompiles {
        inner: precompiles,
        apertum: cfg.chain_id == APERTUM_CHAIN_ID,
    };
    create_main_evm_from_state_with_precompiles(block_env, cfg, state, inspector, precompiles)
}

/// Like [`create_main_evm_from_state`], but with the caller's precompile provider.
///
/// `simulateTransactions` uses it to install HyperCore read precompiles that forward
/// to the upstream instead of treating `0x800..=0x814` as empty accounts.
pub(crate) fn create_main_evm_from_state_with_precompiles<StateDB, INSP, P>(
    block_env: BlockEnv,
    mut cfg: CfgEnv<MainnetSpecId>,
    state: StateDB,
    inspector: INSP,
    precompiles: P,
) -> MainnetEvm<StateDB, INSP, P>
where
    StateDB: DatabaseRef,
{
    if cfg.chain_id == APERTUM_CHAIN_ID {
        // Subnet-EVM refundGas(true) ignores the refund counter, but still
        // reimburses unused gas. Revm caps refunds to spent / quotient; the
        // maximum quotient makes that zero for Apertum's bounded block gas
        // limit (12M), without changing opcode costs or fee settlement.
        cfg.gas_params
            .override_gas([(GasId::max_refund_quotient(), u64::MAX)]);
    }
    Context::mainnet()
        .with_block(block_env)
        .with_cfg(cfg)
        .with_ref_db(state)
        .build_mainnet_with_inspector(inspector)
        .with_precompiles(precompiles)
}

/// Preserve Ethereum execution while signalling Apertum's stateful precompiles
/// to the proxy. EVM storage alone is insufficient to reproduce Warp predicates
/// and chain context. Follow the existing Base/IoTeX -39008 fallback contract.
/// Reject in the provider, not just at the transaction target: nested calls must
/// abort the whole RPC rather than letting a contract swallow an empty result.
#[derive(Clone, Debug)]
pub(crate) struct MainnetPrecompiles {
    inner: EthPrecompiles,
    apertum: bool,
}

impl MainnetPrecompiles {
    fn requires_apertum_writer(&self, address: &Address) -> bool {
        self.apertum
            && address.as_slice()[0] == 2
            && address.as_slice()[1..19].iter().all(|&byte| byte == 0)
            && matches!(address.as_slice()[19], 1 | 3 | 4 | 5)
    }
}

impl<CTX: ContextTr> PrecompileProvider<CTX> for MainnetPrecompiles {
    type Output = InterpreterResult;

    fn set_spec(&mut self, spec: <CTX::Cfg as Cfg>::Spec) -> bool {
        PrecompileProvider::<CTX>::set_spec(&mut self.inner, spec)
    }

    fn run(
        &mut self,
        context: &mut CTX,
        inputs: &CallInputs,
    ) -> Result<Option<InterpreterResult>, String> {
        if self.requires_apertum_writer(&inputs.bytecode_address) {
            return Err(format!(
                "unsupported precompile address: {}",
                inputs.bytecode_address
            ));
        }
        PrecompileProvider::<CTX>::run(&mut self.inner, context, inputs)
    }

    fn warm_addresses(&self) -> &AddressSet {
        self.inner.warm_addresses()
    }

    fn contains(&self, address: &Address) -> bool {
        self.requires_apertum_writer(address) || self.inner.contains(address)
    }
}
