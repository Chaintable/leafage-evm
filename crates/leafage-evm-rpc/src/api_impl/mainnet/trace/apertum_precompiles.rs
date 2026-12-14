//! Apertum archive-only stateful precompiles. The ordinary RPC provider keeps
//! its existing upstream fallback. Storage, permissions, events and fixed gas
//! follow Subnet-EVM v1.15.0 precompile/{allowlist,contracts}.
use super::super::{APERTUM_GRANITE_TIMESTAMP, APERTUM_INVALIDATE_DELEGATE_TIMESTAMP};
use super::apertum_warp::WarpContext;
use crate::api_impl::mainnet::evm::MainnetPrecompiles;
use alloy::primitives::{keccak256, Address, Bytes, Log, B256, U256};
use revm::context_interface::journaled_state::account::JournaledAccountTr;
use revm::context_interface::{Block, ContextTr, JournalTr};
use revm::handler::PrecompileProvider;
use revm::interpreter::{CallInputs, CallScheme, Gas, InstructionResult, InterpreterResult};
use revm::primitives::AddressSet;

pub(crate) const APERTUM_STATEFUL_PRECOMPILE_ACTIVATION: u64 = 1_738_225_579;

pub(crate) fn stateful(address: Address) -> Option<u8> {
    (address[0] == 2
        && address[1..19].iter().all(|b| *b == 0)
        && matches!(address[19], 1 | 3 | 4 | 5))
    .then_some(address[19])
}
fn slot(bytes: &[u8]) -> U256 {
    let mut out = [0; 32];
    out[..bytes.len()].copy_from_slice(bytes);
    U256::from_be_bytes(out)
}
fn address_word(address: Address) -> U256 {
    U256::from_be_slice(address.as_slice())
}
fn blackhole_word() -> U256 {
    let mut out = [0; 32];
    out[12] = 1;
    U256::from_be_bytes(out)
}
fn word(data: &[u8], index: usize) -> Result<U256, Fault> {
    data.get(index * 32..(index + 1) * 32)
        .map(U256::from_be_slice)
        .ok_or(Fault::Invalid)
}
fn address(data: &[u8], index: usize) -> Result<Address, Fault> {
    let value = word(data, index)?.to_be_bytes::<32>();
    // Subnet-EVM takes the low 20 bytes for address arguments, including
    // after Durango when strict ABI length checks were disabled.
    Ok(Address::from_slice(&value[12..]))
}
fn words(values: &[U256]) -> Bytes {
    values
        .iter()
        .flat_map(|v| v.to_be_bytes::<32>())
        .collect::<Vec<_>>()
        .into()
}
fn selector(data: &[u8], signature: &str) -> bool {
    data.get(..4) == Some(&keccak256(signature.as_bytes())[..4])
}
fn get<C: ContextTr>(ctx: &mut C, addr: Address, key: U256) -> Result<U256, Fault> {
    ctx.journal_mut()
        .sload(addr, key)
        .map(|v| v.data)
        .map_err(|e| Fault::Database(e.to_string()))
}
fn put<C: ContextTr>(ctx: &mut C, addr: Address, key: U256, value: U256) -> Result<(), Fault> {
    ctx.journal_mut()
        .sstore(addr, key, value)
        .map(|_| ())
        .map_err(|e| Fault::Database(e.to_string()))
}
fn emit<C: ContextTr>(ctx: &mut C, addr: Address, signature: &str, topics: &[U256], data: &[U256]) {
    let mut hashes = vec![keccak256(signature.as_bytes())];
    hashes.extend(topics.iter().map(|v| B256::from(v.to_be_bytes::<32>())));
    ctx.journal_mut()
        .log(Log::new_unchecked(addr, hashes, words(data)));
}
#[derive(Debug)]
pub(super) enum Fault {
    Invalid,
    OutOfGas,
    Static,
    Revert,
    Database(String),
}
fn charge(remaining: &mut u64, cost: u64) -> Result<(), Fault> {
    *remaining = remaining.checked_sub(cost).ok_or(Fault::OutOfGas)?;
    Ok(())
}
fn writable(inputs: &CallInputs) -> Result<(), Fault> {
    if inputs.is_static {
        Err(Fault::Static)
    } else {
        Ok(())
    }
}
fn enabled<C: ContextTr>(ctx: &mut C, addr: Address, caller: Address) -> Result<(), Fault> {
    let role = get(ctx, addr, address_word(caller))?;
    if [1, 2, 3].iter().any(|v| role == U256::from(*v)) {
        Ok(())
    } else {
        Err(Fault::Invalid)
    }
}
#[derive(Clone)]
pub(crate) struct ApertumPrecompiles {
    inner: MainnetPrecompiles,
    warm: AddressSet,
    active: bool,
    pub warp: WarpContext,
}
impl ApertumPrecompiles {
    pub(crate) fn for_context<C: ContextTr>(
        inner: MainnetPrecompiles,
        ctx: &C,
        warp: WarpContext,
    ) -> Self {
        // All four stateful precompiles activate together at the timestamp
        // configured in Apertum's genesis.
        let active = ctx.block().timestamp() >= U256::from(APERTUM_STATEFUL_PRECOMPILE_ACTIVATION);
        // Subnet-EVM's `ActivePrecompiles` warm list contains built-in
        // precompiles, but not dynamically configured stateful precompiles.
        // Keep their addresses cold so the first CALL pays the 2,600 gas
        // account-access cost, matching canonical Subnet-EVM execution.
        let warm = PrecompileProvider::<C>::warm_addresses(&inner).clone();
        Self {
            inner,
            warp,
            warm,
            active,
        }
    }
}
impl<C: ContextTr> PrecompileProvider<C> for ApertumPrecompiles {
    type Output = InterpreterResult;
    fn set_spec(&mut self, spec: <C::Cfg as revm::context_interface::Cfg>::Spec) -> bool {
        PrecompileProvider::<C>::set_spec(&mut self.inner, spec)
    }
    fn warm_addresses(&self) -> &AddressSet {
        &self.warm
    }
    fn contains(&self, address: &Address) -> bool {
        (self.active && stateful(*address).is_some())
            || PrecompileProvider::<C>::contains(&self.inner, address)
    }
    fn run(
        &mut self,
        ctx: &mut C,
        inputs: &CallInputs,
    ) -> Result<Option<InterpreterResult>, String> {
        let Some(kind) = stateful(inputs.bytecode_address).filter(|_| self.active) else {
            return PrecompileProvider::<C>::run(&mut self.inner, ctx, inputs);
        };
        let input = inputs.input.as_bytes(ctx).to_vec();
        let mut remaining = inputs.gas_limit;
        let result = if matches!(
            inputs.scheme,
            CallScheme::DelegateCall | CallScheme::CallCode
        ) && ctx.block().timestamp()
            >= U256::from(APERTUM_INVALIDATE_DELEGATE_TIMESTAMP)
        {
            // Mirror AvalancheGo v1.15.0 `params.RulesExtra.makePrecompile`:
            // https://github.com/ava-labs/avalanchego/blob/v1.15.0/graft/subnet-evm/params/hooks_libevm.go#L107-L140
            // That function reverts at Granite, invalidates execution from
            // `InvalidateDelegateUnix` until Granite, and allows earlier calls.
            if ctx.block().timestamp() < U256::from(APERTUM_GRANITE_TIMESTAMP) {
                return Err(
                    "Apertum stateful precompile delegate call invalidates execution".into(),
                );
            }
            remaining = 0;
            Err(Fault::Revert)
        } else if kind == 5 {
            self.warp.run(ctx, inputs, &input, &mut remaining)
        } else {
            dispatch(ctx, inputs, kind, &input, &mut remaining)
        };
        let mut gas = Gas::new_with_regular_gas_and_reservoir(inputs.gas_limit, inputs.reservoir);
        let (status, output) = match result {
            Ok(output) => {
                let _ = gas.record_regular_cost(inputs.gas_limit - remaining);
                (InstructionResult::Return, output)
            }
            Err(Fault::Database(error)) => return Err(error),
            Err(Fault::Revert) => {
                let _ = gas.record_regular_cost(inputs.gas_limit - remaining);
                (InstructionResult::Revert, Bytes::new())
            }
            Err(Fault::OutOfGas) => {
                gas.spend_all();
                (InstructionResult::PrecompileOOG, Bytes::new())
            }
            Err(Fault::Static) => {
                gas.spend_all();
                (InstructionResult::StateChangeDuringStaticCall, Bytes::new())
            }
            Err(Fault::Invalid) => {
                gas.spend_all();
                (InstructionResult::PrecompileError, Bytes::new())
            }
        };
        Ok(Some(InterpreterResult {
            result: status,
            gas,
            output,
        }))
    }
}
fn dispatch<C: ContextTr>(
    ctx: &mut C,
    inputs: &CallInputs,
    kind: u8,
    input: &[u8],
    gas: &mut u64,
) -> Result<Bytes, Fault> {
    let data = input.get(4..).ok_or(Fault::Invalid)?;
    let addr = inputs.bytecode_address;
    let caller = inputs.caller;
    if kind != 5 {
        if selector(input, "readAllowList(address)") {
            charge(gas, 5_000)?;
            return Ok(words(&[get(ctx, addr, address_word(address(data, 0)?))?]));
        }
        for (sig, role) in [
            ("setNone(address)", 0),
            ("setEnabled(address)", 1),
            ("setAdmin(address)", 2),
            ("setManager(address)", 3),
        ] {
            if !selector(input, sig) {
                continue;
            }
            charge(gas, 20_000)?;
            let target = address(data, 0)?;
            writable(inputs)?;
            let current = get(ctx, addr, address_word(target))?;
            let actor = get(ctx, addr, address_word(caller))?;
            if actor != U256::from(2)
                && !(actor == U256::from(3) && current <= U256::from(1) && role <= 1)
            {
                return Err(Fault::Invalid);
            }
            charge(gas, 2_131)?;
            emit(
                ctx,
                addr,
                "RoleSet(uint256,address,address,uint256)",
                &[U256::from(role), address_word(target), address_word(caller)],
                &[current],
            );
            put(ctx, addr, address_word(target), U256::from(role))?;
            return Ok(Bytes::new());
        }
    }
    if kind == 1 && selector(input, "mintNativeCoin(address,uint256)") {
        charge(gas, 30_000)?;
        writable(inputs)?;
        let target = address(data, 0)?;
        let amount = word(data, 1)?;
        enabled(ctx, addr, caller)?;
        charge(gas, 1_756)?;
        emit(
            ctx,
            addr,
            "NativeCoinMinted(address,address,uint256)",
            &[address_word(caller), address_word(target)],
            &[amount],
        );
        let mut account = ctx
            .journal_mut()
            .load_account_mut(target)
            .map_err(|e| Fault::Database(e.to_string()))?;
        let was_cold = account.is_cold;
        let balance = account.data.balance().wrapping_add(amount);
        account.data.set_balance(balance);
        if was_cold {
            // Subnet-EVM's AddBalance changes state without warming the recipient.
            // Keep the balance journaled while restoring its original access status.
            account.data.unsafe_mark_cold();
        }
        return Ok(Bytes::new());
    }
    if kind == 3 {
        if selector(input, "getFeeConfig()") {
            charge(gas, 40_000)?;
            let mut result = Vec::new();
            for i in 1..=8 {
                result.push(get(ctx, addr, slot(&[i]))?);
            }
            return Ok(words(&result));
        }
        if selector(input, "getFeeConfigLastChangedAt()") {
            charge(gas, 5_000)?;
            return Ok(words(&[get(ctx, addr, slot(b"lca"))?]));
        }
        if selector(
            input,
            "setFeeConfig(uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256)",
        ) {
            charge(gas, 180_000)?;
            writable(inputs)?;
            let values = (0..8)
                .map(|i| word(data, i))
                .collect::<Result<Vec<_>, _>>()?;
            enabled(ctx, addr, caller)?;
            if values[0].is_zero()
                || values[1].is_zero()
                || values[1] > U256::from(u64::MAX)
                || values[3].is_zero()
                || values[4].is_zero()
                || values[5] > values[6]
                || values[6] > U256::from(u64::MAX)
            {
                return Err(Fault::Invalid);
            }
            // FeeConfigChanged carries old then new fee configs (two static tuples).
            charge(gas, 40_000 + 750 + 375 + 512 * 8)?;
            let mut event = Vec::new();
            for i in 1..=8 {
                event.push(get(ctx, addr, slot(&[i]))?);
            }
            event.extend_from_slice(&values);
            emit(
                ctx,
                addr,
                "FeeConfigChanged(address,(uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256),(uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256))",
                &[address_word(caller)],
                &event,
            );
            for (i, value) in values.into_iter().enumerate() {
                put(ctx, addr, slot(&[(i + 1) as u8]), value)?;
            }
            let number = ctx.block().number();
            put(ctx, addr, slot(b"lca"), number)?;
            return Ok(Bytes::new());
        }
    }
    if kind == 4 {
        let key = slot(b"rask");
        let allowed = slot(b"afrav");
        if selector(input, "areFeeRecipientsAllowed()") {
            charge(gas, 5_000)?;
            return Ok(words(&[U256::from(
                (get(ctx, addr, key)? == allowed) as u8,
            )]));
        }
        if selector(input, "currentRewardAddress()") {
            charge(gas, 5_000)?;
            let value = get(ctx, addr, key)?;
            return Ok(words(&[value & ((U256::from(1) << 160) - U256::from(1))]));
        }
        let operation = if selector(input, "allowFeeRecipients()") {
            0
        } else if selector(input, "disableRewards()") {
            1
        } else if selector(input, "setRewardAddress(address)") {
            2
        } else {
            return Err(Fault::Invalid);
        };
        charge(gas, 25_000)?;
        writable(inputs)?;
        let value = match operation {
            0 => allowed,
            1 => blackhole_word(),
            _ => address_word(address(data, 0)?),
        };
        enabled(ctx, addr, caller)?;
        if operation == 2 && value.is_zero() {
            return Err(Fault::Invalid);
        }
        if operation == 2 {
            charge(gas, 6_875)?;
            let old = get(ctx, addr, key)? & ((U256::from(1) << 160) - U256::from(1));
            emit(
                ctx,
                addr,
                "RewardAddressChanged(address,address,address)",
                &[address_word(caller), old, value],
                &[],
            );
        } else {
            charge(gas, 1_125)?;
            emit(
                ctx,
                addr,
                if operation == 0 {
                    "FeeRecipientsAllowed(address)"
                } else {
                    "RewardsDisabled(address)"
                },
                &[address_word(caller)],
                &[],
            );
        }
        put(ctx, addr, key, value)?;
        return Ok(Bytes::new());
    }
    Err(Fault::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::mainnet::{
        evm::create_main_evm_from_state, APERTUM_CHAIN_ID, APERTUM_GRANITE_TIMESTAMP,
        APERTUM_INVALIDATE_DELEGATE_TIMESTAMP,
    };
    use alloy::eips::eip2930::{AccessList, AccessListItem};
    use leafage_evm_types::MainnetSpecId;
    use revm::state::AccountInfo;
    use revm::{
        context::{BlockEnv, CfgEnv, TxEnv},
        database::InMemoryDB,
        inspector::NoOpInspector,
        InspectEvm,
    };
    fn addr(n: u8) -> Address {
        let mut a = [0; 20];
        a[0] = 2;
        a[19] = n;
        a.into()
    }
    fn execute(
        kind: u8,
        signature: &str,
        args: &[U256],
        admin: bool,
    ) -> revm::context::result::ResultAndState {
        let caller = Address::repeat_byte(0x11);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(10_000_000),
                ..Default::default()
            },
        );
        if admin {
            db.insert_account_storage(addr(kind), address_word(caller), U256::from(2))
                .unwrap();
        }
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        cfg.chain_id = APERTUM_CHAIN_ID;
        let env = BlockEnv {
            timestamp: U256::from(1_763_568_001u64),
            gas_limit: 12_000_000,
            ..Default::default()
        };
        let mut input = keccak256(signature.as_bytes())[..4].to_vec();
        input.extend_from_slice(&words(args));
        let evm = create_main_evm_from_state(env, cfg, &db, NoOpInspector);
        let provider = ApertumPrecompiles::for_context(
            evm.precompiles.clone(),
            &evm.ctx,
            WarpContext {
                granite: true,
                ..Default::default()
            },
        );
        let mut evm = evm.with_precompiles(provider);
        evm.inspect_tx(
            TxEnv::builder()
                .caller(caller)
                .to(addr(kind))
                .gas_limit(1_000_000)
                .gas_price(1)
                .chain_id(Some(APERTUM_CHAIN_ID))
                .data(input.into())
                .build()
                .unwrap(),
        )
        .unwrap()
    }
    #[test]
    fn stateful_mint_updates_balance_and_emits_native_event() {
        let target = Address::repeat_byte(0x22);
        let out = execute(
            1,
            "mintNativeCoin(address,uint256)",
            &[address_word(target), U256::from(7)],
            true,
        );
        assert!(out.result.is_success(), "{:?}", out.result);
        assert_eq!(out.state[&target].info.balance, U256::from(7));
        assert_eq!(out.result.logs().len(), 1);
        assert_eq!(
            out.result.logs()[0].data.topics()[0],
            keccak256("NativeCoinMinted(address,address,uint256)")
        );
        assert_eq!(
            out.result.tx_gas_used(),
            21_000 + 4 * 16 + 20 * 16 + 12 * 4 + 31 * 4 + 16 + 30_000 + 1_756
        );
    }
    #[test]
    fn stateful_unauthorized_mint_halts_without_balance_or_logs() {
        let target = Address::repeat_byte(0x22);
        let out = execute(
            1,
            "mintNativeCoin(address,uint256)",
            &[address_word(target), U256::from(7)],
            false,
        );
        assert!(!out.result.is_success());
        assert_eq!(out.result.tx_gas_used(), 1_000_000);
        assert!(out.result.logs().is_empty());
        assert!(!out.state.contains_key(&target));
    }
    fn push_word(code: &mut Vec<u8>, word: [u8; 32]) {
        code.push(0x7f);
        code.extend(word);
    }

    fn native_minter_then_balance(
        access_list_warms_target: bool,
    ) -> revm::context::result::ResultAndState {
        let caller = Address::repeat_byte(0x11);
        let wrapper = Address::repeat_byte(0x22);
        let target = Address::repeat_byte(0x33);
        let precompile = addr(1);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(10_000_000),
                ..Default::default()
            },
        );
        db.insert_account_info(
            wrapper,
            AccountInfo::from_bytecode(revm::bytecode::Bytecode::new_raw(
                {
                    let mut code = Vec::new();
                    let mut selector = [0; 32];
                    selector[..4]
                        .copy_from_slice(&keccak256("mintNativeCoin(address,uint256)")[..4]);
                    push_word(&mut code, selector);
                    code.extend([0x60, 0x00, 0x52]); // selector at memory[0..4]
                    push_word(&mut code, address_word(target).to_be_bytes::<32>());
                    code.extend([0x60, 0x04, 0x52]); // target at memory[4..36]
                    push_word(&mut code, U256::from(7).to_be_bytes::<32>());
                    code.extend([0x60, 0x24, 0x52]); // amount at memory[36..68]
                    code.extend([0x60, 0x00, 0x60, 0x00, 0x60, 0x44, 0x60, 0x00, 0x60, 0x00]);
                    code.push(0x73);
                    code.extend(precompile.as_slice());
                    code.extend([0x61, 0xff, 0xff, 0xf1, 0x50]); // CALL; discard success
                    code.push(0x73);
                    code.extend(target.as_slice());
                    code.extend([0x31, 0x50, 0x00]); // BALANCE target; discard result
                    code
                }
                .into(),
            )),
        );
        db.insert_account_storage(precompile, address_word(wrapper), U256::from(2))
            .unwrap();

        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        cfg.chain_id = APERTUM_CHAIN_ID;
        let env = BlockEnv {
            timestamp: U256::from(APERTUM_GRANITE_TIMESTAMP),
            gas_limit: 12_000_000,
            ..Default::default()
        };
        let evm = create_main_evm_from_state(env, cfg, &db, NoOpInspector);
        let provider = ApertumPrecompiles::for_context(
            evm.precompiles.clone(),
            &evm.ctx,
            WarpContext {
                granite: true,
                ..Default::default()
            },
        );
        let mut evm = evm.with_precompiles(provider);
        let access_list = if access_list_warms_target {
            AccessList(vec![AccessListItem {
                address: target,
                storage_keys: Vec::new(),
            }])
        } else {
            AccessList::default()
        };
        evm.inspect_tx(
            TxEnv::builder()
                .caller(caller)
                .to(wrapper)
                .gas_limit(1_000_000)
                .gas_price(1)
                .chain_id(Some(APERTUM_CHAIN_ID))
                .access_list(access_list)
                .build()
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn native_minter_preserves_cold_recipient_access_cost() {
        let cold = native_minter_then_balance(false);
        let access_list_warm = native_minter_then_balance(true);
        assert!(cold.result.is_success(), "{:?}", cold.result);
        assert!(
            access_list_warm.result.is_success(),
            "{:?}",
            access_list_warm.result
        );
        assert_eq!(
            cold.state[&Address::repeat_byte(0x33)].info.balance,
            U256::from(7)
        );
        assert_eq!(
            access_list_warm.state[&Address::repeat_byte(0x33)]
                .info
                .balance,
            U256::from(7)
        );
        // EIP-2930 charges 2,400 upfront and saves 2,500 when a cold account
        // access later becomes warm, so the cold transaction costs 100 more.
        // A NativeMinter that accidentally warms a cold target would make it
        // 2,400 cheaper instead.
        assert_eq!(
            cold.result.tx_gas_used(),
            access_list_warm.result.tx_gas_used() + 100
        );
    }

    fn execute_nested_stateful_call(timestamp: u64, opcode: u8) -> Result<(Bytes, u64), String> {
        let caller = Address::repeat_byte(0x11);
        let wrapper = Address::repeat_byte(0x22);
        let precompile = addr(5);
        let mut selector = [0; 32];
        selector[..4].copy_from_slice(&keccak256("getBlockchainID()")[..4]);
        let mut code = Vec::new();
        push_word(&mut code, selector);
        code.extend([0x60, 0x00, 0x52]);
        code.extend([0x60, 0x00, 0x60, 0x00, 0x60, 0x04, 0x60, 0x00]);
        if opcode == 0xf2 {
            code.push(0x60);
            code.push(0x00);
        }
        code.push(0x73);
        code.extend(precompile.as_slice());
        code.extend([0x61, 0xff, 0xff, opcode, 0x50]);
        code.extend([0x3d, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(10_000_000),
                ..Default::default()
            },
        );
        db.insert_account_info(
            wrapper,
            AccountInfo::from_bytecode(revm::bytecode::Bytecode::new_raw(code.into())),
        );
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        cfg.chain_id = APERTUM_CHAIN_ID;
        let env = BlockEnv {
            timestamp: U256::from(timestamp),
            gas_limit: 12_000_000,
            ..Default::default()
        };
        let evm = create_main_evm_from_state(env, cfg, &db, NoOpInspector);
        let provider = ApertumPrecompiles::for_context(
            evm.precompiles.clone(),
            &evm.ctx,
            WarpContext {
                granite: timestamp >= APERTUM_GRANITE_TIMESTAMP,
                ..Default::default()
            },
        );
        let mut evm = evm.with_precompiles(provider);
        let result = evm
            .inspect_tx(
                TxEnv::builder()
                    .caller(caller)
                    .to(wrapper)
                    .gas_limit(1_000_000)
                    .gas_price(1)
                    .chain_id(Some(APERTUM_CHAIN_ID))
                    .build()
                    .unwrap(),
            )
            .map_err(|error| error.to_string())?;
        if !result.result.is_success() {
            return Err(format!("wrapper execution failed: {:?}", result.result));
        }
        Ok((
            result.result.output().unwrap().clone(),
            result.result.tx_gas_used(),
        ))
    }

    #[test]
    fn delegatecall_and_callcode_follow_apertum_invalidation_and_granite_boundaries() {
        for opcode in [0xf2, 0xf4] {
            let (before, before_gas) =
                execute_nested_stateful_call(APERTUM_INVALIDATE_DELEGATE_TIMESTAMP - 1, opcode)
                    .unwrap();
            assert_ne!(before.as_ref(), &[0; 32], "opcode=0x{opcode:02x}");

            assert!(
                execute_nested_stateful_call(APERTUM_INVALIDATE_DELEGATE_TIMESTAMP, opcode)
                    .is_err()
            );
            assert!(execute_nested_stateful_call(APERTUM_GRANITE_TIMESTAMP - 1, opcode).is_err());

            let (at_granite, at_granite_gas) =
                execute_nested_stateful_call(APERTUM_GRANITE_TIMESTAMP, opcode).unwrap();
            assert_eq!(at_granite.as_ref(), &[0; 32], "opcode=0x{opcode:02x}");
            assert!(
                at_granite_gas > before_gas + 60_000,
                "Granite must exhaust the nested call gas: before={before_gas}, granite={at_granite_gas}"
            );
        }
    }

    #[test]
    fn stateful_reward_manager_writes_the_original_storage_slot() {
        let target = Address::repeat_byte(0x22);
        let out = execute(
            4,
            "setRewardAddress(address)",
            &[address_word(target)],
            true,
        );
        assert!(out.result.is_success(), "{:?}", out.result);
        assert_eq!(
            out.state[&addr(4)].storage[&slot(b"rask")].present_value(),
            address_word(target)
        );
        assert_eq!(out.result.logs()[0].data.topics().len(), 4);
    }
    #[test]
    fn stateful_reward_manager_disables_to_the_subnet_blackhole_address() {
        let out = execute(4, "disableRewards()", &[], true);
        assert!(out.result.is_success(), "{:?}", out.result);
        assert_eq!(
            out.state[&addr(4)].storage[&slot(b"rask")].present_value(),
            blackhole_word()
        );
        assert_eq!(
            blackhole_word(),
            U256::from_be_bytes({
                let mut bytes = [0; 32];
                bytes[12] = 1;
                bytes
            })
        );
    }
    #[test]
    fn apertum_address_arguments_use_the_subnet_evm_low_20_bytes() {
        let mut value = [0xff; 32];
        value[12..].copy_from_slice(Address::repeat_byte(0x22).as_slice());
        assert_eq!(address(&value, 0).unwrap(), Address::repeat_byte(0x22));
    }
    #[test]
    fn stateful_precompiles_are_not_available_or_warm_before_genesis_activation() {
        let db = InMemoryDB::default();
        let cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        let mut env = BlockEnv {
            timestamp: U256::from(APERTUM_STATEFUL_PRECOMPILE_ACTIVATION - 1),
            ..Default::default()
        };
        let evm = create_main_evm_from_state(env.clone(), cfg.clone(), &db, NoOpInspector);
        let cold = ApertumPrecompiles::for_context(
            evm.precompiles.clone(),
            &evm.ctx,
            WarpContext::default(),
        );
        assert!(!cold.active);
        assert!(!cold.warm.contains(&addr(5)));
        env.timestamp = U256::from(APERTUM_STATEFUL_PRECOMPILE_ACTIVATION);
        let evm = create_main_evm_from_state(env, cfg, &db, NoOpInspector);
        let active = ApertumPrecompiles::for_context(
            evm.precompiles.clone(),
            &evm.ctx,
            WarpContext::default(),
        );
        assert!(active.active);
        assert!(!active.warm.contains(&addr(5)));
    }
    #[test]
    fn stateful_fee_manager_round_trip_storage_and_event() {
        let values = [
            12_000_000u64,
            2,
            25_000_000_000,
            25_000_000,
            36,
            0,
            1_000_000,
            200_000,
        ]
        .map(U256::from);
        let out = execute(
            3,
            "setFeeConfig(uint256,uint256,uint256,uint256,uint256,uint256,uint256,uint256)",
            &values,
            true,
        );
        assert!(out.result.is_success(), "{:?}", out.result);
        for (i, value) in values.into_iter().enumerate() {
            assert_eq!(
                out.state[&addr(3)].storage[&slot(&[(i + 1) as u8])].present_value(),
                value
            );
        }
        assert_eq!(out.result.logs().len(), 1);
        assert_eq!(out.result.logs()[0].data.data.len(), 512);
    }
    #[test]
    fn stateful_allowlist_admin_can_set_manager() {
        let target = Address::repeat_byte(0x22);
        let out = execute(1, "setManager(address)", &[address_word(target)], true);
        assert!(out.result.is_success());
        assert_eq!(
            out.state[&addr(1)].storage[&address_word(target)].present_value(),
            U256::from(3)
        );
    }
    #[test]
    fn stateful_warp_get_blockchain_id_uses_apertum_blockchain_id() {
        let out = execute(5, "getBlockchainID()", &[], false);
        assert!(out.result.is_success(), "{:?}", out.result);
        assert_eq!(out.result.output().unwrap().len(), 32);
        assert_ne!(out.result.output().unwrap().as_ref(), &[0; 32]);
        assert_eq!(out.result.tx_gas_used(), 21_000 + 4 * 16 + 200);
    }
    #[test]
    fn warp_precompile_does_not_expose_allowlist_methods() {
        let target = Address::repeat_byte(0x22);
        let out = execute(5, "readAllowList(address)", &[address_word(target)], true);
        assert!(!out.result.is_success());
        assert_eq!(out.result.tx_gas_used(), 1_000_000);
    }
}
