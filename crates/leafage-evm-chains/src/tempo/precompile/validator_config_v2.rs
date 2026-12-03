//! Validator Config V2 precompile -- upgraded consensus validator registry with lifecycle
//! tracking, ed25519 ownership proof, and migration support from V1.
//!
//! Ported from `tempo/crates/precompiles/src/validator_config_v2/`.
//!
//! ## Key differences from V1
//!
//! - Append-only validator records with height-based lifecycle (addedAtHeight, deactivatedAtHeight)
//! - Ed25519 signature verification for add/rotate operations
//! - Active-indices vec for O(active_count) enumeration via swap-and-pop
//! - IP uniqueness enforcement (ingress hashing)
//! - V1 migration support
//!
//! ## Storage layout
//!
//! | Slot | Field                             | Type                     |
//! |------|-----------------------------------|--------------------------|
//! |  0   | config                            | Config (packed)          |
//! |  1   | validators                        | Vec<ValidatorRecord>     |
//! |  2   | address_to_index                  | Mapping<Address, u64>    |
//! |  3   | pubkey_to_index                   | Mapping<B256, u64>       |
//! |  4   | next_network_identity_rotation_epoch | u64                  |
//! |  5   | active_ingress_ips                | Mapping<B256, bool>      |
//! |  6   | active_indices                    | Vec<u64>                 |
//!
//! ## Signature verification
//!
//! Ed25519 signature verification uses `ed25519-consensus` (the same crate used internally by
//! Tempo's `commonware-cryptography`). The `union_unique(namespace, message)` format is
//! replicated locally to avoid the heavy `commonware-cryptography` dependency.

use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use alloy::sol_types::{SolError, SolInterface};
use ed25519_consensus::{Signature as Ed25519Signature, VerificationKey as Ed25519VerificationKey};
use revm::precompile::{PrecompileHalt, PrecompileOutput, PrecompileResult};

use super::error::{Result, TempoPrecompileError};
use super::storage::{ContractStorage, StorageCtx, StorageOps};
use super::storage_types::{
    Handler, Layout, LayoutCtx, Mapping, Slot, Storable, StorableType, VecHandler,
};
use super::validator_config::ValidatorConfig;
use super::{
    dispatch_call, input_cost, mutate, mutate_void, view, Precompile,
    VALIDATOR_CONFIG_V2_ADDRESS,
};

// ===========================================================================
// Solidity ABI types
// ===========================================================================

pub use tempo_contracts::precompiles::IValidatorConfigV2;

// ===========================================================================
// Error helpers
// ===========================================================================

fn err_not_initialized() -> TempoPrecompileError {
    TempoPrecompileError::Revert(IValidatorConfigV2::NotInitialized {}.abi_encode().into())
}

fn err_already_initialized() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::AlreadyInitialized {}.abi_encode().into(),
    )
}

fn err_unauthorized() -> TempoPrecompileError {
    TempoPrecompileError::Revert(IValidatorConfigV2::Unauthorized {}.abi_encode().into())
}

fn err_validator_not_found() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::ValidatorNotFound {}.abi_encode().into(),
    )
}

fn err_validator_already_deactivated() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::ValidatorAlreadyDeactivated {}
            .abi_encode()
            .into(),
    )
}

fn err_invalid_public_key() -> TempoPrecompileError {
    TempoPrecompileError::Revert(IValidatorConfigV2::InvalidPublicKey {}.abi_encode().into())
}

fn err_public_key_already_exists() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::PublicKeyAlreadyExists {}
            .abi_encode()
            .into(),
    )
}

fn err_invalid_validator_address() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::InvalidValidatorAddress {}
            .abi_encode()
            .into(),
    )
}

fn err_address_already_has_validator() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::AddressAlreadyHasValidator {}
            .abi_encode()
            .into(),
    )
}

fn err_not_ip_port(value: String, reason: String) -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::NotIpPort {
            input: value,
            backtrace: reason,
        }
        .abi_encode()
        .into(),
    )
}

fn err_not_ip(value: String, reason: String) -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::NotIp {
            input: value,
            backtrace: reason,
        }
        .abi_encode()
        .into(),
    )
}

fn err_ingress_already_exists(ingress: String) -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::IngressAlreadyExists { ingress }
            .abi_encode()
            .into(),
    )
}

fn err_invalid_signature() -> TempoPrecompileError {
    TempoPrecompileError::Revert(IValidatorConfigV2::InvalidSignature {}.abi_encode().into())
}

fn err_invalid_signature_format() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::InvalidSignatureFormat {}
            .abi_encode()
            .into(),
    )
}

fn err_invalid_owner() -> TempoPrecompileError {
    TempoPrecompileError::Revert(IValidatorConfigV2::InvalidOwner {}.abi_encode().into())
}

fn err_invalid_migration_index() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::InvalidMigrationIndex {}
            .abi_encode()
            .into(),
    )
}

fn err_migration_not_complete() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::MigrationNotComplete {}
            .abi_encode()
            .into(),
    )
}

fn err_empty_v1_validator_set() -> TempoPrecompileError {
    TempoPrecompileError::Revert(
        IValidatorConfigV2::EmptyV1ValidatorSet {}
            .abi_encode()
            .into(),
    )
}

// ===========================================================================
// Ed25519 signature verification
// ===========================================================================

/// Signature namespace for `addValidator` operations.
const VALIDATOR_NS_ADD: &[u8] = b"TEMPO_VALIDATOR_CONFIG_V2_ADD_VALIDATOR";
/// Signature namespace for `rotateValidator` operations.
const VALIDATOR_NS_ROTATE: &[u8] = b"TEMPO_VALIDATOR_CONFIG_V2_ROTATE_VALIDATOR";

