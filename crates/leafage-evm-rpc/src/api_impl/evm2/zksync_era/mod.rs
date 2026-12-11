//! The zkSync simulation and estimate on evm2, the counterparts of
//! `api_impl::zksync_era`. Only the parts that read state are copied; the
//! rest of the bootloader is shared.

#![allow(unused_imports)]

pub(crate) mod bootloader;
pub(crate) mod executor;

pub(crate) use executor::{estimate_era_gas, simulate_era_transaction};
