//! EVM Handler related to Bsc chain

use alloy::consensus::{transaction::Recovered, Transaction, TxLegacy};
use alloy::eips::eip4844::DATA_GAS_PER_BLOB;
use alloy::primitives::address;

use crate::bsc::api::{forwarded_precompile_error, rejects_coinbase_code, BscEvmTypes};
use crate::bsc::blacklist::skip_blacklisted_authorities;
use crate::bsc::precompile::BscPrecompiles;
use crate::bsc::transaction::BscTxEnv;
use evm2::{
    env::TxEnvExt,
    ethereum::{self, eip1559, eip2930, eip4844, eip7702, legacy, LazyTxEip7702, PreparedTx},
    evm::handler::{GasSettlement, TxHandlerHooks},
    interpreter::GasTracker,
    registry::{handler, HandlerError, HandlerResult, TxRegistry, TxRequest},
    Evm, EvmFeatures, SpecId, TxResult,
};
use leafage_evm_types::{Address, U256};

const SYSTEM_ADDRESS: Address = address!("fffffffffffffffffffffffffffffffffffffffe");

/// BSC transaction hooks.
struct BscHooks;

/// What runs right before the first message of every transaction, system transactions included.
fn before_first_message(evm: &mut Evm<'_, BscEvmTypes>, tx: &BscTxEnv) -> HandlerResult<()> {
    evm.ext_mut().milli_timestamp = tx.milli_timestamp;
    let error = tx
        .to()
        .and_then(|to| forwarded_precompile_error(evm.config_spec_id(), &to));
    if let Some(error) = error {
        return Err(HandlerError::Fatal(error.into()));
    }

    let coinbase = evm.block().beneficiary;
    let rejects_coinbase_code = rejects_coinbase_code(evm.config_spec_id())
        && tx.to() == Some(coinbase)
        // An authorization of the transaction may still delegate the coinbase.
        && (tx.authorization_list().is_some()
            || !evm.state_mut().account(&coinbase)?.load_code()?.is_empty());
    if let Some(precompiles) = BscPrecompiles::of(evm) {
        precompiles.set_call_to_coinbase(rejects_coinbase_code);
    }
    Ok(())
}

impl TxHandlerHooks<BscEvmTypes> for BscHooks {
    fn before_execution(
        evm: &mut Evm<'_, BscEvmTypes>,
        tx: &BscTxEnv,
        caller: Address,
        upfront_fee: U256,
    ) -> HandlerResult<()> {
        ethereum::charge_upfront(evm, caller, upfront_fee)?;
        before_first_message(evm, tx)
    }

    /// The whole fee, base fee and blob fee included, goes to the system address.
    fn settle_transaction(
        evm: &mut Evm<'_, BscEvmTypes>,
        tx: &BscTxEnv,
        gas: GasSettlement<BscEvmTypes>,
    ) -> HandlerResult<TxResult<BscEvmTypes>> {
        let GasSettlement {
            caller,
            gas_price,
            gas_limit,
            ..
        } = gas;
        let result = ethereum::finalize_gas(evm, gas)?;
        if !evm.feature(EvmFeatures::FEE_CHARGE) {
            return Ok(result);
        }

        let gas_used = result.tx_gas_used();
        let caller_refund = U256::from(gas_limit.saturating_sub(gas_used)) * gas_price;
        evm.state_mut().account(&caller)?.add_balance(caller_refund);
        if tx.read_only {
            return Ok(result);
        }

        let mut tx_fee = U256::from(gas_used) * gas_price;

        // EIP-4844
        if evm.spec_id().enables(SpecId::CANCUN) {
            let blobs = tx.blob_versioned_hashes().map_or(0, <[_]>::len);
            let data_fee = U256::from(blobs as u64 * DATA_GAS_PER_BLOB) * evm.block().blob_basefee;
            tx_fee = tx_fee.saturating_add(data_fee);
        }

        evm.state_mut()
            .account(&SYSTEM_ADDRESS)?
            .add_balance(tx_fee);
        Ok(result)
    }
}

/// A type 0 transaction ready to run.
enum PreparedLegacyTx {
    Ordinary(PreparedTx),
    System { caller: Address, sender_nonce: u64 },
}

/// System transactions in BSC use `i64::MAX` as gas limit, which would fail the
/// EIP-7825 gas limit cap check enabled on Osaka. This mirrors go-bsc setting
/// `SkipTransactionChecks=true` for system transactions. They have no intrinsic gas either.
fn prepare_legacy(
    req: &mut TxRequest<'_, '_, BscEvmTypes, TxLegacy>,
) -> HandlerResult<PreparedLegacyTx> {
    if !req.envelope.is_system_transaction {
        return legacy::prepare_with_hooks::<_, BscHooks>(req).map(PreparedLegacyTx::Ordinary);
    }

    let caller = req.tx.signer();
    let tx = req.tx.inner();
    let sender_nonce =
        ethereum::validate_sender_and_bump_nonce(req.host, caller, tx.nonce, tx.value)?;
    ethereum::warm_base_accounts(req.host, tx.to);
    before_first_message(req.host, req.envelope)?;
    Ok(PreparedLegacyTx::System {
        caller,
        sender_nonce,
    })
}