/// Constructs the `union_unique(namespace, payload)` byte sequence compatible with
/// `commonware-codec`'s varint length-prefixed format used by `commonware-cryptography`.
///
/// Format: `varint(namespace.len() as u32) || namespace || payload`
///
/// Since both namespace constants used here are < 128 bytes, the varint encoding
/// is a single byte equal to the length value.
fn union_unique(namespace: &[u8], payload: &[u8]) -> Vec<u8> {
    // commonware-codec uses protobuf-style LEB128 varint for u32.
    // For lengths < 128, this is a single byte equal to the value.
    debug_assert!(
        namespace.len() < 128,
        "union_unique: namespace length must be < 128 for single-byte varint"
    );
    let mut buf = Vec::with_capacity(1 + namespace.len() + payload.len());
    buf.push(namespace.len() as u8);
    buf.extend_from_slice(namespace);
    buf.extend_from_slice(payload);
    buf
}

// ===========================================================================
// IP validation
// ===========================================================================

fn validate_endpoint(input: &str, ingress: bool, t14: bool) -> Result<()> {
    let invalid = |reason: &str| {
        TempoPrecompileError::Revert(IValidatorConfigV2::InvalidIp {
            input: input.to_owned(),
            reason: reason.to_owned(),
        }.abi_encode().into())
    };
    if t14 && input.len() > u8::MAX as usize {
        return Err(invalid("IP address exceeds 255 bytes"));
    }
    let ip = if ingress {
        input.parse::<std::net::SocketAddr>()
            .map_err(|_| err_not_ip_port(input.into(), "input was not of the form `<ip>:<port>`".into()))?
            .ip()
    } else {
        input.parse::<std::net::IpAddr>()
            .map_err(|_| err_not_ip(input.into(), "input was not a valid IP address".into()))?
    };
    if t14 && ip.to_canonical() != ip {
        return Err(invalid("IPv4-mapped IPv6 address; use the IPv4 form"));
    }
    Ok(())
}

// ===========================================================================
// Config storage type
// ===========================================================================

/// Contract-level configuration: ownership, initialization state, and migration bookkeeping.
///
/// One packed slot, with byte offsets measured from the least-significant byte:
/// owner @ 0, is_init @ 20, init_at_height @ 21,
/// migration_skipped_count @ 29, v1_validator_count @ 30.
#[derive(Debug, Clone)]
struct Config {
    owner: Address,
    is_init: bool,
    init_at_height: u64,
    migration_skipped_count: u8,
    v1_validator_count: u8,
}

impl Config {
    fn new(owner: Address, is_init: bool, init_at_height: u64) -> Self {
        Self {
            owner,
            is_init,
            init_at_height,
            migration_skipped_count: 0,
            v1_validator_count: 0,
        }
    }

    fn require_init(self) -> Result<Self> {
        if !self.is_init {
            return Err(err_not_initialized());
        }
        Ok(self)
    }

    fn require_not_init(self) -> Result<Self> {
        if self.is_init {
            return Err(err_already_initialized());
        }
        Ok(self)
    }

    fn require_owner(self, caller: Address) -> Result<Self> {
        if self.owner != caller {
            return Err(err_unauthorized());
        }
        Ok(self)
    }

    fn require_owner_or_validator(self, caller: Address, validator: Address) -> Result<Self> {
        if caller != validator && self.owner != caller {
            return Err(err_unauthorized());
        }
        Ok(self)
    }
}

impl StorableType for Config {
    const LAYOUT: Layout = Layout::Slots(1);
    type Handler = Slot<Self>;

    fn handle(slot: U256, _ctx: LayoutCtx, address: Address) -> Self::Handler {
        Slot::new(slot, address)
    }
}

impl Storable for Config {
    fn load<S: StorageOps>(storage: &S, slot: U256, _ctx: LayoutCtx) -> Result<Self> {
        // Slot+0: owner (Address, low 20 bytes of big-endian word)
        let word0 = storage.load(slot)?;
        let bytes0 = word0.to_be_bytes::<32>();
        let owner = Address::from_slice(&bytes0[12..32]);

        let is_init = bytes0[11] != 0;
        let init_at_height = u64::from_be_bytes(bytes0[3..11].try_into().unwrap());
        let migration_skipped_count = bytes0[2];
        let v1_validator_count = bytes0[1];

        Ok(Self {
            owner,
            is_init,
            init_at_height,
            migration_skipped_count,
            v1_validator_count,
        })
    }

    fn store<S: StorageOps>(&self, storage: &mut S, slot: U256, _ctx: LayoutCtx) -> Result<()> {
        // Match the official derive: pre-T4 preserves padding via SLOAD;
        // T4+ starts each packed group from zero.
        let mut bytes0 = if StorageCtx::default().spec().is_t4() {
            [0u8; 32]
        } else {
            storage.load(slot)?.to_be_bytes::<32>()
        };
        bytes0[12..32].copy_from_slice(self.owner.as_slice());
        bytes0[11] = u8::from(self.is_init);
        bytes0[3..11].copy_from_slice(&self.init_at_height.to_be_bytes());
        bytes0[2] = self.migration_skipped_count;
        bytes0[1] = self.v1_validator_count;
        storage.store(slot, U256::from_be_bytes(bytes0))?;

        Ok(())
    }

    fn delete<S: StorageOps>(storage: &mut S, slot: U256, _ctx: LayoutCtx) -> Result<()> {
        storage.store(slot, U256::ZERO)?;
        Ok(())
    }
}

// ===========================================================================
// ValidatorRecord storage type
// ===========================================================================

/// A single entry in the `validators` vector.
///
/// Storage layout (Storable, 6 slots):
///   - slot+0: public_key (B256)
///   - slot+1: validator_address (Address, 20 bytes @ offset 0)
///   - slot+2: ingress (String, dynamic)
///   - slot+3: egress (String, dynamic)
///   - slot+4: fee_recipient (Address @ 0), index (u64 @ 20)
///   - slot+5: active_idx (u64 @ 0), added_at_height (u64 @ 8), deactivated_at_height (u64 @ 16)
#[derive(Debug, Clone)]
struct ValidatorRecord {
    public_key: B256,
    validator_address: Address,
    ingress: String,
    egress: String,
    fee_recipient: Address,
    index: u64,
    active_idx: u64,
    added_at_height: u64,
    deactivated_at_height: u64,
}

