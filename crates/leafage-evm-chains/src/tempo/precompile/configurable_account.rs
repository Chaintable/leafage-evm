//! Configurable account management (TIP-1107 and TIP-1113).
use super::{
    decode_precompile_call, dispatch_call,
    error::{Result, TempoPrecompileError},
    input_cost, mutate, mutate_void,
    storage::{ConfigCommitmentWriteGas, StorageCtx},
    view, Precompile,
};
use crate::tempo::{address::TempoAddressExt, hardfork::TempoHardfork};
use alloy::primitives::IntoLogData;
use alloy::{
    primitives::{Address, B256, KECCAK256_EMPTY, U256},
    sol_types::SolInterface,
};
use revm::precompile::{PrecompileHalt, PrecompileOutput, PrecompileResult, Precompiles};
use tempo_contracts::precompiles::{
    ConfigurableAccountError, ConfigurableAccountEvent, IConfigurableAccount,
    CONFIGURABLE_ACCOUNT_ADDRESS,
};
pub use tempo_primitives::account::{CONFIGURABLE_ACCOUNT_CODE, CONFIGURABLE_ACCOUNT_CODE_HASH};
use tempo_primitives::transaction::{
    configurable_account::CONFIGURABLE_ACCOUNT_UPGRADE_DOMAIN, ConfigurableAccountConfig,
    ConfigurableAccountConfigError, ConfigurableAccountOwner,
};

pub fn valid_account(account: Address, spec: TempoHardfork) -> bool {
    !account.is_zero()
        && !account.is_virtual()
        && !account.is_precompile(spec)
        && account.zone_portal_id().is_none()
        && !Precompiles::new(revm::primitives::hardfork::SpecId::from(spec).into())
            .contains(&account)
}

pub struct ConfigurableAccount {
    storage: StorageCtx,
}

impl ConfigurableAccount {
    pub fn new() -> Self {
        Self {
            storage: StorageCtx,
        }
    }

    fn emit_event(&mut self, event: ConfigurableAccountEvent) -> Result<()> {
        self.storage
            .emit_event(CONFIGURABLE_ACCOUNT_ADDRESS, event.into_log_data())
    }
    fn authority(&self, slot: u64) -> Result<Address> {
        Ok(Address::from_word(
            self.storage
                .tload(CONFIGURABLE_ACCOUNT_ADDRESS, U256::from(slot))?
                .into(),
        ))
    }
    /// Seeds only the direct outer owner-quorum authority, never a delegate or sponsor, and
    /// whether the transaction may migrate its sender.
    pub fn set_authority(
        &mut self,
        origin: Address,
        directly_authorized: Address,
        upgrade_eligibility: UpgradeEligibility,
    ) -> Result<()> {
        self.storage.tstore(
            CONFIGURABLE_ACCOUNT_ADDRESS,
            U256::ZERO,
            U256::from_be_bytes(origin.into_word().0),
        )?;
        self.storage.tstore(
            CONFIGURABLE_ACCOUNT_ADDRESS,
            U256::ONE,
            U256::from_be_bytes(directly_authorized.into_word().0),
        )?;
        self.storage.tstore(
            CONFIGURABLE_ACCOUNT_ADDRESS,
            U256::from(2),
            U256::from(upgrade_eligibility as u8),
        )
    }

    fn derive_account(
        &mut self,
        salt: B256,
        threshold: u8,
        owners: &[IConfigurableAccount::ConfigurableAccountOwner],
    ) -> Result<Address> {
        let config = config(salt, 0, threshold, owners);
        // Reject an invalid configuration before charging the derivation gas.
        config.validate()?;
        self.storage.deduct_gas(
            config
                .derivation_gas()
                .ok_or(TempoPrecompileError::OutOfGas)?,
        )?;
        let account = config.derive_account()?;
        if !valid_account(account, self.storage.spec()) {
            return Err(ConfigurableAccountError::invalid_account().into());
        }
        Ok(account)
    }

    fn get_config_commitment(&self, account: Address) -> Result<B256> {
        self.storage.config_commitment(account)
    }

