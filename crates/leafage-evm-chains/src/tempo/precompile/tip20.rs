//! TIP-20 token precompile -- Tempo's native fungible token standard.
//!
//! Each TIP-20 token lives at a deterministic address with the `0x20C0` prefix.
//! Provides ERC-20-like functionality (balances, allowances, transfers) with
//! additional features: role-based access control, pausability, supply caps,
//! transfer policies (TIP-403), and opt-in staking rewards.
//!
//! Ported from `tempo/crates/precompiles/src/tip20/`.
//!
//! ## Storage layout
//!
//! The `#[contract]` macro in the original Tempo codebase assigns storage slots
//! sequentially with packing for small types. The layout is reproduced here
//! manually to match the on-chain storage exactly.
//!
//! | Slot | Field                    | Type                                    |
//! |------|--------------------------|-----------------------------------------|
//! |  0   | roles                    | Mapping<Address, Mapping<B256, bool>>   |
//! |  1   | role_admins              | Mapping<B256, B256>                     |
//! |  2   | name                     | String                                  |
//! |  3   | symbol                   | String                                  |
//! |  4   | currency                 | String                                  |
//! |  5   | logo_uri                 | String (T5+, zero/empty before T5)       |
//! |  6   | quote_token              | Address                                 |
//! |  7   | next_quote_token         | Address (offset 0)                      |
//! |  7   | transfer_policy_id       | u64 (offset 20, packed)                 |
//! |  8   | total_supply             | U256                                    |
//! |  9   | balances                 | Mapping<Address, U256>                  |
//! | 10   | allowances               | Mapping<Address, Mapping<Address, U256>>|
//! | 11   | permit_nonces            | Mapping<Address, U256>                  |
//! | 12   | paused                   | bool                                    |
//! | 13   | supply_cap               | U256                                    |
//! | 14   | _salts                   | Mapping<B256, bool>                     |
//! | 15   | global_reward_per_token  | U256                                    |
//! | 16   | opted_in_supply          | u128                                    |
//! | 17   | user_reward_info         | Mapping<Address, UserRewardInfo>        |

use alloy::primitives::{Address, B256, Bytes, U256, keccak256};
use alloy::sol_types::{SolCall, SolError, SolInterface, SolValue};
use revm::precompile::{PrecompileHalt, PrecompileOutput, PrecompileResult};
use std::sync::LazyLock;

use super::error::{Result, TempoPrecompileError};
use super::receive_policy_guard::{
    IReceivePolicyGuard, ReceivePolicyGuard, RecoveryMode, address_reserved,
};
use super::storage::{ContractStorage, StorageCtx, StorageOps};
use super::storage_types::{
    BytesLikeHandler, FromWord, Handler, Layout, LayoutCtx, Mapping, Slot, Storable, StorableType,
};
use super::{
    Precompile, RECEIVE_POLICY_GUARD_ADDRESS, STABLECOIN_DEX_ADDRESS, TIP_FEE_MANAGER_ADDRESS,
    TIP20_CHANNEL_RESERVE_ADDRESS, decode_precompile_call, dispatch_call, input_cost, metadata,
    mutate, mutate_void, unknown_selector, view,
};
use crate::tempo::address::TempoAddressExt;

// ===========================================================================
// Constants
// ===========================================================================

/// u128::MAX as U256
pub const U128_MAX: U256 = U256::from_limbs([u64::MAX, u64::MAX, 0, 0]);

/// Decimal precision for TIP-20 tokens
const TIP20_DECIMALS: u8 = 6;

/// TIP20 token address prefix (12 bytes)
const TIP20_TOKEN_PREFIX: [u8; 12] = [
    0x20, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Precision multiplier for reward-per-token accumulator (1e18).
pub const ACC_PRECISION: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);

/// The default admin role (zero hash). Holders can grant/revoke any role.
pub const DEFAULT_ADMIN_ROLE: B256 = B256::ZERO;

/// A self-administered role that cannot be granted by any admin.
pub const UNGRANTABLE_ROLE: B256 = B256::new([0xff; 32]);

/// Role hash for pausing token transfers.
pub static PAUSE_ROLE: LazyLock<B256> = LazyLock::new(|| keccak256(b"PAUSE_ROLE"));
/// Role hash for unpausing token transfers.
pub static UNPAUSE_ROLE: LazyLock<B256> = LazyLock::new(|| keccak256(b"UNPAUSE_ROLE"));
/// Role hash for minting new tokens.
pub static ISSUER_ROLE: LazyLock<B256> = LazyLock::new(|| keccak256(b"ISSUER_ROLE"));
/// Role hash that prevents an account from burning tokens.
pub static BURN_BLOCKED_ROLE: LazyLock<B256> = LazyLock::new(|| keccak256(b"BURN_BLOCKED_ROLE"));
/// Role hash for burning from any unprotected account (TIP-1006, T12+).
pub static BURN_AT_ROLE: LazyLock<B256> = LazyLock::new(|| keccak256(b"BURN_AT_ROLE"));

/// Returns true if the address has the TIP20 prefix.
pub fn is_tip20_prefix(token: Address) -> bool {
    token.as_slice().starts_with(&TIP20_TOKEN_PREFIX)
}

/// Resolved transfer recipient for TIP-1022 virtual-address support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Recipient {
    /// Effective account whose balance is credited.
    pub(crate) target: Address,
    /// Original virtual address, when `target` is its registered master.
    pub(crate) virtual_addr: Option<Address>,
}

impl Recipient {
    pub(crate) fn direct(target: Address) -> Self {
        Self {
            target,
            virtual_addr: None,
        }
    }

    pub(crate) fn resolve(address: Address) -> Result<Self> {
        let target = super::address_registry::AddressRegistry::new().resolve_recipient(address)?;
        Ok(if target == address {
            Self::direct(address)
        } else {
            Self {
                target,
                virtual_addr: Some(address),
            }
        })
    }

    fn validate(self) -> Result<()> {
        if self.target.is_zero() || is_tip20_prefix(self.target) {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidRecipient {}.abi_encode().into(),
            ));
        }
        Ok(())
    }

    fn event_address(self) -> Address {
        self.virtual_addr.unwrap_or(self.target)
    }
}

// ===========================================================================
// Solidity ABI types
// ===========================================================================

pub use tempo_contracts::precompiles::{ITIP20, IRolesAuth};

// ===========================================================================
// UserRewardInfo Storable type
// ===========================================================================

/// Per-user reward tracking state for the opt-in staking rewards system.
///
/// Storage layout (3 slots total):
///   - slot+0: reward_recipient (Address, 20 bytes at offset 0)
///   - slot+1: reward_per_token (U256, 32 bytes)
///   - slot+2: reward_balance (U256, 32 bytes)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRewardInfo {
    pub reward_recipient: Address,
    pub reward_per_token: U256,
    pub reward_balance: U256,
}

impl Default for UserRewardInfo {
    fn default() -> Self {
        Self {
            reward_recipient: Address::ZERO,
            reward_per_token: U256::ZERO,
            reward_balance: U256::ZERO,
        }
    }
}

impl StorableType for UserRewardInfo {
    const LAYOUT: Layout = Layout::Slots(3);
    type Handler = Slot<Self>;

    fn handle(slot: U256, _ctx: LayoutCtx, address: Address) -> Self::Handler {
        Slot::new(slot, address)
    }
}

impl Storable for UserRewardInfo {
    fn load<S: StorageOps>(storage: &S, slot: U256, _ctx: LayoutCtx) -> Result<Self> {
        let word0 = storage.load(slot)?;
        let word1 = storage.load(slot + U256::from(1))?;
        let word2 = storage.load(slot + U256::from(2))?;

        Ok(Self {
            reward_recipient: <Address as FromWord>::from_word(word0)?,
            reward_per_token: word1,
            reward_balance: word2,
        })
    }

    fn store<S: StorageOps>(&self, storage: &mut S, slot: U256, _ctx: LayoutCtx) -> Result<()> {
        let current = if StorageCtx::default().spec().is_t4() {
            U256::ZERO
        } else {
            storage.load(slot)?
        };
        let recipient = super::storage_types::packing::insert_into_word(
            current,
            &self.reward_recipient,
            0,
            20,
        )?;
        storage.store(slot, recipient)?;
        storage.store(slot + U256::from(1), self.reward_per_token)?;
        storage.store(slot + U256::from(2), self.reward_balance)?;
        Ok(())
    }
}

impl From<UserRewardInfo> for ITIP20::UserRewardInfo {
    fn from(value: UserRewardInfo) -> Self {
        Self {
            rewardRecipient: value.reward_recipient,
            rewardPerToken: value.reward_per_token,
            rewardBalance: value.reward_balance,
        }
    }
}

// ===========================================================================
// TIP20Token struct (manual macro expansion)
// ===========================================================================

/// TIP-20 token contract -- the native token standard on Tempo.
///
/// Each token lives at a deterministic address with the `0x20C0` prefix.
/// The storage fields are manually laid out to match the Tempo `#[contract]` macro
/// expansion exactly.
pub struct TIP20Token {
    // Slot 0: roles
    pub roles: Mapping<Address, Mapping<B256, bool>>,
    // Slot 1: role_admins
    pub role_admins: Mapping<B256, B256>,
    // Slot 2: name
    pub name: BytesLikeHandler<String>,
    // Slot 3: symbol
    pub symbol: BytesLikeHandler<String>,
    // Slot 4: currency
    pub currency: BytesLikeHandler<String>,
    // Slot 5: logo_uri (TIP-1026; previously unused and therefore zero before T5)
    pub logo_uri: BytesLikeHandler<String>,
    // Slot 6: quote_token
    pub quote_token: Slot<Address>,
    // Slot 7 offset 0: next_quote_token
    pub next_quote_token: Slot<Address>,
    // Slot 7 offset 20: transfer_policy_id (packed with next_quote_token)
    pub transfer_policy_id: Slot<u64>,
    // Slot 8: total_supply
    pub total_supply: Slot<U256>,
    // Slot 9: balances
    pub balances: Mapping<Address, U256>,
    // Slot 10: allowances
    pub allowances: Mapping<Address, Mapping<Address, U256>>,
    // Slot 11: permit_nonces
    pub permit_nonces: Mapping<Address, U256>,
    // Slot 12: paused
    pub paused: Slot<bool>,
    // Slot 13: supply_cap
    pub supply_cap: Slot<U256>,
    // Slot 14: _salts (unused, kept for layout compatibility)
    _salts: Mapping<B256, bool>,
    // Slot 15: global_reward_per_token
    pub global_reward_per_token: Slot<U256>,
    // Slot 16: opted_in_supply
    pub opted_in_supply: Slot<u128>,
    // Slot 17: user_reward_info
    pub user_reward_info: Mapping<Address, UserRewardInfo>,

    pub address: Address,
    pub storage: StorageCtx,
}

impl TIP20Token {
    /// Creates a TIP20Token instance at the given address.
    ///
    /// Does not validate the address prefix -- use [`from_address`] for validated construction.
    fn __new(address: Address) -> Self {
        Self {
            roles: Mapping::new(U256::from(0), address),
            role_admins: Mapping::new(U256::from(1), address),
            name: BytesLikeHandler::new(U256::from(2), address),
            symbol: BytesLikeHandler::new(U256::from(3), address),
            currency: BytesLikeHandler::new(U256::from(4), address),
            logo_uri: BytesLikeHandler::new(U256::from(5), address),
            quote_token: Slot::new(U256::from(6), address),
            next_quote_token: Slot::new_with_ctx(U256::from(7), LayoutCtx::packed(0), address),
            transfer_policy_id: Slot::new_with_ctx(U256::from(7), LayoutCtx::packed(20), address),
            total_supply: Slot::new(U256::from(8), address),
            balances: Mapping::new(U256::from(9), address),
            allowances: Mapping::new(U256::from(10), address),
            permit_nonces: Mapping::new(U256::from(11), address),
            paused: Slot::new(U256::from(12), address),
            supply_cap: Slot::new(U256::from(13), address),
            _salts: Mapping::new(U256::from(14), address),
            global_reward_per_token: Slot::new(U256::from(15), address),
            opted_in_supply: Slot::new(U256::from(16), address),
            user_reward_info: Mapping::new(U256::from(17), address),
            address,
            storage: StorageCtx::default(),
        }
    }

    fn __initialize(&mut self) -> Result<()> {
        let bytecode = revm::state::Bytecode::new_legacy(Bytes::from_static(&[0xef]));
        self.storage.set_code(self.address, bytecode)?;
        Ok(())
    }

    fn emit_event(&mut self, event: impl alloy::primitives::IntoLogData) -> Result<()> {
        self.storage.emit_event(self.address, event.into_log_data())
    }
}

impl ContractStorage for TIP20Token {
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
// Construction
// ===========================================================================

impl TIP20Token {
    /// Creates a `TIP20Token` handle from a raw address.
    ///
    /// Returns an error if the address does not carry the `0x20C0` TIP-20 prefix.
    pub fn from_address(address: Address) -> Result<Self> {
        if !is_tip20_prefix(address) {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidToken {}.abi_encode().into(),
            ));
        }
        Ok(Self::__new(address))
    }

    /// Creates a TIP20Token without validating the prefix.
    #[inline]
    pub fn from_address_unchecked(address: Address) -> Self {
        debug_assert!(is_tip20_prefix(address), "address must have TIP20 prefix");
        Self::__new(address)
    }
}

// ===========================================================================
// Metadata & view methods
// ===========================================================================

impl TIP20Token {
    /// Returns the token name.
    pub fn name(&self) -> Result<String> {
        self.name.read()
    }

    /// Returns the token symbol.
    pub fn symbol(&self) -> Result<String> {
        self.symbol.read()
    }