impl Default for ValidatorRecord {
    fn default() -> Self {
        Self {
            public_key: B256::ZERO,
            validator_address: Address::ZERO,
            ingress: String::new(),
            egress: String::new(),
            fee_recipient: Address::ZERO,
            index: 0,
            active_idx: 0,
            added_at_height: 0,
            deactivated_at_height: 0,
        }
    }
}

impl StorableType for ValidatorRecord {
    const LAYOUT: Layout = Layout::Slots(6);
    const IS_DYNAMIC: bool = true;
    type Handler = Slot<Self>;

    fn handle(slot: U256, _ctx: LayoutCtx, address: Address) -> Self::Handler {
        Slot::new(slot, address)
    }
}

impl Storable for ValidatorRecord {
    fn load<S: StorageOps>(storage: &S, slot: U256, _ctx: LayoutCtx) -> Result<Self> {
        // Slot+0: public_key
        let word0 = storage.load(slot)?;
        let public_key = B256::from(word0.to_be_bytes::<32>());

        // Slot+1: validator_address (Address, low 20 bytes)
        let word1 = storage.load(slot + U256::from(1))?;
        let bytes1 = word1.to_be_bytes::<32>();
        let validator_address = Address::from_slice(&bytes1[12..32]);

        // Slot+2: ingress (String)
        let ingress = String::load(storage, slot + U256::from(2), LayoutCtx::FULL)?;

        // Slot+3: egress (String)
        let egress = String::load(storage, slot + U256::from(3), LayoutCtx::FULL)?;

        // Slot+4: fee_recipient (Address, low 20 bytes)
        let word4 = storage.load(slot + U256::from(4))?;
        let bytes4 = word4.to_be_bytes::<32>();
        let fee_recipient = Address::from_slice(&bytes4[12..32]);
        let index = u64::from_be_bytes(bytes4[4..12].try_into().unwrap());

        // Slot+5: three lifecycle fields; the upper eight bytes are padding.
        let word5 = storage.load(slot + U256::from(5))?;
        let bytes5 = word5.to_be_bytes::<32>();
        let active_idx = u64::from_be_bytes(bytes5[24..32].try_into().unwrap());
        let added_at_height = u64::from_be_bytes(bytes5[16..24].try_into().unwrap());
        let deactivated_at_height = u64::from_be_bytes(bytes5[8..16].try_into().unwrap());

        Ok(Self {
            public_key,
            validator_address,
            ingress,
            egress,
            fee_recipient,
            index,
            active_idx,
            added_at_height,
            deactivated_at_height,
        })
    }

    fn store<S: StorageOps>(&self, storage: &mut S, slot: U256, ctx: LayoutCtx) -> Result<()> {
        // Slot+0: public_key
        storage.store(slot, U256::from_be_bytes(self.public_key.0))?;

        // Slot+1: validator_address
        let mut bytes1 = if StorageCtx::default().spec().is_t4() {
            [0u8; 32]
        } else {
            storage.load(slot + U256::from(1))?.to_be_bytes::<32>()
        };
        bytes1[12..32].copy_from_slice(self.validator_address.as_slice());
        storage.store(slot + U256::from(1), U256::from_be_bytes(bytes1))?;

        // Slot+2: ingress
        self.ingress.store(storage, slot + U256::from(2), ctx)?;

        // Slot+3: egress
        self.egress.store(storage, slot + U256::from(3), ctx)?;

        // Slot+4: fee_recipient
        let mut bytes4 = if StorageCtx::default().spec().is_t4() {
            [0u8; 32]
        } else {
            storage.load(slot + U256::from(4))?.to_be_bytes::<32>()
        };
        bytes4[12..32].copy_from_slice(self.fee_recipient.as_slice());
        bytes4[4..12].copy_from_slice(&self.index.to_be_bytes());
        storage.store(slot + U256::from(4), U256::from_be_bytes(bytes4))?;

        let mut bytes5 = if StorageCtx::default().spec().is_t4() {
            [0u8; 32]
        } else {
            storage.load(slot + U256::from(5))?.to_be_bytes::<32>()
        };
        bytes5[24..32].copy_from_slice(&self.active_idx.to_be_bytes());
        bytes5[16..24].copy_from_slice(&self.added_at_height.to_be_bytes());
        bytes5[8..16].copy_from_slice(&self.deactivated_at_height.to_be_bytes());
        storage.store(slot + U256::from(5), U256::from_be_bytes(bytes5))?;

        Ok(())
    }

    fn delete<S: StorageOps>(storage: &mut S, slot: U256, _ctx: LayoutCtx) -> Result<()> {
        // Dynamic deletion must read the original heads to find long-string tails.
        String::delete(storage, slot + U256::from(2), LayoutCtx::FULL)?;
        String::delete(storage, slot + U256::from(3), LayoutCtx::FULL)?;
        for i in [0, 1, 4, 5] {
            storage.store(slot + U256::from(i), U256::ZERO)?;
        }
        Ok(())
    }
}

// ===========================================================================
// ValidatorConfigV2 struct
// ===========================================================================

/// Validator Config V2 precompile.
pub struct ValidatorConfigV2 {
    // Slot 0: config
    config: Slot<Config>,
    // Slot 1: validators (Vec<ValidatorRecord>)
    validators: VecHandler<ValidatorRecord>,
    // Slot 2: address_to_index
    address_to_index: Mapping<Address, u64>,
    // Slot 3: pubkey_to_index
    pubkey_to_index: Mapping<B256, u64>,
    // Slot 4: next_network_identity_rotation_epoch
    next_network_identity_rotation_epoch: Slot<u64>,
    // Slot 5: active_ingress_ips
    active_ingress_ips: Mapping<B256, bool>,
    // Slot 6: active_indices
    active_indices: VecHandler<u64>,

    pub address: Address,
    pub storage: StorageCtx,
}

impl ValidatorConfigV2 {
    pub fn new() -> Self {
        let address = VALIDATOR_CONFIG_V2_ADDRESS;
        Self {
            config: Slot::new(U256::from(0), address),
            validators: VecHandler::new(U256::from(1), address),
            address_to_index: Mapping::new(U256::from(2), address),
            pubkey_to_index: Mapping::new(U256::from(3), address),
            next_network_identity_rotation_epoch: Slot::new(U256::from(4), address),
            active_ingress_ips: Mapping::new(U256::from(5), address),
            active_indices: VecHandler::new(U256::from(6), address),
            address,
            storage: StorageCtx::default(),
        }
    }

