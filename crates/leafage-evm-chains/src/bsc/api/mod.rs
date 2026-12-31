use crate::bsc::cas20;
use crate::bsc::hardforks::bsc::BscHardfork;
use crate::bsc::precompile::BscPrecompiles;
use crate::bsc::transaction::BscTxEnv;
use alloy::primitives::Address;
use evm2::{
    interpreter::{
        instructions::call_with, op, Gas, InterpreterState, MessageKind, Result, StackMut,
    },
    Evm, EvmConfig, EvmConfigSelector, EvmTypesHost, ExecutionConfig, ExecutionError, OpcodeConfig,
    SpecId,
};
use evm2_macros::instruction;

/// evm2 type family of BSC execution.
#[derive(Clone, Copy, Debug)]
pub struct BscEvmTypes;

impl EvmTypesHost for BscEvmTypes {
    type ConfigSelector = BscConfigSelector;
    type SpecId = BscHardfork;
    type Tx = BscTxEnv;
    type EvmExt = BscEvmExt;
    type MessageExt = ();
    type MessageResultExt = ();
    type TxEnvExt = ();
    type TxResultExt = ();
    type BlockEnvExt = ();
    type Host<'a> = Evm<'a, Self>;
}

/// BSC opcodes over an inherited Ethereum specification.
#[derive(Clone, Copy, Debug)]
pub struct BscConfig<const BASE_SPEC_ID: u32>(());

impl<const BASE_SPEC_ID: u32> EvmConfig<BscEvmTypes> for BscConfig<BASE_SPEC_ID> {
    const BASE_SPEC_ID: SpecId =
        SpecId::try_from_u32(BASE_SPEC_ID).expect("invalid BSC base spec id");
    const OPCODE_CONFIG: &'static OpcodeConfig<BscEvmTypes> = &{
        let mut config = OpcodeConfig::base::<Self>();
        config.set_instruction::<bsc_call>(op::CALL, config.static_gas(op::CALL));
        config.set_instruction::<bsc_callcode>(op::CALLCODE, config.static_gas(op::CALLCODE));
        config.set_instruction::<bsc_delegatecall>(
            op::DELEGATECALL,
            config.static_gas(op::DELEGATECALL),
        );
        config.set_instruction::<bsc_staticcall>(op::STATICCALL, config.static_gas(op::STATICCALL));
        config
    };
}

/// Selects BSC's opcode table for the active Ethereum specification.
#[derive(Clone, Copy, Debug)]
pub struct BscConfigSelector;

impl EvmConfigSelector<BscEvmTypes> for BscConfigSelector {
    type Config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> = BscConfig<BASE_SPEC_ID>;

    fn execution_config(spec: BscHardfork) -> ExecutionConfig<BscEvmTypes> {
        let spec_id = SpecId::from(spec);
        evm2::spec_to_generic!(spec_id, |SPEC_ID| ExecutionConfig::for_config::<
            BscConfig<SPEC_ID>,
        >())
    }
}

/// Values of the running transaction that the engine does not pass on to BSC's precompiles.
/// The handler overwrites all of them for every transaction.
#[derive(Clone, Debug, Default)]
pub struct BscEvmExt {
    /// [`BscTxEnv::milli_timestamp`].
    pub(crate) milli_timestamp: Option<u64>,
}

/// The error of a call to a CAS20 singleton leafage forwards (factory, activation registry,
/// policy registry; see [`cas20::is_forwarded`]), if `address` is one. The message format is
/// parsed by `leafage-evm-rpc` into `-39008`.
pub(crate) fn forwarded_precompile_error(spec: BscHardfork, address: &Address) -> Option<String> {
    (spec >= BscHardfork::Jenner && cas20::is_forwarded(address))
        .then(|| format!("unsupported precompile address: {address}"))
}

/// Whether code may not run in the context of the block's coinbase: such a frame fails and
/// consumes its gas (go-bsc `ErrCoinbaseAsContract`, gated on Pasteur by bnb-chain/bsc#989ad3b0d).
/// A plain transfer to the coinbase is unaffected.
///
/// A contract creation at the coinbase is not checked: it takes a coinbase override that names
/// the address of the new contract.
pub(crate) fn rejects_coinbase_code(spec: BscHardfork) -> bool {
    spec >= BscHardfork::Pasteur
}

/// Fails a call to a forwarded precompile before the engine checks its depth and balance, and
/// tells the precompile provider whether the call may run code at the coinbase.
fn call_inner(
    stack: StackMut<'_>,
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, BscEvmTypes>,
    kind: MessageKind,
) -> Result {
    call_with(
        stack,
        gas,
        state,
        kind,
        |_, state, message| {
            let host = state.host();
            let spec = host.config_spec_id();
            if let Some(error) = forwarded_precompile_error(spec, &message.call_target) {
                return Err(state.fail(ExecutionError::Fatal(error.into())));
            }
            if rejects_coinbase_code(spec) {
                // A STATICCALL enters go-bsc's `Run` even when the target has no code.
                let runs_code = kind == MessageKind::StaticCall || !message.code.is_empty();
                let to_coinbase = runs_code && message.destination == host.block().beneficiary;
                if let Some(precompiles) = BscPrecompiles::of(host) {
                    precompiles.set_call_to_coinbase(to_coinbase);
                }
            }
            Ok(())
        },
        |_, _, _, _| Ok(()),
    )
}

#[instruction(EvmTypes = BscEvmTypes, no_stack_preamble, hooked)]
fn bsc_call(cx: _) -> Result {
    call_inner(stack, cx.gas, cx.state, MessageKind::Call)
}

#[instruction(EvmTypes = BscEvmTypes, no_stack_preamble, hooked)]
fn bsc_callcode(cx: _) -> Result {
    call_inner(stack, cx.gas, cx.state, MessageKind::CallCode)
}

#[instruction(EvmTypes = BscEvmTypes, no_stack_preamble, hooked)]
fn bsc_delegatecall(cx: _) -> Result {
    call_inner(stack, cx.gas, cx.state, MessageKind::DelegateCall)
}

#[instruction(EvmTypes = BscEvmTypes, no_stack_preamble, hooked)]
fn bsc_staticcall(cx: _) -> Result {
    call_inner(stack, cx.gas, cx.state, MessageKind::StaticCall)
}
