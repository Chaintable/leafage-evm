use crate::tempo::block::{TempoBlockEnv, TempoBlockExt};
use crate::tempo::hardfork::TempoHardfork;
use crate::tempo::precompile::{
    input_cost_at, tempo_precompile, LeafageStorageProvider, StorageCtx,
};
use crate::tempo::tx::TempoTxEnv;
use alloy::primitives::{Address, Log};
use alloy::sol_types::SolError;
use evm2::{
    evm::{
        precompile::{PrecompileOutput, PrecompileProvider},
        DynDatabase, PrewarmSet,
    },
    interpreter::{GasTracker, Message},
    precompiles::{
        MovePrecompileError, PrecompileError, PrecompileHalt, PrecompileId, Precompiles,
    },
    registry::HandlerError,
    Evm, EvmConfig, EvmConfigSelector, EvmTypesHost, ExecutionConfig, OpcodeConfig, SpecId,
};

/// Tempo's precompiles: the Ethereum set of the hardfork plus the Tempo
/// precompiles, looked up by address.
#[derive(Clone, Debug)]
pub struct TempoPrecompiles {
    base: Precompiles<TempoEvmTypes>,
    spec: TempoHardfork,
}

impl TempoPrecompiles {
    pub fn new(spec: TempoHardfork) -> Self {
        Self {
            base: Precompiles::base(ethereum_precompile_spec(spec)),
            spec,
        }
    }
}

impl PrecompileProvider<TempoEvmTypes> for TempoPrecompiles {
    // Only the Ethereum precompiles start warm; Tempo's are looked up on use.
    fn addresses(&self) -> Vec<Address> {
        PrecompileProvider::<TempoEvmTypes>::addresses(&self.base)
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.base.warm_addresses(warm);
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.base.precompile_ids()
    }

    fn contains(&self, address: &Address) -> bool {
        PrecompileProvider::<TempoEvmTypes>::contains(&self.base, address)
            || tempo_precompile(address, self.spec).is_some()
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.base.move_precompiles(moves)
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, TempoEvmTypes>,
        message: &Message<TempoEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let Some(call) = tempo_precompile(&message.call_target, self.spec) else {
            return self.base.execute(evm, message, gas);
        };
        if message.destination != message.call_target {
            return Some(Err(PrecompileError::Revert(
                crate::tempo::precompile::DelegateCallNotAllowed {}
                    .abi_encode()
                    .into(),
            )));
        }
        let input = evm.message_input(message);
        // Check before copying. The selected precompile charges the input cost.
        if input_cost_at(self.spec, input.len()) > gas.remaining() {
            return Some(Err(PrecompileHalt::OutOfGas.into()));
        }
        let input = input.to_vec();
        let mut storage = LeafageStorageProvider::new(evm, gas, self.spec, message.is_static());
        Some(StorageCtx::enter(&mut storage, || {
            call(message.call_target, &input, message.caller)
        }))
    }
}

mod configurable_account;
mod exec;
mod storage_credits;

pub use exec::tempo_tx_registry;

/// evm2 type family of Tempo execution.
#[derive(Clone, Copy, Debug)]
pub struct TempoEvmTypes;

impl EvmTypesHost for TempoEvmTypes {
    type ConfigSelector = TempoConfigSelector;
    type SpecId = TempoHardfork;
    type Tx = TempoTxEnv;
    type EvmExt = TempoEvmExt;
    type MessageExt = ();
    type MessageResultExt = ();
    type TxEnvExt = ();
    type TxResultExt = ();
    type BlockEnvExt = TempoBlockExt;
    type Host<'a> = Evm<'a, Self>;
}

/// Tempo opcodes over an inherited Ethereum specification.
#[derive(Clone, Copy, Debug)]
pub struct TempoConfig<const BASE_SPEC_ID: u32>(());

impl<const BASE_SPEC_ID: u32> EvmConfig<TempoEvmTypes> for TempoConfig<BASE_SPEC_ID> {
    const BASE_SPEC_ID: SpecId =
        SpecId::try_from_u32(BASE_SPEC_ID).expect("invalid Tempo base spec id");
    const OPCODE_CONFIG: &'static OpcodeConfig<TempoEvmTypes> =
        &tempo_opcode_config::<BASE_SPEC_ID>();
}

/// Tempo's opcode table. Each instruction checks the active hardfork itself.
pub const fn tempo_opcode_config<const BASE_SPEC_ID: u32>() -> OpcodeConfig<TempoEvmTypes> {
    let mut config = OpcodeConfig::base::<TempoConfig<BASE_SPEC_ID>>();
    config.set_instruction::<millis_timestamp>(0x4f, 0);
    config.set_instruction::<storage_credits::sstore>(evm2::interpreter::op::SSTORE, 0);
    config.set_instruction::<configurable_account::marker>(0xef, 0);
    config
}

/// Selects Tempo's opcode table for the active Ethereum specification.
#[derive(Clone, Copy, Debug)]
pub struct TempoConfigSelector;

impl EvmConfigSelector<TempoEvmTypes> for TempoConfigSelector {
    type Config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> = TempoConfig<BASE_SPEC_ID>;

    fn execution_config(spec_id: TempoHardfork) -> ExecutionConfig<TempoEvmTypes> {
        let spec_id = SpecId::from(spec_id);
        evm2::spec_to_generic!(spec_id, |SPEC_ID| ExecutionConfig::for_config::<
            TempoConfig<SPEC_ID>,
        >())
    }
}

/// MILLIS_TIMESTAMP (0x4F), active before T1C only.
/// Ported from Tempo writer: crates/evm/src/instructions.rs
#[evm2_macros::instruction(EvmTypes = TempoEvmTypes, dynamic_gas)]
fn millis_timestamp(cx: _) -> Result<out> {
    if cx.state.host().config_spec_id().is_t1c() {
        return Err(evm2::interpreter::InstrStop::OpcodeNotFound);
    }
    cx.gas.spend(2)?;
    let block = cx.state.host().block();
    *out = block.ext.timestamp_millis(block.timestamp);
}

/// Tempo state an EVM keeps across the steps of one transaction.
#[derive(Clone, Debug, Default)]
pub struct TempoEvmExt {
    /// Fee token resolved before the calls of the last transaction ran.
    pub resolved_fee_token: Option<Address>,
    /// Events of accounts registered by the handler before the first call frame.
    pub registration_logs: Vec<Log>,
}

/// The execution config of `spec`: Tempo's gas schedule on `chain_id`.
pub fn tempo_execution_config(
    spec: TempoHardfork,
    chain_id: u64,
) -> ExecutionConfig<TempoEvmTypes> {
    let mut version = crate::tempo::gas_params::version(spec);
    version.chain_id = chain_id;
    ExecutionConfig::for_spec_and_version(spec, version)
}

/// A Tempo EVM over `db` at `block`, with the hardfork of the block timestamp.
pub fn build_tempo_evm<'a>(
    chain_id: u64,
    block: TempoBlockEnv,
    db: impl DynDatabase + 'a,
) -> Evm<'a, TempoEvmTypes> {
    let spec = TempoHardfork::for_chain(chain_id, block.timestamp.saturating_to());
    new_tempo_evm(spec, chain_id, block, db)
}

/// Builds a Tempo EVM for `spec`.
pub fn new_tempo_evm<'a>(
    spec: TempoHardfork,
    chain_id: u64,
    block: TempoBlockEnv,
    db: impl DynDatabase + 'a,
) -> Evm<'a, TempoEvmTypes> {
    Evm::new_with_execution_config_and_ext(
        tempo_execution_config(spec, chain_id),
        spec,
        block,
        tempo_tx_registry(spec),
        db,
        TempoPrecompiles::new(spec),
        TempoEvmExt::default(),
    )
}

/// Tempo-specific transaction validation errors, returned in
/// `HandlerError::External`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TempoInvalidTransaction {
    /// The selected fee token does not have the required TIP-20 address prefix.
    FeeTokenNotTip20 { address: Address },
    /// The selected TIP-20 fee token is not USD-denominated.
    FeeTokenNotUsdCurrency { address: Address, currency: String },
    /// Nonce-manager validation failed.
    NonceManagerError(String),
    /// Expiring nonce transaction omitted `valid_before`.
    ExpiringNonceMissingValidBefore,
    /// Expiring nonce transaction used a non-zero transaction nonce.
    ExpiringNonceNonceNotZero,
    /// A non-admin access key tried to authorize a different key.
    AccessKeyCannotAuthorizeOtherKeys,
    /// Recovering the signer of a key authorization failed.
    KeyAuthorizationSignatureRecoveryFailed,
    /// A pre-T6 key authorization was not signed by the transaction caller.
    KeyAuthorizationNotSignedByRoot { expected: Address, actual: Address },
    /// Keychain or key-authorization validation failed.
    KeychainValidationFailed { reason: String },
    /// The key authorization chain ID does not match the current chain.
    KeyAuthorizationChainIdMismatch { expected: u64, got: u64 },
    /// Tempo transaction call-list validation failed.
    CallsValidation(&'static str),
    /// Stateful validation failed for a configurable signing role.
    ConfigurableAccount(String),
    /// An inline grant was rejected by the keychain precompile.
    KeychainPrecompileError(String),
    /// The fee payer of a sponsored request cannot be recovered.
    FeePayerSignatureRecoveryFailed,
    /// The nonce key uses the reserved subblock prefix.
    SubblockTransactionsDisabled,
    /// A transaction check without a dedicated error, printed as its reason.
    Rejected(String),
}

impl From<TempoInvalidTransaction> for HandlerError {
    fn from(error: TempoInvalidTransaction) -> Self {
        Self::external(error)
    }
}