    fn __initialize(&mut self) -> Result<()> {
        let bytecode = revm::state::Bytecode::new_legacy(Bytes::from_static(&[0xef]));
        self.storage.set_code(self.address, bytecode)?;
        Ok(())
    }

    #[allow(dead_code)]
    fn emit_event(&mut self, event: impl alloy::primitives::IntoLogData) -> Result<()> {
        self.storage
            .emit_event(self.address, event.into_log_data())
    }

    /// Initializes the validator config V2 precompile.
    pub fn initialize(&mut self, owner: Address) -> Result<()> {
        self.__initialize()?;
        let config = Config::new(owner, true, self.storage.block_number());
        self.config.write(config)
    }

    // =========================================================================
    // View methods
    // =========================================================================

    /// Returns the current owner (reads only slot+0, not entire Config).
    /// Writer: `self.config.owner.read()` — single slot read.
    pub fn owner(&self) -> Result<Address> {
        use super::storage_types::Slot;
        let owner_slot: Slot<Address> = Slot::new(U256::from(0), self.address);
        owner_slot.read()
    }

    /// Returns the block height at which the contract was initialized.
    /// Reads Config slot 0, byte offset 21.
    pub fn get_initialized_at_height(&self) -> Result<u64> {
        let config: Config = self.config.read()?;
        Ok(config.init_at_height)
    }

    /// Returns whether V2 has been initialized.
    /// Reads Config slot 0, byte offset 20.
    pub fn is_initialized(&self) -> Result<bool> {
        let config: Config = self.config.read()?;
        Ok(config.is_init)
    }

    /// Returns the total number of validators ever added.
    pub fn validator_count(&self) -> Result<u64> {
        Ok(self.validators.len()? as u64)
    }

    /// Access one lifecycle field without reading or rewriting the full record.
    fn lifecycle_field(&self, index: u64, offset: usize) -> Slot<u64> {
        Slot::new_with_ctx(
            self.validators[index as usize].slot() + U256::from(5),
            LayoutCtx::packed(offset),
            self.address,
        )
    }

    fn get_active_validator(&self, idx: u64) -> Result<ValidatorRecord> {
        if idx >= self.validators.len()? as u64 {
            return Err(err_validator_not_found());
        }
        let v = self.validators[idx as usize].read()?;
        if v.deactivated_at_height != 0 {
            return Err(err_validator_already_deactivated());
        }
        Ok(v)
    }

    fn read_validator_at(&self, index: u64) -> Result<IValidatorConfigV2::Validator> {
        let v = self.validators[index as usize].read()?;
        Ok(IValidatorConfigV2::Validator {
            publicKey: v.public_key,
            validatorAddress: v.validator_address,
            ingress: v.ingress,
            egress: v.egress,
            feeRecipient: v.fee_recipient,
            index: v.index,
            addedAtHeight: v.added_at_height,
            deactivatedAtHeight: v.deactivated_at_height,
        })
    }

    /// Returns the validator at the given global index.
    pub fn validator_by_index(&self, index: u64) -> Result<IValidatorConfigV2::Validator> {
        if index >= self.validator_count()? {
            return Err(err_validator_not_found());
        }
        self.read_validator_at(index)
    }

    /// Looks up a validator by its address.
    pub fn validator_by_address(&self, addr: Address) -> Result<IValidatorConfigV2::Validator> {
        let idx1 = self.address_to_index[addr].read()?;
        if idx1 == 0 {
            return Err(err_validator_not_found());
        }
        self.read_validator_at(idx1 - 1)
    }

    /// Looks up a validator by its Ed25519 public key.
    pub fn validator_by_public_key(&self, pubkey: B256) -> Result<IValidatorConfigV2::Validator> {
        let idx1 = self.pubkey_to_index[pubkey].read()?;
        if idx1 == 0 {
            return Err(err_validator_not_found());
        }
        self.read_validator_at(idx1 - 1)
    }

    /// Returns all validators ever added.
    pub fn get_validators(&self) -> Result<Vec<IValidatorConfigV2::Validator>> {
        let count = self.validator_count()?;
        let mut out = Vec::new();
        for i in 0..count {
            out.push(self.read_validator_at(i)?);
        }
        Ok(out)
    }

    /// Returns only active validators.
    pub fn get_active_validators(&self) -> Result<Vec<IValidatorConfigV2::Validator>> {
        let count = self.active_indices.len()?;
        let mut out = Vec::new();
        for i in 0..count {
            let global_idx1 = self.active_indices[i].read()?;
            out.push(self.read_validator_at(global_idx1 - 1)?);
        }
        Ok(out)
    }

    /// Returns the next network identity rotation epoch.
    pub fn get_next_network_identity_rotation_epoch(&self) -> Result<u64> {
        self.next_network_identity_rotation_epoch.read()
    }

    // =========================================================================
    // Internal helpers
    // =========================================================================

    fn validate_endpoints(ingress: &str, egress: &str, t14: bool) -> Result<()> {
        validate_endpoint(ingress, true, t14)?;
        validate_endpoint(egress, false, t14)
    }

    /// Computes the keccak256 hash of the ingress IP:port for uniqueness checking.
    fn ingress_key(ingress: &str) -> Result<B256> {
        let addr = ingress.parse::<std::net::SocketAddr>().map_err(|e| {
            let err = super::validator_config::IpWithPortParseError::Parse(e);
            err_not_ip_port(ingress.to_string(), err.to_string())
        })?;

        let mut data = Vec::new();
        match addr {
            std::net::SocketAddr::V4(v4) => {
                data.extend_from_slice(&v4.ip().octets());
                data.extend_from_slice(&v4.port().to_be_bytes());
            }
            std::net::SocketAddr::V6(v6) => {
                data.extend_from_slice(&v6.ip().octets());
                data.extend_from_slice(&v6.scope_id().to_be_bytes());
                data.extend_from_slice(&v6.port().to_be_bytes());
            }
        }
        Ok(keccak256(&data))
    }

