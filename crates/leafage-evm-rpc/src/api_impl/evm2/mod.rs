//! The RPC entry of chains that execute on evm2. Each file is a copy of the
//! revm entry's file of the same name, changed only where evm2 needs it.

mod api_impl;
mod blockx;
// Used once the first chain moves to evm2.
#[allow(unused)]
mod build;
pub use build::ApiBuilder;
pub(crate) mod core;
pub use core::MultiChainCfgEnv;
mod debank;
mod eth;
// Used once the first chain moves to evm2.
#[allow(unused)]
mod mainnet;
mod pre;
mod utils;
mod warmup;
mod zksync_era;
