//! Regression coverage for lazy TIP-1115 balance probing in the production handler.
use super::*;
use crate::tempo::precompile::{TIP_FEE_MANAGER_ADDRESS, storage_types::StorageKey};
use crate::tempo::precompile::{fee_manager::IFeeManager, tip20::ITIP20};
use alloy::primitives::{Address, B256, TxKind, address};
use alloy::sol_types::SolCall;
use crate::tempo::api::test_env::{
    test_evm_with_spec, SeededAccounts, SeededStorage, TestCfg, TestEnv,
};
use crate::tempo::block::TempoBlockEnv;
use crate::tempo::tx::TestTxEnv;
use evm2::evm::{CacheDB, DbResult, DynDatabase, EmptyDB};
use evm2::{AccountInfo, DatabaseError, bytecode::Bytecode};

#[derive(Debug)]
struct InjectedReadError;
impl core::fmt::Display for InjectedReadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("injected fallback balance read failure")
    }
}
impl core::error::Error for InjectedReadError {}

#[derive(Debug)]
struct FaultDb {
    inner: CacheDB<EmptyDB>,
    fail: Option<(Address, U256)>,
    reads: Vec<(Address, U256)>,
}
impl SeededStorage for FaultDb {
    fn has_storage(&self, address: &Address) -> bool {
        self.inner.has_storage(address)
    }
}

impl DynDatabase for FaultDb {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        self.inner.get_account(address)
    }
    fn get_code_by_hash(&mut self, hash: &B256) -> DbResult<Bytecode> {
        self.inner.get_code_by_hash(hash)
    }
    fn get_storage(&mut self, address: &Address, slot: &U256) -> DbResult<U256> {
        self.reads.push((*address, *slot));
        if self.fail == Some((*address, *slot)) {
            return Err(DatabaseError::new(InjectedReadError, true));
        }
        self.inner.get_storage(address, slot)
    }
    fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
        self.inner.get_block_hash(number)
    }
}