    /// Returns the token decimals (always 6 for TIP-20).
    pub fn decimals(&self) -> Result<u8> {
        Ok(TIP20_DECIMALS)
    }

    /// Returns the token's currency denomination (e.g. `"USD"`).
    pub fn currency(&self) -> Result<String> {
        self.currency.read()
    }

    /// Returns the TIP-1026 logo URI. Pre-T5 tokens read the previously-unused
    /// zero slot as an empty Solidity string.
    pub fn logo_uri(&self) -> Result<String> {
        self.logo_uri.read()
    }

    /// Returns the current total supply.
    pub fn total_supply(&self) -> Result<U256> {
        self.total_supply.read()
    }

    /// Returns the active quote token address used for pricing.
    pub fn quote_token(&self) -> Result<Address> {
        self.quote_token.read()
    }

    /// Returns the pending next quote token address (set but not yet finalized).
    pub fn next_quote_token(&self) -> Result<Address> {
        self.next_quote_token.read()
    }

    /// Returns the maximum mintable supply.
    pub fn supply_cap(&self) -> Result<U256> {
        self.supply_cap.read()
    }

    /// Returns whether the token is currently paused.
    pub fn paused(&self) -> Result<bool> {
        self.paused.read()
    }

    /// Returns the TIP-403 transfer policy ID governing this token's transfers.
    pub fn transfer_policy_id(&self) -> Result<u64> {
        if self.storage.spec().is_t9() {
            if let Some(policy_id) = super::tip403_registry::TIP403Registry::new()
                .registered_token_transfer_policy_id(self.address)?
            {
                return Ok(policy_id);
            }
        }
        self.legacy_transfer_policy_id()
    }

    pub(crate) fn legacy_transfer_policy_id(&self) -> Result<u64> {
        self.transfer_policy_id.read()
    }

    pub(crate) fn delete_legacy_transfer_policy_id(&mut self) -> Result<()> {
        self.transfer_policy_id.delete()
    }

    /// Returns the PAUSE_ROLE constant.
    pub fn pause_role() -> B256 {
        *PAUSE_ROLE
    }

    /// Returns the UNPAUSE_ROLE constant.
    pub fn unpause_role() -> B256 {
        *UNPAUSE_ROLE
    }

    /// Returns the ISSUER_ROLE constant.
    pub fn issuer_role() -> B256 {
        *ISSUER_ROLE
    }

    /// Returns the BURN_BLOCKED_ROLE constant.
    pub fn burn_blocked_role() -> B256 {
        *BURN_BLOCKED_ROLE
    }

    /// Returns the BURN_AT_ROLE constant (TIP-1006).
    pub fn burn_at_role() -> B256 {
        *BURN_AT_ROLE
    }

    /// Returns the token balance of `account`.
    pub fn balance_of(&self, call: ITIP20::balanceOfCall) -> Result<U256> {
        self.balances[call.account].read()
    }

    /// Returns the remaining allowance that `spender` can transfer on behalf of `owner`.
    pub fn allowance(&self, call: ITIP20::allowanceCall) -> Result<U256> {
        self.allowances[call.owner][call.spender].read()
    }

    /// Returns the current nonce for an address (EIP-2612).
    pub fn nonces(&self, call: ITIP20::noncesCall) -> Result<U256> {
        self.permit_nonces[call.owner].read()
    }

    /// Returns the EIP-712 domain separator.
    pub fn domain_separator(&self) -> Result<B256> {
        static EIP712_DOMAIN_TYPEHASH: LazyLock<B256> = LazyLock::new(|| {
            keccak256(
                b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
            )
        });
        static VERSION_HASH: LazyLock<B256> = LazyLock::new(|| keccak256(b"1"));

        let name = self.name()?;
        let name_hash = self.storage.keccak256(name.as_bytes())?;
        let chain_id = U256::from(self.storage.chain_id());

        let encoded = (
            *EIP712_DOMAIN_TYPEHASH,
            name_hash,
            *VERSION_HASH,
            chain_id,
            self.address,
        )
            .abi_encode();

        self.storage.keccak256(&encoded)
    }
}

// ===========================================================================
// Internal balance/allowance helpers
// ===========================================================================

impl TIP20Token {
    fn get_balance(&self, account: Address) -> Result<U256> {
        self.balances[account].read()
    }

    fn set_balance(&mut self, account: Address, amount: U256) -> Result<()> {
        self.balances[account].write(amount)
    }

    fn get_allowance(&self, owner: Address, spender: Address) -> Result<U256> {
        self.allowances[owner][spender].read()
    }

    fn set_allowance(&mut self, owner: Address, spender: Address, amount: U256) -> Result<()> {
        self.allowances[owner][spender].write(amount)
    }

    fn set_total_supply(&mut self, amount: U256) -> Result<()> {
        self.total_supply.write(amount)
    }

    pub(crate) fn check_not_paused(&self) -> Result<()> {
        if self.paused()? {
            return Err(TempoPrecompileError::Revert(
                ITIP20::ContractPaused {}.abi_encode().into(),
            ));
        }
        Ok(())
    }
}

// ===========================================================================
// TIP-403 compliance
// ===========================================================================

impl TIP20Token {
    /// Check whether a transfer is authorized by the token's TIP-403 policy.
    ///
    /// Reads the token's `transfer_policy_id`, then checks sender and recipient
    /// authorization against TIP403Registry.
    pub fn is_transfer_authorized(&self, from: Address, to: Address) -> Result<bool> {
        let policy_id = self.transfer_policy_id()?;
        let registry = super::tip403_registry::TIP403Registry::new();

        // T2+ short-circuit: skip recipient check if sender fails.
        // Pre-T2: always evaluate both sender and recipient (matching writer).
        let sender_auth = registry.is_authorized_as(
            policy_id,
            from,
            super::tip403_registry::AuthRole::sender(),
        )?;
        if self.storage.spec().is_t2() && !sender_auth {
            return Ok(false);
        }
        let recipient_auth = registry.is_authorized_as(
            policy_id,
            to,
            super::tip403_registry::AuthRole::recipient(),
        )?;
        Ok(sender_auth && recipient_auth)
    }

    /// Ensures the transfer is authorized by the token's TIP-403 policy.
    pub fn ensure_transfer_authorized(&self, from: Address, to: Address) -> Result<()> {
        if !self.is_transfer_authorized(from, to)? {
            return Err(TempoPrecompileError::Revert(
                ITIP20::PolicyForbids {}.abi_encode().into(),
            ));
        }
        Ok(())
    }

    /// Ensures each account is authorized for the requested TIP-403 role.
    pub fn ensure_authorized_as(
        &self,
        checks: &[(Address, super::tip403_registry::AuthRole)],
    ) -> Result<()> {
        let policy_id = self.transfer_policy_id()?;
        let registry = super::tip403_registry::TIP403Registry::new();
        for &(account, role) in checks {
            if !registry.is_authorized_as(policy_id, account, role)? {
                return Err(TempoPrecompileError::Revert(
                    ITIP20::PolicyForbids {}.abi_encode().into(),
                ));
            }
        }
        Ok(())
    }

    /// Ensures `receiver` currently accepts this token from `sender` under TIP-1028.
    pub(crate) fn ensure_receive_policy_authorized(
        &self,
        sender: Address,
        receiver: Address,
    ) -> Result<()> {
        if super::tip403_registry::TIP403Registry::new()
            .validate_receive_policy(self.address, sender, receiver)?
            .is_some()
        {
            return Err(TempoPrecompileError::Revert(
                ITIP20::PolicyForbids {}.abi_encode().into(),
            ));
        }
        Ok(())
    }
}

// ===========================================================================
// Roles (access control)
// ===========================================================================

impl TIP20Token {
    /// Initializes the roles precompile by setting UNGRANTABLE_ROLE to be self-administered.
    pub fn initialize_roles(&mut self) -> Result<()> {
        self.set_role_admin_internal(UNGRANTABLE_ROLE, UNGRANTABLE_ROLE)
    }

    /// Grants `DEFAULT_ADMIN_ROLE` to `admin`. Used during token initialization.
    pub fn grant_default_admin(&mut self, msg_sender: Address, admin: Address) -> Result<()> {
        self.grant_role_internal(admin, DEFAULT_ADMIN_ROLE)?;

        self.emit_event(IRolesAuth::RoleMembershipUpdated {
            role: DEFAULT_ADMIN_ROLE,
            account: admin,
            sender: msg_sender,
            hasRole: true,
        })
    }

    /// Returns whether `account` holds the given `role`.
    pub fn has_role(&self, call: IRolesAuth::hasRoleCall) -> Result<bool> {
        self.has_role_internal(call.account, call.role)
    }

    /// Returns the admin role that governs `role`.
    pub fn get_role_admin(&self, call: IRolesAuth::getRoleAdminCall) -> Result<B256> {
        self.get_role_admin_internal(call.role)
    }

    /// Grants `role` to `account`.
    pub fn grant_role(
        &mut self,
        msg_sender: Address,
        call: IRolesAuth::grantRoleCall,
    ) -> Result<()> {
        let admin_role = self.get_role_admin_internal(call.role)?;
        self.check_role_internal(msg_sender, admin_role)?;
        self.grant_role_internal(call.account, call.role)?;

        self.emit_event(IRolesAuth::RoleMembershipUpdated {
            role: call.role,
            account: call.account,
            sender: msg_sender,
            hasRole: true,
        })
    }

    /// Revokes `role` from `account`.
    pub fn revoke_role(
        &mut self,
        msg_sender: Address,
        call: IRolesAuth::revokeRoleCall,
    ) -> Result<()> {
        let admin_role = self.get_role_admin_internal(call.role)?;
        self.check_role_internal(msg_sender, admin_role)?;
        self.revoke_role_internal(call.account, call.role)?;

        self.emit_event(IRolesAuth::RoleMembershipUpdated {
            role: call.role,
            account: call.account,
            sender: msg_sender,
            hasRole: false,
        })
    }

    /// Allows the caller to voluntarily give up their own `role`.
    pub fn renounce_role(
        &mut self,
        msg_sender: Address,
        call: IRolesAuth::renounceRoleCall,
    ) -> Result<()> {
        self.check_role_internal(msg_sender, call.role)?;
        self.revoke_role_internal(msg_sender, call.role)?;

        self.emit_event(IRolesAuth::RoleMembershipUpdated {
            role: call.role,
            account: msg_sender,
            sender: msg_sender,
            hasRole: false,
        })
    }

    /// Changes the admin role that governs `role`.
    pub fn set_role_admin(
        &mut self,
        msg_sender: Address,
        call: IRolesAuth::setRoleAdminCall,
    ) -> Result<()> {
        let current_admin_role = self.get_role_admin_internal(call.role)?;
        self.check_role_internal(msg_sender, current_admin_role)?;

        self.set_role_admin_internal(call.role, call.adminRole)?;

        self.emit_event(IRolesAuth::RoleAdminUpdated {
            role: call.role,
            newAdminRole: call.adminRole,
            sender: msg_sender,
        })
    }

    /// Reverts if `account` does not hold `role`.
    pub fn check_role(&self, account: Address, role: B256) -> Result<()> {
        self.check_role_internal(account, role)
    }

    fn has_role_internal(&self, account: Address, role: B256) -> Result<bool> {
        self.roles[account][role].read()
    }

    fn grant_role_internal(&mut self, account: Address, role: B256) -> Result<()> {
        self.roles[account][role].write(true)
    }

    fn revoke_role_internal(&mut self, account: Address, role: B256) -> Result<()> {
        self.roles[account][role].write(false)
    }

    fn get_role_admin_internal(&self, role: B256) -> Result<B256> {
        self.role_admins[role].read()
    }

    fn set_role_admin_internal(&mut self, role: B256, admin_role: B256) -> Result<()> {
        self.role_admins[role].write(admin_role)
    }

    fn check_role_internal(&self, account: Address, role: B256) -> Result<()> {
        if !self.has_role_internal(account, role)? {
            return Err(TempoPrecompileError::Revert(
                IRolesAuth::Unauthorized {}.abi_encode().into(),
            ));
        }
        Ok(())
    }
}

// ===========================================================================
// Token operations (state-changing)
// ===========================================================================

impl TIP20Token {
    /// Initializes the TIP-20 token precompile with metadata, quote token, supply cap, and
    /// default admin role.
    pub fn initialize(
        &mut self,
        msg_sender: Address,
        name: &str,
        symbol: &str,
        currency: &str,
        quote_token: Address,
        admin: Address,
    ) -> Result<()> {
        self.__initialize()?;

        self.name.write(name.to_string())?;
        self.symbol.write(symbol.to_string())?;
        self.currency.write(currency.to_string())?;

        self.quote_token.write(quote_token)?;
        self.next_quote_token.write(quote_token)?;

        self.supply_cap.write(U256::from(u128::MAX))?;
        if self.storage.spec().is_t9() {
            super::tip403_registry::TIP403Registry::new().set_token_transfer_policy(
                self.address,
                super::tip403_registry::ALLOW_ALL_POLICY_ID,
            )?;
        } else {
            self.transfer_policy_id
                .write(super::tip403_registry::ALLOW_ALL_POLICY_ID)?;
        }

        self.initialize_roles()?;
        self.grant_default_admin(msg_sender, admin)
    }

