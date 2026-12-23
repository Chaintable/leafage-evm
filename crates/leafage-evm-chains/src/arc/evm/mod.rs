use super::{
    opcode::{
        arc_call, arc_callcode, arc_create, arc_delegatecall, arc_staticcall, not_activated,
        refused, ArcSelfdestruct, ARC_SELFDESTRUCT_STATIC_GAS, REFUSED_OPCODE,
    },
    precompile::call_from::{CallFromRunner, SubcallChild},
};
use crate::arc::{ArcChainConfig, ArcHardfork, ArcHardforkFlags};
use alloy::primitives::{Address, Bytes, U256};
use evm2::{
    env::{BlockEnv, BlockEnvExt},
    ethereum::TxEnvelope,
    evm::{DynDatabase, PrewarmSet},
    interpreter::op,
    precompile::PrecompileProvider,
    registry::TxRegistry,
    Evm, EvmConfig, EvmConfigSelector, EvmFeatures, EvmTypesHost, ExecutionConfig, OpcodeConfig,
    SpecId, TxResult, Version,
};
use std::{error::Error, fmt};

/// Errors detected while turning an RPC execution environment into an Arc EVM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArcEvmEnvError {
    ChainId { expected: u64, actual: u64 },
    EthereumSpec { expected: SpecId, actual: SpecId },
    BlockNumber(U256),
    Timestamp(U256),
}

impl fmt::Display for ArcEvmEnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChainId { expected, actual } => {
                write!(f, "Arc EVM requires chain ID {expected}, got {actual}")
            }
            Self::EthereumSpec { expected, actual } => {
                write!(
                    f,
                    "Arc EVM requires Ethereum spec {expected:?}, got {actual:?}"
                )
            }
            Self::BlockNumber(number) => {
                write!(f, "Arc block number does not fit in u64: {number}")
            }
            Self::Timestamp(timestamp) => {
                write!(f, "Arc block timestamp does not fit in u64: {timestamp}")
            }
        }
    }
}

impl Error for ArcEvmEnvError {}

impl ArcEvmEnvError {
    /// Checks that `config` can execute a block environment.
    pub fn check<Ext>(
        config: &ArcChainConfig,
        chain_id: u64,
        ethereum_spec: SpecId,
        block_env: &BlockEnvExt<Ext>,
    ) -> Result<(), Self> {
        if chain_id != config.chain_id() {
            return Err(Self::ChainId {
                expected: config.chain_id(),
                actual: chain_id,
            });
        }
        if ethereum_spec != ARC_ETHEREUM_SPEC {
            return Err(Self::EthereumSpec {
                expected: ARC_ETHEREUM_SPEC,
                actual: ethereum_spec,
            });
        }
        if u64::try_from(block_env.number).is_err() {
            return Err(Self::BlockNumber(block_env.number));
        }
        if u64::try_from(block_env.timestamp).is_err() {
            return Err(Self::Timestamp(block_env.timestamp));
        }
        Ok(())
    }
}

/// The Ethereum rules of every Arc hardfork.
pub(crate) const ARC_ETHEREUM_SPEC: SpecId = SpecId::OSAKA;

/// Arc's hardforks are independent flags on top of one Ethereum specification.
impl From<ArcHardforkFlags> for SpecId {
    fn from(_: ArcHardforkFlags) -> Self {
        ARC_ETHEREUM_SPEC
    }
}

/// evm2 type family of Arc execution.
#[derive(Clone, Copy, Debug)]
pub struct ArcEvmTypes;

impl EvmTypesHost for ArcEvmTypes {
    type ConfigSelector = ArcConfigSelector;
    type SpecId = ArcHardforkFlags;
    type Tx = TxEnvelope;
    type EvmExt = ArcEvmExt;
    type MessageExt = ArcMessageExt;
    type MessageResultExt = ();
    type TxEnvExt = ();
    type TxResultExt = ();
    type BlockEnvExt = ();
    type Host<'a> = Evm<'a, Self>;
}

/// Arc opcodes over an inherited Ethereum specification.
#[derive(Clone, Copy, Debug)]
pub struct ArcConfig<const BASE_SPEC_ID: u32>(());