#[test]
fn fee_token_probe_skips_unneeded_balances_and_propagates_needed_errors() {
    let payer = Address::repeat_byte(0x11);
    let selected = address!("20c0000000000000000000000000000000000011");
    let [path, ousd] = *TempoHardfork::T13.fallback_fee_tokens() else {
        panic!()
    };
    let balance_slot = payer.mapping_slot(U256::from(9));
    let mut usd = [0u8; 32];
    usd[..3].copy_from_slice(b"USD");
    usd[31] = 6;
    // mode: explicit, stored preference, or fallback.
    let cases = [
        (
            "explicit/control",
            0,
            None,
            false,
            TempoHardfork::T13,
            1_000_000_000_000u128,
            false,
        ),
        (
            "explicit/path-fault",
            0,
            Some(path),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
        (
            "explicit/ousd-fault",
            0,
            Some(ousd),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
        (
            "preference/ousd-fault",
            1,
            Some(ousd),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
        (
            "fallback/path-sufficient/ousd-fault",
            2,
            Some(ousd),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
        (
            "explicit/balance-check-on",
            0,
            Some(ousd),
            true,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
        (
            "explicit/T12",
            0,
            Some(ousd),
            false,
            TempoHardfork::T12,
            1_000_000_000_000,
            false,
        ),
        (
            "explicit/free",
            0,
            Some(ousd),
            false,
            TempoHardfork::T13,
            0,
            false,
        ),
        (
            "inferred/ousd-fault",
            3,
            Some(ousd),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
        (
            "preference-update/ousd-fault",
            4,
            Some(ousd),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
        (
            "fallback/path-needed/path-fault",
            2,
            Some(path),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            true,
        ),
        (
            "fallback/path-short/ousd-fault",
            2,
            Some(ousd),
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            true,
        ),
        (
            "fallback/control",
            2,
            None,
            false,
            TempoHardfork::T13,
            1_000_000_000_000,
            false,
        ),
    ];
    for (name, mode, fail, balance_check, spec, gas_price, expect_error) in cases {
        let mut inner = CacheDB::new(EmptyDB::default());
        for token in [selected, path, ousd] {
            inner.insert_account_storage(&token, &U256::from(4), &U256::from_be_bytes(usd));
            inner.insert_account_storage(&token, &balance_slot, &U256::from(2_000_000));
        }
        if name.contains("path-short") {
            inner.insert_account_storage(&path, &balance_slot, &U256::ZERO);
        }
        if mode == 1 {
            inner.insert_account_storage(
                &TIP_FEE_MANAGER_ADDRESS,
                &payer.mapping_slot(U256::ONE),
                &U256::from_be_slice(selected.as_slice()),
            );
        }
        let db = FaultDb {
            inner,
            fail: fail.map(|token| (token, balance_slot)),
            reads: vec![],
        };
        let mut cfg = TestCfg::new_with_spec(spec);
        cfg.chain_id = 4217;
        cfg.disable_balance_check = !balance_check;
        // The EVM derives the fork from block timestamp in production. This
        // helper-level test selects the fork explicitly, matching existing exec tests.
        let mut evm =
            test_evm_with_spec(TestEnv::new(cfg, TempoBlockEnv::default()), spec, db);
        let tx = TempoTxEnv {
            tempo_fields: (mode == 0).then(|| TempoTxFields {
                fee_token: Some(selected),
                ..Default::default()
            }),
            ..TestTxEnv {
                caller: payer,
                kind: TxKind::Call(match mode {
                    3 => selected,
                    4 => TIP_FEE_MANAGER_ADDRESS,
                    _ => Address::repeat_byte(0x33),
                }),
                data: match mode {
                    3 => ITIP20::transferCall {
                        to: Address::repeat_byte(0x22),
                        amount: U256::ONE,
                    }
                    .abi_encode()
                    .into(),
                    4 => IFeeManager::setUserTokenCall { token: selected }
                        .abi_encode()
                        .into(),
                    _ => Default::default(),
                },
                gas_limit: 1_000_000,
                gas_price,
                ..Default::default()
            }
            .into()
        };
        let result = warm_fee_token_balance(&mut evm, &tx);
        let db: &mut (dyn evm2::evm::NonStaticAny + 'static) = evm.database_mut();
        let db = &mut db.downcast_mut::<SeededAccounts<FaultDb>>().unwrap().0;
        let fallback_reads: Vec<_> = db
            .reads
            .iter()
            .filter(|(a, s)| (*a == path || *a == ousd) && *s == balance_slot)
            .collect();
        println!("{name}: result={result:?}; fallback_reads={fallback_reads:?}");
        assert_eq!(
            // Fallback balances are read through the precompile storage, which
            // reports a database failure as fatal.
            match &result {
                Err(HandlerError::Database(error)) => {
                    error.downcast_ref::<InjectedReadError>().is_some()
                }
                Err(HandlerError::Fatal(error)) => {
                    error.to_string() == InjectedReadError.to_string()
                }
                _ => false,
            },
            expect_error,
            "{name}"
        );
        if mode != 2 {
            assert!(
                fallback_reads.is_empty(),
                "{name}: selected tokens must not probe fallback balances"
            );
        } else if !expect_error {
            assert!(
                fallback_reads.iter().all(|(token, _)| *token == path),
                "{name}: pathUSD covers the fee"
            );
        }
        if !expect_error {
            result.unwrap();
            assert_eq!(
                evm.ext().resolved_fee_token,
                Some(if mode == 2 { path } else { selected }),
                "{name}"
            );
        }
    }
}

/// T4+: a precompile SLOAD or SSTORE charges its warm or static cost first and does
/// not read a cold slot the remaining gas cannot pay, so a slot that cannot be read
/// ends the call out of gas instead of failing it (writer: storage/evm.rs
/// `sload_inner`, `sstore_inner`). Earlier forks read the slot first.
#[test]
fn precompile_storage_skips_cold_loads_gas_cannot_pay() {
    use crate::tempo::precompile::{
        LeafageStorageProvider, PrecompileStorageProvider, TempoPrecompileError,
    };
    use evm2::interpreter::GasTracker;

    let address = Address::repeat_byte(0x5c);
    let slot = U256::from(7);
    // A cold slot costs 100 + 2_000 more. (spec, sstore, gas, slot read, succeeds)
    for (spec, store, gas, read, ok) in [
        (TempoHardfork::T4, false, 100 + 1_999, false, false),
        (TempoHardfork::T4, false, 100 + 2_000, true, true),
        (TempoHardfork::T3, false, 100 + 1_999, true, false),
        (TempoHardfork::T4, true, 100 + 1_999, false, false),
        (TempoHardfork::T3, true, 100 + 1_999, true, false),
    ] {
        for fail in [false, true] {
            // The account has storage, so its slots are read from the database.
            let mut inner = CacheDB::new(EmptyDB::default());
            inner.insert_account_storage(&address, &slot, &U256::from(5));
            let db = FaultDb {
                inner,
                fail: fail.then_some((address, slot)),
                reads: vec![],
            };
            let mut cfg = TestCfg::new_with_spec(spec);
            cfg.chain_id = 4217;
            let mut evm = test_evm_with_spec(TestEnv::new(cfg, TempoBlockEnv::default()), spec, db);
            let mut gas_tracker = GasTracker::new(gas);
            let result = {
                let mut storage =
                    LeafageStorageProvider::new(&mut evm, &mut gas_tracker, spec, false);
                if store {
                    storage.sstore(address, slot, U256::ONE)
                } else {
                    storage.sload(address, slot).map(|_| ())
                }
            };
            let case = format!("{spec:?} sstore={store} gas={gas} fail={fail}");
            let db: &mut (dyn evm2::evm::NonStaticAny + 'static) = evm.database_mut();
            let db = &mut db.downcast_mut::<SeededAccounts<FaultDb>>().unwrap().0;
            assert_eq!(db.reads.contains(&(address, slot)), read, "{case}");
            match (read && fail, ok) {
                (true, _) => assert!(
                    matches!(result, Err(TempoPrecompileError::Fatal(_))),
                    "{case}: {result:?}"
                ),
                (false, true) => assert!(result.is_ok(), "{case}: {result:?}"),
                (false, false) => {
                    assert_eq!(result, Err(TempoPrecompileError::OutOfGas), "{case}")
                }
            }
        }
    }
}
