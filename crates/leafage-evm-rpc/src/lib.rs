mod api;
pub use api::{
    BlockxApiClient, BlockxApiServer, DebankApiClient, DebankApiServer, EthApiClient, EthApiServer,
    PreApiClient, TraceApiClient,
};

mod error;

mod api_impl;
#[cfg(target_os = "linux")]
pub use api_impl::InterceptorConfig;
pub use api_impl::{
    build_op_custom_config, classify_proxy_bytecode, hash_account_address, hash_storage_slot_u256,
    lookup_proxy_profile, ApiBuilder, CodePrefetchProfile, CollectorStats, HotspotCollector,
    MultiChainCfgEnv, WarmupPlan,
};
/// The builder of chains that execute on evm2.
pub mod evm2 {
    pub use crate::api_impl::core::runs_on_evm2;
    pub use crate::api_impl::evm2::{ApiBuilder, MultiChainCfgEnv};

    /// The stack of the threads that execute transactions. evm2 runs nested calls on the native
    /// stack, and overflowing it aborts the process. This is the size evm2 gives its own fibers:
    /// enough for the call depth limit of 1024. The system commits it only as it is used.
    pub const THREAD_STACK_SIZE: usize = 16 * 1024 * 1024;
}

mod metrics;

mod pipeline;
pub use pipeline::{
    bundle_range, export_bundles, Chain, ExportConfig, Resource, S3Target, BUNDLE_SIZE,
};