impl<const BASE_SPEC_ID: u32> EvmConfig<ArcEvmTypes> for ArcConfig<BASE_SPEC_ID> {
    const BASE_SPEC_ID: SpecId =
        SpecId::try_from_u32(BASE_SPEC_ID).expect("invalid Arc base spec id");
    const OPCODE_CONFIG: &'static OpcodeConfig<ArcEvmTypes> = &{
        // Static gas of the call instructions is the warm access cost, as in Osaka.
        let mut config = OpcodeConfig::base::<Self>();
        config.set_instruction::<arc_call>(op::CALL, 100);
        config.set_instruction::<arc_callcode>(op::CALLCODE, 100);
        config.set_instruction::<arc_delegatecall>(op::DELEGATECALL, 100);
        config.set_instruction::<arc_staticcall>(op::STATICCALL, 100);
        config.set_instruction::<arc_create<false>>(op::CREATE, 0);
        config.set_instruction::<arc_create<true>>(op::CREATE2, 0);
        config.set_instruction::<ArcSelfdestruct>(op::SELFDESTRUCT, ARC_SELFDESTRUCT_STATIC_GAS);
        config.set_instruction::<refused>(REFUSED_OPCODE, 0);
        config.set_instruction::<not_activated>(op::SLOTNUM, 2);
        config.set_instruction::<not_activated>(op::DUPN, 3);
        config.set_instruction::<not_activated>(op::SWAPN, 3);
        config.set_instruction::<not_activated>(op::EXCHANGE, 3);
        config
    };
}

/// Selects Arc's opcode table. The instructions check the active hardforks themselves.
#[derive(Clone, Copy, Debug)]
pub struct ArcConfigSelector;

impl EvmConfigSelector<ArcEvmTypes> for ArcConfigSelector {
    type Config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> = ArcConfig<BASE_SPEC_ID>;

    fn execution_config(_: ArcHardforkFlags) -> ExecutionConfig<ArcEvmTypes> {
        ExecutionConfig::for_config::<ArcConfig<{ ARC_ETHEREUM_SPEC as u32 }>>()
    }
}

/// Values of the running transaction that the engine does not pass on to Arc's hooks.
/// The handler overwrites all of them for every transaction.
#[derive(Clone, Debug, Default)]
pub struct ArcEvmExt {
    /// The transaction's sender.
    pub(crate) sender: Address,
    pub(crate) intrinsic_gas: u64,
    pub(crate) floor_gas: u64,
    /// Precompiles, beneficiary and access-list addresses: before Zero8 only these count as
    /// warm for a SELFDESTRUCT that cannot pay for a cold target.
    pub(crate) selfdestruct_warm_addresses: PrewarmSet,
    /// Gas left when the last CallFrom child stopped, before the engine settles a halted frame
    /// as all spent.
    pub(crate) subcall_gas_left: Option<u64>,
    /// Under an inspector: what a CallFrom child has left once the current instruction has paid
    /// everything it pays before it grows memory.
    pub(crate) subcall_gas_before_memory: u64,
}

/// What Arc decided about a message before it runs, read by the instructions, the precompiles
/// and the inspector.
#[derive(Clone, Debug, Default)]
pub struct ArcMessageExt {
    /// Arc refused the message, which reverts instead of executing.
    pub(crate) refusal: Option<Box<Refusal>>,
    /// The value asked for, when a refusal replaced it by zero.
    pub(crate) requested_value: Option<U256>,
    /// The depth asked for, when a refusal replaced it to fail a creation early.
    pub(crate) requested_depth: Option<u16>,
    /// The address asked for, when it was replaced to run its code instead of a precompile.
    pub(crate) requested_call_target: Option<Address>,
    /// The child call a CallFrom message asks for.
    pub(crate) subcall: Option<Box<SubcallChild>>,
    /// This message is the child call of CallFrom.
    pub(crate) is_subcall_child: bool,
    /// Set for a tracer: the child call succeeded, but CallFrom failed after it.
    pub(crate) subcall_rolled_back: bool,
}