    /// Sets a new supply cap. Must be >= current total supply and <= U128_MAX.
    pub fn set_supply_cap(
        &mut self,
        msg_sender: Address,
        call: ITIP20::setSupplyCapCall,
    ) -> Result<()> {
        self.check_role(msg_sender, DEFAULT_ADMIN_ROLE)?;
        if call.newSupplyCap < self.total_supply()? {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidSupplyCap {}.abi_encode().into(),
            ));
        }
        if call.newSupplyCap > U128_MAX {
            return Err(TempoPrecompileError::Revert(
                ITIP20::SupplyCapExceeded {}.abi_encode().into(),
            ));
        }

        self.supply_cap.write(call.newSupplyCap)?;

        self.emit_event(ITIP20::SupplyCapUpdate {
            updater: msg_sender,
            newSupplyCap: call.newSupplyCap,
        })
    }

    /// Maximum encoded UTF-8 byte length accepted by TIP-1026.
    pub const MAX_LOGO_URI_BYTES: usize = 256;
    pub const ALLOWED_LOGO_URI_SCHEMES: &'static [&'static str] =
        &["https", "http", "ipfs", "data"];

    pub(super) fn validate_logo_uri(uri: &str) -> Result<()> {
        if uri.len() > Self::MAX_LOGO_URI_BYTES {
            return Err(TempoPrecompileError::Revert(
                ITIP20::LogoURITooLong {}.abi_encode().into(),
            ));
        }
        if !uri.is_empty() && !Self::is_allowed_logo_uri(uri) {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidLogoURI {}.abi_encode().into(),
            ));
        }
        Ok(())
    }

    fn is_allowed_logo_uri(uri: &str) -> bool {
        let Some((scheme, _)) = uri.split_once(':') else {
            return false;
        };
        let mut bytes = scheme.bytes();
        let Some(first) = bytes.next() else {
            return false;
        };
        if !first.is_ascii_alphabetic()
            || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        {
            return false;
        }
        Self::ALLOWED_LOGO_URI_SCHEMES
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    }

    pub fn set_logo_uri(
        &mut self,
        msg_sender: Address,
        call: ITIP20::setLogoURICall,
    ) -> Result<()> {
        self.check_role(msg_sender, DEFAULT_ADMIN_ROLE)?;
        Self::validate_logo_uri(&call.newLogoURI)?;
        self.write_logo_uri(msg_sender, call.newLogoURI)
    }

    /// Shared with factory initialization after URI validation, without requiring admin == creator.
    pub(super) fn write_logo_uri(&mut self, msg_sender: Address, uri: String) -> Result<()> {
        self.logo_uri.write(uri.clone())?;
        self.emit_event(ITIP20::LogoURIUpdated {
            updater: msg_sender,
            newLogoURI: uri,
        })
    }

    /// Pauses all token transfers.
    pub fn pause(&mut self, msg_sender: Address, _call: ITIP20::pauseCall) -> Result<()> {
        self.check_role(msg_sender, *PAUSE_ROLE)?;
        self.paused.write(true)?;

        self.emit_event(ITIP20::PauseStateUpdate {
            updater: msg_sender,
            isPaused: true,
        })
    }

    /// Unpauses token transfers.
    pub fn unpause(&mut self, msg_sender: Address, _call: ITIP20::unpauseCall) -> Result<()> {
        self.check_role(msg_sender, *UNPAUSE_ROLE)?;
        self.paused.write(false)?;

        self.emit_event(ITIP20::PauseStateUpdate {
            updater: msg_sender,
            isPaused: false,
        })
    }

    /// Updates the TIP-403 transfer policy governing this token's transfers.
    pub fn change_transfer_policy_id(
        &mut self,
        msg_sender: Address,
        call: ITIP20::changeTransferPolicyIdCall,
    ) -> Result<()> {
        self.check_role(msg_sender, DEFAULT_ADMIN_ROLE)?;

        // Validate that the policy exists in TIP403Registry
        if !super::tip403_registry::TIP403Registry::new().policy_exists(
            super::tip403_registry::ITIP403Registry::policyExistsCall {
                policyId: call.newPolicyId,
            },
        )? {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidTransferPolicyId {}.abi_encode().into(),
            ));
        }
        if self.storage.spec().is_t9() {
            super::tip403_registry::TIP403Registry::new()
                .set_token_transfer_policy(self.address, call.newPolicyId)?;
        } else {
            self.transfer_policy_id.write(call.newPolicyId)?;
        }

        self.emit_event(ITIP20::TransferPolicyUpdate {
            updater: msg_sender,
            newPolicyId: call.newPolicyId,
        })
    }

    /// Stages a new quote token.
    pub fn set_next_quote_token(
        &mut self,
        msg_sender: Address,
        call: ITIP20::setNextQuoteTokenCall,
    ) -> Result<()> {
        self.check_role(msg_sender, DEFAULT_ADMIN_ROLE)?;

        if self.address == super::PATH_USD_ADDRESS {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidQuoteToken {}.abi_encode().into(),
            ));
        }

        // Verify the new quote token is a valid deployed TIP20 via factory
        if !super::tip20_factory::TIP20Factory::new().is_tip20(call.newQuoteToken)? {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidQuoteToken {}.abi_encode().into(),
            ));
        }

        // If currency is USD, the quote token's currency must also be USD
        let currency = self.currency()?;
        if currency == "USD" {
            let quote_token_currency = Self::from_address(call.newQuoteToken)?.currency()?;
            if quote_token_currency != "USD" {
                return Err(TempoPrecompileError::Revert(
                    ITIP20::InvalidQuoteToken {}.abi_encode().into(),
                ));
            }
        }

        self.next_quote_token.write(call.newQuoteToken)?;

        self.emit_event(ITIP20::NextQuoteTokenSet {
            updater: msg_sender,
            nextQuoteToken: call.newQuoteToken,
        })
    }

    /// Finalizes the staged quote token update.
    pub fn complete_quote_token_update(
        &mut self,
        msg_sender: Address,
        _call: ITIP20::completeQuoteTokenUpdateCall,
    ) -> Result<()> {
        self.check_role(msg_sender, DEFAULT_ADMIN_ROLE)?;

        let next_quote_token = self.next_quote_token()?;

        // Cycle detection: walk the quote-token chain from next_quote_token back
        // to pathUSD. If we encounter self.address, the update would create a cycle.
        let mut current = next_quote_token;
        while current != super::PATH_USD_ADDRESS {
            if current == self.address {
                return Err(TempoPrecompileError::Revert(
                    ITIP20::InvalidQuoteToken {}.abi_encode().into(),
                ));
            }
            current = Self::from_address(current)?.quote_token()?;
        }

        self.quote_token.write(next_quote_token)?;

        self.emit_event(ITIP20::QuoteTokenUpdate {
            updater: msg_sender,
            newQuoteToken: next_quote_token,
        })
    }

    /// Sets `spender`'s allowance to `amount` for the caller's tokens.
    pub fn approve(&mut self, msg_sender: Address, call: ITIP20::approveCall) -> Result<bool> {
        // AccountKeychain spending limit check for approve
        let old_allowance = self.get_allowance(msg_sender, call.spender)?;
        super::account_keychain::AccountKeychain::new().authorize_approve(
            msg_sender,
            self.address,
            old_allowance,
            call.amount,
        )?;
        self.set_allowance(msg_sender, call.spender, call.amount)?;

        self.emit_event(ITIP20::Approval {
            owner: msg_sender,
            spender: call.spender,
            amount: call.amount,
        })?;

        Ok(true)
    }

    /// EIP-2612 permit.
    pub fn permit(&mut self, call: ITIP20::permitCall) -> Result<()> {
        static PERMIT_TYPEHASH: LazyLock<B256> = LazyLock::new(|| {
            keccak256(
                b"Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)",
            )
        });

        // 1. Check deadline
        if self.storage.timestamp() > call.deadline {
            return Err(TempoPrecompileError::Revert(
                ITIP20::PermitExpired {}.abi_encode().into(),
            ));
        }

        // 2. Construct EIP-712 struct hash
        let nonce = self.permit_nonces[call.owner].read()?;
        let struct_hash = self.storage.keccak256(
            &(
                *PERMIT_TYPEHASH,
                call.owner,
                call.spender,
                call.value,
                nonce,
                call.deadline,
            )
                .abi_encode(),
        )?;

        // 3. Construct EIP-712 digest
        let domain_separator = self.domain_separator()?;
        let digest = self.storage.keccak256(
            &[
                &[0x19, 0x01],
                domain_separator.as_slice(),
                struct_hash.as_slice(),
            ]
            .concat(),
        )?;

        // 4. Validate ECDSA signature
        // Only v=27/28 is accepted; v=0/1 is intentionally NOT normalized (see TIP-1004 spec).
        let recovered = self
            .storage
            .recover_signer(digest, call.v, call.r, call.s)?
            .ok_or_else(|| {
                TempoPrecompileError::Revert(ITIP20::InvalidSignature {}.abi_encode().into())
            })?;
        if recovered != call.owner {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidSignature {}.abi_encode().into(),
            ));
        }

        if self.storage.is_retired_root(call.owner)? {
            return Err(TempoPrecompileError::Revert(
                ITIP20::RootKeyRetired {
                    account: call.owner,
                }
                .abi_encode()
                .into(),
            ));
        }

        // 5. Increment nonce
        self.permit_nonces[call.owner].write(
            nonce
                .checked_add(U256::from(1))
                .ok_or(TempoPrecompileError::under_overflow())?,
        )?;

        // 6. Set allowance
        self.set_allowance(call.owner, call.spender, call.value)?;

        // 7. Emit Approval event
        self.emit_event(ITIP20::Approval {
            owner: call.owner,
            spender: call.spender,
            amount: call.value,
        })
    }

    /// Transfers `amount` tokens from the caller to `to`.
    pub fn transfer(&mut self, msg_sender: Address, call: ITIP20::transferCall) -> Result<bool> {
        let Some(to) =
            self.validate_transfer(None, msg_sender, call.to, call.amount, B256::ZERO)?
        else {
            return Ok(true);
        };
        self._transfer_to(msg_sender, to, call.amount)?;
        self.emit_virtual_hop(to, call.amount)?;
        Ok(true)
    }

    /// Transfers `amount` on behalf of `from` using the caller's allowance.
    pub fn transfer_from(
        &mut self,
        msg_sender: Address,
        call: ITIP20::transferFromCall,
    ) -> Result<bool> {
        let Some(to) = self.validate_transfer(
            Some(msg_sender),
            call.from,
            call.to,
            call.amount,
            B256::ZERO,
        )?
        else {
            return Ok(true);
        };
        self._transfer_to(call.from, to, call.amount)?;
        self.emit_virtual_hop(to, call.amount)?;
        Ok(true)
    }

    /// Like `transfer_from`, but attaches a 32-byte memo.
    pub fn transfer_from_with_memo(
        &mut self,
        msg_sender: Address,
        call: ITIP20::transferFromWithMemoCall,
    ) -> Result<bool> {
        let Some(to) =
            self.validate_transfer(Some(msg_sender), call.from, call.to, call.amount, call.memo)?
        else {
            return Ok(true);
        };
        self._transfer_to(call.from, to, call.amount)?;

        self.emit_event(ITIP20::TransferWithMemo {
            from: call.from,
            to: call.to,
            amount: call.amount,
            memo: call.memo,
        })?;
        self.emit_virtual_hop(to, call.amount)?;
        Ok(true)
    }

    /// Like `transfer`, but attaches a 32-byte memo.
    pub fn transfer_with_memo(
        &mut self,
        msg_sender: Address,
        call: ITIP20::transferWithMemoCall,
    ) -> Result<()> {
        let Some(to) = self.validate_transfer(None, msg_sender, call.to, call.amount, call.memo)?
        else {
            return Ok(());
        };
        self._transfer_to(msg_sender, to, call.amount)?;

        self.emit_event(ITIP20::TransferWithMemo {
            from: msg_sender,
            to: call.to,
            amount: call.amount,
            memo: call.memo,
        })?;
        self.emit_virtual_hop(to, call.amount)
    }

    /// Transfers `amount` from `from` to `to` without approval, for use by other
    /// precompiles only (not exposed via ABI). Enforces compliance via TIP-403
    /// and AccountKeychain spending limits.
    pub fn system_transfer_from(
        &mut self,
        caller: Address,
        from: Address,
        amount: U256,
    ) -> Result<bool> {
        if self.storage.spec().is_t5()
            && !super::address_registry::is_implicitly_approved(caller, self.storage.spec())
        {
            return Err(TempoPrecompileError::Revert(
                IRolesAuth::Unauthorized {}.abi_encode().into(),
            ));
        }

        let Some(to) = self.validate_transfer(None, from, caller, amount, B256::ZERO)? else {
            return Ok(true);
        };
        self._transfer_to(from, to, amount)?;
        self.emit_virtual_hop(to, amount)?;
        Ok(true)
    }

    /// Moves channel-reserve custody after the reserve applies its TIP-403 rules (TIP-1095, T12).
    ///
    /// One endpoint must be the channel reserve. `receive_policy_sender` is the sender presented
    /// to TIP-1028; unlike ordinary transfers, a rejected delivery reverts instead of being
    /// routed to the receive-policy guard.
    pub(crate) fn channel_reserve_transfer(
        &mut self,
        from: Address,
        to: Recipient,
        amount: U256,
        receive_policy_sender: Address,
    ) -> Result<()> {
        if from != TIP20_CHANNEL_RESERVE_ADDRESS
            && to.event_address() != TIP20_CHANNEL_RESERVE_ADDRESS
        {
            return Err(TempoPrecompileError::Revert(
                ITIP20::Unauthorized {}.abi_encode().into(),
            ));
        }

        self.check_not_paused()?;
        to.validate()?;
        super::account_keychain::AccountKeychain::new().authorize_transfer(
            from,
            self.address,
            amount,
        )?;

        if to.target == RECEIVE_POLICY_GUARD_ADDRESS {
            return Err(address_reserved());
        }
        self.ensure_receive_policy_authorized(receive_policy_sender, to.target)?;

        self._transfer_to(from, to, amount)?;
        self.emit_virtual_hop(to, amount)
    }

    fn consume_allowance(&mut self, owner: Address, spender: Address, amount: U256) -> Result<()> {
        let allowed = self.get_allowance(owner, spender)?;
        if amount > allowed {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InsufficientAllowance {}.abi_encode().into(),
            ));
        }
        if allowed != U256::MAX {
            self.set_allowance(
                owner,
                spender,
                allowed.checked_sub(amount).ok_or_else(|| {
                    TempoPrecompileError::Revert(
                        ITIP20::InsufficientAllowance {}.abi_encode().into(),
                    )
                })?,
            )?;
        }
        Ok(())
    }

    /// Performs common transfer validation and T6 receive-policy redirection.
    fn validate_transfer(
        &mut self,
        spender: Option<Address>,
        from: Address,
        to: Address,
        amount: U256,
        memo: B256,
    ) -> Result<Option<Recipient>> {
        let to = Recipient::resolve(to)?;
        self.check_not_paused()?;
        to.validate()?;
        self.ensure_transfer_authorized(from, to.target)?;

        if let Some(spender) = spender {
            self.consume_allowance(from, spender, amount)?;
        } else {
            super::account_keychain::AccountKeychain::new().authorize_transfer(
                from,
                self.address,
                amount,
            )?;
        }

        if self.validate_inbound_or_block(from, to, amount, None, memo)? {
            return Ok(None);
        }
        Ok(Some(to))
    }

    /// Resolves and validates a mint, returning the pre-mint supply and effective recipient.
    fn validate_mint(
        &mut self,
        msg_sender: Address,
        to: Address,
        amount: U256,
        memo: B256,
    ) -> Result<Option<(U256, Recipient)>> {
        let to = Recipient::resolve(to)?;
        self.check_role(msg_sender, *ISSUER_ROLE)?;
        let total_supply = self.total_supply()?;
        if self.storage.spec().is_t3() {
            self.check_not_paused()?;
            to.validate()?;
        }

        let policy_id = self.transfer_policy_id()?;
        if !super::tip403_registry::TIP403Registry::new().is_authorized_as(
            policy_id,
            to.target,
            super::tip403_registry::AuthRole::mint_recipient(),
        )? {
            return Err(TempoPrecompileError::Revert(
                ITIP20::PolicyForbids {}.abi_encode().into(),
            ));
        }

        if self.validate_inbound_or_block(msg_sender, to, amount, Some(total_supply), memo)? {
            return Ok(None);
        }
        Ok(Some((total_supply, to)))
    }

    /// Redirects a T6-blocked inbound transfer or mint to the guard and stores its receipt.
    fn validate_inbound_or_block(
        &mut self,
        originator: Address,
        to: Recipient,
        amount: U256,
        mint_total_supply: Option<U256>,
        memo: B256,
    ) -> Result<bool> {
        if !self.storage.spec().is_t6() {
            return Ok(false);
        }
        if to.target == RECEIVE_POLICY_GUARD_ADDRESS {
            return Err(address_reserved());
        }

        let Some((reason, recovery_authority)) = super::tip403_registry::TIP403Registry::new()
            .check_receive_policy(self.address, originator, to.target)?
        else {
            return Ok(false);
        };

        let guard = Recipient::direct(RECEIVE_POLICY_GUARD_ADDRESS);
        let kind = if let Some(total_supply) = mint_total_supply {
            self._mint_to(guard, total_supply, amount)?;
            self.emit_event(ITIP20::Mint {
                to: guard.target,
                amount,
            })?;
            IReceivePolicyGuard::InboundKind::MINT
        } else {
            self._transfer_to(originator, guard, amount)?;
            IReceivePolicyGuard::InboundKind::TRANSFER
        };

        ReceivePolicyGuard::new().store_blocked(
            self.address,
            originator,
            to.event_address(),
            to.target,
            recovery_authority,
            amount,
            reason as u8,
            kind,
            memo,
        )?;
        Ok(true)
    }

    fn emit_virtual_hop(&mut self, to: Recipient, amount: U256) -> Result<()> {
        if let Some(virtual_address) = to.virtual_addr {
            self.emit_event(ITIP20::Transfer {
                from: virtual_address,
                to: to.target,
                amount,
            })?;
        }
        Ok(())
    }

    /// Core internal transfer. Adjusts balances and emits the primary Transfer event.
    fn _transfer_to(&mut self, from: Address, to: Recipient, amount: U256) -> Result<()> {
        let from_balance = self.get_balance(from)?;
        if amount > from_balance {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InsufficientBalance {
                    available: from_balance,
                    required: amount,
                    token: self.address,
                }
                .abi_encode()
                .into(),
            ));
        }

        self.handle_rewards_on_transfer(from, to.target, amount)?;

        let new_from_balance = from_balance
            .checked_sub(amount)
            .ok_or_else(TempoPrecompileError::under_overflow)?;
        self.set_balance(from, new_from_balance)?;

        if to.target != Address::ZERO {
            let to_balance = self.get_balance(to.target)?;
            let new_to_balance = to_balance.checked_add(amount).ok_or_else(|| {
                TempoPrecompileError::Revert(ITIP20::SupplyCapExceeded {}.abi_encode().into())
            })?;
            self.set_balance(to.target, new_to_balance)?;
        }

        self.emit_event(ITIP20::Transfer {
            from,
            to: to.event_address(),
            amount,
        })
    }

    /// Address-only wrapper used by internal protocol flows.
    fn _transfer(&mut self, from: Address, to: Address, amount: U256) -> Result<()> {
        let to = Recipient::resolve(to)?;
        self._transfer_to(from, to, amount)?;
        self.emit_virtual_hop(to, amount)
    }

    /// Mints `amount` tokens to the specified `to` address.
    pub fn mint(&mut self, msg_sender: Address, call: ITIP20::mintCall) -> Result<()> {
        let Some((total_supply, to)) =
            self.validate_mint(msg_sender, call.to, call.amount, B256::ZERO)?
        else {
            return Ok(());
        };
        self._mint_to(to, total_supply, call.amount)?;
        self.emit_event(ITIP20::Mint {
            to: call.to,
            amount: call.amount,
        })?;
        self.emit_virtual_hop(to, call.amount)
    }

    /// Like `mint`, but attaches a 32-byte memo.
    pub fn mint_with_memo(
        &mut self,
        msg_sender: Address,
        call: ITIP20::mintWithMemoCall,
    ) -> Result<()> {
        let Some((total_supply, to)) =
            self.validate_mint(msg_sender, call.to, call.amount, call.memo)?
        else {
            return Ok(());
        };
        self._mint_to(to, total_supply, call.amount)?;

        self.emit_event(ITIP20::TransferWithMemo {
            from: Address::ZERO,
            to: call.to,
            amount: call.amount,
            memo: call.memo,
        })?;
        self.emit_event(ITIP20::Mint {
            to: call.to,
            amount: call.amount,
        })?;
        self.emit_virtual_hop(to, call.amount)
    }

    fn _mint_to(&mut self, to: Recipient, total_supply: U256, amount: U256) -> Result<()> {
        let new_supply = total_supply
            .checked_add(amount)
            .ok_or_else(TempoPrecompileError::under_overflow)?;

        let supply_cap = self.supply_cap()?;
        if new_supply > supply_cap {
            return Err(TempoPrecompileError::Revert(
                ITIP20::SupplyCapExceeded {}.abi_encode().into(),
            ));
        }

        self.handle_rewards_on_mint(to.target, amount)?;

        self.set_total_supply(new_supply)?;
        let to_balance = self.get_balance(to.target)?;
        let new_to_balance = to_balance.checked_add(amount).ok_or_else(|| {
            TempoPrecompileError::Revert(ITIP20::SupplyCapExceeded {}.abi_encode().into())
        })?;
        self.set_balance(to.target, new_to_balance)?;

        self.emit_event(ITIP20::Transfer {
            from: Address::ZERO,
            to: to.event_address(),
            amount,
        })
    }

    /// Burns `amount` from the caller's balance and reduces total supply.
    pub fn burn(&mut self, msg_sender: Address, call: ITIP20::burnCall) -> Result<()> {
        self._burn(msg_sender, call.amount)?;
        self.emit_event(ITIP20::Burn {
            from: msg_sender,
            amount: call.amount,
        })
    }

    /// Like `burn`, but attaches a 32-byte memo.
    pub fn burn_with_memo(
        &mut self,
        msg_sender: Address,
        call: ITIP20::burnWithMemoCall,
    ) -> Result<()> {
        self._burn(msg_sender, call.amount)?;

        self.emit_event(ITIP20::TransferWithMemo {
            from: msg_sender,
            to: Address::ZERO,
            amount: call.amount,
            memo: call.memo,
        })?;
        self.emit_event(ITIP20::Burn {
            from: msg_sender,
            amount: call.amount,
        })
    }

    /// Burns tokens from addresses blocked by TIP-403 policy.
    pub fn burn_blocked(
        &mut self,
        msg_sender: Address,
        call: ITIP20::burnBlockedCall,
    ) -> Result<()> {
        self.burn_blocked_internal(msg_sender, call.from, call.amount, true)
    }

    /// Burns funds owned directly by `owner`, or held by the receive-policy guard on its behalf.
    pub(crate) fn burn_blocked_internal(
        &mut self,
        msg_sender: Address,
        owner: Address,
        amount: U256,
        check_protected: bool,
    ) -> Result<()> {
        // TIP-1038 #2 (T3+): burn_blocked must respect the paused flag.
        if self.storage.spec().is_t3() {
            self.check_not_paused()?;
        }
        self.check_role(msg_sender, *BURN_BLOCKED_ROLE)?;

        if check_protected {
            self.check_burn_address(owner)?;
        }

        // TIP403Registry: verify sender is NOT authorized (burn_blocked targets blacklisted accounts)
        let policy_id = self.transfer_policy_id()?;
        if super::tip403_registry::TIP403Registry::new().is_authorized_as(
            policy_id,
            owner,
            super::tip403_registry::AuthRole::sender(),
        )? {
            // burn_blocked only works on accounts that are NOT authorized (i.e., blocked)
            return Err(TempoPrecompileError::Revert(
                ITIP20::PolicyForbids {}.abi_encode().into(),
            ));
        }
        let burn_from = if check_protected {
            owner
        } else {
            RECEIVE_POLICY_GUARD_ADDRESS
        };
        self._transfer(burn_from, Address::ZERO, amount)?;

        let total_supply = self.total_supply()?;
        let new_supply = total_supply.checked_sub(amount).ok_or_else(|| {
            TempoPrecompileError::Revert(
                ITIP20::InsufficientBalance {
                    available: total_supply,
                    required: amount,
                    token: self.address,
                }
                .abi_encode()
                .into(),
            )
        })?;
        self.set_total_supply(new_supply)?;

        self.emit_event(ITIP20::BurnBlocked {
            from: owner,
            amount,
        })
    }

    /// Burns from an unprotected account without checking its transfer policy (TIP-1006).
    ///
    /// Requires `BURN_AT_ROLE` and an unpaused token. When `from` is the transaction origin,
    /// the burn consumes the access key's spending limit even if a bridge is the caller.
    pub fn burn_at(&mut self, msg_sender: Address, call: ITIP20::burnAtCall) -> Result<()> {
        self.check_not_paused()?;
        self.check_role(msg_sender, *BURN_AT_ROLE)?;
        self.check_burn_address(call.from)?;
        super::account_keychain::AccountKeychain::new().authorize_transfer(
            call.from,
            self.address,
            call.amount,
        )?;

        self._transfer(call.from, Address::ZERO, call.amount)?;
        let total_supply = self.total_supply()?;
        let new_supply = total_supply.checked_sub(call.amount).ok_or_else(|| {
            TempoPrecompileError::Revert(
                ITIP20::InsufficientBalance {
                    available: total_supply,
                    required: call.amount,
                    token: self.address,
                }
                .abi_encode()
                .into(),
            )
        })?;
        self.set_total_supply(new_supply)?;

        self.emit_event(ITIP20::BurnAt {
            burner: msg_sender,
            from: call.from,
            amount: call.amount,
        })
    }

    /// Rejects pooled custody balances whose destruction would leave outstanding claims
    /// unbacked; shared by `burnBlocked` and `burnAt`.
    fn check_burn_address(&self, from: Address) -> Result<()> {
        let spec = self.storage.spec();
        if from == TIP_FEE_MANAGER_ADDRESS
            || from == STABLECOIN_DEX_ADDRESS
            || (spec.is_t5() && (from == super::TIP20_CHANNEL_RESERVE_ADDRESS || from == self.address))
            || (spec.is_t6() && from == RECEIVE_POLICY_GUARD_ADDRESS)
            || (spec.is_t12() && from.as_slice().starts_with(&Address::ZONE_PORTAL_PREFIX))
        {
            return Err(TempoPrecompileError::Revert(
                ITIP20::ProtectedAddress {}.abi_encode().into(),
            ));
        }
        Ok(())
    }

    /// Releases guarded funds. A resume skips the receive-policy check; a reroute revalidates it.
    pub(crate) fn release_blocked_funds(
        &mut self,
        originator: Address,
        receiver: Address,
        to: Address,
        amount: U256,
        recovery_mode: RecoveryMode,
        recovery_authority: Address,
    ) -> Result<()> {
        self.check_not_paused()?;
        let destination = Recipient::resolve(to)?;
        destination.validate()?;

        if recovery_mode.is_reroute(to, receiver) {
            let policy_subject = recovery_mode.policy_subject(originator, receiver);
            self.ensure_transfer_authorized(policy_subject, destination.target)?;
            if super::tip403_registry::TIP403Registry::new()
                .validate_receive_policy(self.address, policy_subject, destination.target)?
                .is_some()
            {
                return Err(TempoPrecompileError::Revert(
                    ITIP20::PolicyForbids {}.abi_encode().into(),
                ));
            }
            if let Some(account) = recovery_mode.spending_account(recovery_authority) {
                super::account_keychain::AccountKeychain::new().authorize_transfer(
                    account,
                    self.address,
                    amount,
                )?;
            }
        } else {
            self.ensure_authorized_as(&[(
                destination.target,
                super::tip403_registry::AuthRole::recipient(),
            )])?;
        }

        self._transfer_to(RECEIVE_POLICY_GUARD_ADDRESS, destination, amount)?;
        self.emit_virtual_hop(destination, amount)
    }

    fn _burn(&mut self, msg_sender: Address, amount: U256) -> Result<()> {
        // TIP-1038 #2 (T3+): burn must respect the paused flag. `_transfer`
        // checks paused only on its public-entry callers, so _burn needs an
        // explicit guard here on T3+. Official checks paused before the role.
        if self.storage.spec().is_t3() {
            self.check_not_paused()?;
        }
        self.check_role(msg_sender, *ISSUER_ROLE)?;

        self._transfer(msg_sender, Address::ZERO, amount)?;

        let total_supply = self.total_supply()?;
        let new_supply = total_supply.checked_sub(amount).ok_or_else(|| {
            TempoPrecompileError::Revert(
                ITIP20::InsufficientBalance {
                    available: total_supply,
                    required: amount,
                    token: self.address,
                }
                .abi_encode()
                .into(),
            )
        })?;
        self.set_total_supply(new_supply)
    }
}

