//! Tempo state reads for T14 account commitments and boundary precompile markers.
//!
//! Execution keeps commitments as journaled storage (see
//! [`leafage_evm_chains::tempo::commitment`]). [`TempoStorage`] wraps an
//! [`EvmStorageRead`] so a storage miss for one of those slots reads the row the
//! writer projected for the account at the selected block. A missing row reads as
//! zero, as for any storage slot.
//!
//! An account read for a boundary precompile gets the writer's `0xef` marker code
//! once its fork is active (see [`BOUNDARY_PRECOMPILES`]). Other reads pass through
//! unchanged.
use alloy::primitives::{keccak256, Address, Bytes};
use evm2::{bytecode::Bytecode, AccountInfo};
use leafage_evm_chains::tempo::{commitment, hardfork::TempoHardfork, precompile};
use leafage_evm_storage::{BlockContext, BlockIndex, Evm2State, EvmStorageRead, StateDB};
use leafage_evm_types::{BlockId, BlockInfo, BlockStorageDiff, H256, U256};
use std::sync::{Arc, LazyLock};

/// Whether a precompile's activation fork is active, as `TempoHardfork::is_t*`.
type IsActive = fn(&TempoHardfork) -> bool;

/// The precompiles the writer gives `0xef` marker code, each with the fork that
/// activates it. Before every block, the writer's `TempoBlockExecutor` deploys the
/// marker to each active one that has no code (`deploy_precompile_at_boundary`, and
/// `deploy_zone_factory_at_boundary` for T10; official `crates/evm/src/block.rs`), so
/// in the writer's state they always have code once active. The pipeline has lost
/// these account rows before while keeping the precompiles' storage.
///
/// The marker is supplied here, below the request's `CacheDB`, because that cache
/// records a missing account as absent and then reads all of its uncached slots as
/// zero, hiding the precompile's storage. Only the marker is supplied: the T10
/// factory's initial storage and Zone runtimes still come from the store.
const BOUNDARY_PRECOMPILES: [(Address, IsActive); 9] = [
    (
        precompile::VALIDATOR_CONFIG_V2_ADDRESS,
        TempoHardfork::is_t2,
    ),
    (precompile::SIGNATURE_VERIFIER_ADDRESS, TempoHardfork::is_t3),
    (precompile::ADDRESS_REGISTRY_ADDRESS, TempoHardfork::is_t3),
    (
        precompile::TIP20_CHANNEL_RESERVE_ADDRESS,
        TempoHardfork::is_t5,
    ),
    (
        precompile::RECEIVE_POLICY_GUARD_ADDRESS,
        TempoHardfork::is_t6,
    ),
    (precompile::STORAGE_CREDITS_ADDRESS, TempoHardfork::is_t7),
    (precompile::CURRENT_COMMITTEE_ADDRESS, TempoHardfork::is_t8),
    (precompile::ZONE_FACTORY_ADDRESS, TempoHardfork::is_t10),
    (
        precompile::CONFIGURABLE_ACCOUNT_ADDRESS,
        TempoHardfork::is_t14,
    ),
];

/// [`BOUNDARY_PRECOMPILES`] keyed by the hashed address the state reads take.
static BOUNDARY_PRECOMPILE_KEYS: LazyLock<Vec<(H256, IsActive)>> = LazyLock::new(|| {
    BOUNDARY_PRECOMPILES
        .iter()
        .map(|&(address, is_active)| (keccak256(address), is_active))
        .collect()
});

static MARKER: LazyLock<Bytecode> =
    LazyLock::new(|| Bytecode::new_legacy(Bytes::from_static(&[0xef])));

/// The storage of a Tempo chain, with `chain_id` selecting its fork schedule.
#[derive(Clone, Debug)]
pub(crate) struct TempoStorage<T>(pub T, pub u64);

impl<T: EvmStorageRead<Evm2State>> EvmStorageRead<Evm2State> for TempoStorage<T> {
    type Error = T::Error;
    type StateDB = TempoStateDB<T::StateDB>;

    fn state_at(&self, block_arg: BlockId) -> Result<Option<Self::StateDB>, Self::Error> {
        Ok(self
            .0
            .state_at(block_arg)?
            .map(|state| TempoStateDB(state, self.1)))
    }
}

impl<T: BlockIndex> BlockIndex for TempoStorage<T> {
    type Error = T::Error;

    fn get_block_by_id(&self, block_id: BlockId) -> Result<Option<BlockInfo>, Self::Error> {
        self.0.get_block_by_id(block_id)
    }

    fn get_block_by_id_arc(
        &self,
        block_id: BlockId,
    ) -> Result<Option<Arc<BlockInfo>>, Self::Error> {
        self.0.get_block_by_id_arc(block_id)
    }
}

/// The state of one block, with the chain id of [`TempoStorage`].
#[derive(Clone, Debug)]
pub(crate) struct TempoStateDB<S>(S, u64);

