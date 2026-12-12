pub const CHAIN_ID: u64 = 4217;

pub const VIRTUAL_BALANCE: alloy::primitives::U256 = alloy::primitives::uint!(
    4242424242424242424242424242424242424242424242424242424242424242424242424242_U256
);

pub mod api;
pub use api::{
    build_tempo_evm, new_tempo_evm, tempo_execution_config, tempo_tx_registry, TempoEvmExt, TempoEvmTypes,
    TempoInvalidTransaction, TempoPrecompiles,
};

pub mod address;
pub mod block;
pub mod commitment;
pub(crate) mod fee_token;
pub mod fee_payer;
pub mod gas_params;
pub mod hardfork;
pub mod precompile;

pub mod tx;
pub use tx::TempoTxEnv;