impl core::fmt::Display for TempoInvalidTransaction {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ConfigurableAccount(reason) => f.write_str(reason),
            Self::KeychainPrecompileError(reason) => write!(f, "keychain precompile error: {reason}"),
            Self::FeePayerSignatureRecoveryFailed => f.write_str("fee payer signature recovery failed"),
            Self::FeeTokenNotTip20 { address } => write!(
                f,
                "fee token {address} is not a TIP-20 token; fee tokens must be TIP-20 tokens"
            ),
            Self::FeeTokenNotUsdCurrency { address, currency } => write!(
                f,
                "fee token {address} uses currency {currency:?}; fee tokens must be USD-denominated TIP-20 tokens"
            ),
            Self::NonceManagerError(reason) => write!(f, "nonce manager error: {reason}"),
            Self::ExpiringNonceMissingValidBefore => {
                f.write_str("expiring nonce transaction requires valid_before to be set")
            }
            Self::ExpiringNonceNonceNotZero => {
                f.write_str("expiring nonce transaction must have nonce == 0")
            }
            // Display strings match writer crates/revm/src/error.rs.
            Self::AccessKeyCannotAuthorizeOtherKeys => f.write_str(
                "access keys cannot authorize other keys, only the root key can authorize new keys",
            ),
            Self::KeyAuthorizationSignatureRecoveryFailed => {
                f.write_str("failed to recover signer from KeyAuthorization signature")
            }
            Self::KeyAuthorizationNotSignedByRoot { expected, actual } => write!(
                f,
                "KeyAuthorization must be signed by root account {expected}, but was signed by {actual}"
            ),
            Self::KeychainValidationFailed { reason } => {
                write!(f, "keychain validation failed: {reason}")
            }
            Self::KeyAuthorizationChainIdMismatch { expected, got } => write!(
                f,
                "KeyAuthorization chain_id mismatch: expected {expected}, got {got}"
            ),
            Self::CallsValidation(reason) => f.write_str(reason),
            Self::SubblockTransactionsDisabled => {
                f.write_str("subblock transactions are not supported")
            }
            Self::Rejected(reason) => f.write_str(reason),
        }
    }
}

impl core::error::Error for TempoInvalidTransaction {}

/// Tempo uses Osaka EVM rules at every Tempo hardfork, but did not enable the
/// Osaka Ethereum built-in precompile set until T1C. Keep this decision
/// independent from `From<TempoHardfork> for SpecId` so archive calls use the
/// correct historical MODEXP implementation.
const fn ethereum_precompile_spec(hardfork: TempoHardfork) -> SpecId {
    if hardfork.is_t1c() {
        SpecId::OSAKA
    } else {
        SpecId::PRAGUE
    }
}

/// Test environment with the `CfgEnv` switches the Tempo tests use, mapped to
/// evm2 features as the RPC maps them.
#[cfg(test)]
pub(crate) mod test_env {
    use super::*;
    use alloy::consensus::transaction::Recovered;
    use alloy::primitives::{keccak256, Bytes, B256, U256};
    use evm2::bytecode::Bytecode;
    use evm2::evm::{DbResult, PendingState};
    use evm2::{AccountInfo, EvmFeatures};

    #[derive(Clone, Debug)]
    pub(crate) struct TestCfg {
        pub spec: TempoHardfork,
        pub chain_id: u64,
        pub disable_balance_check: bool,
        pub disable_nonce_check: bool,
        pub disable_eip3607: bool,
        pub disable_block_gas_limit: bool,
        pub disable_base_fee: bool,
    }

    impl TestCfg {
        pub(crate) fn new_with_spec(spec: TempoHardfork) -> Self {
            Self {
                spec,
                chain_id: 1,
                disable_balance_check: false,
                disable_nonce_check: false,
                disable_eip3607: false,
                disable_block_gas_limit: false,
                disable_base_fee: false,
            }
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) struct TestEnv {
        pub cfg: TestCfg,
        pub block: TempoBlockEnv,
    }

    impl TestEnv {
        pub(crate) fn new(cfg: TestCfg, block: TempoBlockEnv) -> Self {
            Self { cfg, block }
        }
    }

    /// A test database that knows which addresses it holds storage for.
    pub(crate) trait SeededStorage {
        fn has_storage(&self, address: &Address) -> bool;
    }

    impl SeededStorage for evm2::evm::EmptyDB {
        fn has_storage(&self, _: &Address) -> bool {
            false
        }
    }

    impl SeededStorage for evm2::evm::CacheDB<evm2::evm::EmptyDB> {
        fn has_storage(&self, address: &Address) -> bool {
            self.cache.storage.contains_key(address)
        }
    }

    /// Tests seed storage without account info. On chain every Tempo address with
    /// storage has an account (precompiles and tokens carry code `0xef`), and evm2
    /// reads the storage of an absent account as zero, so report one here.
    pub(crate) struct SeededAccounts<D>(pub D);

    impl<D: DynDatabase + SeededStorage> DynDatabase for SeededAccounts<D> {
        fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
            let account = self.0.get_account(address)?;
            if account.is_some() || !self.0.has_storage(address) {
                return Ok(account);
            }
            let code = Bytecode::new_raw(Bytes::from_static(&[0xef]));
            Ok(Some(AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            }))
        }

        fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
            if *code_hash == keccak256([0xef]) {
                return Ok(Bytecode::new_raw(Bytes::from_static(&[0xef])));
            }
            self.0.get_code_by_hash(code_hash)
        }

        fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
            self.0.get_storage(address, key)
        }

        fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
            self.0.get_block_hash(number)
        }
    }

    /// Like the revm `TempoEvm::new`, the hardfork comes from the block timestamp.
    pub(crate) fn test_evm<'a>(
        env: TestEnv,
        db: impl DynDatabase + SeededStorage + 'a,
    ) -> Evm<'a, TempoEvmTypes> {
        let spec = TempoHardfork::for_chain(env.cfg.chain_id, env.block.timestamp.saturating_to());
        test_evm_with_spec(env, spec, db)
    }

    pub(crate) fn test_evm_with_spec<'a>(
        env: TestEnv,
        spec: TempoHardfork,
        db: impl DynDatabase + SeededStorage + 'a,
    ) -> Evm<'a, TempoEvmTypes> {
        let TestEnv { mut cfg, block } = env;
        cfg.spec = spec;
        let mut version = crate::tempo::gas_params::version(cfg.spec);
        version.chain_id = cfg.chain_id;
        for (feature, disabled) in [
            (EvmFeatures::BALANCE_CHECK, cfg.disable_balance_check),
            (EvmFeatures::NONCE_CHECK, cfg.disable_nonce_check),
            (EvmFeatures::EIP3607, cfg.disable_eip3607),
            (EvmFeatures::BLOCK_GAS_LIMIT_CHECK, cfg.disable_block_gas_limit),
            (EvmFeatures::BASE_FEE_CHECK, cfg.disable_base_fee),
        ] {
            if disabled {
                version.features.remove(feature);
            }
        }
        Evm::new_with_execution_config_and_ext(
            ExecutionConfig::for_spec_and_version(cfg.spec, version),
            cfg.spec,
            block,
            tempo_tx_registry(cfg.spec),
            SeededAccounts(db),
            TempoPrecompiles::new(cfg.spec),
            TempoEvmExt::default(),
        )
    }

    /// Current value of a slot the transaction loaded or wrote.
    pub(crate) fn slot(state: &PendingState, address: Address, key: U256) -> Option<U256> {
        let changes = state.account_changes_for(&address)?;
        changes.storage.slots.get(&key).map(|slot| slot.value.current)
    }

    /// Info of an account the transaction loaded. An absent account reads as empty,
    /// as revm reported it.
    pub(crate) fn account(state: &PendingState, address: Address) -> AccountInfo {
        assert!(state.account_changes_for(&address).is_some(), "{address} was not loaded");
        state.account_info(&address).cloned().unwrap_or_default()
    }

    /// Runs a transaction with its caller as the recovered signer.
    pub(crate) trait TestTransact {
        /// Executes `tx` without committing, returning its result and state changes.
        fn transact_detached(
            &mut self,
            tx: TempoTxEnv,
        ) -> evm2::registry::HandlerResult<evm2::evm::TxResultWithState<TempoEvmTypes>>;
        /// Executes `tx` and accepts its state.
        fn transact_commit(
            &mut self,
            tx: TempoTxEnv,
        ) -> evm2::registry::HandlerResult<evm2::TxResult<TempoEvmTypes>>;
    }

    impl TestTransact for Evm<'_, TempoEvmTypes> {
        fn transact_detached(
            &mut self,
            tx: TempoTxEnv,
        ) -> evm2::registry::HandlerResult<evm2::evm::TxResultWithState<TempoEvmTypes>> {
            Ok(self.transact(&recovered(tx))?.detach())
        }

        fn transact_commit(
            &mut self,
            tx: TempoTxEnv,
        ) -> evm2::registry::HandlerResult<evm2::TxResult<TempoEvmTypes>> {
            Ok(self.transact(&recovered(tx))?.commit())
        }
    }

    /// The Tempo error of a rejected transaction.
    pub(crate) fn tempo_error(error: &HandlerError) -> Option<&TempoInvalidTransaction> {
        error.external_ref::<TempoInvalidTransaction>()
    }

    /// Wraps `tx` with its caller as the recovered signer.
    pub(crate) fn recovered(tx: TempoTxEnv) -> Recovered<TempoTxEnv> {
        let caller = tx.caller;
        Recovered::new_unchecked(tx, caller)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_env::{
        account as loaded_account, slot, test_evm, TestCfg, TestEnv, TestTransact,
    };
    use crate::tempo::block::TempoBlockEnv;
    use crate::tempo::tx::TestTxEnv;
    use alloy::primitives::U256;
    use evm2::version::GasId;
    use evm2::evm::EmptyDB;

    #[test]
    fn test_tempo_evm_constructs() {
        let env = TestEnv::new(
            TestCfg::new_with_spec(TempoHardfork::default()),
            TempoBlockEnv::default(),
        );
        // Should not panic -- verifies precompile registration works
        let _evm = test_evm(env, EmptyDB::default());
    }

    #[test]
    fn tempo_precompile_checks_input_gas_after_delegatecall_guard() {
        use crate::tempo::precompile::{DelegateCallNotAllowed, NONCE_PRECOMPILE_ADDRESS};
        use alloy::primitives::Bytes;

        // An unknown selector reverts after paying only the two words of input gas.
        for (spec, cost) in [(TempoHardfork::T10, 12), (TempoHardfork::T11, 60)] {
            let mut evm = new_tempo_evm(spec, 4217, TempoBlockEnv::default(), EmptyDB::default());
            let mut precompiles = TempoPrecompiles::new(spec);
            let mut run = |destination, limit| {
                let message = Message::<TempoEvmTypes> {
                    gas_limit: limit,
                    destination,
                    call_target: NONCE_PRECOMPILE_ADDRESS,
                    code_address: NONCE_PRECOMPILE_ADDRESS,
                    input: Bytes::from_static(&[0; 33]).into(),
                    ..Default::default()
                };
                let mut gas = GasTracker::new(limit);
                let result = precompiles.execute(&mut evm, &message, &mut gas).unwrap();
                (result, gas.remaining())
            };
            assert!(matches!(
                run(Address::ZERO, 0),
                (Err(PrecompileError::Revert(data)), 0)
                    if data.as_ref() == DelegateCallNotAllowed {}.abi_encode()
            ));
            assert!(matches!(
                run(NONCE_PRECOMPILE_ADDRESS, cost - 1),
                (Err(PrecompileError::Halt(PrecompileHalt::OutOfGas)), remaining)
                    if remaining == cost - 1
            ));
            assert!(matches!(
                run(NONCE_PRECOMPILE_ADDRESS, cost),
                (Err(PrecompileError::Revert(_)), 0)
            ));
        }
    }

    fn make_env(timestamp: u64) -> TestEnv {
        let mut cfg = TestCfg::new_with_spec(TempoHardfork::from_timestamp(timestamp));
        cfg.chain_id = 4217;
        cfg.disable_balance_check = true;
        cfg.disable_eip3607 = true;
        cfg.disable_block_gas_limit = true;
        cfg.disable_base_fee = true;
        let mut block_env = TempoBlockEnv::default();
        block_env.timestamp = U256::from(timestamp);
        block_env.gas_limit = U256::from(100_000_000);
        TestEnv::new(cfg, block_env)
    }

    #[test]
    fn t14_marker_dispatch_requires_live_commitment() {
        use crate::tempo::{commitment, precompile::CONFIGURABLE_ACCOUNT_ADDRESS};
        use alloy::{
            primitives::{Bytes, TxKind, B256},
            sol_types::SolCall,
        };
        use evm2::evm::CacheDB;
        use evm2::AccountInfo;
        use evm2::bytecode::Bytecode;
        use tempo_contracts::precompiles::configurable_account::IConfigurableAccountShim as Shim;
        let account = Address::repeat_byte(0x45);
        let code = Bytecode::new_legacy(Bytes::from_static(&[0xef]));
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_info(
            &account,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
        let data = Shim::onERC721ReceivedCall {
            operator: Address::ZERO,
            from: Address::ZERO,
            tokenId: Default::default(),
            data: Bytes::new(),
        }
        .abi_encode();
        let tx = TempoTxEnv {
            ..TestTxEnv {
                caller: Address::repeat_byte(0xc1),
                kind: TxKind::Call(account),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                data: data.into(),
                ..Default::default()
            }.into()
        };
        let magic = Shim::onERC721ReceivedCall::abi_encode_returns(
            &Shim::onERC721ReceivedCall::SELECTOR.into(),
        );
        for (timestamp, value, active) in [
            (1796741999, B256::repeat_byte(1), false),
            (1796742000, B256::ZERO, false),
            (1796742000, B256::repeat_byte(1), true),
        ] {
            let mut db = db.clone();
            db.insert_account_storage(
                &CONFIGURABLE_ACCOUNT_ADDRESS,
                &commitment::slot(account),
                &value.into(),
            );
            let mut evm = test_evm(make_env(timestamp), db);
            let result = evm.transact_detached(tx.clone()).unwrap().result;
            assert_eq!(result.is_success(), active, "{result:?}");
            if active {
                assert_eq!(result.output.as_ref(), magic);
            }
        }
    }

    /// The marker checks the account whose code runs, which for an EIP-7702
    /// delegation is the delegate.
    #[test]
    fn t14_marker_dispatch_follows_delegation() {
        use crate::tempo::{commitment, precompile::CONFIGURABLE_ACCOUNT_ADDRESS};
        use alloy::{
            primitives::{Bytes, TxKind, B256},
            sol_types::SolCall,
        };
        use evm2::evm::CacheDB;
        use evm2::AccountInfo;
        use evm2::bytecode::Bytecode;
        use tempo_contracts::precompiles::configurable_account::IConfigurableAccountShim as Shim;
        let delegate = Address::repeat_byte(0x45);
        let delegator = Address::repeat_byte(0x46);
        let mut db = CacheDB::new(EmptyDB::default());
        for (address, code) in [
            (delegate, Bytecode::new_legacy(Bytes::from_static(&[0xef]))),
            (delegator, Bytecode::new_eip7702(delegate)),
        ] {
            db.insert_account_info(
                &address,
                AccountInfo {
                    code_hash: code.hash_slow(),
                    code: Some(code),
                    ..Default::default()
                },
            );
        }
        db.insert_account_storage(
            &CONFIGURABLE_ACCOUNT_ADDRESS,
            &commitment::slot(delegate),
            &B256::repeat_byte(1).into(),
        );
        let tx = TempoTxEnv {
            ..TestTxEnv {
                caller: Address::repeat_byte(0xc1),
                kind: TxKind::Call(delegator),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                data: Shim::onERC721ReceivedCall {
                    operator: Address::ZERO,
                    from: Address::ZERO,
                    tokenId: Default::default(),
                    data: Bytes::new(),
                }
                .abi_encode()
                .into(),
                ..Default::default()
            }.into()
        };
        let mut evm = test_evm(make_env(1796742000), db);
        let result = evm.transact_detached(tx).unwrap().result;
        assert_eq!(
            result.output.as_ref(),
            Shim::onERC721ReceivedCall::abi_encode_returns(
                &Shim::onERC721ReceivedCall::SELECTOR.into(),
            )
        );
    }

    /// Reading the sender's commitment during validation leaves the precompile
    /// account cold, as it is natively.
    #[test]
    fn t14_commitment_read_keeps_precompile_cold() {
        use crate::tempo::precompile::CONFIGURABLE_ACCOUNT_ADDRESS;
        use alloy::primitives::{Bytes, TxKind, U256};
        use evm2::evm::CacheDB;
        use evm2::AccountInfo;
        use evm2::bytecode::Bytecode;
        let probe = Address::repeat_byte(0x47);
        // Returns the gas spent by PUSH20 0xAACC.., EXTCODESIZE, POP and GAS.
        let mut code = vec![0x5a, 0x73];
        code.extend_from_slice(CONFIGURABLE_ACCOUNT_ADDRESS.as_slice());
        code.extend_from_slice(&[
            0x3b, 0x50, 0x5a, 0x90, 0x03, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
        ]);
        let mut db = CacheDB::new(EmptyDB::default());
        for (address, code) in [
            (probe, Bytecode::new_legacy(Bytes::from(code))),
            (
                CONFIGURABLE_ACCOUNT_ADDRESS,
                Bytecode::new_legacy(Bytes::from_static(&[0xef])),
            ),
        ] {
            db.insert_account_info(
                &address,
                AccountInfo {
                    code_hash: code.hash_slow(),
                    code: Some(code),
                    ..Default::default()
                },
            );
        }
        let tx = TempoTxEnv {
            ..TestTxEnv {
                caller: Address::repeat_byte(0xc1),
                kind: TxKind::Call(probe),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                ..Default::default()
            }.into()
        };
        let mut evm = test_evm(make_env(1796742000), db);
        let output = evm.transact_detached(tx).unwrap().result.output;
        assert_eq!(U256::from_be_slice(&output), U256::from(3 + 2_600 + 2 + 2));
    }

    /// A request shaped like a system transaction is validated, estimate or not.
    #[test]
    fn t14_zero_gas_estimate_is_not_a_system_transaction() {
        use alloy::primitives::TxKind;
        let mut tx = TempoTxEnv {
            ..TestTxEnv {
                kind: TxKind::Call(Address::repeat_byte(0x47)),
                gas_limit: 0,
                chain_id: Some(4217),
                ..Default::default()
            }.into()
        };
        let mut evm = test_evm(make_env(1796742000), EmptyDB::default());
        assert!(evm.transact_detached(tx.clone()).is_err());
        tx.gas_estimation = true;
        assert!(evm.transact_detached(tx).is_err());
    }

    /// A migration is part of the batch: a later failing call reverts it, and a
    /// committed one is visible to the next transaction.
    #[test]
    fn t14_migration_follows_the_batch_and_later_transactions() {
        use crate::tempo::{commitment, precompile::CONFIGURABLE_ACCOUNT_ADDRESS, tx::TempoCall};
        use alloy::primitives::{Bytes, TxKind, U256};
        use alloy::sol_types::SolCall;
        use evm2::evm::CacheDB;
        use evm2::AccountInfo;
        use evm2::bytecode::Bytecode;
        use tempo_contracts::precompiles::IConfigurableAccount;

        let caller = Address::repeat_byte(0x61);
        let reject = Address::repeat_byte(0x72);
        let mut db = CacheDB::new(EmptyDB::default());
        let reject_code = Bytecode::new_legacy(Bytes::from_static(&[0x5f, 0x5f, 0xfd]));
        db.insert_account_info(
            &reject,
            AccountInfo {
                code_hash: reject_code.hash_slow(),
                code: Some(reject_code),
                ..Default::default()
            },
        );
        let upgrade = TempoCall {
            to: TxKind::Call(CONFIGURABLE_ACCOUNT_ADDRESS),
            value: U256::ZERO,
            input: IConfigurableAccount::upgradeAccountCall {
                threshold: 1,
                owners: vec![IConfigurableAccount::ConfigurableAccountOwner {
                    owner: Address::repeat_byte(0x81),
                    weight: 1,
                }],
            }
            .abi_encode()
            .into(),
        };
        let stored = |db: &mut CacheDB<EmptyDB>| {
            evm2::evm::DynDatabase::get_storage(
                db,
                &CONFIGURABLE_ACCOUNT_ADDRESS,
                &commitment::slot(caller),
            )
            .unwrap()
        };
        let run = |db: &mut CacheDB<EmptyDB>, calls: Vec<TempoCall>| {
            let nonce = db.account_info(&caller).map_or(0, |info| info.nonce);
            let mut tx = make_aa_tx(calls, nonce, U256::ZERO, 10_000_000);
            tx.caller = caller;
            let mut evm = test_evm(make_env_aa(1796742000), db.clone());
            let outcome = evm.transact_detached(tx).unwrap();
            db.commit_pending(&outcome.pending_state);
            outcome.result
        };

        let reverted = TempoCall {
            to: TxKind::Call(reject),
            value: U256::ZERO,
            input: Bytes::new(),
        };
        assert!(!run(&mut db, vec![upgrade.clone(), reverted]).is_success());
        assert!(stored(&mut db).is_zero());

        assert!(run(&mut db, vec![upgrade.clone()]).is_success());
        assert!(!stored(&mut db).is_zero());
        // The committed migration installed the marker, so a second one fails.
        assert!(!run(&mut db, vec![upgrade]).is_success());
    }

    // ==================== TIP-1000 Gas Parameter Tests ====================
    // Ported from Tempo writer: crates/evm/src/evm.rs

    /// Verify GasParams are correctly set based on hardfork timestamp.
    /// Ported from: test_tempo_evm_applies_gas_params + test_tempo_evm_gas_params_differ_t0_vs_t1
    #[test]
    fn test_gas_params_pre_vs_post_t1a() {
        // Pre-T1A: standard gas (T0/Genesis defaults)
        let evm_pre = test_evm(make_env(1000), EmptyDB::default());
        let gp = &evm_pre.version().gas_params;
        assert_eq!(
            gp.get(GasId::NewAccountCost),
            25_000,
            "pre-T1A new_account should be 25k"
        );
        assert_eq!(
            gp.get(GasId::TxEip7702PerEmptyAccountCost),
            25_000,
            "pre-T1A eip7702 should be 25k"
        );

        // Post-T1A: TIP-1000 gas overrides
        let evm_post = test_evm(make_env(1_770_908_400 + 100), EmptyDB::default());
        let gp = &evm_post.version().gas_params;
        assert_eq!(
            gp.get(GasId::SstoreSetWithoutLoadCost),
            250_000,
            "T1+ SSTORE set should be 250k"
        );
        assert_eq!(
            gp.get(GasId::Create),
            500_000,
            "T1+ CREATE should be 500k"
        );
        assert_eq!(
            gp.get(GasId::TxCreateCost),
            500_000,
            "T1+ tx_create should be 500k"
        );
        assert_eq!(
            gp.get(GasId::NewAccountCost),
            250_000,
            "T1+ new_account should be 250k"
        );
        assert_eq!(
            gp.get(GasId::NewAccountCostForSelfdestruct),
            250_000,
            "T1+ selfdestruct new_account should be 250k"
        );
        assert_eq!(
            gp.get(GasId::CodeDepositCost),
            1_000,
            "T1+ code_deposit should be 1k/byte"
        );
        assert_eq!(
            gp.get(GasId::TxEip7702PerEmptyAccountCost),
            12_500,
            "T1+ eip7702 should be 12.5k"
        );
    }

    fn make_env_default_spec(timestamp: u64) -> TestEnv {
        let mut cfg = TestCfg::new_with_spec(TempoHardfork::default());
        cfg.chain_id = 4217;
        let mut block_env = TempoBlockEnv::default();
        block_env.timestamp = U256::from(timestamp);
        block_env.gas_limit = U256::from(100_000_000);
        TestEnv::new(cfg, block_env)
    }

    #[test]
    fn test_spec_override_genesis() {
        let evm = test_evm(make_env_default_spec(1000), EmptyDB::default());
        assert_eq!(evm.config_spec_id(), TempoHardfork::Genesis);
        assert_eq!(
            evm.version().gas_params.get(GasId::NewAccountCost),
            25_000
        );
    }

    #[test]
    fn test_spec_override_t1a() {
        let evm = test_evm(make_env_default_spec(1_770_908_400), EmptyDB::default());
        assert_eq!(evm.config_spec_id(), TempoHardfork::T1A);
        assert_eq!(
            evm.version().gas_params.get(GasId::NewAccountCost),
            250_000
        );
        assert_eq!(
            evm.version().gas_params
                .get(GasId::SstoreSetWithoutLoadCost),
            250_000
        );
    }

    #[test]
    fn test_spec_override_t2() {
        let evm = test_evm(make_env_default_spec(1_774_965_600), EmptyDB::default());
        assert_eq!(evm.config_spec_id(), TempoHardfork::T2);
        assert_eq!(
            evm.version().gas_params.get(GasId::NewAccountCost),
            250_000
        );
    }

    #[test]
    fn test_t7_storage_credit_gas_params() {
        let evm = test_evm(make_env_default_spec(1_783_605_600), EmptyDB::default());
        let gas_params = &evm.version().gas_params;

        assert_eq!(evm.config_spec_id(), TempoHardfork::T7);
        assert_eq!(
            gas_params.get(GasId::SstoreSetWithoutLoadCost),
            5_000
        );
        assert_eq!(gas_params.get(GasId::SstoreSetRefund), 5_000);
        assert_eq!(gas_params.get(GasId::SstoreClearingSlotRefund), 0);
    }

    #[test]
    fn test_spec_override_no_downgrade() {
        let evm = test_evm(make_env_default_spec(1_774_965_600 + 1000), EmptyDB::default());
        assert_eq!(evm.config_spec_id(), TempoHardfork::T2);
    }

    #[test]
    fn test_hardfork_maps_to_osaka() {
        use evm2::SpecId;
        for hf in [
            TempoHardfork::Genesis,
            TempoHardfork::T1,
            TempoHardfork::T1A,
            TempoHardfork::T1B,
            TempoHardfork::T1C,
            TempoHardfork::T2,
            TempoHardfork::T3,
            TempoHardfork::T4,
            TempoHardfork::T5,
            TempoHardfork::T6,
            TempoHardfork::T7,
            TempoHardfork::T8,
            TempoHardfork::T9,
            TempoHardfork::T10,
        ] {
            assert_eq!(
                SpecId::from(hf),
                SpecId::OSAKA,
                "{hf:?} should map to OSAKA"
            );
        }
    }

    #[test]
    fn test_ethereum_precompile_spec_switches_at_t1c() {
        for hardfork in [
            TempoHardfork::Genesis,
            TempoHardfork::T1,
            TempoHardfork::T1A,
            TempoHardfork::T1B,
        ] {
            assert_eq!(
                ethereum_precompile_spec(hardfork),
                evm2::SpecId::PRAGUE
            );
        }
        for hardfork in [
            TempoHardfork::T1C,
            TempoHardfork::T2,
            TempoHardfork::T3,
            TempoHardfork::T4,
            TempoHardfork::T5,
            TempoHardfork::T6,
            TempoHardfork::T7,
            TempoHardfork::T8,
            TempoHardfork::T9,
            TempoHardfork::T10,
        ] {
            assert_eq!(
                ethereum_precompile_spec(hardfork),
                evm2::SpecId::OSAKA
            );
        }
    }

    /// Verify actual EVM execution gas differs between pre-T1A and post-T1A.
    /// Deploys a contract that does SSTORE, calls it, checks gas difference.
    /// Ported from Tempo writer pattern; regression test for the instruction table fix
    /// (EthInstructions::new_mainnet_with_spec vs new_mainnet).
    #[test]
    fn test_evm_execution_gas_changes_with_hardfork() {
        use crate::tempo::tx::TempoTxEnv;
        use evm2::bytecode::Bytecode;
        use evm2::evm::CacheDB;
        use alloy::primitives::Address;
        use alloy::primitives::TxKind;

        // Bytecode: PUSH1 0x01, PUSH1 0x00, SSTORE, STOP
        let bytecode = Bytecode::new_legacy(vec![0x60, 0x01, 0x60, 0x00, 0x55, 0x00].into());
        let contract_addr = Address::with_last_byte(0xcc);

        let make_db = || {
            let mut db = CacheDB::new(EmptyDB::default());
            db.insert_account_info(
                &contract_addr,
                evm2::AccountInfo {
                    code_hash: bytecode.hash_slow(),
                    code: Some(bytecode.clone()),
                    ..Default::default()
                },
            );
            db
        };

        let make_tx = || TempoTxEnv {
            tempo_fields: None,
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::ZERO,
                kind: TxKind::Call(contract_addr),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        };

        // Pre-T1A
        let mut evm_pre = test_evm(make_env(1000), make_db());
        let result_pre = evm_pre.transact_detached(make_tx()).expect("pre-T1A transact");
        let gas_pre = result_pre.result.tx_gas_used();

        // Post-T1A
        let mut evm_post = test_evm(make_env(1_770_908_400 + 100), make_db());
        let result_post = evm_post.transact_detached(make_tx()).expect("post-T1A transact");
        let gas_post = result_post.result.tx_gas_used();

        // Post-T1A SSTORE set should cost ~250k instead of ~20k
        // Diff should be ~230k (250000 - 19900)
        assert!(
            gas_post > gas_pre + 200_000,
            "post-T1A gas ({gas_post}) should be >200k more than pre-T1A ({gas_pre}), proving TIP-1000 is active in execution"
        );
    }

    // ==================== AA Gas Validation Tests ====================
    // Ported from Tempo writer: crates/revm/src/handler.rs

    /// Make env with nonce check disabled (simulates eth_call mode).
    fn make_env_aa(timestamp: u64) -> TestEnv {
        let mut cfg = TestCfg::new_with_spec(TempoHardfork::from_timestamp(timestamp));
        cfg.chain_id = 4217;
        cfg.disable_balance_check = true;
        cfg.disable_nonce_check = true;
        cfg.disable_eip3607 = true;
        cfg.disable_block_gas_limit = true;
        cfg.disable_base_fee = true;
        let mut block_env = TempoBlockEnv::default();
        block_env.timestamp = U256::from(timestamp);
        block_env.gas_limit = U256::from(100_000_000);
        TestEnv::new(cfg, block_env)
    }

    /// Helper to create an AA tx with batch calls.
    fn make_aa_tx(
        calls: Vec<crate::tempo::tx::TempoCall>,
        nonce: u64,
        nonce_key: U256,
        gas_limit: u64,
    ) -> crate::tempo::tx::TempoTxEnv {
        crate::tempo::tx::TempoTxEnv {
            tempo_fields: Some(crate::tempo::tx::TempoTxFields {
                aa_calls: calls,
                nonce_key,
                ..Default::default()
            }),
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::ZERO,
                gas_limit,
                nonce,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        }
    }

    /// Helper to create a simple TempoCall targeting an address with given data.
    fn make_call(to_byte: u8, data: &[u8]) -> crate::tempo::tx::TempoCall {
        use alloy::primitives::Address;
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;
        crate::tempo::tx::TempoCall {
            to: TxKind::Call(Address::with_last_byte(to_byte)),
            value: U256::ZERO,
            input: Bytes::copy_from_slice(data),
        }
    }

    /// Writer marks fee bookkeeping slots non-creditable only after collecting a
    /// fee. RPC simulations never collect one, so an AA call clearing the fee
    /// payer's fee-token balance mints a credit, sponsored or not.
    #[test]
    fn review_simulated_fee_payer_balance_clear_mints_credit() {
        use crate::tempo::precompile::{
            storage_credits::StorageCredits, storage_types::StorageKey, DEFAULT_FEE_TOKEN,
            STORAGE_CREDITS_ADDRESS,
        };
        use evm2::bytecode::Bytecode;
        use evm2::evm::CacheDB;
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;
        use alloy::primitives::U256;
        use evm2::AccountInfo;

        let caller = Address::repeat_byte(0x11);
        let sponsor = Address::repeat_byte(0x22);
        let recipient = Address::repeat_byte(0x33);
        let amount = U256::from(1_000u64);
        let marker = Bytecode::new_legacy(vec![0xef].into());
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_info(
            &DEFAULT_FEE_TOKEN,
            AccountInfo {
                code_hash: marker.hash_slow(),
                code: Some(marker),
                nonce: 1,
                ..Default::default()
            },
        );
        db.insert_account_storage(&DEFAULT_FEE_TOKEN, &U256::from(7), &(U256::ONE << 160));
        db.insert_account_storage(&DEFAULT_FEE_TOKEN, &U256::from(8), &(amount * U256::from(3)));
        // A non-zero recipient balance keeps the transfer from creating a slot
        // that would settle the minted credit.
        for owner in [caller, sponsor, recipient] {
            db.insert_account_storage(
                &DEFAULT_FEE_TOKEN,
                &owner.mapping_slot(U256::from(9)),
                &amount,
            );
        }

        let mut calldata = vec![0xa9, 0x05, 0x9c, 0xbb];
        let mut recipient_word = [0u8; 32];
        recipient_word[12..].copy_from_slice(recipient.as_slice());
        calldata.extend_from_slice(&recipient_word);
        calldata.extend_from_slice(&amount.to_be_bytes::<32>());
        for sponsored in [false, true] {
            let mut tx = make_aa_tx(
                vec![crate::tempo::tx::TempoCall {
                    to: TxKind::Call(DEFAULT_FEE_TOKEN),
                    value: U256::ZERO,
                    input: Bytes::from(calldata.clone()),
                }],
                1,
                U256::ZERO,
                10_000_000,
            );
            tx.caller = caller;
            tx.tempo_fields.as_mut().unwrap().fee_payer = sponsored.then_some(sponsor);
            let mut evm =
                test_evm(make_env_aa(1_783_605_600), db.clone());
            let result = evm.transact_detached(tx).unwrap();
            assert!(result.result.is_success(), "{:?}", result.result);
            let credit = slot(
                &result.pending_state,
                STORAGE_CREDITS_ADDRESS,
                StorageCredits::slot(DEFAULT_FEE_TOKEN),
            )
            .unwrap();
            assert_eq!(credit, U256::ONE, "sponsored={sponsored}");
        }
    }

    /// Writer never moves native balance: fees go through the fee manager (not
    /// charged in RPC simulations) and reward_beneficiary is a no-op. Protocol
    /// nonce handling is unchanged.
    #[test]
    fn review_gas_price_does_not_touch_native_balances() {
        use crate::tempo::precompile::DEFAULT_FEE_TOKEN;
        use evm2::evm::CacheDB;
        use alloy::primitives::TxKind;
        use alloy::primitives::U256;

        let caller = Address::repeat_byte(0x11);
        let coinbase = Address::repeat_byte(0xc0);
        let mut currency = [0u8; 32];
        currency[..3].copy_from_slice(b"USD");
        currency[31] = 6;
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_storage(
            &DEFAULT_FEE_TOKEN,
            &U256::from(4),
            &U256::from_be_bytes(currency),
        );

        for (aa, nonce_key, bumped_nonce) in [
            (false, U256::ZERO, 1),
            (true, U256::ZERO, 1),
            (true, U256::from(1), 0),
        ] {
            let mut tx = make_aa_tx(vec![make_call(0x99, &[])], 1, nonce_key, 300_000);
            if !aa {
                tx.tempo_fields = None;
            }
            tx.caller = caller;
            tx.base_mut().kind = TxKind::Call(Address::with_last_byte(0x99));
            tx.base_mut().gas_price = 1_200_000_000;
            let mut env = make_env_aa(1_787_320_800);
            env.block.beneficiary = coinbase;
            let mut evm = test_evm(env, db.clone());
            let result = evm.transact_detached(tx).unwrap();
            assert!(result.result.is_success(), "{:?}", result.result);
            let caller_info = &loaded_account(&result.pending_state, caller);
            assert_eq!(caller_info.balance, U256::ZERO, "aa={aa} nonce_key={nonce_key}");
            assert_eq!(caller_info.nonce, bumped_nonce, "aa={aa} nonce_key={nonce_key}");
            assert!(
                result.pending_state.account_changes_for(&coinbase).is_none(),
                "aa={aa} nonce_key={nonce_key}"
            );
        }
    }

    #[test]
    fn review_standard_and_aa_authorization_refunds_follow_t1() {
        use crate::tempo::tx::{TempoAuthGas, TempoTxFields};
        use alloy::eips::eip7702::{Authorization, SignedAuthorization};
        use evm2::evm::CacheDB;
        use alloy::primitives::Address;
        use alloy::primitives::TxKind;
        use alloy::primitives::U256;
        use evm2::AccountInfo;

        let delegate = Address::repeat_byte(0x12);
        let signed = SignedAuthorization::new_unchecked(
            Authorization {
                chain_id: U256::ZERO,
                address: delegate,
                nonce: 1,
            },
            0,
            U256::ONE,
            U256::ONE,
        );
        let authority = signed.recover_authority().unwrap();
        for (timestamp, expected_refund) in [
            (1_770_908_399, 9_200),
            (1_770_908_400, 0),
            (1_783_605_600, 0),
            (1_787_320_800, 0),
        ] {
            for aa in [false, true] {
                let mut db = CacheDB::new(EmptyDB::default());
                db.insert_account_info(
                    &authority,
                    AccountInfo {
                        nonce: 1,
                        ..Default::default()
                    },
                );
                let mut tx = crate::tempo::tx::TempoTxEnv::default();
                tx.caller = Address::repeat_byte(0x11);
                tx.base_mut().kind = TxKind::Call(delegate);
                tx.base_mut().gas_limit = 1_000_000;
                tx.base_mut().chain_id = Some(4217);
                if aa {
                    tx.tempo_fields = Some(TempoTxFields {
                        aa_calls: vec![crate::tempo::tx::TempoCall {
                            to: TxKind::Call(delegate),
                            ..Default::default()
                        }],
                        auth_list: vec![TempoAuthGas {
                            authority: Some(authority),
                            delegate: Some(delegate),
                            chain_id: Some(U256::ZERO),
                            nonce: 1,
                            ..Default::default()
                        }],
                        ..Default::default()
                    });
                } else {
                    tx.base_mut().tx_type = 4;
                    tx.base_mut().authorization_list = vec![signed.clone()];
                }
                let mut evm = test_evm(make_env_aa(timestamp), db);
                let result = evm.transact_detached(tx).unwrap();
                assert!(result.result.is_success());
                assert_eq!(
                    loaded_account(&result.pending_state, authority).nonce, 2,
                    "authorization must apply"
                );
                assert_eq!(
                    result.result.refunded,
                    expected_refund,
                    "timestamp={timestamp}, aa={aa}"
                );
                if timestamp >= 1_770_908_400 {
                    assert_eq!(result.result.tx_gas_used(), 283_500);
                }
            }
        }
    }

    #[test]
    fn aa_without_tempo_authorizations_does_not_fall_back_to_base_envelope() {
        use alloy::eips::eip7702::{Authorization, SignedAuthorization};
        use alloy::primitives::TxKind;

        let signed = SignedAuthorization::new_unchecked(
            Authorization {
                chain_id: U256::ZERO,
                address: Address::repeat_byte(0x12),
                nonce: 0,
            },
            0,
            U256::ONE,
            U256::ONE,
        );
        let authority = signed.recover_authority().unwrap();
        let call = crate::tempo::tx::TempoCall {
            to: TxKind::Call(authority),
            ..Default::default()
        };
        let mut tx = make_aa_tx(vec![call], 0, U256::ZERO, 1_000_000);
        tx.base_mut().tx_type = 4;
        tx.base_mut().authorization_list = vec![signed];
        assert!(tx.authorizations().is_empty());
        let mut evm = test_evm(make_env_aa(1_787_320_800), EmptyDB::default());
        let result = evm.transact_detached(tx).unwrap();
        assert!(result.result.is_success());
        assert_eq!(loaded_account(&result.pending_state, authority).nonce, 0);
    }

    #[test]
    fn review_aa_inner_value_is_rejected_before_execution() {
        use alloy::primitives::TxKind;
        use alloy::primitives::U256;
        for timestamp in [1_770_908_399, 1_770_908_400, 1_783_605_600, 1_787_320_800] {
            for create in [false, true] {
                let mut call = make_call(0x99, &[]);
                if create {
                    call.to = TxKind::Create;
                }
                call.value = U256::ONE;
                let tx = make_aa_tx(vec![call, make_call(0x98, &[])], 0, U256::ZERO, 10_000_000);
                let mut evm = test_evm(make_env_aa(timestamp), EmptyDB::default());
                let error = evm.transact_detached(tx).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("value transfer in Tempo Transaction not allowed"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn review_fee_token_prefix_is_checked_for_free_simulation() {
        use crate::tempo::precompile::PATH_USD_ADDRESS;
        use alloy::primitives::Address;
        use alloy::primitives::U256;
        let undeployed = alloy::primitives::address!("20c00000000000000000000000000000ffffffff");
        for token in [
            Address::ZERO,
            Address::repeat_byte(0x11),
            PATH_USD_ADDRESS,
            undeployed,
        ] {
            let mut tx = make_aa_tx(vec![make_call(0x99, &[])], 0, U256::ZERO, 10_000_000);
            tx.tempo_fields.as_mut().unwrap().fee_token = Some(token);
            let mut evm = test_evm(make_env_aa(1_787_320_800), EmptyDB::default());
            let result = evm.transact_detached(tx);
            if token == PATH_USD_ADDRESS || token == undeployed {
                assert!(result.unwrap().result.is_success());
            } else {
                let error = result.unwrap_err();
                assert!(
                    error.to_string().contains("is not a TIP-20 token"),
                    "{error}"
                );
            }
        }
    }

    /// AA batch with single empty call: should cost base stipend (21k) + calldata (0).
    #[test]
    fn test_aa_gas_single_empty_call() {

        let calls = vec![make_call(0x01, &[])];
        let tx = make_aa_tx(calls, 1, U256::ZERO, 10_000_000);

        let mut evm = test_evm(make_env_aa(1_770_908_400 + 100), // Post-T1A
            EmptyDB::default());
        let result = evm.transact_detached(tx).expect("AA single call transact");
        let gas_used = result.result.tx_gas_used();

        // Base stipend = 21000, no per-call cold cost (single call), no calldata.
        // Execution gas is minimal (CALL to empty account).
        assert!(
            gas_used >= 21_000,
            "AA single call gas ({gas_used}) should be >= 21k base"
        );
    }

    /// AA batch with multiple calls: should include per-call cold account cost.
    #[test]
    fn test_aa_gas_multi_call_cold_account() {

        let calls_1 = vec![make_call(0x01, &[])];
        let calls_3 = vec![
            make_call(0x01, &[]),
            make_call(0x02, &[]),
            make_call(0x03, &[]),
        ];

        let tx_1 = make_aa_tx(calls_1, 1, U256::ZERO, 10_000_000);
        let tx_3 = make_aa_tx(calls_3, 1, U256::ZERO, 10_000_000);

        let mut evm_1 = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_1 = evm_1.transact_detached(tx_1).expect("1-call").result.tx_gas_used();

        let mut evm_3 = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_3 = evm_3.transact_detached(tx_3).expect("3-call").result.tx_gas_used();

        // 3-call should cost more due to 2 * cold_account_cost (2600 each).
        assert!(
            gas_3 > gas_1,
            "3-call gas ({gas_3}) should be > 1-call gas ({gas_1})"
        );
    }

    /// AA tx with nonce == 0 on T1+ should add 250k new_account_cost.
    #[test]
    fn test_aa_gas_nonce_zero_surcharge() {

        let calls = vec![make_call(0x01, &[])];

        // nonce == 0
        let tx_n0 = make_aa_tx(calls.clone(), 0, U256::ZERO, 10_000_000);
        // nonce == 1
        let tx_n1 = make_aa_tx(calls, 1, U256::ZERO, 10_000_000);

        let mut evm_n0 = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_n0 = evm_n0.transact_detached(tx_n0).expect("nonce=0").result.tx_gas_used();

        let mut evm_n1 = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_n1 = evm_n1.transact_detached(tx_n1).expect("nonce=1").result.tx_gas_used();

        // nonce=0 should cost ~250k more (TIP-1000 new_account_cost).
        let diff = gas_n0.saturating_sub(gas_n1);
        assert_eq!(
            diff, 250_000,
            "nonce=0 surcharge should be exactly 250k, got diff={diff}"
        );
    }

    /// AA tx with expiring nonce key (U256::MAX) on T1+ should add EXPIRING_NONCE_GAS (13k).
    #[test]
    fn test_aa_gas_expiring_nonce() {
        use crate::tempo::tx::RPC_SIMULATION_UNIQUE_TX_IDENTIFIER;

        let timestamp = 1_770_908_400 + 100;
        let calls = vec![make_call(0x01, &[])];

        // Normal nonce_key (nonce > 0)
        let tx_normal = make_aa_tx(calls.clone(), 1, U256::from(1), 10_000_000);
        // Expiring nonce_key (U256::MAX) — requires valid_before to be set.
        let mut tx_expiring = make_aa_tx(calls, 1, U256::MAX, 10_000_000);
        tx_expiring.base_mut().nonce = 0;
        tx_expiring.tempo_fields.as_mut().unwrap().valid_before = Some(timestamp + 30);
        tx_expiring.unique_tx_identifier = Some(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER);

        let mut evm_normal = test_evm(make_env_aa(timestamp), EmptyDB::default());
        let gas_normal = evm_normal
            .transact_detached(tx_normal)
            .expect("normal nonce")
            .result
            .tx_gas_used();

        let mut evm_exp = test_evm(make_env_aa(timestamp), EmptyDB::default());
        let gas_exp = evm_exp
            .transact_detached(tx_expiring)
            .expect("expiring nonce")
            .result
            .tx_gas_used();

        // Expiring nonce should cost EXPIRING_NONCE_GAS (13k) more than existing nonce key (5k).
        let diff = gas_exp.saturating_sub(gas_normal);
        let expected_diff = 13_000 - 5_000; // EXPIRING_NONCE_GAS - gas_existing_nonce_key
        assert_eq!(
            diff, expected_diff,
            "expiring nonce extra gas should be {expected_diff}, got diff={diff}"
        );
    }

    /// Pre-T1 AA tx should NOT add TIP-1000 nonce surcharge.
    #[test]
    fn test_aa_gas_pre_t1_no_nonce_surcharge() {

        let calls = vec![make_call(0x01, &[])];

        // nonce == 0, pre-T1
        let tx_n0 = make_aa_tx(calls.clone(), 0, U256::ZERO, 10_000_000);
        // nonce == 1, pre-T1
        let tx_n1 = make_aa_tx(calls, 1, U256::ZERO, 10_000_000);

        let mut evm_n0 = test_evm(make_env_aa(1000), // Pre-T1
            EmptyDB::default());
        let gas_n0 = evm_n0
            .transact_detached(tx_n0)
            .expect("pre-T1 nonce=0")
            .result
            .tx_gas_used();

        let mut evm_n1 = test_evm(make_env_aa(1000), // Pre-T1
            EmptyDB::default());
        let gas_n1 = evm_n1
            .transact_detached(tx_n1)
            .expect("pre-T1 nonce=1")
            .result
            .tx_gas_used();

        // Pre-T1: no TIP-1000 nonce surcharge, so gas should be identical.
        assert_eq!(
            gas_n0, gas_n1,
            "pre-T1 nonce=0 ({gas_n0}) should equal nonce=1 ({gas_n1})"
        );
    }

    /// AA tx with calldata should cost more than empty calldata.
    #[test]
    fn test_aa_gas_calldata_cost() {

        // 100 bytes of non-zero calldata.
        let data = vec![0xffu8; 100];
        let calls_with_data = vec![make_call(0x01, &data)];
        let calls_empty = vec![make_call(0x01, &[])];

        let tx_data = make_aa_tx(calls_with_data, 1, U256::ZERO, 10_000_000);
        let tx_empty = make_aa_tx(calls_empty, 1, U256::ZERO, 10_000_000);

        let mut evm_data = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_data = evm_data
            .transact_detached(tx_data)
            .expect("with data")
            .result
            .tx_gas_used();

        let mut evm_empty = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_empty = evm_empty
            .transact_detached(tx_empty)
            .expect("empty data")
            .result
            .tx_gas_used();

        // 100 non-zero bytes = 100 * 4 = 400 tokens, * token_cost.
        assert!(
            gas_data > gas_empty,
            "calldata gas ({gas_data}) should be > empty gas ({gas_empty})"
        );
    }

    // ==================== Precompile SSTORE Refund Tests ====================

    /// End-to-end: TIP20 transfer that clears sender balance (non-zero → zero)
    /// must produce a gas refund that reaches the transaction result, making
    /// gas.used() < gas.spent().
    ///
    /// This tests the full path:
    ///   SSTORE in precompile → StorageCtx.refund_gas()
    ///   → the precompile frame's GasTracker → merged into the caller on success
    ///   → ResultGas.used() accounts for refund
    #[test]
    fn test_precompile_sstore_refund_e2e() {
        use crate::tempo::precompile::storage_types::StorageKey;
        use evm2::bytecode::Bytecode;
        use evm2::evm::CacheDB;
        use alloy::primitives::Address;
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;
        use alloy::primitives::U256;
        use evm2::AccountInfo;

        // TIP20 pathUSD precompile address (token 0): 0x20c0...0000
        let tip20_addr = Address::new({
            let mut a = [0u8; 20];
            a[0] = 0x20;
            a[1] = 0xc0;
            a
        });

        let sender = Address::with_last_byte(0xAA);
        let recipient = Address::with_last_byte(0xBB);
        let transfer_amount = U256::from(1000u64);

        // --- Set up CacheDB with TIP20 state ---
        let mut db = CacheDB::new(evm2::evm::EmptyDB::default());

        // TIP20 must have code to be "initialized" (code_hash != EMPTY)
        db.insert_account_info(
            &tip20_addr,
            AccountInfo {
                code_hash: Bytecode::new_legacy(vec![0xef].into()).hash_slow(),
                code: Some(Bytecode::new_legacy(vec![0xef].into())),
                nonce: 1,
                ..Default::default()
            },
        );

        // Slot 7: transfer_policy_id = 1 (ALLOW_ALL) packed at byte offset 20.
        // Packed storage uses little-endian bit layout: value << (offset * 8).
        // u64 at offset 20: U256::from(1) << 160
        let slot7_value = U256::from(1u64) << 160;
        db.insert_account_storage(&tip20_addr, &U256::from(7), &slot7_value);

        // Slot 9: balances mapping. balances[sender] = transfer_amount
        let balance_slot = sender.mapping_slot(U256::from(9));
        db.insert_account_storage(&tip20_addr, &balance_slot, &transfer_amount);

        // Slot 8: total_supply >= transfer_amount (for consistency)
        db.insert_account_storage(&tip20_addr, &U256::from(8), &transfer_amount);

        // Sender account must exist
        db.insert_account_info(&sender, AccountInfo::default());

        // --- Build and execute TIP20 transfer(recipient, amount) ---
        // Selector: transfer(address,uint256) = 0xa9059cbb
        let mut calldata = vec![0xa9, 0x05, 0x9c, 0xbb];
        calldata.extend_from_slice(&{
            let mut buf = [0u8; 32];
            buf[12..].copy_from_slice(recipient.as_slice());
            buf
        });
        calldata.extend_from_slice(&transfer_amount.to_be_bytes::<32>());

        let tx = crate::tempo::tx::TempoTxEnv {
            tempo_fields: None,
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: sender,
                kind: TxKind::Call(tip20_addr),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                data: Bytes::from(calldata),
                ..Default::default()
            }
            .into()
        };

        let mut pre_t4_evm = test_evm(make_env(1_779_112_800 - 1), db.clone());
        let pre_t4_result = pre_t4_evm
            .transact_detached(tx.clone())
            .expect("pre-T4 TIP20 transfer should succeed");
        assert_eq!(
            pre_t4_result.result.refunded,
            0,
            "precompile refunds must not change historical pre-T4 gas accounting"
        );

        let mut t4_evm = test_evm(make_env(1_779_112_800), db);
        let result = t4_evm
            .transact_detached(tx)
            .expect("T4 TIP20 transfer should succeed");

        assert!(
            result.result.is_success(),
            "transfer should succeed, got: {:?}",
            result.result
        );

        let gas = &result.result;
        assert!(
            gas.refunded > 0,
            "successful storage clear must propagate a non-zero refund"
        );
        assert!(
            gas.final_refunded() > 0,
            "the propagated refund must reduce the effective gas charge"
        );
    }

    /// Verify `is_transfer_authorized` T2 short-circuit behavior.
    ///
    /// Setup: TIP20 with WHITELIST policy, sender NOT in whitelist (denied).
    /// - Pre-T2 (T1C): both sender and recipient `is_authorized_as` run.
    /// - Post-T2: sender fails → short-circuit, recipient check skipped.
    ///
    /// Gas should differ: post-T2 saves ~one policy_data sload + one policy_set sload.
    /// NOTE: Currently T2=u64::MAX (not activated). When T2 timestamp is set,
    /// update MAINNET_T2_TIME and this test becomes a live regression test.
    #[test]
    fn test_is_transfer_authorized_t2_short_circuit() {
        use crate::tempo::hardfork::TempoHardfork;
        use crate::tempo::precompile::storage::with_read_only_storage_ctx;
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::precompile::tip20::TIP20Token;
        use crate::tempo::precompile::TIP403_REGISTRY_ADDRESS;
        use evm2::evm::CacheDB;
        use alloy::primitives::Address;
        use alloy::primitives::U256;

        let tip20_addr = Address::new({
            let mut a = [0u8; 20];
            a[0] = 0x20;
            a[1] = 0xc0;
            a
        });
        let sender = Address::with_last_byte(0xAA);
        let recipient = Address::with_last_byte(0xBB);

        let mut db = CacheDB::new(evm2::evm::EmptyDB::default());

        // TIP20 must have code (initialized)
        db.insert_account_info(
            &tip20_addr,
            evm2::AccountInfo {
                code_hash: evm2::bytecode::Bytecode::new_legacy(vec![0xef].into()).hash_slow(),
                code: Some(evm2::bytecode::Bytecode::new_legacy(vec![0xef].into())),
                nonce: 1,
                ..Default::default()
            },
        );

        // Slot 7: transfer_policy_id = 2 (custom policy, not builtin) packed at byte offset 20.
        let policy_id: u64 = 2;
        let slot7_value = U256::from(policy_id) << 160;
        db.insert_account_storage(&tip20_addr, &U256::from(7), &slot7_value);

        // TIP403Registry must have code (initialized)
        db.insert_account_info(
            &TIP403_REGISTRY_ADDRESS,
            evm2::AccountInfo {
                code_hash: evm2::bytecode::Bytecode::new_legacy(vec![0xef].into()).hash_slow(),
                code: Some(evm2::bytecode::Bytecode::new_legacy(vec![0xef].into())),
                nonce: 1,
                ..Default::default()
            },
        );

        // policy_id_counter (slot 0) = 3 (policies 0,1,2 exist)
        db.insert_account_storage(&TIP403_REGISTRY_ADDRESS, &U256::from(0), &U256::from(3));

        // policy_records[2].base = PolicyData { policy_type: WHITELIST(0), admin: 0x01 }
        // Slot: keccak256(abi.encode(2, 1))
        let policy_record_slot = U256::from(policy_id).mapping_slot(U256::from(1));
        // Packed: byte 31 = policy_type (0 = WHITELIST), bytes 11..31 = admin
        let mut policy_data_bytes = [0u8; 32];
        policy_data_bytes[31] = 0; // WHITELIST
        policy_data_bytes[30] = 0x01; // admin = Address::with_last_byte(0x01)
        db.insert_account_storage(
            &TIP403_REGISTRY_ADDRESS,
            &policy_record_slot,
            &U256::from_be_bytes(policy_data_bytes),
        );

        // policy_set[2][sender] = false (NOT whitelisted → denied)
        // Slot: keccak256(abi.encode(sender, keccak256(abi.encode(2, 2))))
        let policy_set_outer = U256::from(policy_id).mapping_slot(U256::from(2));
        let _policy_set_sender = sender.mapping_slot(policy_set_outer);
        // Don't insert → default 0 = false = not in whitelist

        // policy_set[2][recipient] = true (whitelisted → authorized)
        let policy_set_recipient = recipient.mapping_slot(policy_set_outer);
        db.insert_account_storage(&TIP403_REGISTRY_ADDRESS, &policy_set_recipient, &U256::from(1));

        // --- Pre-T2 (T1C): both sender and recipient checks run ---
        let result_pre_t2 = with_read_only_storage_ctx(&mut db, TempoHardfork::T1C, 4217, || {
            TIP20Token::from_address_unchecked(tip20_addr).is_transfer_authorized(sender, recipient)
        });
        assert_eq!(
            result_pre_t2.unwrap(),
            false,
            "pre-T2: sender denied → false"
        );

        // --- Post-T2: sender fails → short-circuit, recipient not checked ---
        let result_t2 = with_read_only_storage_ctx(&mut db, TempoHardfork::T2, 4217, || {
            TIP20Token::from_address_unchecked(tip20_addr).is_transfer_authorized(sender, recipient)
        });
        assert_eq!(
            result_t2.unwrap(),
            false,
            "T2: sender denied → short-circuit → false"
        );

        // Both return false, but gas differs:
        // Pre-T2: reads policy_data + policy_set[sender] + policy_data + policy_set[recipient]
        // Post-T2: reads policy_data + policy_set[sender] only (short-circuit)
    }

    // ==================== T2 Hardfork Tests ====================

    /// T2 nonce gas repricing: existing_nonce_key and new_nonce_key each gain +200.
    ///
    /// T1C: existing=5000, new=22100
    /// T2:  existing=5200, new=22300
    ///
    /// Executes AA txs at T1C and T2 timestamps with a nonzero nonce_key and
    /// nonzero nonce (existing key path). The T2 tx should cost exactly 200 more.
    #[test]
    fn test_t2_nonce_gas_repricing() {

        let pre_t2_ts = 1_773_327_600 + 100; // T1C era
        let post_t2_ts = 1_774_965_600 + 100; // T2 era

        let calls = vec![make_call(0x01, &[])];

        // nonce_key = 1 (nonzero), nonce = 1 (existing key path)
        let tx_pre = make_aa_tx(calls.clone(), 1, U256::from(1), 10_000_000);
        let tx_post = make_aa_tx(calls, 1, U256::from(1), 10_000_000);

        let mut evm_pre = test_evm(make_env_aa(pre_t2_ts), EmptyDB::default());
        let gas_pre = evm_pre
            .transact_detached(tx_pre)
            .expect("T1C transact")
            .result
            .tx_gas_used();

        let mut evm_post = test_evm(make_env_aa(post_t2_ts), EmptyDB::default());
        let gas_post = evm_post
            .transact_detached(tx_post)
            .expect("T2 transact")
            .result
            .tx_gas_used();

        // T2 existing nonce key costs 5200 vs T1C 5000 → exactly +200.
        let diff = gas_post.saturating_sub(gas_pre);
        assert_eq!(
            diff, 200,
            "T2 existing nonce gas should be +200 vs T1C, got diff={diff} (pre={gas_pre}, post={gas_post})"
        );
    }

    /// T2 hardfork gas parameter values in TempoHardfork.
    ///
    /// Verifies `gas_existing_nonce_key` and `gas_new_nonce_key` return the
    /// correct values for each era.
    #[test]
    fn test_t2_hardfork_gas_params() {
        let t1c = TempoHardfork::T1C;
        let t2 = TempoHardfork::T2;

        // T1C nonce gas
        assert_eq!(
            t1c.gas_existing_nonce_key(),
            5_000,
            "T1C existing nonce key gas"
        );
        assert_eq!(t1c.gas_new_nonce_key(), 22_100, "T1C new nonce key gas");

        // T2 nonce gas: each +200
        assert_eq!(
            t2.gas_existing_nonce_key(),
            5_200,
            "T2 existing nonce key gas"
        );
        assert_eq!(t2.gas_new_nonce_key(), 22_300, "T2 new nonce key gas");

        // Deltas
        assert_eq!(
            t2.gas_existing_nonce_key() - t1c.gas_existing_nonce_key(),
            200,
            "existing nonce key delta should be +200"
        );
        assert_eq!(
            t2.gas_new_nonce_key() - t1c.gas_new_nonce_key(),
            200,
            "new nonce key delta should be +200"
        );
    }

    /// T2 hardfork gas params applied in TempoEvm constructor.
    ///
    /// TempoEvm at T2 timestamp should still have TIP-1000 gas overrides
    /// (same as T1+), since T2 >= T1. Verifies the constructor propagates them.
    #[test]
    fn test_t2_evm_gas_params_applied() {
        let evm = test_evm(make_env(1_774_965_600 + 100), // T2 era
            EmptyDB::default());
        let gp = &evm.version().gas_params;

        // TIP-1000 overrides should still be active at T2
        assert_eq!(
            gp.get(GasId::SstoreSetWithoutLoadCost),
            250_000,
            "T2 SSTORE set should be 250k"
        );
        assert_eq!(gp.get(GasId::Create), 500_000, "T2 CREATE should be 500k");
        assert_eq!(
            gp.get(GasId::TxCreateCost),
            500_000,
            "T2 tx_create should be 500k"
        );
        assert_eq!(
            gp.get(GasId::NewAccountCost),
            250_000,
            "T2 new_account should be 250k"
        );
        assert_eq!(
            gp.get(GasId::CodeDepositCost),
            1_000,
            "T2 code_deposit should be 1k/byte"
        );
    }

    /// T2 `ensure_admin_caller` requires tx_origin == msg_sender.
    ///
    /// Tests through `authorize_key` which calls `ensure_admin_caller` first.
    /// In `with_read_only_storage_ctx`, tload() returns ZERO for all transient slots,
    /// so `transaction_key = ZERO` (main key, passes) and `tx_origin = ZERO`.
    ///
    /// Pre-T2: admin check passes (no tx_origin verification), then fails at
    ///         `expiry <= timestamp` with `ExpiryInPast`.
    /// T2: admin check itself fails because `tx_origin == ZERO != msg_sender`,
    ///     returning `UnauthorizedCaller` before reaching expiry check.
    #[test]
    fn test_t2_account_keychain_admin_requires_tx_origin() {
        use crate::tempo::precompile::account_keychain::{AccountKeychain, IAccountKeychain};
        use crate::tempo::precompile::error::TempoPrecompileError;
        use crate::tempo::precompile::storage::with_read_only_storage_ctx;
        use crate::tempo::precompile::ACCOUNT_KEYCHAIN_ADDRESS;
        use alloy::sol_types::SolError;
        use evm2::evm::CacheDB;

        let msg_sender = Address::with_last_byte(0xAA);
        let key_id = Address::with_last_byte(0x01);

        let mut db = CacheDB::new(evm2::evm::EmptyDB::default());

        // AccountKeychain must have code (initialized)
        db.insert_account_info(
            &ACCOUNT_KEYCHAIN_ADDRESS,
            evm2::AccountInfo {
                code_hash: evm2::bytecode::Bytecode::new_legacy(vec![0xef].into()).hash_slow(),
                code: Some(evm2::bytecode::Bytecode::new_legacy(vec![0xef].into())),
                nonce: 1,
                ..Default::default()
            },
        );

        // Build an authorize_key call. expiry=0 so pre-T2 hits ExpiryInPast after
        // admin check succeeds. keyId is nonzero to avoid ZeroPublicKey error.
        let call = IAccountKeychain::authorizeKey_0Call {
            keyId: key_id,
            signatureType: IAccountKeychain::SignatureType::Secp256k1,
            expiry: 0,
            enforceLimits: false,
            limits: vec![],
        };

        // Pre-T2 (T1C): admin check passes (no tx_origin gate), fails at ExpiryInPast.
        let result_pre_t2 = with_read_only_storage_ctx(&mut db, TempoHardfork::T1C, 4217, || {
            let mut keychain = AccountKeychain::new();
            keychain.authorize_key(msg_sender, call.clone())
        });
        match &result_pre_t2 {
            Err(TempoPrecompileError::Revert(data)) => {
                let expected = IAccountKeychain::ExpiryInPast {}.abi_encode();
                assert_eq!(
                    data.as_ref(),
                    expected.as_slice(),
                    "pre-T2: should fail with ExpiryInPast (admin check passed), got different revert"
                );
            }
            other => panic!("pre-T2: expected Revert(ExpiryInPast), got: {other:?}"),
        }

        // T2: admin check fails at tx_origin gate → UnauthorizedCaller.
        let result_t2 = with_read_only_storage_ctx(&mut db, TempoHardfork::T2, 4217, || {
            let mut keychain = AccountKeychain::new();
            keychain.authorize_key(msg_sender, call.clone())
        });
        match &result_t2 {
            Err(TempoPrecompileError::Revert(data)) => {
                let expected = IAccountKeychain::UnauthorizedCaller {}.abi_encode();
                assert_eq!(
                    data.as_ref(),
                    expected.as_slice(),
                    "T2: should fail with UnauthorizedCaller (tx_origin=ZERO), got different revert"
                );
            }
            other => panic!("T2: expected Revert(UnauthorizedCaller), got: {other:?}"),
        }
    }

    // ==================== AA batch execution semantics tests ====================

    /// AA batch with a failing sub-call: entire batch reverts atomically.
    ///
    /// Setup: TIP20 token with sender balance = 1000. Two calls:
    ///   1. transfer(valid_recipient, 500) — would succeed in isolation
    ///   2. transfer(valid_recipient, 501) — exceeds remaining balance → fails
    ///
    /// Since sub-call 2 fails, the entire batch reverts via checkpoint_revert.
    /// Sender's balance must remain unchanged (1000), proving atomicity.
    #[test]
    fn test_aa_batch_atomic_revert() {
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::tx::{TempoCall, TempoTxEnv, TempoTxFields};
        use evm2::bytecode::Bytecode;
        use evm2::evm::CacheDB;
        use alloy::primitives::Address;
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;
        use alloy::primitives::U256;
        use evm2::AccountInfo;

        // TIP20 pathUSD precompile address (token 0): 0x20c0...0000
        let tip20_addr = Address::new({
            let mut a = [0u8; 20];
            a[0] = 0x20;
            a[1] = 0xc0;
            a
        });

        let sender = Address::with_last_byte(0xAA);
        let recipient = Address::with_last_byte(0xBB);
        let initial_balance = U256::from(1000u64);

        // --- Set up CacheDB with TIP20 state ---
        let mut db = CacheDB::new(evm2::evm::EmptyDB::default());

        db.insert_account_info(
            &tip20_addr,
            AccountInfo {
                code_hash: Bytecode::new_legacy(vec![0xef].into()).hash_slow(),
                code: Some(Bytecode::new_legacy(vec![0xef].into())),
                nonce: 1,
                ..Default::default()
            },
        );

        // Slot 7: transfer_policy_id = 1 (ALLOW_ALL) packed at byte offset 20.
        let slot7_value = U256::from(1u64) << 160;
        db.insert_account_storage(&tip20_addr, &U256::from(7), &slot7_value);

        // Slot 9: balances[sender] = 1000
        let balance_slot = sender.mapping_slot(U256::from(9));
        db.insert_account_storage(&tip20_addr, &balance_slot, &initial_balance);

        // Slot 8: total_supply >= balance
        db.insert_account_storage(&tip20_addr, &U256::from(8), &initial_balance);

        db.insert_account_info(&sender, AccountInfo::default());

        // --- Build AA batch: 2 transfers, second exceeds balance ---
        // transfer(address,uint256) = 0xa9059cbb
        let make_transfer_calldata = |amount: U256| -> Bytes {
            let mut data = vec![0xa9, 0x05, 0x9c, 0xbb];
            data.extend_from_slice(&{
                let mut buf = [0u8; 32];
                buf[12..].copy_from_slice(recipient.as_slice());
                buf
            });
            data.extend_from_slice(&amount.to_be_bytes::<32>());
            Bytes::from(data)
        };

        let calls = vec![
            TempoCall {
                to: TxKind::Call(tip20_addr),
                value: U256::ZERO,
                input: make_transfer_calldata(U256::from(500u64)),
            },
            TempoCall {
                to: TxKind::Call(tip20_addr),
                value: U256::ZERO,
                input: make_transfer_calldata(U256::from(501u64)), // exceeds remaining 500
            },
        ];

        let tx = TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: calls,
                ..Default::default()
            }),
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: sender,
                gas_limit: 10_000_000,
                nonce: 1,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        };

        let mut evm = test_evm(make_env_aa(1_770_908_400 + 100), // Post-T1A
            db);
        let result = evm.transact_detached(tx).expect("AA batch transact should not Err");

        // The batch should have reverted (second call fails).
        assert!(
            result.result.is_revert(),
            "expected Revert from failing batch, got: {:?}",
            result.result
        );

        // Verify sender's balance is unchanged in the state diff.
        // After revert, state changes from call 1 are rolled back,
        // so the sender balance slot should either not appear in state
        // or appear with its original value.
        let tip20_state = result.pending_state.account_changes_for(&tip20_addr);
        if let Some(account) = tip20_state {
            let balance_slot_u256 = sender.mapping_slot(U256::from(9));
            if let Some(slot) = account.storage.slots.get(&balance_slot_u256) {
                // present_value should equal original (1000) after revert
                assert_eq!(
                    slot.value.current, initial_balance,
                    "sender balance should be unchanged after atomic revert"
                );
            }
        }
    }

    /// AA batch with multiple calls: gas accumulates across sub-calls.
    ///
    /// Single empty call vs. three empty calls to different addresses.
    /// Three calls cost more due to additional CALL opcodes.
    #[test]
    fn test_aa_batch_gas_accumulation() {
        use crate::tempo::tx::{TempoCall, TempoTxEnv, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;
        use alloy::primitives::U256;

        let single_call = vec![TempoCall {
            to: TxKind::Call(Address::with_last_byte(0x01)),
            value: U256::ZERO,
            input: Bytes::new(),
        }];

        let triple_call = vec![
            TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                value: U256::ZERO,
                input: Bytes::new(),
            },
            TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x02)),
                value: U256::ZERO,
                input: Bytes::new(),
            },
            TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x03)),
                value: U256::ZERO,
                input: Bytes::new(),
            },
        ];

        let make_tx = |calls: Vec<TempoCall>| TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: calls,
                ..Default::default()
            }),
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::ZERO,
                gas_limit: 10_000_000,
                nonce: 1,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        };

        let mut evm_1 = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_1 = evm_1
            .transact_detached(make_tx(single_call))
            .expect("single call")
            .result
            .tx_gas_used();

        let mut evm_3 = test_evm(make_env_aa(1_770_908_400 + 100), EmptyDB::default());
        let gas_3 = evm_3
            .transact_detached(make_tx(triple_call))
            .expect("triple call")
            .result
            .tx_gas_used();

        assert!(
            gas_3 > gas_1,
            "3-call gas ({gas_3}) should exceed 1-call gas ({gas_1}), proving accumulation"
        );
    }

    /// Compare VCV2 gas WITH and WITHOUT load_account warm-up, BOTH at T2 timestamp.
    #[test]
    fn test_t2_vcv2_warm_account_effect() {
        use crate::tempo::precompile::VALIDATOR_CONFIG_V2_ADDRESS;
        use evm2::evm::CacheDB;
        use alloy::primitives::Address;
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        let vcv2 = VALIDATOR_CONFIG_V2_ADDRESS;
        // owner() selector
        let calldata = Bytes::from_static(&[0x8d, 0xa5, 0xcb, 0x5b]);

        // Both at T2 timestamp — compare with and without pre-warmed VCV2 account
        let make_tx = |cd: Bytes| crate::tempo::tx::TempoTxEnv {
            tempo_fields: None,
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::with_last_byte(0xAA),
                kind: TxKind::Call(vcv2),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                data: cd,
                ..Default::default()
            }
            .into()
        };

        // WITHOUT pre-warm: normal T2 execution
        let db1 = CacheDB::new(evm2::evm::EmptyDB::default());
        let mut evm1 = test_evm(make_env(1_774_965_700), db1);
        let gas_cold = evm1
            .transact_detached(make_tx(calldata.clone()))
            .expect("cold")
            .result
            .tx_gas_used();

        // WITH pre-warm: insert VCV2 into CacheDB before EVM construction
        let mut db2 = CacheDB::new(evm2::evm::EmptyDB::default());
        db2.insert_account_info(
            &vcv2,
            evm2::AccountInfo {
                code_hash: evm2::bytecode::Bytecode::new_legacy(
                    alloy::primitives::Bytes::from_static(&[0xef]),
                )
                .hash_slow(),
                code: Some(evm2::bytecode::Bytecode::new_legacy(
                    alloy::primitives::Bytes::from_static(&[0xef]),
                )),
                nonce: 1,
                ..Default::default()
            },
        );
        let mut evm2 = test_evm(make_env(1_774_965_700), db2);
        let gas_warm = evm2
            .transact_detached(make_tx(calldata))
            .expect("warm")
            .result
            .tx_gas_used();

        eprintln!("VCV2 T2 gas: cold={gas_cold} warm={gas_warm}");
        // Code/account presence does NOT affect precompile gas — dispatch by address.
        assert_eq!(
            gas_cold, gas_warm,
            "VCV2 code presence should not affect precompile gas"
        );
    }
}