impl<S> TempoStateDB<S>
where
    S: StateDB<Evm2State> + BlockContext<Error = <S as StateDB<Evm2State>>::Error>,
{
    /// `info` for the account keyed `address`, with the marker code when it is an
    /// active boundary precompile without code, as the writer leaves it. Its balance,
    /// nonce and storage stay as stored.
    fn with_boundary_marker(
        &self,
        address: H256,
        info: Option<AccountInfo>,
    ) -> Result<Option<AccountInfo>, <S as StateDB<Evm2State>>::Error> {
        let Some(&(_, is_active)) = BOUNDARY_PRECOMPILE_KEYS
            .iter()
            .find(|(key, _)| *key == address)
        else {
            return Ok(info);
        };
        if info.as_ref().is_some_and(|info| !info.is_empty_code_hash()) {
            return Ok(info);
        }
        // The writer deploys the marker before executing a block, so the state after
        // this block has it once the block's fork is active.
        let timestamp = self.0.block_info_arc()?.header.timestamp;
        if !is_active(&TempoHardfork::for_chain(self.1, timestamp)) {
            return Ok(info);
        }
        let mut info = info.unwrap_or_else(AccountInfo::empty);
        info.set_code(MARKER.clone());
        Ok(Some(info))
    }
}

impl<S> StateDB<Evm2State> for TempoStateDB<S>
where
    S: StateDB<Evm2State> + BlockContext<Error = <S as StateDB<Evm2State>>::Error>,
{
    type Error = <S as StateDB<Evm2State>>::Error;

    fn basic(&self, address: H256) -> Result<Option<AccountInfo>, Self::Error> {
        let info = self.0.basic(address)?;
        self.with_boundary_marker(address, info)
    }

    fn code_by_hash(&self, code_hash: H256) -> Result<Bytecode, Self::Error> {
        self.0.code_by_hash(code_hash)
    }

    fn storage(&self, address: H256, index: H256) -> Result<U256, Self::Error> {
        match commitment::projected_key(address) {
            Some(key) => self.0.storage(commitment::NAMESPACE, key),
            None => self.0.storage(address, index),
        }
    }

    fn block_hash(&self, number: u64) -> Result<H256, Self::Error> {
        self.0.block_hash(number)
    }

    fn basic_many(&self, addresses: &[H256]) -> Result<Vec<Option<AccountInfo>>, Self::Error> {
        let infos = self.0.basic_many(addresses)?;
        addresses
            .iter()
            .zip(infos)
            .map(|(&address, info)| self.with_boundary_marker(address, info))
            .collect()
    }

    fn code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytecode>, Self::Error> {
        self.0.code_by_hash_many(code_hashes)
    }

    fn raw_code_by_hash(&self, code_hash: H256) -> Result<Bytes, Self::Error> {
        self.0.raw_code_by_hash(code_hash)
    }

    fn raw_code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytes>, Self::Error> {
        self.0.raw_code_by_hash_many(code_hashes)
    }

    fn storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Self::Error> {
        self.0.storage_many(keys)
    }

    fn supports_batched_reads(&self) -> bool {
        self.0.supports_batched_reads()
    }

    fn storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, Self::Error> {
        self.0.storage_slots(address)
    }
}

impl<S: BlockContext> BlockContext for TempoStateDB<S> {
    type Error = <S as BlockContext>::Error;

    fn block_info(&self) -> Result<BlockInfo, Self::Error> {
        self.0.block_info()
    }

    fn block_info_arc(&self) -> Result<Arc<BlockInfo>, Self::Error> {
        self.0.block_info_arc()
    }

    fn state_diff(&self) -> Result<BlockStorageDiff, Self::Error> {
        self.0.state_diff()
    }