    fn require_unique_ingress(&self, ingress: &str) -> Result<B256> {
        let ingress_hash = Self::ingress_key(ingress)?;
        if self.active_ingress_ips[ingress_hash].read()? {
            return Err(err_ingress_already_exists(ingress.to_string()));
        }
        Ok(ingress_hash)
    }

    fn update_ingress_ip_tracking(&mut self, old_ingress: &str, new_ingress: &str) -> Result<()> {
        let old_hash = Self::ingress_key(old_ingress)?;
        let new_hash = Self::ingress_key(new_ingress)?;

        if old_hash != new_hash {
            if self.active_ingress_ips[new_hash].read()? {
                return Err(err_ingress_already_exists(new_ingress.to_string()));
            }
            self.active_ingress_ips[old_hash].delete()?;
            self.active_ingress_ips[new_hash].write(true)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn append_validator(
        &mut self,
        addr: Address,
        pubkey: B256,
        ingress: String,
        egress: String,
        fee_recipient: Address,
        added_at_height: u64,
        deactivated_at_height: u64,
    ) -> Result<u64> {
        let count = self.validator_count()?;
        let mut active_idx = 0u64;

        if deactivated_at_height == 0 {
            self.active_indices.push(count + 1)?; // 1-indexed
            active_idx = self.active_indices.len()? as u64; // 1-indexed
        }

        let v = ValidatorRecord {
            public_key: pubkey,
            validator_address: addr,
            ingress,
            egress,
            fee_recipient,
            index: count,
            active_idx,
            added_at_height,
            deactivated_at_height,
        };

        self.validators.push(v)?;
        self.pubkey_to_index[pubkey].write(count + 1)?;
        self.address_to_index[addr].write(count + 1)?;

        Ok(count)
    }

    fn require_new_address(&self, addr: Address) -> Result<()> {
        if addr.is_zero() {
            return Err(err_invalid_validator_address());
        }
        let idx1 = self.address_to_index[addr].read()?;
        if idx1 != 0 && self.lifecycle_field(idx1 - 1, 16).read()? == 0 {
            return Err(err_address_already_has_validator());
        }
        Ok(())
    }

    fn require_new_pubkey(&self, pubkey: B256) -> Result<()> {
        if pubkey.is_zero() {
            return Err(err_invalid_public_key());
        }
        if self.pubkey_to_index[pubkey].read()? != 0 {
            return Err(err_public_key_already_exists());
        }
        Ok(())
    }

    /// Verifies a validator Ed25519 signature for add or rotate operations.
    ///
    /// Constructs the message as:
    /// `keccak256(chainId || contractAddr || validatorAddr || len(ingress) || ingress || len(egress) || egress [|| feeRecipient])`
    ///
    /// Then verifies the Ed25519 signature over `union_unique(namespace, message)` using
    /// `ed25519-consensus`, matching Tempo's `commonware-cryptography` behavior.
    fn verify_validator_signature(
        &self,
        pubkey: &B256,
        signature: &[u8],
        validator_address: Address,
        ingress: &str,
        egress: &str,
        is_add: bool,
        fee_recipient: Option<Address>,
    ) -> Result<()> {
        // Decode Ed25519 signature (64 bytes)
        let sig = Ed25519Signature::try_from(signature)
            .map_err(|_| err_invalid_signature_format())?;

        // Build the message hash (same as Tempo's Keccak256 hasher)
        use alloy::primitives::Keccak256;
        let mut hasher = Keccak256::new();
        hasher.update(self.storage.chain_id().to_be_bytes());
        hasher.update(VALIDATOR_CONFIG_V2_ADDRESS.as_slice());
        hasher.update(validator_address.as_slice());
        hasher.update([
            u8::try_from(ingress.len()).expect("validator ingress length must fit in uint8"),
        ]);
        hasher.update(ingress.as_bytes());
        hasher.update([
            u8::try_from(egress.len()).expect("validator egress length must fit in uint8"),
        ]);
        hasher.update(egress.as_bytes());

        let namespace = if is_add {
            if let Some(fee_recipient) = fee_recipient {
                hasher.update(fee_recipient.as_slice());
            }
            VALIDATOR_NS_ADD
        } else {
            VALIDATOR_NS_ROTATE
        };
        let message = hasher.finalize();

        // Decode public key and verify
        let vk = Ed25519VerificationKey::try_from(pubkey.as_slice())
            .map_err(|_| err_invalid_public_key())?;

        let payload = union_unique(namespace, message.as_slice());
        vk.verify(&sig, &payload)
            .map_err(|_| err_invalid_signature())?;

        Ok(())
    }

    // =========================================================================
    // Mutating methods
    // =========================================================================

    /// Adds a new validator.
    pub fn add_validator(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::addValidatorCall,
    ) -> Result<u64> {
        self.config.read()?.require_init()?.require_owner(sender)?;
        self.require_new_pubkey(call.publicKey)?;
        self.require_new_address(call.validatorAddress)?;
        Self::validate_endpoints(&call.ingress, &call.egress, self.storage.spec().is_t14())?;
        let ingress_hash = self.require_unique_ingress(&call.ingress)?;

        self.verify_validator_signature(
            &call.publicKey,
            &call.signature,
            call.validatorAddress,
            &call.ingress,
            &call.egress,
            true,
            Some(call.feeRecipient),
        )?;

        let block_height = self.storage.block_number();
        self.active_ingress_ips[ingress_hash].write(true)?;

        let index = self.append_validator(
            call.validatorAddress,
            call.publicKey,
            call.ingress.clone(),
            call.egress.clone(),
            call.feeRecipient,
            block_height,
            0,
        )?;

        self.emit_event(IValidatorConfigV2::ValidatorAdded {
            index,
            validatorAddress: call.validatorAddress,
            publicKey: call.publicKey,
            ingress: call.ingress,
            egress: call.egress,
            feeRecipient: call.feeRecipient,
        })?;

        Ok(index)
    }

    /// Deactivates a validator by setting its deactivatedAtHeight.
    pub fn deactivate_validator(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::deactivateValidatorCall,
    ) -> Result<()> {
        let v = self.get_active_validator(call.idx)?;
        self.config
            .read()?
            .require_owner_or_validator(sender, v.validator_address)?;

        self.active_ingress_ips[Self::ingress_key(&v.ingress)?].delete()?;

        let block_height = self.storage.block_number();

        self.lifecycle_field(call.idx, 16).write(block_height)?;

        // Swap-and-pop for active_indices
        let active_index = (v.active_idx - 1) as usize;
        let last_pos = self.active_indices.len()? - 1;

        if active_index != last_pos {
            let moved_val = self.active_indices[last_pos].read()?;
            self.active_indices[active_index].write(moved_val)?;
            // Update the moved validator's active_idx backpointer
            self.lifecycle_field(moved_val - 1, 0)
                .write((active_index + 1) as u64)?;
        }
        self.active_indices.pop()?;
        self.lifecycle_field(call.idx, 0).write(0)?;

        self.emit_event(IValidatorConfigV2::ValidatorDeactivated {
            index: call.idx,
            validatorAddress: v.validator_address,
        })
    }

    /// Rotates a validator to a new identity.
    pub fn rotate_validator(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::rotateValidatorCall,
    ) -> Result<()> {
        let v = self.get_active_validator(call.idx)?;
        self.config
            .read()?
            .require_init()?
            .require_owner_or_validator(sender, v.validator_address)?;
        self.require_new_pubkey(call.publicKey)?;
        Self::validate_endpoints(&call.ingress, &call.egress, self.storage.spec().is_t14())?;
        self.require_unique_ingress(&call.ingress)?;

        self.verify_validator_signature(
            &call.publicKey,
            &call.signature,
            v.validator_address,
            &call.ingress,
            &call.egress,
            false,
            None,
        )?;

        let block_height = self.storage.block_number();
        self.update_ingress_ip_tracking(&v.ingress, &call.ingress)?;

        // Append deactivated snapshot
        let appended_idx = self.validators.len()? as u64;
        let snapshot = ValidatorRecord {
            public_key: v.public_key,
            validator_address: v.validator_address,
            ingress: v.ingress.clone(),
            egress: v.egress.clone(),
            fee_recipient: v.fee_recipient,
            index: appended_idx,
            active_idx: 0,
            added_at_height: v.added_at_height,
            deactivated_at_height: block_height,
        };
        self.validators.push(snapshot)?;

        // Update pubkey_to_index: old pubkey -> appended_idx + 1
        self.pubkey_to_index[v.public_key].write(appended_idx + 1)?;

        // Modify in-place at the original index
        let mut updated = self.validators[call.idx as usize].read()?;
        updated.public_key = call.publicKey;
        updated.ingress = call.ingress.clone();
        updated.egress = call.egress.clone();
        updated.added_at_height = block_height;
        self.validators[call.idx as usize].write(updated)?;

        // Set pubkey_to_index for new pubkey
        self.pubkey_to_index[call.publicKey].write(call.idx + 1)?;

        self.emit_event(IValidatorConfigV2::ValidatorRotated {
            index: call.idx,
            deactivatedIndex: appended_idx,
            validatorAddress: v.validator_address,
            oldPublicKey: v.public_key,
            newPublicKey: call.publicKey,
            ingress: call.ingress,
            egress: call.egress,
            caller: sender,
        })
    }

    /// Sets the fee recipient for a validator.
    pub fn set_fee_recipient(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::setFeeRecipientCall,
    ) -> Result<()> {
        let mut v = self.get_active_validator(call.idx)?;
        self.config
            .read()?
            .require_init()?
            .require_owner_or_validator(sender, v.validator_address)?;

        v.fee_recipient = call.feeRecipient;
        self.validators[call.idx as usize].write(v)?;

        self.emit_event(IValidatorConfigV2::FeeRecipientUpdated {
            index: call.idx,
            feeRecipient: call.feeRecipient,
            caller: sender,
        })
    }

    /// Updates a validator's IP addresses.
    pub fn set_ip_addresses(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::setIpAddressesCall,
    ) -> Result<()> {
        let mut v = self.get_active_validator(call.idx)?;
        self.config
            .read()?
            .require_init()?
            .require_owner_or_validator(sender, v.validator_address)?;

        Self::validate_endpoints(&call.ingress, &call.egress, self.storage.spec().is_t14())?;
        self.update_ingress_ip_tracking(&v.ingress, &call.ingress)?;

        v.ingress = call.ingress.clone();
        v.egress = call.egress.clone();
        self.validators[call.idx as usize].write(v)?;

        self.emit_event(IValidatorConfigV2::IpAddressesUpdated {
            index: call.idx,
            ingress: call.ingress,
            egress: call.egress,
            caller: sender,
        })
    }

    /// Transfers a validator entry to a new address.
    pub fn transfer_validator_ownership(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::transferValidatorOwnershipCall,
    ) -> Result<()> {
        let mut v = self.get_active_validator(call.idx)?;
        self.config
            .read()?
            .require_init()?
            .require_owner_or_validator(sender, v.validator_address)?;
        self.require_new_address(call.newAddress)?;

        let old_address = v.validator_address;
        v.validator_address = call.newAddress;
        self.validators[call.idx as usize].write(v)?;

        self.address_to_index[old_address].delete()?;
        self.address_to_index[call.newAddress].write(call.idx + 1)?;

        self.emit_event(IValidatorConfigV2::ValidatorOwnershipTransferred {
            index: call.idx,
            oldAddress: old_address,
            newAddress: call.newAddress,
            caller: sender,
        })
    }

    /// Transfers contract ownership.
    pub fn transfer_ownership(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::transferOwnershipCall,
    ) -> Result<()> {
        if call.newOwner.is_zero() {
            return Err(err_invalid_owner());
        }
        let mut config = self.config.read()?.require_init()?.require_owner(sender)?;
        let old_owner = config.owner;
        config.owner = call.newOwner;
        self.config.write(config)?;

        self.emit_event(IValidatorConfigV2::OwnershipTransferred {
            oldOwner: old_owner,
            newOwner: call.newOwner,
        })
    }

    /// Sets the network identity rotation epoch.
    pub fn set_network_identity_rotation_epoch(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::setNetworkIdentityRotationEpochCall,
    ) -> Result<()> {
        self.config.read()?.require_init()?.require_owner(sender)?;
        let previous_epoch = self.next_network_identity_rotation_epoch.read()?;
        self.next_network_identity_rotation_epoch.write(call.epoch)?;
        self.emit_event(IValidatorConfigV2::NetworkIdentityRotationEpochSet {
            previousEpoch: previous_epoch,
            nextEpoch: call.epoch,
        })
    }

    // =========================================================================
    // Migration
    // =========================================================================

    fn require_migration_owner(&mut self, caller: Address) -> Result<Config> {
        let mut config = self.config.read()?.require_not_init()?;

        if config.owner.is_zero() {
            let v1 = ValidatorConfig::new();
            config.owner = v1.owner()?;
            let v1_count = v1.validator_count()?;
            if v1_count == 0 {
                return Err(err_empty_v1_validator_set());
            }
            config.v1_validator_count = v1_count as u8;
            self.config.write(Config {
                owner: config.owner,
                is_init: false,
                init_at_height: 0,
                migration_skipped_count: 0,
                v1_validator_count: config.v1_validator_count,
            })?;
        }

        config.require_owner(caller)
    }

    /// Migrates a single validator from V1 to V2.
    pub fn migrate_validator(
        &mut self,
        sender: Address,
        call: IValidatorConfigV2::migrateValidatorCall,
    ) -> Result<()> {
        let config = self.require_migration_owner(sender)?;
        let block_height = self.storage.block_number();

        let v1 = ValidatorConfig::new();
        let v1_count = u64::from(config.v1_validator_count);
        let migrated = self.validator_count()?;
        let skipped = config.migration_skipped_count;

        let total_processed = migrated + u64::from(skipped);
        if total_processed >= v1_count || call.idx != v1_count - total_processed - 1 {
            return Err(err_invalid_migration_index());
        }

        let v1_val = v1.validators(v1.validators_array(call.idx)?)?;

        // Closure-like skip helper
        let skip = |s: &mut Self| -> Result<()> {
            s.emit_event(IValidatorConfigV2::SkippedValidatorMigration {
                index: call.idx,
                validatorAddress: v1_val.validatorAddress,
                publicKey: v1_val.publicKey,
            })?;
            Slot::<u8>::new_with_ctx(U256::ZERO, LayoutCtx::packed(29), s.address)
                .write(skipped.saturating_add(1))
        };

        // Skip if public key is not a valid Ed25519 point
        if Ed25519VerificationKey::try_from(v1_val.publicKey.as_slice()).is_err() {
            return skip(self);
        }

        // Skip if egress decoding fails (convert outboundAddress to bare IP)
        let egress = match v1_val.outboundAddress.parse::<std::net::SocketAddr>() {
            Ok(sa) => sa.ip().to_string(),
            Err(_) => return skip(self),
        };

        // Skip if public key is a duplicate
        if self.pubkey_to_index[v1_val.publicKey].read()? != 0 {
            return skip(self);
        }

        // Skip if address is a duplicate of an active validator
        let addr_idx = self.address_to_index[v1_val.validatorAddress].read()?;
        if addr_idx != 0 && self.lifecycle_field(addr_idx - 1, 16).read()? == 0 {
            return Err(err_address_already_has_validator());
        }

        let now_active = v1_val.active;
        let ingress_hash = Self::ingress_key(&v1_val.inboundAddress)?;

        // Skip if ingress IP is a duplicate for active validators
        if now_active && self.active_ingress_ips[ingress_hash].read()? {
            return skip(self);
        }

        let migrated_idx = self.append_validator(
            v1_val.validatorAddress,
            v1_val.publicKey,
            v1_val.inboundAddress,
            egress,
            Address::ZERO,
            block_height,
            if now_active { 0 } else { block_height },
        )?;

        if now_active {
            self.active_ingress_ips[ingress_hash].write(true)?;
        }

        self.emit_event(IValidatorConfigV2::ValidatorMigrated {
            index: migrated_idx,
            validatorAddress: v1_val.validatorAddress,
            publicKey: v1_val.publicKey,
        })
    }

    /// Finalizes V1 -> V2 migration.
    pub fn initialize_if_migrated(&mut self, sender: Address) -> Result<()> {
        let mut config = self.require_migration_owner(sender)?;

        if config.v1_validator_count == 0
            || self.validator_count()? + u64::from(config.migration_skipped_count)
                < u64::from(config.v1_validator_count)
        {
            return Err(err_migration_not_complete());
        }

        let v1 = ValidatorConfig::new();
        let v1_next_dkg = v1.get_next_full_dkg_ceremony()?;
        self.next_network_identity_rotation_epoch.write(v1_next_dkg)?;

        let height = self.storage.block_number();
        config.init_at_height = height;
        config.is_init = true;
        self.config.write(config)?;

        self.emit_event(IValidatorConfigV2::Initialized { height })
    }
}

impl ContractStorage for ValidatorConfigV2 {
    #[inline]
    fn address(&self) -> Address {
        self.address
    }

    #[inline]
    fn storage(&self) -> &StorageCtx {
        &self.storage
    }

    #[inline]
    fn storage_mut(&mut self) -> &mut StorageCtx {
        &mut self.storage
    }
}

// ===========================================================================
// Dispatch
// ===========================================================================


impl Precompile for ValidatorConfigV2 {
    fn call(&mut self, calldata: &[u8], msg_sender: Address) -> PrecompileResult {
        if self.storage.deduct_gas(input_cost(calldata.len())).is_err() {
            // Reservoir is filled in by `tempo_precompile!` from the call input.
            return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, 0));
        }

        // Pre-T2: behave like an empty contract (call succeeds, no execution).
        // V2 is not initialized until T2 activates. Without this check, leafage
        // dispatches and returns zero-filled ABI responses, while writer returns
        // empty 0x (matching standard EVM behavior for no-code addresses).
        // Ported from writer: crates/precompiles/src/validator_config_v2/dispatch.rs:16-21
        if !self.storage.spec().is_t2() {
            return Ok(PrecompileOutput::new(
                self.storage.gas_used(),
                Default::default(),
                0,
            ));
        }

        dispatch_call(
            calldata,
            IValidatorConfigV2::IValidatorConfigV2Calls::valid_selector,
            |data| {
                crate::tempo::precompile::decode_precompile_call::<
                    IValidatorConfigV2::IValidatorConfigV2Calls,
                >(data, StorageCtx.spec())
            },
            |call| match call {
                // View functions
                IValidatorConfigV2::IValidatorConfigV2Calls::owner(call) => {
                    view(call, |_| self.owner())
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::getActiveValidators(call) => {
                    view(call, |_| self.get_active_validators())
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::getInitializedAtHeight(call) => {
                    view(call, |_| self.get_initialized_at_height())
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::validatorCount(call) => {
                    view(call, |_| self.validator_count())
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::validatorByIndex(call) => {
                    view(call, |c| self.validator_by_index(c.index))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::validatorByAddress(call) => {
                    view(call, |c| self.validator_by_address(c.validatorAddress))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::validatorByPublicKey(call) => {
                    view(call, |c| self.validator_by_public_key(c.publicKey))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::getNextNetworkIdentityRotationEpoch(call) => {
                    view(call, |_| self.get_next_network_identity_rotation_epoch())
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::isInitialized(call) => {
                    view(call, |_| self.is_initialized())
                }

                // Mutate functions
                IValidatorConfigV2::IValidatorConfigV2Calls::addValidator(call) => {
                    mutate(call, msg_sender, |s, c| self.add_validator(s, c))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::deactivateValidator(call) => {
                    mutate_void(call, msg_sender, |s, c| self.deactivate_validator(s, c))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::rotateValidator(call) => {
                    mutate_void(call, msg_sender, |s, c| self.rotate_validator(s, c))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::setFeeRecipient(call) => {
                    mutate_void(call, msg_sender, |s, c| self.set_fee_recipient(s, c))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::setIpAddresses(call) => {
                    mutate_void(call, msg_sender, |s, c| self.set_ip_addresses(s, c))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::transferValidatorOwnership(call) => {
                    mutate_void(call, msg_sender, |s, c| {
                        self.transfer_validator_ownership(s, c)
                    })
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::transferOwnership(call) => {
                    mutate_void(call, msg_sender, |s, c| self.transfer_ownership(s, c))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::setNetworkIdentityRotationEpoch(call) => {
                    mutate_void(call, msg_sender, |s, c| {
                        self.set_network_identity_rotation_epoch(s, c)
                    })
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::migrateValidator(call) => {
                    mutate_void(call, msg_sender, |s, c| self.migrate_validator(s, c))
                }
                IValidatorConfigV2::IValidatorConfigV2Calls::initializeIfMigrated(call) => {
                    mutate_void(call, msg_sender, |s, _| self.initialize_if_migrated(s))
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempo::hardfork::TempoHardfork;
    use crate::tempo::precompile::storage::{AccessLogProvider, PrecompileStorageProvider};

    #[test]
    fn invalid_endpoint_backtraces_use_writer_messages() {
        let revert_data = |result: Result<()>| match result {
            Err(TempoPrecompileError::Revert(data)) => data,
            other => panic!("unexpected result {other:?}"),
        };

        let ingress = revert_data(ValidatorConfigV2::validate_endpoints("bad", "1.2.3.4", false));
        assert_eq!(
            IValidatorConfigV2::NotIpPort::abi_decode(&ingress)
                .unwrap()
                .backtrace,
            "input was not of the form `<ip>:<port>`"
        );
        let egress = revert_data(ValidatorConfigV2::validate_endpoints("1.2.3.4:1", "bad", false));
        assert_eq!(
            IValidatorConfigV2::NotIp::abi_decode(&egress)
                .unwrap()
                .backtrace,
            "input was not a valid IP address"
        );
    }

    #[test]
    fn t14_endpoint_validation_preserves_error_order_and_legacy_addresses() {
        for (ingress, egress, invalid) in [
            ("[::ffff:127.0.0.1]:8000", "::1", "[::ffff:127.0.0.1]:8000"),
            ("127.0.0.1:8000", "::ffff:127.0.0.1", "::ffff:127.0.0.1"),
        ] {
            ValidatorConfigV2::validate_endpoints(ingress, egress, false).unwrap();
            let Err(TempoPrecompileError::Revert(data)) =
                ValidatorConfigV2::validate_endpoints(ingress, egress, true)
            else { panic!("expected InvalidIp") };
            assert_eq!(IValidatorConfigV2::InvalidIp::abi_decode(&data).unwrap().input, invalid);
        }
        let long = "x".repeat(256);
        let Err(TempoPrecompileError::Revert(data)) =
            ValidatorConfigV2::validate_endpoints(&long, "invalid", true)
        else { panic!("expected ingress length error") };
        assert_eq!(IValidatorConfigV2::InvalidIp::abi_decode(&data).unwrap().reason,
                   "IP address exceeds 255 bytes");
        ValidatorConfigV2::validate_endpoints("[::1]:8000", "127.0.0.1", true).unwrap();
    }

    #[test]
    fn validator_lists_with_huge_stored_length_run_out_of_gas() {
        // Slot 1: validators length; slot 6: active_indices length.
        for len_slot in [1u64, 6] {
            let mut provider = AccessLogProvider::new(TempoHardfork::T2);
            provider
                .inner
                .sstore(
                    VALIDATOR_CONFIG_V2_ADDRESS,
                    U256::from(len_slot),
                    U256::from(u32::MAX),
                )
                .unwrap();
            // Enough for the cold length read only: the first element read runs out of
            // gas, so active_indices never evaluates `idx1 - 1` on an empty entry.
            provider.inner.set_gas_limit(3_000);

            let result = StorageCtx::enter(&mut provider, || {
                let config = ValidatorConfigV2::new();
                if len_slot == 1 {
                    config.get_validators()
                } else {
                    config.get_active_validators()
                }
            });

            assert_eq!(result.unwrap_err(), TempoPrecompileError::OutOfGas);
        }
    }
}