impl ArcMessageExt {
    /// Whether this child call of CallFrom succeeded and was undone because CallFrom failed
    /// after it. Only [`ArcInspector`](super::ArcInspector) reports it, in `call_end`.
    pub const fn subcall_rolled_back(&self) -> bool {
        self.subcall_rolled_back
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Refusal {
    /// ABI-encoded revert data.
    pub(crate) output: Bytes,
    pub(crate) cost: RefusalCost,
}

/// How much of its gas a refused frame spends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefusalCost {
    Nothing,
    /// The dispatch cost of a subcall precompile, or everything if there is less.
    Dispatch,
    All,
}

/// The execution config of `hardfork_flags` over `version`, the Ethereum version of Arc with
/// the caller's settings applied.
pub fn arc_execution_config(
    hardfork_flags: ArcHardforkFlags,
    mut version: Version,
) -> ExecutionConfig<ArcEvmTypes> {
    // Zero5 adopted EIP-7708 transfer logs on top of Osaka.
    version.features.set(
        EvmFeatures::EIP7708,
        hardfork_flags.is_active(ArcHardfork::Zero5),
    );
    ExecutionConfig::for_spec_and_version(hardfork_flags, version)
}

/// Builds an Arc EVM for `hardfork_flags`, with the interpreter runner CallFrom needs.
pub fn new_arc_evm<'a>(
    hardfork_flags: ArcHardforkFlags,
    config: ExecutionConfig<ArcEvmTypes>,
    block: BlockEnv<ArcEvmTypes>,
    registry: TxRegistry<ArcEvmTypes, TxResult<ArcEvmTypes>>,
    db: impl DynDatabase + 'a,
    precompiles: impl PrecompileProvider<ArcEvmTypes> + 'a,
) -> Evm<'a, ArcEvmTypes> {
    let mut evm =
        Evm::new_with_execution_config(config, hardfork_flags, block, registry, db, precompiles);
    evm.set_interpreter_runner(CallFromRunner);
    evm
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::{
        native::{
            blocklist_storage_slot, eip7708_transfer_log, revert_message, ERR_BLOCKED_ADDRESS,
            ERR_SELFDESTRUCTED_BALANCE_INCREASED, ERR_ZERO_ADDRESS,
        },
        opcode::before_call,
        precompile::{NATIVE_COIN_AUTHORITY_ADDRESS, NATIVE_COIN_CONTROL_ADDRESS},
        test_utils::{
            arc_evm_at, balance, block_env, call_tx, commit, evm_with, execute, genesis_db,
            insert_balance, insert_contract, is_slot_warm, mainnet_flags, message, storage, tx,
            ArcEvm, PRE_ZERO7,
        },
        ArcForkActivation, ArcHardforkSchedule, ArcInspector, ArcInvalidTransaction,
        ARC_MAINNET_CHAIN_ID, ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
        ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
    };
    use alloy::primitives::{address, Log, TxKind};
    use evm2::{
        evm::InMemoryDB,
        interpreter::{op as opcode, InstrStop},
        AccountInfo, Inspector, NoopInspector,
    };

    const SOURCE: Address = address!("1000000000000000000000000000000000000001");
    const TARGET: Address = address!("2000000000000000000000000000000000000002");
    const ZERO7: u64 = ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET;

    fn blocklist_in_db(db: &mut InMemoryDB, address: Address) {
        db.insert_account_storage(
            &NATIVE_COIN_CONTROL_ADDRESS,
            &blocklist_storage_slot(address),
            &U256::ONE,
        );
    }

    fn is_blocklist_slot_warm(evm: &mut ArcEvm, address: Address) -> bool {
        is_slot_warm(
            evm,
            NATIVE_COIN_CONTROL_ADDRESS,
            blocklist_storage_slot(address),
        )
    }

    /// The revert data Arc's checks give a call from `SOURCE`, if they refuse it.
    fn refusal_of_call(evm: &mut ArcEvm, target: Address, value: U256) -> Option<Bytes> {
        let mut message = message(SOURCE, target, Bytes::new(), value, 100_000);
        before_call(evm, &mut message).unwrap();
        message.ext.refusal.map(|refusal| {
            assert_eq!(
                refusal.cost,
                RefusalCost::Nothing,
                "Arc blocklist reads are unmetered"
            );
            refusal.output
        })
    }

    fn call_with_value_bytecode(target: Address, value: U256, revert_after_call: bool) -> Bytes {
        let mut code = vec![
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            0,
            opcode::PUSH1,
            0,
            opcode::PUSH32,
        ];
        code.extend_from_slice(&value.to_be_bytes::<32>());
        code.push(opcode::PUSH20);
        code.extend_from_slice(target.as_slice());
        code.extend_from_slice(&[opcode::GAS, opcode::CALL, opcode::POP]);
        if revert_after_call {
            code.extend_from_slice(&[opcode::PUSH1, 0, opcode::PUSH1, 0, opcode::REVERT]);
        } else {
            code.push(opcode::STOP);
        }
        code.into()
    }

    fn create_with_value_bytecode(init_code: &[u8], value: U256) -> Bytes {
        let mut code = Vec::new();
        for (offset, byte) in init_code.iter().enumerate() {
            code.extend_from_slice(&[
                opcode::PUSH1,
                *byte,
                opcode::PUSH1,
                offset as u8,
                opcode::MSTORE8,
            ]);
        }
        code.extend_from_slice(&[opcode::PUSH1, init_code.len() as u8, opcode::PUSH1, 0]);
        code.push(opcode::PUSH32);
        code.extend_from_slice(&value.to_be_bytes::<32>());
        code.extend_from_slice(&[opcode::CREATE, opcode::POP, opcode::STOP]);
        code.into()
    }

    #[test]
    fn mainnet_flags_are_resolved_for_each_block() {
        let flags = mainnet_flags(PRE_ZERO7);
        for hardfork in [
            ArcHardfork::Zero3,
            ArcHardfork::Zero4,
            ArcHardfork::Zero5,
            ArcHardfork::Zero6,
        ] {
            assert!(flags.is_active(hardfork));
        }
        assert!(!flags.is_active(ArcHardfork::Zero7));
        assert!(!flags.is_active(ArcHardfork::Zero8));
        assert_eq!(arc_evm_at(PRE_ZERO7, genesis_db()).config_spec_id(), flags);
    }

    #[test]
    fn check_rejects_wrong_chain_spec_and_oversized_block_fields() {
        let config = ArcChainConfig::mainnet();
        let check = |chain_id, spec, block: &BlockEnvExt| {
            ArcEvmEnvError::check(&config, chain_id, spec, block)
        };
        let block = block_env(PRE_ZERO7);
        let chain_id = ARC_MAINNET_CHAIN_ID;

        assert_eq!(check(chain_id, SpecId::OSAKA, &block), Ok(()));
        assert!(matches!(
            check(1, SpecId::OSAKA, &block),
            Err(ArcEvmEnvError::ChainId { actual: 1, .. })
        ));
        assert!(matches!(
            check(chain_id, SpecId::PRAGUE, &block),
            Err(ArcEvmEnvError::EthereumSpec {
                actual: SpecId::PRAGUE,
                ..
            })
        ));

        let too_large = U256::from(u64::MAX) + U256::ONE;
        let mut oversized = block;
        oversized.number = too_large;
        assert_eq!(
            check(chain_id, SpecId::OSAKA, &oversized),
            Err(ArcEvmEnvError::BlockNumber(too_large))
        );
        let mut oversized = block;
        oversized.timestamp = too_large;
        assert_eq!(
            check(chain_id, SpecId::OSAKA, &oversized),
            Err(ArcEvmEnvError::Timestamp(too_large))
        );
    }

    /// Ported from arc-node v0.9.0 `test_value_create_to_blocklisted_address`.
    #[test]
    fn value_create_to_blocklisted_address_is_invalid_from_zero9() {
        const SENDER: Address = address!("5555555555555555555555555555555555555555");
        const SENDER_NONCE: u64 = 5;
        const FACTORY: Address = address!("6666666666666666666666666666666666666666");
        // `cast compute-address <creator> --nonce <n>`
        const SENDER_CREATED_AT_5: Address = address!("5c6551b230a3794d6cd060f4234ecb45bab2f5ff");
        const FACTORY_CREATED_AT_1: Address = address!("73c4a97892c8afb97f81d2484cf310451d5abb12");

        // PUSH1 0; PUSH1 0; REVERT
        const REVERT_INITCODE: [u8; 5] = [0x60, 0, 0x60, 0, 0xfd];
        let mut factory_code = vec![opcode::PUSH5];
        factory_code.extend_from_slice(&REVERT_INITCODE);
        factory_code.extend_from_slice(&[
            opcode::PUSH1,
            0,
            opcode::MSTORE,
            opcode::PUSH1,
            5,
            opcode::PUSH1,
            27,
            opcode::PUSH1,
            100,
            opcode::CREATE,
            opcode::STOP,
        ]);
        let create = (TxKind::Create, Bytes::from_static(&REVERT_INITCODE));
        let nested = (TxKind::Call(FACTORY), Bytes::new());
        let unrelated = Address::with_last_byte(0xee);

        // (tx, value, blocked, zero9, Some((success, creator, creator nonce)) or None if invalid)
        for ((kind, data), value, blocked, zero9, expected) in [
            (&create, 100, unrelated, true, Some((false, SENDER, 6))),
            (
                &create,
                100,
                SENDER_CREATED_AT_5,
                false,
                Some((false, SENDER, 5)),
            ),
            (&create, 100, SENDER_CREATED_AT_5, true, None),
            (
                &create,
                0,
                SENDER_CREATED_AT_5,
                true,
                Some((false, SENDER, 6)),
            ),
            (
                &create,
                100,
                SENDER.create(SENDER_NONCE - 1),
                true,
                Some((false, SENDER, 6)),
            ),
            (&nested, 0, unrelated, false, Some((true, FACTORY, 2))),
            (&nested, 0, unrelated, true, Some((true, FACTORY, 2))),
            (
                &nested,
                0,
                FACTORY_CREATED_AT_1,
                false,
                Some((true, FACTORY, 1)),
            ),
            (
                &nested,
                0,
                FACTORY_CREATED_AT_1,
                true,
                Some((true, FACTORY, 1)),
            ),
        ] {
            for inspect in [false, true] {
                let mut db = genesis_db();
                db.insert_account_info(
                    &SENDER,
                    AccountInfo {
                        balance: U256::from(1000),
                        nonce: SENDER_NONCE,
                        ..Default::default()
                    },
                );
                insert_contract(&mut db, FACTORY, 1000, factory_code.clone());
                blocklist_in_db(&mut db, blocked);
                let timestamp = ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET - u64::from(!zero9);
                let mut evm = arc_evm_at(timestamp, db);
                let tx = tx(
                    SENDER,
                    *kind,
                    U256::from(value),
                    data.clone(),
                    200_000,
                    SENDER_NONCE,
                );
                let mut inspector = ArcInspector::new(NoopInspector::default());
                let outcome = if inspect {
                    evm.transact_with_inspector(&tx, &mut inspector)
                } else {
                    evm.transact(&tx)
                }
                .map(|executed| executed.commit());
                let case = format!("{kind:?} value={value} blocked={blocked} zero9={zero9}");
                match expected {
                    None => assert_eq!(
                        outcome.unwrap_err().external_ref::<ArcInvalidTransaction>(),
                        Some(&ArcInvalidTransaction::BlockedAddress),
                        "{case}"
                    ),
                    Some((success, creator, nonce)) => {
                        let outcome = outcome.unwrap();
                        assert_eq!(outcome.is_success(), success, "{case}");
                        let creator = evm.state_mut().account(&creator).unwrap();
                        assert_eq!(creator.nonce(), nonce, "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn osaka_standard_precompiles_include_p256() {
        let evm = arc_evm_at(PRE_ZERO7, genesis_db());
        let p256 = address!("0000000000000000000000000000000000000100");
        assert!(evm.precompiles().contains(&p256));
    }

    #[test]
    fn engine_transfer_logs_start_at_zero5() {
        let never = ArcForkActivation::Never;
        let always = ArcForkActivation::Block(0);
        let zero4 = ArcHardforkSchedule::new(always, always, never, never, never, never, never);
        let version = Version::new(SpecId::OSAKA);
        for (flags, active) in [
            (zero4.flags_at(1, 1), false),
            (mainnet_flags(PRE_ZERO7), true),
        ] {
            let config = arc_execution_config(flags, version);
            assert_eq!(
                config.version().features.contains(EvmFeatures::EIP7708),
                active
            );
        }
    }

    #[test]
    fn nested_call_blocklist_checks_source_before_target_without_gas_charge() {
        let mut db = genesis_db();
        blocklist_in_db(&mut db, SOURCE);
        blocklist_in_db(&mut db, TARGET);
        let mut evm = arc_evm_at(PRE_ZERO7, db);

        assert_eq!(
            refusal_of_call(&mut evm, TARGET, U256::ONE),
            Some(revert_message(ERR_BLOCKED_ADDRESS))
        );
        assert!(is_blocklist_slot_warm(&mut evm, SOURCE));
        assert!(!is_blocklist_slot_warm(&mut evm, TARGET));

        let call = message(SOURCE, TARGET, Bytes::new(), U256::ONE, 100_000);
        let result = execute(&mut evm, call);
        assert_eq!(result.stop, InstrStop::Revert);
        assert_eq!(result.output, revert_message(ERR_BLOCKED_ADDRESS));
        assert_eq!(result.gas.spent(), 0);
    }

    #[test]
    fn nested_zero_and_zero_value_checks_short_circuit_blocklist_reads() {
        let mut db = genesis_db();
        blocklist_in_db(&mut db, SOURCE);
        blocklist_in_db(&mut db, TARGET);
        let mut evm = arc_evm_at(PRE_ZERO7, db);

        assert_eq!(
            refusal_of_call(&mut evm, Address::ZERO, U256::ONE),
            Some(revert_message(ERR_ZERO_ADDRESS))
        );
        assert!(!is_blocklist_slot_warm(&mut evm, SOURCE));

        assert_eq!(refusal_of_call(&mut evm, TARGET, U256::ZERO), None);
        assert!(!is_blocklist_slot_warm(&mut evm, SOURCE));
    }

    #[test]
    fn nested_create_and_create2_check_the_derived_target() {
        // PUSH1 0 in memory as initcode; the salt of CREATE2 is 123.
        let init_code = Bytes::from_static(&[0x60, 0x00]);
        let salt = U256::from(123);
        let create_target = SOURCE.create(1);
        let create2_target =
            SOURCE.create2(salt.to_be_bytes(), alloy::primitives::keccak256(&init_code));
        for (create, target) in [
            (opcode::CREATE, create_target),
            (opcode::CREATE2, create2_target),
        ] {
            let mut code = vec![opcode::PUSH1, 0x60, opcode::PUSH1, 0, opcode::MSTORE8];
            if create == opcode::CREATE2 {
                code.extend_from_slice(&[opcode::PUSH1, 123]);
            }
            code.extend_from_slice(&[opcode::PUSH1, 2, opcode::PUSH1, 0, opcode::PUSH1, 1]);
            // Return the revert data of the creation, after checking that it pushed zero.
            code.extend_from_slice(&[
                create,
                opcode::PUSH1,
                0,
                opcode::MSTORE,
                opcode::RETURNDATASIZE,
                opcode::PUSH1,
                0,
                opcode::PUSH1,
                32,
                opcode::RETURNDATACOPY,
                opcode::RETURNDATASIZE,
                opcode::PUSH1,
                32,
                opcode::ADD,
                opcode::PUSH1,
                0,
                opcode::RETURN,
            ]);
            for (blocked, refused) in [(target, true), (TARGET, false)] {
                let mut db = genesis_db();
                insert_balance(&mut db, TARGET.create(0), 1_000_000);
                insert_contract(&mut db, SOURCE, 1, code.clone());
                blocklist_in_db(&mut db, blocked);
                let mut evm = arc_evm_at(PRE_ZERO7, db);
                let result = commit(&mut evm, &call_tx(TARGET.create(0), SOURCE, 200_000));
                assert!(result.is_success());
                let created = Address::from_slice(&result.output[12..32]);
                let nonce = evm.state_mut().account(&SOURCE).unwrap().nonce();
                if refused {
                    assert_eq!(created, Address::ZERO);
                    assert_eq!(result.output[32..], revert_message(ERR_BLOCKED_ADDRESS)[..]);
                    assert_eq!(nonce, 1, "a refused creation does not use the nonce");
                } else {
                    assert_eq!(created, target);
                    assert_eq!(nonce, 2);
                }
            }
        }
    }

    #[test]
    fn nested_transfer_rejects_a_selfdestructed_target_and_skips_self_logs() {
        let mut db = genesis_db();
        insert_balance(&mut db, SOURCE, 1);
        let mut evm = arc_evm_at(PRE_ZERO7, db);
        evm.state_mut().account(&TARGET).unwrap().mark_destructed();

        assert_eq!(
            refusal_of_call(&mut evm, TARGET, U256::ONE),
            Some(revert_message(ERR_SELFDESTRUCTED_BALANCE_INCREASED))
        );

        let self_transfer = message(SOURCE, SOURCE, Bytes::new(), U256::ONE, 100_000);
        assert!(execute(&mut evm, self_transfer).is_success());
        assert!(evm.logs().is_empty());
    }

    #[test]
    fn value_call_emits_exactly_one_eip7708_log_on_osaka() {
        let mut db = genesis_db();
        insert_balance(&mut db, SOURCE, 1_000_000);
        let mut evm = arc_evm_at(PRE_ZERO7, db);
        let value = U256::from(100);
        let kind = TxKind::Call(TARGET);
        let result = commit(&mut evm, &tx(SOURCE, kind, value, Bytes::new(), 21_000, 0));
        assert!(result.is_success());
        assert_eq!(result.logs, [eip7708_transfer_log(SOURCE, TARGET, value)]);
    }

    #[test]
    fn reverted_nested_call_and_create_remove_transfer_logs() {
        let sender = Address::with_last_byte(0x11);
        let caller = Address::with_last_byte(0x22);
        let reverting = Address::with_last_byte(0x33);
        let revert_code = [opcode::PUSH1, 0, opcode::PUSH1, 0, opcode::REVERT];
        let value = U256::from(100);
        let mut db = genesis_db();
        insert_balance(&mut db, sender, 1_000_000);
        insert_contract(&mut db, reverting, 0, revert_code.to_vec());

        for code in [
            call_with_value_bytecode(reverting, value, false),
            create_with_value_bytecode(&revert_code, value),
        ] {
            insert_contract(&mut db, caller, 1_000, code);
            let mut evm = arc_evm_at(PRE_ZERO7, db.clone());
            let result = commit(&mut evm, &call_tx(sender, caller, 120_000));
            assert!(result.is_success(), "only the nested frame reverts");
            assert!(result.logs.is_empty());
        }
    }

    #[test]
    fn parent_revert_rolls_back_selfdestruct_transfer_log() {
        let sender = Address::with_last_byte(0x51);
        let parent = Address::with_last_byte(0x52);
        let child = Address::with_last_byte(0x53);
        let beneficiary = Address::with_last_byte(0x54);
        let mut child_code = vec![opcode::PUSH20];
        child_code.extend_from_slice(beneficiary.as_slice());
        child_code.push(opcode::SELFDESTRUCT);

        let mut db = genesis_db();
        insert_balance(&mut db, sender, 1_000_000);
        let parent_code = call_with_value_bytecode(child, U256::ZERO, true);
        insert_contract(&mut db, parent, 0, parent_code);
        insert_contract(&mut db, child, 42, child_code);

        let mut evm = arc_evm_at(PRE_ZERO7, db);
        let result = commit(&mut evm, &call_tx(sender, parent, 150_000));

        assert!(result.is_revert());
        assert!(result.logs.is_empty());
        assert_eq!(balance(&mut evm, child), U256::from(42));
        assert_eq!(balance(&mut evm, beneficiary), U256::ZERO);
        let child = evm.state_mut().account(&child).unwrap();
        assert!(!child.is_empty_code_hash() && !child.is_destructed());
    }

    #[test]
    fn selfdestruct_dynamic_topup_oog_reverts_state_and_log() {
        let sender = Address::with_last_byte(0x61);
        let child = Address::with_last_byte(0x62);
        let target = Address::with_last_byte(0x63);
        let mut child_code = vec![opcode::PUSH20];
        child_code.extend_from_slice(target.as_slice());
        child_code.push(opcode::SELFDESTRUCT);

        let mut db = genesis_db();
        insert_balance(&mut db, sender, 1_000_000);
        insert_contract(&mut db, child, 42, child_code);

        // 30,000 execution gas covers PUSH20 + SELFDESTRUCT's static and cold-load costs,
        // but not the 25,000 new-account topup.
        let mut evm = arc_evm_at(PRE_ZERO7, db);
        let result = commit(&mut evm, &call_tx(sender, child, 21_000 + 30_000));

        assert_eq!(result.stop, InstrStop::OutOfGas);
        assert!(result.logs.is_empty());
        assert_eq!(balance(&mut evm, child), U256::from(42));
        assert_eq!(balance(&mut evm, target), U256::ZERO);
        let child = evm.state_mut().account(&child).unwrap();
        assert!(!child.is_empty_code_hash() && !child.is_destructed());
    }

    #[test]
    fn inspector_sees_selfdestruct_to_self_only_if_it_destroys() {
        #[derive(Default)]
        struct Targets(Vec<Address>);
        impl Inspector<ArcEvmTypes> for Targets {
            fn selfdestruct(
                &mut self,
                _: &Address,
                target: &Address,
                _: &U256,
                _: &mut Evm<'_, ArcEvmTypes>,
            ) {
                self.0.push(*target);
            }
        }
        let code = vec![opcode::ADDRESS, opcode::SELFDESTRUCT];
        let mut db = genesis_db();
        insert_balance(&mut db, SOURCE, 1_000_000);
        insert_contract(&mut db, TARGET, 0, code.clone());
        let create = tx(SOURCE, TxKind::Create, U256::ZERO, code.into(), 100_000, 0);
        for (tx, seen) in [
            (call_tx(SOURCE, TARGET, 100_000), vec![]),
            (create, vec![SOURCE.create(0)]),
        ] {
            let mut evm = arc_evm_at(ZERO7, db.clone());
            let mut inspector = ArcInspector::new(Targets::default());
            let result = evm
                .transact_with_inspector(&tx, &mut inspector)
                .unwrap()
                .commit();
            assert!(result.status);
            assert_eq!(inspector.into_inner().0, seen);
        }
    }

    #[test]
    fn zero7_value_transfer_probe_does_not_warm_target() {
        let mut evm = arc_evm_at(ZERO7, genesis_db());
        assert_eq!(refusal_of_call(&mut evm, TARGET, U256::ONE), None);
        assert!(
            !evm.state_mut().account(&TARGET).unwrap().is_warm(),
            "Zero7 selfdestruct probe must not warm the transfer target"
        );
    }

    #[test]
    fn normal_and_inspected_execution_give_the_same_result() {
        let mut db = genesis_db();
        insert_balance(&mut db, SOURCE, 1_000_000);
        let kind = TxKind::Call(TARGET);
        let tx = tx(SOURCE, kind, U256::ONE, Bytes::new(), 21_000, 0);
        let mut normal = arc_evm_at(PRE_ZERO7, db.clone());
        let normal_result = commit(&mut normal, &tx);

        let mut inspected = arc_evm_at(PRE_ZERO7, db);
        let mut inspector = ArcInspector::new(NoopInspector::default());
        let inspected_result = inspected
            .transact_with_inspector(&tx, &mut inspector)
            .unwrap()
            .commit();

        assert_eq!(normal_result, inspected_result);
        assert_eq!(normal_result.logs.len(), 1);
        for evm in [&mut normal, &mut inspected] {
            assert_eq!(balance(evm, SOURCE), U256::from(999_999));
            assert_eq!(balance(evm, TARGET), U256::ONE);
            assert_eq!(storage(evm, TARGET, U256::ZERO), U256::ZERO);
        }
    }

    #[test]
    fn inspector_sees_the_transfer_to_a_precompile_only_if_the_call_succeeds() {
        #[derive(Default)]
        struct Logs(Vec<Log>);
        impl Inspector<ArcEvmTypes> for Logs {
            fn log(&mut self, log: &Log, _: &mut Evm<'_, ArcEvmTypes>) {
                self.0.push(log.clone());
            }
        }

        let sha256 = Address::with_last_byte(2);
        let blake2f = Address::with_last_byte(9);
        for (target, succeeds) in [
            (sha256, true),
            (blake2f, false),
            (NATIVE_COIN_AUTHORITY_ADDRESS, false),
        ] {
            let mut db = genesis_db();
            insert_balance(&mut db, SOURCE, 1_000_000);
            let mut evm = arc_evm_at(ZERO7, db);
            let kind = TxKind::Call(target);
            let tx = tx(SOURCE, kind, U256::ONE, Bytes::new(), 100_000, 0);
            let mut inspector = ArcInspector::new(Logs::default());
            let result = evm
                .transact_with_inspector(&tx, &mut inspector)
                .unwrap()
                .commit();
            assert_eq!(result.status, succeeds, "{target}");
            let transfer = eip7708_transfer_log(SOURCE, target, U256::ONE);
            let expected = if succeeds { vec![transfer] } else { vec![] };
            assert_eq!(result.logs, expected, "{target}");
            assert_eq!(inspector.into_inner().0, expected, "{target}");
        }
    }

    #[test]
    fn traced_halts_use_all_gas_and_return_nothing() {
        use evm2::interpreter::{Interpreter, Message, MessageResult};

        #[derive(Default)]
        struct Ends(Vec<(InstrStop, u64, Bytes)>);
        impl Ends {
            fn push(&mut self, result: &MessageResult<ArcEvmTypes>) {
                let output = result.output.clone();
                self.0.push((result.stop, result.gas.spent(), output));
            }
        }
        impl Inspector<ArcEvmTypes> for Ends {
            fn call_end(
                &mut self,
                _: &mut Interpreter<'_, '_, ArcEvmTypes>,
                _: &Message<ArcEvmTypes>,
                result: &mut MessageResult<ArcEvmTypes>,
            ) {
                self.push(result);
            }
            fn create_end(
                &mut self,
                _: &mut Interpreter<'_, '_, ArcEvmTypes>,
                _: &Message<ArcEvmTypes>,
                result: &mut MessageResult<ArcEvmTypes>,
            ) {
                self.push(result);
            }
        }

        const GAS: u64 = 50_000;
        let run = |to: Address, code: Vec<u8>| {
            let mut db = genesis_db();
            insert_balance(&mut db, SOURCE, 1_000_000);
            insert_contract(&mut db, TARGET, 0, code);
            let tx = call_tx(SOURCE, to, 21_000 + GAS);
            let mut evm = arc_evm_at(ZERO7, db);
            let mut inspector = ArcInspector::new(Ends::default());
            let result = evm
                .transact_with_inspector(&tx, &mut inspector)
                .unwrap()
                .commit();
            (result.tx_gas_used(), inspector.into_inner().0)
        };
        let all = 21_000 + GAS;
        let none = Bytes::new;

        for (code, stop) in [
            (vec![opcode::INVALID], InstrStop::InvalidFEOpcode),
            (vec![opcode::PUSH0, opcode::JUMP], InstrStop::InvalidJump),
            (
                vec![opcode::PUSH0, opcode::PUSH3, 255, 255, 255, opcode::MSTORE],
                InstrStop::MemoryOOG,
            ),
            (vec![opcode::DUP1], InstrStop::StackUnderflow),
        ] {
            assert_eq!(
                run(TARGET, code),
                (all, vec![(stop, GAS, none())]),
                "{stop:?}"
            );
        }

        // The caller goes on after a creation that returns 256 bytes it cannot pay for:
        // PUSH2 256, PUSH0, RETURN with 256 bytes of memory.
        let init = [opcode::PUSH2, 1, 0, opcode::PUSH0, opcode::RETURN];
        let mut code = vec![opcode::PUSH5];
        code.extend(init);
        code.extend([opcode::PUSH0, opcode::MSTORE]);
        code.extend([
            opcode::PUSH1,
            5,
            opcode::PUSH1,
            27,
            opcode::PUSH0,
            opcode::CREATE,
        ]);
        code.push(opcode::STOP);
        let (_, ends) = run(TARGET, code);
        let (stop, spent, output) = &ends[0];
        assert_eq!((*stop, output), (InstrStop::OutOfGas, &none()));
        // All of the 63/64 the creation was given, not the 29 gas its code used.
        assert!(*spent > 10_000, "{spent}");
        assert_eq!(ends[1].0, InstrStop::Stop);
    }

    #[test]
    fn unassigned_opcode_of_refused_calls_stays_unknown_elsewhere() {
        let mut db = genesis_db();
        insert_balance(&mut db, SOURCE, 1_000_000);
        insert_contract(&mut db, TARGET, 0, vec![REFUSED_OPCODE]);
        let mut evm = evm_with(
            mainnet_flags(ZERO7),
            block_env(ZERO7),
            EvmFeatures::empty(),
            db,
        );
        let result = commit(&mut evm, &call_tx(SOURCE, TARGET, 100_000));
        assert_eq!(result.stop, InstrStop::OpcodeNotFound);
        assert_eq!(result.tx_gas_used(), 100_000);
    }
}