// ===========================================================================
// Rewards
// ===========================================================================

impl TIP20Token {
    /// Distributes `amount` of reward tokens from the caller into the opted-in reward pool.
    pub fn distribute_reward(
        &mut self,
        msg_sender: Address,
        call: ITIP20::distributeRewardCall,
    ) -> Result<()> {
        if self.storage.spec().is_t7() {
            return Ok(());
        }

        self.check_not_paused()?;
        let token_address = self.address;

        if call.amount == U256::ZERO {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidAmount {}.abi_encode().into(),
            ));
        }

        self.ensure_transfer_authorized(msg_sender, token_address)?;
        // AccountKeychain spending limit check for distributeReward
        super::account_keychain::AccountKeychain::new().authorize_transfer(
            msg_sender,
            self.address,
            call.amount,
        )?;
        self._transfer(msg_sender, token_address, call.amount)?;

        let opted_in_supply = U256::from(self.get_opted_in_supply()?);
        if opted_in_supply.is_zero() {
            return Err(TempoPrecompileError::Revert(
                ITIP20::NoOptedInSupply {}.abi_encode().into(),
            ));
        }

        let delta_rpt = call
            .amount
            .checked_mul(ACC_PRECISION)
            .and_then(|v| v.checked_div(opted_in_supply))
            .ok_or_else(TempoPrecompileError::under_overflow)?;
        let current_rpt = self.get_global_reward_per_token()?;
        let new_rpt = current_rpt
            .checked_add(delta_rpt)
            .ok_or_else(TempoPrecompileError::under_overflow)?;
        self.set_global_reward_per_token(new_rpt)?;

        self.emit_event(ITIP20::RewardDistributed {
            funder: msg_sender,
            amount: call.amount,
        })
    }

    /// Updates and accumulates accrued rewards for a specific token holder.
    pub fn update_rewards(&mut self, holder: Address) -> Result<Address> {
        if self.storage.spec().is_t8() {
            return Ok(Address::ZERO);
        }

        let mut info = self.user_reward_info[holder].read()?;
        let cached_delegate = info.reward_recipient;

        let global_reward_per_token = self.get_global_reward_per_token()?;
        let reward_per_token_delta = global_reward_per_token
            .checked_sub(info.reward_per_token)
            .ok_or_else(TempoPrecompileError::under_overflow)?;

        if reward_per_token_delta != U256::ZERO {
            if cached_delegate != Address::ZERO {
                let holder_balance = self.get_balance(holder)?;
                let reward = holder_balance
                    .checked_mul(reward_per_token_delta)
                    .and_then(|v| v.checked_div(ACC_PRECISION))
                    .ok_or_else(TempoPrecompileError::under_overflow)?;

                if cached_delegate == holder {
                    info.reward_balance = info
                        .reward_balance
                        .checked_add(reward)
                        .ok_or_else(TempoPrecompileError::under_overflow)?;
                } else {
                    let mut delegate_info = self.user_reward_info[cached_delegate].read()?;
                    delegate_info.reward_balance = delegate_info
                        .reward_balance
                        .checked_add(reward)
                        .ok_or_else(TempoPrecompileError::under_overflow)?;
                    self.user_reward_info[cached_delegate].write(delegate_info)?;
                }
            }
            info.reward_per_token = global_reward_per_token;
            self.user_reward_info[holder].write(info)?;
        }

        Ok(cached_delegate)
    }

    /// Sets or changes the reward recipient for a token holder.
    pub fn set_reward_recipient(
        &mut self,
        msg_sender: Address,
        call: ITIP20::setRewardRecipientCall,
    ) -> Result<()> {
        if self.storage.spec().is_t7() {
            return Ok(());
        }

        self.check_not_paused()?;
        // TIP-1022 (T3+): reward recipients cannot be virtual addresses. They are
        // accumulators that must be claimed; routing to a virtual recipient would
        // mean the rewards land on a master EOA that may not be the original
        // intent. Reject at recipient-set time. Pre-T3 behaviour is unchanged.
        if self.storage.spec().is_t3() && call.recipient.is_virtual() {
            return Err(TempoPrecompileError::Revert(
                ITIP20::InvalidRecipient {}.abi_encode().into(),
            ));
        }
        if call.recipient != Address::ZERO {
            self.ensure_transfer_authorized(msg_sender, call.recipient)?;
        }

        let from_delegate = self.update_rewards(msg_sender)?;
        let holder_balance = self.get_balance(msg_sender)?;

        if from_delegate != Address::ZERO {
            if call.recipient == Address::ZERO {
                let opted_in_supply = U256::from(self.get_opted_in_supply()?)
                    .checked_sub(holder_balance)
                    .ok_or_else(TempoPrecompileError::under_overflow)?;
                self.set_opted_in_supply(
                    opted_in_supply
                        .try_into()
                        .map_err(|_| TempoPrecompileError::under_overflow())?,
                )?;
            }
        } else if call.recipient != Address::ZERO {
            let opted_in_supply = U256::from(self.get_opted_in_supply()?)
                .checked_add(holder_balance)
                .ok_or_else(TempoPrecompileError::under_overflow)?;
            self.set_opted_in_supply(
                opted_in_supply
                    .try_into()
                    .map_err(|_| TempoPrecompileError::under_overflow())?,
            )?;
        }

        let mut info = self.user_reward_info[msg_sender].read()?;
        info.reward_recipient = call.recipient;
        self.user_reward_info[msg_sender].write(info)?;

        self.emit_event(ITIP20::RewardRecipientSet {
            holder: msg_sender,
            recipient: call.recipient,
        })
    }

    /// Claims accumulated rewards for a recipient.
    pub fn claim_rewards(&mut self, msg_sender: Address) -> Result<U256> {
        self.check_not_paused()?;
        self.ensure_transfer_authorized(self.address, msg_sender)?;

        let reward_recipient = self.update_rewards(msg_sender)?;

        let mut info = self.user_reward_info[msg_sender].read()?;
        let amount = info.reward_balance;
        let contract_address = self.address;
        let contract_balance = self.get_balance(contract_address)?;
        let max_amount = amount.min(contract_balance);

        info.reward_balance = amount
            .checked_sub(max_amount)
            .ok_or_else(TempoPrecompileError::under_overflow)?;
        self.user_reward_info[msg_sender].write(info)?;

        if max_amount > U256::ZERO {
            let new_contract_balance = contract_balance
                .checked_sub(max_amount)
                .ok_or_else(TempoPrecompileError::under_overflow)?;
            self.set_balance(contract_address, new_contract_balance)?;

            let recipient_balance = self
                .get_balance(msg_sender)?
                .checked_add(max_amount)
                .ok_or_else(TempoPrecompileError::under_overflow)?;
            self.set_balance(msg_sender, recipient_balance)?;

            if reward_recipient != Address::ZERO {
                let opted_in_supply = U256::from(self.get_opted_in_supply()?)
                    .checked_add(max_amount)
                    .ok_or_else(TempoPrecompileError::under_overflow)?;
                self.set_opted_in_supply(
                    opted_in_supply
                        .try_into()
                        .map_err(|_| TempoPrecompileError::under_overflow())?,
                )?;
            }

            self.emit_event(ITIP20::Transfer {
                from: contract_address,
                to: msg_sender,
                amount: max_amount,
            })?;
        }

        Ok(max_amount)
    }

    /// Gets the accumulated global reward per token.
    pub fn get_global_reward_per_token(&self) -> Result<U256> {
        self.global_reward_per_token.read()
    }

    fn set_global_reward_per_token(&mut self, value: U256) -> Result<()> {
        self.global_reward_per_token.write(value)
    }

    /// Gets the total supply of tokens opted into rewards.
    pub fn get_opted_in_supply(&self) -> Result<u128> {
        self.opted_in_supply.read()
    }

    pub fn set_opted_in_supply(&mut self, value: u128) -> Result<()> {
        self.opted_in_supply.write(value)
    }

    /// Handles reward accounting for both sender and receiver during token transfers.
    pub fn handle_rewards_on_transfer(
        &mut self,
        from: Address,
        to: Address,
        amount: U256,
    ) -> Result<()> {
        let from_delegate = self.update_rewards(from)?;
        let to_delegate = self.update_rewards(to)?;

        if !from_delegate.is_zero() {
            if to_delegate.is_zero() {
                let opted_in_supply = U256::from(self.get_opted_in_supply()?)
                    .checked_sub(amount)
                    .ok_or_else(TempoPrecompileError::under_overflow)?;
                self.set_opted_in_supply(
                    opted_in_supply
                        .try_into()
                        .map_err(|_| TempoPrecompileError::under_overflow())?,
                )?;
            }
        } else if !to_delegate.is_zero() {
            let opted_in_supply = U256::from(self.get_opted_in_supply()?)
                .checked_add(amount)
                .ok_or_else(TempoPrecompileError::under_overflow)?;
            self.set_opted_in_supply(
                opted_in_supply
                    .try_into()
                    .map_err(|_| TempoPrecompileError::under_overflow())?,
            )?;
        }

        Ok(())
    }

    /// Handles reward accounting when tokens are minted to an address.
    pub fn handle_rewards_on_mint(&mut self, to: Address, amount: U256) -> Result<()> {
        let to_delegate = self.update_rewards(to)?;

        if !to_delegate.is_zero() {
            let opted_in_supply = U256::from(self.get_opted_in_supply()?)
                .checked_add(amount)
                .ok_or_else(TempoPrecompileError::under_overflow)?;
            self.set_opted_in_supply(
                opted_in_supply
                    .try_into()
                    .map_err(|_| TempoPrecompileError::under_overflow())?,
            )?;
        }

        Ok(())
    }

    /// Retrieves user reward information for a given account.
    pub fn get_user_reward_info(&self, account: Address) -> Result<UserRewardInfo> {
        self.user_reward_info[account].read()
    }

    /// Calculates the pending claimable rewards for an account without modifying state.
    pub fn get_pending_rewards(&self, account: Address) -> Result<u128> {
        let info = self.user_reward_info[account].read()?;

        let mut pending = info.reward_balance;

        if self.storage.spec().is_t8() {
            return pending
                .try_into()
                .map_err(|_| TempoPrecompileError::under_overflow());
        }

        if info.reward_recipient == account {
            let holder_balance = self.get_balance(account)?;
            if holder_balance > U256::ZERO {
                let global_reward_per_token = self.get_global_reward_per_token()?;
                let reward_per_token_delta = global_reward_per_token
                    .checked_sub(info.reward_per_token)
                    .ok_or_else(TempoPrecompileError::under_overflow)?;

                if reward_per_token_delta > U256::ZERO {
                    let accrued = holder_balance
                        .checked_mul(reward_per_token_delta)
                        .and_then(|v| v.checked_div(ACC_PRECISION))
                        .ok_or_else(TempoPrecompileError::under_overflow)?;
                    pending = pending
                        .checked_add(accrued)
                        .ok_or_else(TempoPrecompileError::under_overflow)?;
                }
            }
        }

        pending
            .try_into()
            .map_err(|_| TempoPrecompileError::under_overflow())
    }
}