    fn update_config(
        &mut self,
        sender: Address,
        current: &IConfigurableAccount::ConfigurableAccountConfig,
        threshold: u8,
        owners: Vec<IConfigurableAccount::ConfigurableAccountOwner>,
    ) -> Result<()> {
        // The wrapper rejects delegatecall. `directly_authorized_account` is seeded only with the
        // account of the transaction's outer owner quorum, which validation binds to the
        // transaction caller, so a match with `sender` already implies `sender` is the origin.
        if sender.is_zero() || self.authority(1)? != sender {
            return Err(
                ConfigurableAccountError::unauthorized_configurable_account_caller().into(),
            );
        }
        let current = config(
            current.salt,
            current.version,
            current.threshold,
            &current.owners,
        );
        let stored = self.get_config_commitment(sender)?;
        // `current` is not validated: only validated configurations are stored, so an invalid one
        // cannot match the stored hash and is rejected as stale.
        let hash = self.storage.keccak256(
            &current
                .commitment_preimage()
                .map_err(|_| ConfigurableAccountError::invalid_config())?,
        )?;
        if stored != hash {
            return Err(ConfigurableAccountError::invalid_config().into());
        }
        let version = current
            .version
            .checked_add(1)
            .ok_or_else(ConfigurableAccountError::invalid_config)?;
        let next = config(current.salt, version, threshold, &owners);
        next.validate_for_account(sender)?;
        let hash = self.storage.keccak256(&next.commitment_preimage()?)?;
        if hash.is_zero() {
            return Err(ConfigurableAccountError::invalid_config().into());
        }
        self.storage
            .set_config_commitment(sender, hash, ConfigCommitmentWriteGas::Precompile)?;
        self.emit_event(
            ConfigurableAccountEvent::configurable_account_config_updated(
                sender, next.salt, version, threshold, owners,
            ),
        )
    }

    /// Installs a version-one configuration for `sender`, an EOA that signed with its root key.
    ///
    /// Checks fail in TIP-1113's order, so the first failing condition decides the error. The
    /// root key may also be listed as an owner.
    fn upgrade_account(
        &mut self,
        sender: Address,
        threshold: u8,
        owners: Vec<IConfigurableAccount::ConfigurableAccountOwner>,
    ) -> Result<B256> {
        // Only the transaction's own sender may migrate itself.
        if self.authority(0)? != sender {
            return Err(ConfigurableAccountError::upgrade_must_be_direct_call().into());
        }
        match self
            .storage
            .tload(CONFIGURABLE_ACCOUNT_ADDRESS, U256::from(2))?
            .saturating_to::<u8>()
        {
            0 => {
                return Err(ConfigurableAccountError::upgrade_must_be_direct_call().into());
            }
            1 => {
                return Err(ConfigurableAccountError::primitive_root_required().into());
            }
            2 => {}
            _ => return Err(ConfigurableAccountError::upgrade_must_be_direct_call().into()),
        }
        let (invalid_code, commitment) = self.storage.with_account_info(sender, |info| {
            let commitment =
                crate::tempo::commitment::read(sender).map_err(TempoPrecompileError::Fatal)?;
            Ok((
                !info.is_empty_code_hash() && !valid_account_code(info.code_hash, commitment),
                commitment,
            ))
        })?;
        if invalid_code {
            return Err(ConfigurableAccountError::account_has_code().into());
        }
        if !commitment.is_zero() {
            return Err(ConfigurableAccountError::account_already_configurable().into());
        }
        let salt = self
            .storage
            .keccak256(&[CONFIGURABLE_ACCOUNT_UPGRADE_DOMAIN, sender.as_slice()].concat())?;
        let upgraded = config(salt, 1, threshold, &owners);
        upgraded
            .validate_for_account(sender)
            .map_err(|_| ConfigurableAccountError::invalid_config())?;
        let hash = self.storage.keccak256(
            &upgraded
                .commitment_preimage()
                .map_err(|_| ConfigurableAccountError::invalid_config())?,
        )?;
        if hash.is_zero() {
            return Err(ConfigurableAccountError::invalid_config().into());
        }
        self.storage
            .set_config_commitment(sender, hash, ConfigCommitmentWriteGas::Precompile)?;
        self.emit_event(ConfigurableAccountEvent::account_upgraded(
            sender, hash, salt, threshold, owners,
        ))?;
        Ok(hash)
    }

    /// Registers `account` at its initial `config` when it has no commitment yet, and emits
    /// [`registration_event`]. The write and the event are charged in intrinsic gas.
    pub fn register(
        &mut self,
        account: Address,
        config: &ConfigurableAccountConfig,
        commitment: B256,
    ) -> Result<()> {
        if !self.get_config_commitment(account)?.is_zero() {
            return Ok(());
        }
        self.storage.set_config_commitment(
            account,
            commitment,
            ConfigCommitmentWriteGas::Intrinsic,
        )?;
        self.emit_event(registration_event(account, config))
    }
}
/// What the transaction allows `upgradeAccount` to do, as decided by the handler before execution.
///
/// Variants are ordered from the most to the least restrictive, so the zero value of an unseeded
/// context rejects every migration.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeEligibility {
    /// The transaction carries an authorization list.
    HasAuthorizationList,
    /// No authorization list, but the outer signature is not a primitive root signature.
    NotPrimitiveRoot,
    /// The transaction carries no authorization list and is signed by a primitive root key.
    PrimitiveRoot,
}

