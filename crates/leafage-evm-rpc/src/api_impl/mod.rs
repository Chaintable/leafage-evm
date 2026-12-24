mod api_impl;
pub(crate) use api_impl::ApiImpl;

mod eth;

mod utils;
mod prefetch;
pub use prefetch::{classify_proxy_bytecode, lookup_proxy_profile, CodePrefetchProfile};

mod build;
pub use build::ApiBuilder;

mod pre;

mod blockx;

mod debank;

mod historical_overload;

#[cfg(target_os = "linux")]
mod interceptor;
#[cfg(target_os = "linux")]
pub use interceptor::{InterceptorConfig, InterceptorLayer};

pub(crate) mod core;
pub use core::MultiChainCfgEnv;
pub(crate) use core::{ApiCore, EvmExecutor, GasFeeHandler};

pub(crate) mod mainnet;
pub(crate) mod arc;

mod arbitrum;
mod base;
pub(crate) mod bsc;
mod celo;
mod citrea;
mod conflux;
mod op;
pub use op::build_op_custom_config;
mod hemi;
mod hyper;
mod mantle;
mod cosmos;
mod iotex;
mod monad;
mod moonbeam;
mod polygon;
mod rsk;
mod tempo;
pub(crate) mod zksync_era;

pub(crate) mod hotspot_collector;
pub use hotspot_collector::{
    hash_account_address, hash_storage_slot_u256, CollectorStats, HotspotCollector, WarmupPlan,
};

// No chain dispatches to the evm2 entry yet.
#[allow(dead_code)]
pub(crate) mod evm2;