    fn state_diff_arc(&self) -> Result<Arc<BlockStorageDiff>, Self::Error> {
        self.0.state_diff_arc()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::evm::{CacheDB, DbRef, DynDatabase};
    use leafage_evm_storage::EvmStorageWrapper;
    use std::{collections::HashMap, convert::Infallible};

    const CHAIN_ID: u64 = 4217;

    /// One block's state, keyed by hashed address as the store is.
    #[derive(Clone, Debug, Default)]
    struct State {
        block: BlockInfo,
        accounts: HashMap<H256, AccountInfo>,
        storage: HashMap<(H256, H256), U256>,
    }

    impl StateDB<Evm2State> for State {
        type Error = Infallible;
        fn basic(&self, address: H256) -> Result<Option<AccountInfo>, Self::Error> {
            Ok(self.accounts.get(&address).cloned())
        }
        fn code_by_hash(&self, _: H256) -> Result<Bytecode, Self::Error> {
            Ok(Bytecode::default())
        }
        fn storage(&self, address: H256, index: H256) -> Result<U256, Self::Error> {
            Ok(self
                .storage
                .get(&(address, index))
                .copied()
                .unwrap_or_default())
        }
        fn block_hash(&self, _: u64) -> Result<H256, Self::Error> {
            Ok(H256::ZERO)
        }
    }

    impl BlockContext for State {
        type Error = Infallible;
        fn block_info(&self) -> Result<BlockInfo, Self::Error> {
            Ok(self.block.clone())
        }
        fn state_diff(&self) -> Result<BlockStorageDiff, Self::Error> {
            Ok(Default::default())
        }
    }

    fn state_at(timestamp: u64) -> State {
        let mut state = State::default();
        state.block.header.timestamp = timestamp;
        state
    }

    fn activation(fork: TempoHardfork) -> u64 {
        fork.as_official().mainnet_activation_timestamp().unwrap()
    }

    fn account(state: State, address: Address) -> Option<AccountInfo> {
        TempoStateDB(state, CHAIN_ID)
            .basic(keccak256(address))
            .unwrap()
    }

    fn has_marker(info: &Option<AccountInfo>) -> bool {
        info.as_ref()
            .is_some_and(|info| info.code_hash == MARKER.hash_slow())
    }

    /// Each boundary precompile has the marker from its writer fork on, and not
    /// before. The forks are those of the official `TempoBlockExecutor`.
    #[test]
    fn boundary_precompiles_get_the_marker_from_their_fork() {
        let expected = [
            (precompile::VALIDATOR_CONFIG_V2_ADDRESS, TempoHardfork::T2),
            (precompile::SIGNATURE_VERIFIER_ADDRESS, TempoHardfork::T3),
            (precompile::ADDRESS_REGISTRY_ADDRESS, TempoHardfork::T3),
            (precompile::TIP20_CHANNEL_RESERVE_ADDRESS, TempoHardfork::T5),
            (precompile::RECEIVE_POLICY_GUARD_ADDRESS, TempoHardfork::T6),
            (precompile::STORAGE_CREDITS_ADDRESS, TempoHardfork::T7),
            (precompile::CURRENT_COMMITTEE_ADDRESS, TempoHardfork::T8),
            (precompile::ZONE_FACTORY_ADDRESS, TempoHardfork::T10),
            (precompile::CONFIGURABLE_ACCOUNT_ADDRESS, TempoHardfork::T14),
        ];
        assert_eq!(expected.len(), BOUNDARY_PRECOMPILES.len());
        for (address, fork) in expected {
            let at = activation(fork);
            assert!(
                !has_marker(&account(state_at(at - 1), address)),
                "{address} before {fork:?}"
            );
            let info = account(state_at(at), address);
            assert!(has_marker(&info), "{address} at {fork:?}");
            assert_eq!(
                info.unwrap().code.unwrap().original_byte_slice(),
                &[0xef][..]
            );
        }

        // Other accounts pass through.
        let other = Address::with_last_byte(0x42);
        assert_eq!(
            account(state_at(activation(TempoHardfork::T14)), other),
            None
        );
    }

    /// The marker keeps the stored balance and nonce, and stored code wins.
    #[test]
    fn boundary_marker_keeps_the_stored_account() {
        let vcv2 = precompile::VALIDATOR_CONFIG_V2_ADDRESS;
        let mut state = state_at(activation(TempoHardfork::T2));
        state.accounts.insert(
            keccak256(vcv2),
            AccountInfo {
                nonce: 3,
                balance: U256::from(7),
                ..AccountInfo::empty()
            },
        );
        let info = account(state.clone(), vcv2).unwrap();
        assert!(has_marker(&Some(info.clone())));
        assert_eq!((info.nonce, info.balance), (3, U256::from(7)));

        let mut code_account = AccountInfo::empty();
        code_account.set_code(Bytecode::new_legacy(Bytes::from_static(&[0xfe])));
        state.accounts.insert(keccak256(vcv2), code_account.clone());
        assert_eq!(
            account(state, vcv2).unwrap().code_hash,
            code_account.code_hash
        );
    }

    /// The batched read applies the marker too.
    #[test]
    fn boundary_marker_applies_to_batched_reads() {
        let keys = [
            keccak256(precompile::VALIDATOR_CONFIG_V2_ADDRESS),
            keccak256(Address::with_last_byte(0x42)),
        ];
        let infos = TempoStateDB(state_at(activation(TempoHardfork::T2)), CHAIN_ID)
            .basic_many(&keys)
            .unwrap();
        assert!(has_marker(&infos[0]));
        assert_eq!(infos[1], None);
    }

    /// A request's `CacheDB` reads a boundary precompile's stored slots when the
    /// store lost its account row. Without the marker below the cache, the account
    /// is cached as absent and every slot reads as zero.
    #[test]
    fn request_cache_reads_storage_of_a_precompile_without_account_row() {
        let vcv2 = precompile::VALIDATOR_CONFIG_V2_ADDRESS;
        let slot = U256::from(1);
        let mut state = state_at(activation(TempoHardfork::T2));
        state.storage.insert(
            (keccak256(vcv2), keccak256(H256::from(slot))),
            U256::from(42),
        );
        let mut db = CacheDB::new(DbRef::new(EvmStorageWrapper::new(TempoStateDB(
            state, CHAIN_ID,
        ))));
        assert!(has_marker(&db.get_account(&vcv2).unwrap()));
        assert_eq!(db.get_storage(&vcv2, &slot).unwrap(), U256::from(42));
    }
}