/// A system transaction pays no fee and gets no refund.
fn execute_legacy(
    req: TxRequest<'_, '_, BscEvmTypes, TxLegacy>,
    prepared: PreparedLegacyTx,
) -> HandlerResult<TxResult<BscEvmTypes>> {
    let (caller, sender_nonce) = match prepared {
        PreparedLegacyTx::Ordinary(prepared) => {
            return legacy::execute_prepared::<_, BscHooks>(req, prepared)
        }
        PreparedLegacyTx::System {
            caller,
            sender_nonce,
        } => (caller, sender_nonce),
    };

    let tx = req.tx.inner();
    *req.host.tx_env_mut() = TxEnvExt {
        origin: caller,
        chain_id: U256::from(req.host.version().chain_id),
        ..Default::default()
    };
    let mut tx_gas = GasTracker::new(tx.gas_limit);
    let frame = ethereum::prepare_initial_frame(
        req.host,
        caller,
        sender_nonce,
        tx.to,
        &tx.input,
        tx.value,
        &mut tx_gas,
    )?;
    let mut result =
        ethereum::execute_initial_frame(req.host, frame, &mut tx_gas, tx.gas_limit, 0)?;
    result.gas.set_refunded(0);
    ethereum::finalize_gas(
        req.host,
        GasSettlement {
            caller,
            gas_price: U256::ZERO,
            gas_limit: tx.gas_limit,
            floor_gas: 0,
            initial_state_gas: 0,
            result,
        },
    )
}

fn execute_eip7702(
    req: TxRequest<'_, '_, BscEvmTypes, LazyTxEip7702>,
    prepared: PreparedTx,
) -> HandlerResult<TxResult<BscEvmTypes>> {
    let tx = skip_blacklisted_authorities(req.tx.inner(), req.host.version().chain_id);
    let tx = Recovered::new_unchecked(&tx, req.tx.signer());
    eip7702::execute_prepared::<_, BscHooks>(TxRequest { tx, ..req }, prepared)
}

/// The transaction handlers of `spec_id`: the Ethereum ones with BSC's fees and system
/// transactions.
pub fn bsc_tx_registry(spec_id: SpecId) -> TxRegistry<BscEvmTypes, TxResult<BscEvmTypes>> {
    let mut registry = TxRegistry::new().with_handler(
        0,
        |tx: &BscTxEnv| tx.base.as_legacy(),
        handler(prepare_legacy, execute_legacy),
    );

    if spec_id.enables(SpecId::BERLIN) {
        registry.register(
            1,
            |tx: &BscTxEnv| tx.base.as_eip2930(),
            handler(
                eip2930::prepare_with_hooks::<_, BscHooks>,
                eip2930::execute_prepared::<_, BscHooks>,
            ),
        );
    }
    if spec_id.enables(SpecId::LONDON) {
        registry.register(
            2,
            |tx: &BscTxEnv| tx.base.as_eip1559(),
            handler(
                eip1559::prepare_with_hooks::<_, BscHooks>,
                eip1559::execute_prepared::<_, BscHooks>,
            ),
        );
    }
    if spec_id.enables(SpecId::CANCUN) {
        registry.register(
            3,
            |tx: &BscTxEnv| tx.base.as_eip4844(),
            handler(
                eip4844::prepare_with_hooks::<_, BscHooks>,
                eip4844::execute_prepared::<_, BscHooks>,
            ),
        );
    }
    if spec_id.enables(SpecId::PRAGUE) {
        registry.register(
            4,
            |tx: &BscTxEnv| tx.base.as_eip7702(),
            handler(eip7702::prepare_with_hooks::<_, BscHooks>, execute_eip7702),
        );
    }

    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsc::{BscHardfork, BscPrecompiles};
    use alloy::consensus::TxEip7702;
    use alloy::eips::eip7702::{Authorization, SignedAuthorization};
    use evm2::env::BlockEnvExt;
    use evm2::ethereum::TxEnvelope;
    use evm2::evm::InMemoryDB;
    use evm2::{ExecutionConfig, Version};

    const BLACKLISTED: Address = address!("0xdb789Eb5BDb4E559beD199B8b82dED94e1d056C9");
    const ALLOWED: Address = Address::repeat_byte(0x33);

    fn set_code_tx(gas_limit: u64) -> TxEip7702 {
        let authorization = Authorization {
            chain_id: U256::ZERO,
            address: Address::repeat_byte(0x44),
            nonce: 0,
        };
        let signed =
            SignedAuthorization::new_unchecked(authorization, 0, U256::from(1), U256::from(1));
        TxEip7702 {
            chain_id: 56,
            gas_limit,
            to: Address::repeat_byte(0x22),
            authorization_list: vec![signed.clone(), signed],
            ..Default::default()
        }
    }

    #[test]
    fn blacklisted_authorities_are_not_delegated() {
        let spec = BscHardfork::Maxwell;
        let mut version = Version::new(spec.into());
        version.chain_id = 56;
        let block = BlockEnvExt {
            gas_limit: U256::from(30_000_000),
            ..Default::default()
        };
        let mut evm = Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block,
            bsc_tx_registry(spec.into()),
            InMemoryDB::default(),
            BscPrecompiles::new(spec),
        );
        let tx = LazyTxEip7702::from_cached_recovered_authorizations(
            set_code_tx(100_000),
            vec![Some(BLACKLISTED), Some(ALLOWED)],
        );
        let tx = BscTxEnv::new(TxEnvelope::Eip7702(tx));
        let tx = Recovered::new_unchecked(tx, Address::repeat_byte(0x11));
        assert!(evm.transact(&tx).unwrap().commit().is_success());

        let nonce = |evm: &mut Evm<'_, BscEvmTypes>, address| {
            let info = evm.read_account_info(address).unwrap();
            info.map_or(0, |info| info.nonce)
        };
        assert_eq!(nonce(&mut evm, &BLACKLISTED), 0);
        assert_eq!(nonce(&mut evm, &ALLOWED), 1);
    }

    /// Signatures are recovered only once the transaction passed its validation.
    #[test]
    fn building_a_transaction_recovers_no_authority() {
        let base = TxEnvelope::Eip7702(set_code_tx(0).into());
        assert_eq!(BscTxEnv::new(base.clone()).base, base);
    }
}