/// Builds the configuration with the given `salt`, `version`, `threshold` and `owners`.
pub fn config(
    salt: B256,
    version: u64,
    threshold: u8,
    owners: &[IConfigurableAccount::ConfigurableAccountOwner],
) -> ConfigurableAccountConfig {
    ConfigurableAccountConfig {
        salt,
        version,
        threshold,
        owners: owners
            .iter()
            .map(|owner| ConfigurableAccountOwner {
                owner: owner.owner,
                weight: owner.weight,
            })
            .collect(),
    }
}

/// The `ConfigurableAccountConfigUpdated` event announcing `account`'s initial `config`.
pub fn registration_event(
    account: Address,
    config: &ConfigurableAccountConfig,
) -> ConfigurableAccountEvent {
    ConfigurableAccountEvent::configurable_account_config_updated(
        account,
        config.salt,
        config.version,
        config.threshold,
        config
            .owners
            .iter()
            .map(|owner| IConfigurableAccount::ConfigurableAccountOwner {
                owner: owner.owner,
                weight: owner.weight,
            })
            .collect(),
    )
}

/// Whether code matches the account's registration state.
pub fn valid_account_code(code_hash: B256, commitment: B256) -> bool {
    code_hash
        == if commitment.is_zero() {
            KECCAK256_EMPTY
        } else {
            CONFIGURABLE_ACCOUNT_CODE_HASH
        }
}

impl From<ConfigurableAccountError> for TempoPrecompileError {
    fn from(e: ConfigurableAccountError) -> Self {
        Self::Revert(e.abi_encode().into())
    }
}
impl From<ConfigurableAccountConfigError> for TempoPrecompileError {
    fn from(error: ConfigurableAccountConfigError) -> Self {
        match error {
            ConfigurableAccountConfigError::EmptyOwners
            | ConfigurableAccountConfigError::ZeroOwner
            | ConfigurableAccountConfigError::AccountIsOwner => {
                ConfigurableAccountError::invalid_configurable_account_owner()
            }
            ConfigurableAccountConfigError::TooManyOwners => {
                ConfigurableAccountError::too_many_owners()
            }
            ConfigurableAccountConfigError::ZeroThreshold
            | ConfigurableAccountConfigError::ThresholdExceedsWeight => {
                ConfigurableAccountError::invalid_threshold()
            }
            ConfigurableAccountConfigError::ZeroWeight
            | ConfigurableAccountConfigError::TotalWeightExceedsMax => {
                ConfigurableAccountError::invalid_weight()
            }
            ConfigurableAccountConfigError::DuplicateOwner => {
                ConfigurableAccountError::duplicate_owner()
            }
            ConfigurableAccountConfigError::OwnersNotAscending => {
                ConfigurableAccountError::invalid_owner_order()
            }
            ConfigurableAccountConfigError::DerivedAccountZero => {
                ConfigurableAccountError::invalid_account()
            }
        }
        .into()
    }
}

impl Precompile for ConfigurableAccount {
    fn call(&mut self, calldata: &[u8], sender: Address) -> PrecompileResult {
        if self.storage.deduct_gas(input_cost(calldata.len())).is_err() {
            return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, 0));
        }
        use IConfigurableAccount::IConfigurableAccountCalls as Calls;
        dispatch_call(
            calldata,
            Calls::valid_selector,
            |data| decode_precompile_call::<Calls>(data, StorageCtx.spec()),
            |call| match call {
                Calls::deriveAccount(c) => {
                    view(c, |c| self.derive_account(c.salt, c.threshold, &c.owners))
                }
                Calls::getConfigCommitment(c) => view(c, |c| self.get_config_commitment(c.account)),
                Calls::updateConfig(c) => mutate_void(c, sender, |sender, c| {
                    self.update_config(sender, &c.current, c.threshold, c.owners)
                }),
                Calls::upgradeAccount(c) => mutate(c, sender, |sender, c| {
                    self.upgrade_account(sender, c.threshold, c.owners)
                }),
            },
        )
    }
}