// ===========================================================================
// Precompile dispatch
// ===========================================================================

/// Decoded call variant -- either a TIP-20 token call or a role-management call.
enum TIP20Call {
    TIP20(ITIP20::ITIP20Calls),
    RolesAuth(IRolesAuth::IRolesAuthCalls),
}

/// Selectors outside their official `#[schedule]` window (tip20/dispatch.rs):
/// `logoURI` / `setLogoURI` since T5, EIP-2612 `permit` / `nonces` /
/// `DOMAIN_SEPARATOR` since T2, TIP-1006 `burnAt` / `BURN_AT_ROLE` since T12.
fn selector_is_disabled(spec: crate::tempo::hardfork::TempoHardfork, selector: [u8; 4]) -> bool {
    ((selector == ITIP20::logoURICall::SELECTOR || selector == ITIP20::setLogoURICall::SELECTOR)
        && !spec.is_t5())
        || ((selector == ITIP20::permitCall::SELECTOR
            || selector == ITIP20::noncesCall::SELECTOR
            || selector == ITIP20::DOMAIN_SEPARATORCall::SELECTOR)
            && !spec.is_t2())
        || ((selector == ITIP20::burnAtCall::SELECTOR
            || selector == ITIP20::BURN_AT_ROLECall::SELECTOR)
            && !spec.is_t12())
}

