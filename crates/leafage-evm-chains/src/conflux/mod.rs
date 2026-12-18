//! Conflux eSpace (`--evm-type=conflux`, chain id 1030).
//!
//! eSpace runs the Ethereum instruction set, priced by conflux-rust's own
//! schedule:
//!
//! * new storage, new accounts and deployed code cost twice Ethereum's price,
//!   in every version (`Spec::evm_gas_ratio`), see [`conflux_cfg_env`];
//! * since v3.0 (CIP-645) the rest of the schedule is Ethereum's, except
//!   `BLOCKHASH`, which serves 65536 epochs of history (CIP-133), see
//!   [`install_conflux_instructions`];
//! * versions activate by epoch number, which is the eSpace block number, see
//!   [`ConfluxHardfork`].
//!
//! Blocks before v3.0 are executed with the v3.0 rules: the older schedule
//! (without EIP-2929, EIP-2200 and EIP-3529) is not modelled.

mod gas;
mod hardforks;
mod instructions;

pub use gas::{conflux_cfg_env, EVM_GAS_RATIO, MAX_CODE_SIZE, MAX_INITCODE_SIZE};
pub use hardforks::{ConfluxHardfork, CONFLUX_ESPACE_MAINNET_CHAIN_ID, V3_0_EPOCH, V3_1_EPOCH};
pub use instructions::{install_conflux_instructions, EPOCH_HASH_HISTORY};