impl TIP20Call {
    fn valid_selector(selector: [u8; 4]) -> bool {
        ITIP20::ITIP20Calls::valid_selector(selector)
            || IRolesAuth::IRolesAuthCalls::valid_selector(selector)
    }

    fn decode(calldata: &[u8]) -> core::result::Result<Self, alloy::sol_types::Error> {
        let selector: [u8; 4] = calldata[..4].try_into().expect("calldata len >= 4");
        let spec = StorageCtx.spec();

        if IRolesAuth::IRolesAuthCalls::valid_selector(selector) {
            decode_precompile_call::<IRolesAuth::IRolesAuthCalls>(calldata, spec)
                .map(Self::RolesAuth)
        } else {
            decode_precompile_call::<ITIP20::ITIP20Calls>(calldata, spec).map(Self::TIP20)
        }
    }
}

impl Precompile for TIP20Token {
    fn call(&mut self, calldata: &[u8], msg_sender: Address) -> PrecompileResult {
        if self.storage.deduct_gas(input_cost(calldata.len())).is_err() {
            // Reservoir is filled in by `tempo_precompile!` from the call input.
            return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, 0));
        }

        // Ensure that the token is initialized (has bytecode). Like official, a failed
        // account load only counts as "uninitialized" before T4.
        let initialized = match self.is_initialized() {
            Ok(initialized) => initialized,
            Err(_) if !self.storage.spec().is_t4() => false,
            Err(err) => return err.into_precompile_result(self.storage.gas_used(), 0),
        };
        if !initialized {
            return TempoPrecompileError::Revert(ITIP20::Uninitialized {}.abi_encode().into())
                .into_precompile_result(self.storage.gas_used(), 0);
        }

        // Fork-gated selectors are rejected before ABI decode, like official `dispatch!`.
        if let Some(&selector) = calldata.first_chunk::<4>() {
            if selector_is_disabled(self.storage.spec(), selector) {
                return unknown_selector(selector, self.storage.gas_used());
            }
        }

        dispatch_call(calldata, TIP20Call::valid_selector, TIP20Call::decode, |call| match call {
            // Metadata functions (no calldata decoding needed)
            TIP20Call::TIP20(ITIP20::ITIP20Calls::name(_)) => {
                metadata::<ITIP20::nameCall>(|| self.name())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::symbol(_)) => {
                metadata::<ITIP20::symbolCall>(|| self.symbol())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::decimals(_)) => {
                metadata::<ITIP20::decimalsCall>(|| self.decimals())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::currency(_)) => {
                metadata::<ITIP20::currencyCall>(|| self.currency())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::logoURI(_)) => {
                metadata::<ITIP20::logoURICall>(|| self.logo_uri())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::totalSupply(_)) => {
                metadata::<ITIP20::totalSupplyCall>(|| self.total_supply())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::supplyCap(_)) => {
                metadata::<ITIP20::supplyCapCall>(|| self.supply_cap())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::transferPolicyId(_)) => {
                metadata::<ITIP20::transferPolicyIdCall>(|| self.transfer_policy_id())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::paused(_)) => {
                metadata::<ITIP20::pausedCall>(|| self.paused())
            }

            // View functions
            TIP20Call::TIP20(ITIP20::ITIP20Calls::balanceOf(call)) => {
                view(call, |c| self.balance_of(c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::allowance(call)) => {
                view(call, |c| self.allowance(c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::quoteToken(call)) => {
                view(call, |_| self.quote_token())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::nextQuoteToken(call)) => {
                view(call, |_| self.next_quote_token())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::PAUSE_ROLE(call)) => {
                view(call, |_| Ok(Self::pause_role()))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::UNPAUSE_ROLE(call)) => {
                view(call, |_| Ok(Self::unpause_role()))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::ISSUER_ROLE(call)) => {
                view(call, |_| Ok(Self::issuer_role()))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::BURN_BLOCKED_ROLE(call)) => {
                view(call, |_| Ok(Self::burn_blocked_role()))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::BURN_AT_ROLE(call)) => {
                view(call, |_| Ok(Self::burn_at_role()))
            }

            // State-changing functions
            TIP20Call::TIP20(ITIP20::ITIP20Calls::transferFrom(call)) => {
                mutate(call, msg_sender, |s, c| self.transfer_from(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::transfer(call)) => {
                mutate(call, msg_sender, |s, c| self.transfer(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::approve(call)) => {
                mutate(call, msg_sender, |s, c| self.approve(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::changeTransferPolicyId(call)) => {
                mutate_void(call, msg_sender, |s, c| {
                    self.change_transfer_policy_id(s, c)
                })
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::setSupplyCap(call)) => {
                mutate_void(call, msg_sender, |s, c| self.set_supply_cap(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::setLogoURI(call)) => {
                mutate_void(call, msg_sender, |s, c| self.set_logo_uri(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::pause(call)) => {
                mutate_void(call, msg_sender, |s, c| self.pause(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::unpause(call)) => {
                mutate_void(call, msg_sender, |s, c| self.unpause(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::setNextQuoteToken(call)) => {
                mutate_void(call, msg_sender, |s, c| self.set_next_quote_token(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::completeQuoteTokenUpdate(call)) => {
                mutate_void(call, msg_sender, |s, c| {
                    self.complete_quote_token_update(s, c)
                })
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::mint(call)) => {
                mutate_void(call, msg_sender, |s, c| self.mint(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::mintWithMemo(call)) => {
                mutate_void(call, msg_sender, |s, c| self.mint_with_memo(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::burn(call)) => {
                mutate_void(call, msg_sender, |s, c| self.burn(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::burnWithMemo(call)) => {
                mutate_void(call, msg_sender, |s, c| self.burn_with_memo(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::burnBlocked(call)) => {
                mutate_void(call, msg_sender, |s, c| self.burn_blocked(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::burnAt(call)) => {
                mutate_void(call, msg_sender, |s, c| self.burn_at(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::transferWithMemo(call)) => {
                mutate_void(call, msg_sender, |s, c| self.transfer_with_memo(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::transferFromWithMemo(call)) => {
                mutate(call, msg_sender, |sender, c| {
                    self.transfer_from_with_memo(sender, c)
                })
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::distributeReward(call)) => {
                mutate_void(call, msg_sender, |s, c| self.distribute_reward(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::setRewardRecipient(call)) => {
                mutate_void(call, msg_sender, |s, c| self.set_reward_recipient(s, c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::claimRewards(call)) => {
                mutate(call, msg_sender, |_, _| self.claim_rewards(msg_sender))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::globalRewardPerToken(call)) => {
                view(call, |_| self.get_global_reward_per_token())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::optedInSupply(call)) => {
                view(call, |_| self.get_opted_in_supply())
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::userRewardInfo(call)) => view(call, |c| {
                self.get_user_reward_info(c.account).map(|info| info.into())
            }),
            TIP20Call::TIP20(ITIP20::ITIP20Calls::getPendingRewards(call)) => {
                view(call, |c| self.get_pending_rewards(c.account))
            }

            // EIP-2612 (T2+, gated in `selector_is_disabled`)
            TIP20Call::TIP20(ITIP20::ITIP20Calls::permit(call)) => {
                mutate_void(call, msg_sender, |_s, c| self.permit(c))
            }
            TIP20Call::TIP20(ITIP20::ITIP20Calls::nonces(call)) => view(call, |c| self.nonces(c)),
            TIP20Call::TIP20(ITIP20::ITIP20Calls::DOMAIN_SEPARATOR(call)) => {
                view(call, |_| self.domain_separator())
            }

            // RolesAuth functions
            TIP20Call::RolesAuth(IRolesAuth::IRolesAuthCalls::hasRole(call)) => {
                view(call, |c| self.has_role(c))
            }
            TIP20Call::RolesAuth(IRolesAuth::IRolesAuthCalls::getRoleAdmin(call)) => {
                view(call, |c| self.get_role_admin(c))
            }
            TIP20Call::RolesAuth(IRolesAuth::IRolesAuthCalls::grantRole(call)) => {
                mutate_void(call, msg_sender, |s, c| self.grant_role(s, c))
            }
            TIP20Call::RolesAuth(IRolesAuth::IRolesAuthCalls::revokeRole(call)) => {
                mutate_void(call, msg_sender, |s, c| self.revoke_role(s, c))
            }
            TIP20Call::RolesAuth(IRolesAuth::IRolesAuthCalls::renounceRole(call)) => {
                mutate_void(call, msg_sender, |s, c| self.renounce_role(s, c))
            }
            TIP20Call::RolesAuth(IRolesAuth::IRolesAuthCalls::setRoleAdmin(call)) => {
                mutate_void(call, msg_sender, |s, c| self.set_role_admin(s, c))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempo::hardfork::TempoHardfork;
    use crate::tempo::precompile::storage::AccessLogProvider;
    use crate::tempo::precompile::test_utils::TestStorageProvider;
    use crate::tempo::precompile::{PATH_USD_ADDRESS, UnknownFunctionSelector};
    use alloy::sol_types::SolCall;

    #[test]
    fn logo_uri_validation_matches_tip1026() {
        for uri in [
            "",
            "https://example.com/logo.svg",
            "HTTP://example.com/logo.png",
            "ipfs://bafybeigdyrzt",
            "data:image/svg+xml;base64,PHN2Zz4=",
        ] {
            assert!(TIP20Token::validate_logo_uri(uri).is_ok(), "{uri}");
        }
        for uri in [
            "javascript:alert(1)",
            "example.com/logo.png",
            "1https://example.com/logo.png",
        ] {
            assert!(TIP20Token::validate_logo_uri(uri).is_err(), "{uri}");
        }
        assert!(
            TIP20Token::validate_logo_uri(&format!(
                "https:{}",
                "a".repeat(TIP20Token::MAX_LOGO_URI_BYTES - 6)
            ))
            .is_ok()
        );
        assert!(
            TIP20Token::validate_logo_uri(&format!(
                "https:{}",
                "a".repeat(TIP20Token::MAX_LOGO_URI_BYTES - 5)
            ))
            .is_err()
        );
    }

    /// PATH_USD with `admin` as default admin and issuer.
    fn burn_test_token(admin: Address) -> TIP20Token {
        let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
        token
            .initialize(Address::ZERO, "Path USD", "pathUSD", "USD", PATH_USD_ADDRESS, admin)
            .unwrap();
        grant(&mut token, admin, *ISSUER_ROLE, admin);
        token
    }

    fn grant(token: &mut TIP20Token, admin: Address, role: B256, account: Address) {
        token
            .grant_role(admin, IRolesAuth::grantRoleCall { role, account })
            .unwrap();
    }

    fn revert(error: impl SolError) -> TempoPrecompileError {
        TempoPrecompileError::Revert(error.abi_encode().into())
    }

    // Ported from official v1.16.0 tip20/mod.rs `burn_at_selectors_activate_at_t12`.
    #[test]
    fn burn_at_selectors_activate_at_t12() {
        let admin = Address::repeat_byte(0xa1);
        for spec in [TempoHardfork::T11, TempoHardfork::T12] {
            let mut provider = TestStorageProvider::new(spec);
            StorageCtx::enter(&mut provider, || {
                let mut token = burn_test_token(admin);
                grant(&mut token, admin, *BURN_AT_ROLE, admin);
                token
                    .mint(admin, ITIP20::mintCall { to: admin, amount: U256::from(10) })
                    .unwrap();
                let role = token
                    .call(&ITIP20::BURN_AT_ROLECall {}.abi_encode(), admin)
                    .unwrap();
                let burn = token
                    .call(
                        &ITIP20::burnAtCall { from: admin, amount: U256::ONE }.abi_encode(),
                        admin,
                    )
                    .unwrap();
                if spec.is_t12() {
                    assert!(role.is_success());
                    assert_eq!(
                        ITIP20::BURN_AT_ROLECall::abi_decode_returns(&role.bytes).unwrap(),
                        keccak256("BURN_AT_ROLE")
                    );
                    assert!(burn.is_success());
                    assert_eq!(token.get_balance(admin).unwrap(), U256::from(9));
                } else {
                    for output in [role, burn] {
                        assert!(output.status.is_revert());
                        UnknownFunctionSelector::abi_decode(&output.bytes).unwrap();
                    }
                    assert_eq!(token.get_balance(admin).unwrap(), U256::from(10));
                    assert_eq!(token.total_supply().unwrap(), U256::from(10));
                }
            });
        }
    }

    // Ported from official v1.16.0 `burn_at_requires_its_own_role_and_respects_pause`.
    #[test]
    fn burn_at_requires_its_own_role_and_respects_pause() {
        let admin = Address::repeat_byte(0xa2);
        let burner = Address::repeat_byte(0xb2);
        let mut provider = TestStorageProvider::new(TempoHardfork::T12);
        StorageCtx::enter(&mut provider, || {
            let mut token = burn_test_token(admin);
            grant(&mut token, admin, *BURN_BLOCKED_ROLE, burner);
            grant(&mut token, admin, *PAUSE_ROLE, admin);
            grant(&mut token, admin, *UNPAUSE_ROLE, admin);
            token
                .mint(admin, ITIP20::mintCall { to: admin, amount: U256::from(10) })
                .unwrap();
            let call = ITIP20::burnAtCall { from: admin, amount: U256::ZERO };
            // Neither the issuer nor the blocked-burn role grants arbitrary burning authority.
            for caller in [admin, burner] {
                assert_eq!(
                    token.burn_at(caller, call.clone()),
                    Err(revert(IRolesAuth::Unauthorized {}))
                );
            }
            grant(&mut token, admin, *BURN_AT_ROLE, burner);
            token.burn_at(burner, call.clone()).unwrap();
            token.pause(admin, ITIP20::pauseCall {}).unwrap();
            assert_eq!(
                token.burn_at(burner, call.clone()),
                Err(revert(ITIP20::ContractPaused {}))
            );
            token.unpause(admin, ITIP20::unpauseCall {}).unwrap();
            token
                .revoke_role(
                    admin,
                    IRolesAuth::revokeRoleCall { role: *BURN_AT_ROLE, account: burner },
                )
                .unwrap();
            assert_eq!(
                token.burn_at(burner, call),
                Err(revert(IRolesAuth::Unauthorized {}))
            );
            assert_eq!(token.get_balance(admin).unwrap(), U256::from(10));
            assert_eq!(token.total_supply().unwrap(), U256::from(10));
        });
    }

    // Ported from official v1.16.0 `burn_at_ignores_policy_and_emits_caller_and_holder`.
    #[test]
    fn burn_at_ignores_policy_and_emits_caller_and_holder() {
        use alloy::sol_types::SolEvent;
        use crate::tempo::precompile::tip403_registry::{ALLOW_ALL_POLICY_ID, REJECT_ALL_POLICY_ID};

        let admin = Address::repeat_byte(0xa3);
        let holder = Address::repeat_byte(0xc3);
        let burner = Address::repeat_byte(0xb3);
        for policy in [ALLOW_ALL_POLICY_ID, REJECT_ALL_POLICY_ID] {
            let mut provider = TestStorageProvider::new(TempoHardfork::T12);
            StorageCtx::enter(&mut provider, || {
                let mut token = burn_test_token(admin);
                grant(&mut token, admin, *BURN_AT_ROLE, burner);
                token
                    .mint(admin, ITIP20::mintCall { to: holder, amount: U256::from(100) })
                    .unwrap();
                token
                    .change_transfer_policy_id(
                        admin,
                        ITIP20::changeTransferPolicyIdCall { newPolicyId: policy },
                    )
                    .unwrap();
            });
            for amount in [U256::ZERO, U256::from(100)] {
                let before = provider.events(PATH_USD_ADDRESS).len();
                StorageCtx::enter(&mut provider, || {
                    let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
                    token
                        .burn_at(burner, ITIP20::burnAtCall { from: holder, amount })
                        .unwrap();
                    assert_eq!(token.get_balance(holder).unwrap(), U256::from(100) - amount);
                    assert_eq!(token.total_supply().unwrap(), U256::from(100) - amount);
                });
                assert_eq!(
                    &provider.events(PATH_USD_ADDRESS)[before..],
                    &[
                        ITIP20::Transfer { from: holder, to: Address::ZERO, amount }
                            .encode_log_data(),
                        ITIP20::BurnAt { burner, from: holder, amount }.encode_log_data(),
                    ]
                );
            }
            StorageCtx::enter(&mut provider, || {
                let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
                assert_eq!(
                    token.burn_at(burner, ITIP20::burnAtCall { from: holder, amount: U256::ONE }),
                    Err(revert(ITIP20::InsufficientBalance {
                        available: U256::ZERO,
                        required: U256::ONE,
                        token: PATH_USD_ADDRESS,
                    })),
                );
            });
        }
    }

    // Ported from official v1.16.0
    // `burn_at_charges_the_holder_access_key_and_resets_periodic_limits`.
    #[test]
    fn burn_at_charges_the_holder_access_key_and_resets_periodic_limits() {
        use alloy::sol_types::SolEvent;
        use crate::tempo::precompile::account_keychain::{AccountKeychain, IAccountKeychain};
        use crate::tempo::precompile::ACCOUNT_KEYCHAIN_ADDRESS;

        let admin = Address::repeat_byte(0xa7);
        let holder = Address::repeat_byte(0xc7);
        let bridge = Address::repeat_byte(0xb7);
        let key = Address::repeat_byte(0xd7);
        let mut provider = TestStorageProvider::new(TempoHardfork::T12);
        provider.set_timestamp(U256::from(1000));
        StorageCtx::enter(&mut provider, || {
            let mut token = burn_test_token(admin);
            grant(&mut token, admin, *BURN_AT_ROLE, bridge);
            token
                .mint(admin, ITIP20::mintCall { to: holder, amount: U256::from(300) })
                .unwrap();
            token
                .mint(admin, ITIP20::mintCall { to: bridge, amount: U256::from(200) })
                .unwrap();
            let mut keychain = AccountKeychain::new();
            keychain.initialize().unwrap();
            keychain.set_tx_origin(holder).unwrap();
            keychain
                .authorize_key_with_restrictions(
                    holder,
                    key,
                    IAccountKeychain::SignatureType::Secp256k1,
                    IAccountKeychain::KeyRestrictions {
                        expiry: u64::MAX,
                        enforceLimits: true,
                        limits: vec![IAccountKeychain::TokenLimit {
                            token: PATH_USD_ADDRESS,
                            amount: U256::from(100),
                            period: 60,
                        }],
                        allowAnyCalls: true,
                        allowedCalls: vec![],
                    },
                    None,
                )
                .unwrap();
            keychain.set_transaction_key(key).unwrap();
        });

        let before = provider.events(ACCOUNT_KEYCHAIN_ADDRESS).len();
        StorageCtx::enter(&mut provider, || {
            TIP20Token::from_address_unchecked(PATH_USD_ADDRESS)
                .burn_at(bridge, ITIP20::burnAtCall { from: holder, amount: U256::from(100) })
                .unwrap();
        });
        assert_eq!(
            &provider.events(ACCOUNT_KEYCHAIN_ADDRESS)[before..],
            &[IAccountKeychain::AccessKeySpend {
                account: holder,
                publicKey: key,
                token: PATH_USD_ADDRESS,
                amount: U256::from(100),
                remainingLimit: U256::ZERO,
            }
            .encode_log_data()]
        );

        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            assert_eq!(
                token.burn_at(bridge, ITIP20::burnAtCall { from: holder, amount: U256::ONE }),
                Err(revert(IAccountKeychain::SpendingLimitExceeded {}))
            );
            // Burning a different account must not charge the transaction origin's exhausted limit.
            token
                .burn_at(bridge, ITIP20::burnAtCall { from: bridge, amount: U256::from(200) })
                .unwrap();
        });

        provider.set_timestamp(U256::from(1060));
        StorageCtx::enter(&mut provider, || {
            TIP20Token::from_address_unchecked(PATH_USD_ADDRESS)
                .burn_at(bridge, ITIP20::burnAtCall { from: holder, amount: U256::from(40) })
                .unwrap();
            assert_eq!(
                AccountKeychain::new()
                    .get_remaining_limit(IAccountKeychain::getRemainingLimitCall {
                        account: holder,
                        keyId: key,
                        token: PATH_USD_ADDRESS,
                    })
                    .unwrap(),
                U256::from(60)
            );
        });
    }

    // Ported from official v1.16.0 `burn_at_and_burn_blocked_share_protected_addresses`.
    #[test]
    fn burn_at_and_burn_blocked_share_protected_addresses() {
        use crate::tempo::precompile::tip403_registry::REJECT_ALL_POLICY_ID;
        use alloy::primitives::address;

        let admin = Address::repeat_byte(0xa4);
        let mut provider = TestStorageProvider::new(TempoHardfork::T12);
        StorageCtx::enter(&mut provider, || {
            let mut token = burn_test_token(admin);
            grant(&mut token, admin, *BURN_AT_ROLE, admin);
            grant(&mut token, admin, *BURN_BLOCKED_ROLE, admin);
            token
                .change_transfer_policy_id(
                    admin,
                    ITIP20::changeTransferPolicyIdCall { newPolicyId: REJECT_ALL_POLICY_ID },
                )
                .unwrap();
            for from in [
                PATH_USD_ADDRESS,
                TIP_FEE_MANAGER_ADDRESS,
                STABLECOIN_DEX_ADDRESS,
                super::super::TIP20_CHANNEL_RESERVE_ADDRESS,
                RECEIVE_POLICY_GUARD_ADDRESS,
                // The entire reserved prefix, including undeployed portals and the zero suffix.
                address!("5AD0000000000000000000000000000000000000"),
                address!("5AD0000000000000000000000000000000000001"),
                address!("5AD000000000000000000000ffffffffffffffff"),
            ] {
                for amount in [U256::ZERO, U256::ONE] {
                    assert_eq!(
                        token.burn_at(admin, ITIP20::burnAtCall { from, amount }),
                        Err(revert(ITIP20::ProtectedAddress {})),
                        "{from}"
                    );
                    assert_eq!(
                        token.burn_blocked(admin, ITIP20::burnBlockedCall { from, amount }),
                        Err(revert(ITIP20::ProtectedAddress {})),
                        "{from}"
                    );
                }
            }
            // Adjacent prefixes are ordinary balances, not protected protocol custody.
            token
                .burn_at(
                    admin,
                    ITIP20::burnAtCall {
                        from: address!("5AD0000000000000000000010000000000000001"),
                        amount: U256::ZERO,
                    },
                )
                .unwrap();
        });
    }

    // Ported from official v1.16.0 `burn_blocked_portal_protection_preserves_pre_t12_behavior`.
    #[test]
    fn burn_blocked_portal_protection_preserves_pre_t12_behavior() {
        use crate::tempo::precompile::tip403_registry::REJECT_ALL_POLICY_ID;
        use alloy::primitives::address;

        let admin = Address::repeat_byte(0xa5);
        let portal = address!("5AD0000000000000000000000000000000000001");
        for spec in [TempoHardfork::T11, TempoHardfork::T12] {
            let mut provider = TestStorageProvider::new(spec);
            StorageCtx::enter(&mut provider, || {
                let mut token = burn_test_token(admin);
                grant(&mut token, admin, *BURN_BLOCKED_ROLE, admin);
                token
                    .mint(admin, ITIP20::mintCall { to: portal, amount: U256::from(10) })
                    .unwrap();
                token
                    .change_transfer_policy_id(
                        admin,
                        ITIP20::changeTransferPolicyIdCall { newPolicyId: REJECT_ALL_POLICY_ID },
                    )
                    .unwrap();
                let result = token
                    .burn_blocked(admin, ITIP20::burnBlockedCall { from: portal, amount: U256::ONE });
                if spec.is_t12() {
                    assert_eq!(result, Err(revert(ITIP20::ProtectedAddress {})));
                    assert_eq!(token.get_balance(portal).unwrap(), U256::from(10));
                } else {
                    result.unwrap();
                    assert_eq!(token.get_balance(portal).unwrap(), U256::from(9));
                }
            });
        }
    }

    #[test]
    fn logo_uri_selectors_activate_at_t5_and_reuse_slot_5() {
        let admin = Address::repeat_byte(0xaa);
        let uri = "https://example.com/logo.svg";
        let mut provider = TestStorageProvider::new(TempoHardfork::T4);

        StorageCtx::enter(&mut provider, || {
            TIP20Token::from_address_unchecked(PATH_USD_ADDRESS).initialize(
                Address::ZERO,
                "Path USD",
                "pathUSD",
                "USD",
                PATH_USD_ADDRESS,
                admin,
            )
        })
        .unwrap();

        let pre_t5 = StorageCtx::enter(&mut provider, || {
            TIP20Token::from_address_unchecked(PATH_USD_ADDRESS)
                .call(&ITIP20::logoURICall {}.abi_encode(), admin)
        })
        .unwrap();
        assert!(pre_t5.status.is_revert());
        assert_eq!(
            provider.storage(PATH_USD_ADDRESS, U256::from(5)),
            U256::ZERO
        );

        provider.set_spec(TempoHardfork::T5);
        let set_result = StorageCtx::enter(&mut provider, || {
            TIP20Token::from_address_unchecked(PATH_USD_ADDRESS).call(
                &ITIP20::setLogoURICall {
                    newLogoURI: uri.to_string(),
                }
                .abi_encode(),
                admin,
            )
        })
        .unwrap();
        assert!(set_result.is_success());

        let view_result = StorageCtx::enter(&mut provider, || {
            TIP20Token::from_address_unchecked(PATH_USD_ADDRESS)
                .call(&ITIP20::logoURICall {}.abi_encode(), admin)
        })
        .unwrap();
        assert!(view_result.is_success());
        assert_eq!(String::abi_decode(&view_result.bytes).unwrap(), uri);
    }

    #[test]
    fn fork_gated_selectors_are_unknown_before_activation_even_if_malformed() {
        let admin = Address::repeat_byte(0xab);
        let malformed = |selector: [u8; 4]| [selector.as_slice(), &[0xff; 10]].concat();
        let permit = ITIP20::permitCall {
            owner: admin,
            spender: admin,
            value: U256::ONE,
            deadline: U256::MAX,
            v: 27,
            r: B256::ZERO,
            s: B256::ZERO,
        }
        .abi_encode();
        let gated: [(TempoHardfork, Vec<u8>); 7] = [
            (TempoHardfork::T2, permit),
            (TempoHardfork::T2, malformed(ITIP20::permitCall::SELECTOR)),
            (
                TempoHardfork::T2,
                ITIP20::noncesCall { owner: admin }.abi_encode(),
            ),
            (
                TempoHardfork::T2,
                ITIP20::DOMAIN_SEPARATORCall {}.abi_encode(),
            ),
            (TempoHardfork::T5, ITIP20::logoURICall {}.abi_encode()),
            (
                TempoHardfork::T5,
                malformed(ITIP20::setLogoURICall::SELECTOR),
            ),
            (TempoHardfork::T2, malformed(ITIP20::noncesCall::SELECTOR)),
        ];

        for (activation, calldata) in gated {
            let selector: [u8; 4] = calldata[..4].try_into().unwrap();
            let mut provider = TestStorageProvider::new(TempoHardfork::T1C);
            StorageCtx::enter(&mut provider, || {
                TIP20Token::from_address_unchecked(PATH_USD_ADDRESS).initialize(
                    Address::ZERO,
                    "Path USD",
                    "pathUSD",
                    "USD",
                    PATH_USD_ADDRESS,
                    admin,
                )
            })
            .unwrap();

            for spec in [TempoHardfork::T1C, TempoHardfork::T4] {
                provider.set_spec(spec);
                let output = StorageCtx::enter(&mut provider, || {
                    TIP20Token::from_address_unchecked(PATH_USD_ADDRESS).call(&calldata, admin)
                })
                .unwrap();
                if spec >= activation {
                    continue;
                }
                assert!(output.status.is_revert(), "{selector:?} at {spec:?}");
                assert_eq!(
                    UnknownFunctionSelector::abi_decode(&output.bytes)
                        .unwrap()
                        .selector,
                    selector,
                    "{spec:?}"
                );
            }
        }

        // Active selectors dispatch normally.
        let mut provider = TestStorageProvider::new(TempoHardfork::T2);
        let nonce = StorageCtx::enter(&mut provider, || {
            TIP20Token::from_address_unchecked(PATH_USD_ADDRESS).initialize(
                Address::ZERO,
                "Path USD",
                "pathUSD",
                "USD",
                PATH_USD_ADDRESS,
                admin,
            )?;
            Ok::<_, TempoPrecompileError>(
                TIP20Token::from_address_unchecked(PATH_USD_ADDRESS)
                    .call(&ITIP20::noncesCall { owner: admin }.abi_encode(), admin),
            )
        })
        .unwrap()
        .unwrap();
        assert!(nonce.is_success());
        assert_eq!(U256::abi_decode(&nonce.bytes).unwrap(), U256::ZERO);
    }

    #[test]
    fn system_transfer_from_rejects_unlisted_caller_from_t5() {
        let mut provider = TestStorageProvider::new(TempoHardfork::T5);
        let payer = Address::repeat_byte(0x11);
        let unlisted = Address::repeat_byte(0x22);

        let result = StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            token.set_balance(payer, U256::from(10))?;
            token.transfer_policy_id.write(1)?;
            token.system_transfer_from(unlisted, payer, U256::ONE)
        });

        assert!(matches!(result, Err(TempoPrecompileError::Revert(_))));
    }

    #[test]
    fn system_transfer_from_allows_implicit_caller_at_t5() {
        let mut provider = TestStorageProvider::new(TempoHardfork::T5);
        let payer = Address::repeat_byte(0x33);

        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            token.set_balance(payer, U256::from(10))?;
            token.transfer_policy_id.write(1)?;
            token.system_transfer_from(STABLECOIN_DEX_ADDRESS, payer, U256::from(4))?;
            assert_eq!(token.get_balance(payer)?, U256::from(6));
            assert_eq!(token.get_balance(STABLECOIN_DEX_ADDRESS)?, U256::from(4));
            Result::<()>::Ok(())
        })
        .unwrap();
    }

    #[test]
    fn system_transfer_from_preserves_pre_t5_unlisted_behavior() {
        let mut provider = TestStorageProvider::new(TempoHardfork::T4);
        let payer = Address::repeat_byte(0x44);
        let unlisted = Address::repeat_byte(0x55);

        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            token.set_balance(payer, U256::from(10))?;
            token.transfer_policy_id.write(1)?;
            token.system_transfer_from(unlisted, payer, U256::from(3))?;
            assert_eq!(token.get_balance(payer)?, U256::from(7));
            assert_eq!(token.get_balance(unlisted)?, U256::from(3));
            Result::<()>::Ok(())
        })
        .unwrap();
    }

    #[test]
    fn burn_checks_paused_before_issuer_role_from_t3() {
        let issuer = Address::repeat_byte(0x61);
        let outsider = Address::repeat_byte(0x62);
        let burn = |spec, paused: bool, caller: Address| {
            let mut provider = TestStorageProvider::new(spec);
            StorageCtx::enter(&mut provider, || {
                let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
                token.transfer_policy_id.write(1)?;
                token.grant_role_internal(issuer, *ISSUER_ROLE)?;
                token.set_balance(issuer, U256::from(10))?;
                token.set_total_supply(U256::from(10))?;
                token.paused.write(paused)?;
                token.burn(caller, ITIP20::burnCall { amount: U256::ONE })
            })
        };
        let revert_data = |result: Result<()>| match result {
            Err(TempoPrecompileError::Revert(data)) => Some(data.to_vec()),
            _ => None,
        };
        let paused = Some(ITIP20::ContractPaused {}.abi_encode());
        let unauthorized = Some(IRolesAuth::Unauthorized {}.abi_encode());

        // T3+: paused takes precedence over the issuer role check.
        assert_eq!(revert_data(burn(TempoHardfork::T3, true, outsider)), paused);
        assert_eq!(revert_data(burn(TempoHardfork::T3, true, issuer)), paused);
        assert_eq!(
            revert_data(burn(TempoHardfork::T3, false, outsider)),
            unauthorized
        );
        assert!(burn(TempoHardfork::T3, false, issuer).is_ok());
        // Pre-T3: burn ignores the paused flag.
        assert_eq!(
            revert_data(burn(TempoHardfork::T2, true, outsider)),
            unauthorized
        );
        assert!(burn(TempoHardfork::T2, true, issuer).is_ok());
    }

    #[test]
    fn is_initialized_error_is_returned_from_t4() {
        let call = |spec| {
            let mut provider = AccessLogProvider::new(spec);
            // Covers the 6 gas input cost but not the cold account load.
            provider.inner.set_gas_limit(60);
            StorageCtx::enter(&mut provider, || {
                TIP20Token::from_address_unchecked(PATH_USD_ADDRESS)
                    .call(&ITIP20::totalSupplyCall {}.abi_encode(), Address::ZERO)
            })
        };

        let pre_t4 = call(TempoHardfork::T3).unwrap();
        assert!(pre_t4.status.is_revert());
        assert_eq!(pre_t4.bytes, ITIP20::Uninitialized {}.abi_encode());
        assert!(matches!(
            call(TempoHardfork::T4),
            Ok(ref output) if output.status == revm::precompile::PrecompileStatus::Halt(revm::precompile::PrecompileHalt::OutOfGas)
        ));
    }

    #[test]
    fn mint_overflows_revert_like_official() {
        let issuer = Address::repeat_byte(0x63);
        let holder = Address::repeat_byte(0x64);
        let mint = |total_supply: U256, holder_balance: U256, amount: U256| {
            let mut provider = TestStorageProvider::new(TempoHardfork::T2);
            StorageCtx::enter(&mut provider, || {
                let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
                token.transfer_policy_id.write(1)?;
                token.supply_cap.write(U256::MAX)?;
                token.grant_role_internal(issuer, *ISSUER_ROLE)?;
                token.set_total_supply(total_supply)?;
                token.set_balance(holder, holder_balance)?;
                token.mint(issuer, ITIP20::mintCall { to: holder, amount })
            })
        };

        // totalSupply + amount overflows: Panic(0x11).
        assert_eq!(
            mint(U256::ONE, U256::ZERO, U256::MAX).unwrap_err(),
            TempoPrecompileError::under_overflow()
        );
        // Recipient balance overflows: official `increment_balance` maps it to
        // SupplyCapExceeded.
        assert_eq!(
            mint(U256::ZERO, U256::MAX, U256::ONE).unwrap_err(),
            TempoPrecompileError::Revert(ITIP20::SupplyCapExceeded {}.abi_encode().into())
        );
    }

    #[test]
    fn permit_rejects_high_s_signature() {
        use alloy::consensus::crypto::SECP256K1N_HALF;
        use secp256k1::{Message, SECP256K1, SecretKey};

        let secret = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let owner = Address::from_raw_public_key(
            &secret.public_key(SECP256K1).serialize_uncompressed()[1..],
        );
        let spender = Address::repeat_byte(0x77);
        let value = U256::from(5);
        let mut provider = TestStorageProvider::new(TempoHardfork::T2);

        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            let struct_hash = keccak256(
                (
                    keccak256(
                        b"Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)",
                    ),
                    owner,
                    spender,
                    value,
                    U256::ZERO,
                    U256::MAX,
                )
                    .abi_encode(),
            );
            let digest = keccak256(
                [
                    &[0x19, 0x01],
                    token.domain_separator()?.as_slice(),
                    struct_hash.as_slice(),
                ]
                .concat(),
            );
            let (recid, sig) = SECP256K1
                .sign_ecdsa_recoverable(&Message::from_digest(digest.0), &secret)
                .serialize_compact();
            let v = 27 + i32::from(recid) as u8;
            let r = B256::from_slice(&sig[..32]);
            let s = U256::from_be_slice(&sig[32..]);
            assert!(s <= SECP256K1N_HALF);
            let permit = |v: u8, s: U256| ITIP20::permitCall {
                owner,
                spender,
                value,
                deadline: U256::MAX,
                v,
                r,
                s: s.into(),
            };

            // Malleated (r, n - s, flipped v) recovers the same key but must be rejected.
            let secp256k1_n = SECP256K1N_HALF * U256::from(2) + U256::ONE;
            let high_s = token.permit(permit(55 - v, secp256k1_n - s));
            assert!(matches!(
                high_s,
                Err(TempoPrecompileError::Revert(data))
                    if data.as_ref() == ITIP20::InvalidSignature {}.abi_encode().as_slice()
            ));
            assert_eq!(token.permit_nonces[owner].read()?, U256::ZERO);
            assert_eq!(token.get_allowance(owner, spender)?, U256::ZERO);

            // A valid root signature must fail once this owner has migrated.
            let mut t14_provider=TestStorageProvider::new(TempoHardfork::T14);
            let _scope=crate::tempo::commitment::enter(move |account|Ok(if account==owner { B256::repeat_byte(1) }else{B256::ZERO}));
            StorageCtx::enter(&mut t14_provider,|| -> Result<()> {
                let mut t14_token=TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
                assert_eq!(t14_token.permit(permit(v,s)),Err(TempoPrecompileError::Revert(ITIP20::RootKeyRetired{account:owner}.abi_encode().into())));
                assert_eq!(t14_token.permit_nonces[owner].read()?,U256::ZERO);
                assert_eq!(t14_token.get_allowance(owner,spender)?,U256::ZERO);
                Ok(())
            })?;
            token.permit(permit(v, s))?;
            assert_eq!(token.permit_nonces[owner].read()?, U256::ONE);
            assert_eq!(token.get_allowance(owner, spender)?, value);
            Result::<()>::Ok(())
        })
        .unwrap();
    }

    #[test]
    fn explicit_reward_configuration_becomes_noop_at_t7() {
        let holder = Address::repeat_byte(0x66);
        let recipient = Address::repeat_byte(0x67);
        let mut provider = TestStorageProvider::new(TempoHardfork::T6);

        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            token.paused.write(true)?;
            assert!(
                token
                    .distribute_reward(holder, ITIP20::distributeRewardCall { amount: U256::ONE })
                    .is_err()
            );
            assert!(
                token
                    .set_reward_recipient(holder, ITIP20::setRewardRecipientCall { recipient })
                    .is_err()
            );
            Result::<()>::Ok(())
        })
        .unwrap();

        provider.set_spec(TempoHardfork::T7);
        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            token.distribute_reward(holder, ITIP20::distributeRewardCall { amount: U256::ONE })?;
            token.set_reward_recipient(holder, ITIP20::setRewardRecipientCall { recipient })?;
            assert_eq!(
                token.get_user_reward_info(holder)?,
                UserRewardInfo::default()
            );
            assert_eq!(token.get_global_reward_per_token()?, U256::ZERO);
            Result::<()>::Ok(())
        })
        .unwrap();
    }

    #[test]
    fn t8_rewards_expose_and_claim_only_settled_balance() {
        let holder = Address::repeat_byte(0x71);
        let settled = U256::from(30u64);
        let holder_balance = U256::from(100u64);
        let contract_balance = U256::from(50u64);
        let mut provider = TestStorageProvider::new(TempoHardfork::T7);

        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            token.transfer_policy_id.write(1)?;
            token.set_balance(holder, holder_balance)?;
            token.set_balance(token.address, contract_balance)?;
            token.global_reward_per_token.write(ACC_PRECISION)?;
            token.opted_in_supply.write(holder_balance.to::<u128>())?;
            token.user_reward_info[holder].write(UserRewardInfo {
                reward_recipient: holder,
                reward_per_token: U256::ZERO,
                reward_balance: settled,
            })?;
            assert_eq!(token.get_pending_rewards(holder)?, 130);
            Result::<()>::Ok(())
        })
        .unwrap();

        provider.set_spec(TempoHardfork::T8);
        StorageCtx::enter(&mut provider, || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            assert_eq!(token.get_pending_rewards(holder)?, settled.to::<u128>());
            assert_eq!(token.update_rewards(holder)?, Address::ZERO);
            assert_eq!(
                token.get_user_reward_info(holder)?,
                UserRewardInfo {
                    reward_recipient: holder,
                    reward_per_token: U256::ZERO,
                    reward_balance: settled,
                }
            );

            assert_eq!(token.claim_rewards(holder)?, settled);
            assert_eq!(token.get_balance(holder)?, holder_balance + settled);
            assert_eq!(
                token.get_balance(token.address)?,
                contract_balance - settled
            );
            assert_eq!(token.get_opted_in_supply()?, holder_balance.to::<u128>());
            assert_eq!(token.get_pending_rewards(holder)?, 0);
            Result::<()>::Ok(())
        })
        .unwrap();
    }
}
