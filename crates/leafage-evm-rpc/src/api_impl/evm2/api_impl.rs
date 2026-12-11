use crate::api_impl::core::{ApiBase, EvmCfg, GetTransactionError, ToJsonRpcError};
use crate::api_impl::token_collector::TokenCollector;
use crate::error::rpc_error_with_code;
use jsonrpsee::http_client::HttpClient;
use leafage_evm_types::{Address, DebankBlock, DebankErrorCode};
use revm::context::result::{EVMError, InvalidTransaction};
use revm::context::CfgEnv;
use revm::primitives::hardfork::SpecId as EthSpecId;
use revm::primitives::keccak256;
use std::str::FromStr;

/// [`ApiImpl`] implements the EthApi trait.
pub struct ApiImpl<DB, SpecId, CustomCfg> {
    pub db: DB,
    pub evm_cfg: EvmCfg<SpecId, CustomCfg>,
    pub historical_client: Option<HttpClient>,
    pub historical_height: Option<u64>,
    pub rpc_block_zero: Option<DebankBlock>,
    pub upstream_client: Option<HttpClient>,
    pub forward_simulate: bool,
    pub forward_estimategas: bool,
    pub token_collector: Option<TokenCollector>,
}

impl<DB, SpecId, CustomCfg> ApiImpl<DB, SpecId, CustomCfg> {
    pub fn new(
        db: DB,
        cfg: CfgEnv<SpecId>,
        custom_cfg: Option<CustomCfg>,
        ovm_address: Option<Address>,
        historical_client: Option<HttpClient>,
        historical_height: Option<u64>,
        is_archive: bool,
        normalize_state_key: bool,
        version: String,
        estimate_gas_buffer: u64,
        token_collector: Option<TokenCollector>,
        exec_limiter: Option<std::sync::Arc<tokio::sync::Semaphore>>,
        state_read_limiter: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    ) -> Self {
        Self {
            db,
            evm_cfg: EvmCfg {
                is_archive,
                normalize_state_key,
                zksync: false,
                cfg,
                ovm_address: ovm_address.map(|addr| keccak256(addr.as_slice())),
                version,
                estimate_gas_buffer,
                custom_cfg,
                exec_limiter,
                state_read_limiter,
                multicall_parallelism: 0,
            },
            historical_client,
            historical_height,
            rpc_block_zero: None,
            upstream_client: None,
            forward_simulate: false,
            forward_estimategas: false,
            token_collector,
        }
    }
}

impl<DB, SpecId, CustomCfg> ApiBase for ApiImpl<DB, SpecId, CustomCfg>
where
    DB: Sync + Send + 'static,
    SpecId: Send + Sync + 'static + Into<EthSpecId> + Clone,
    CustomCfg: Send + Sync + 'static,
{
    type DB = DB;
    type SpecId = SpecId;
    type CustomCfg = CustomCfg;

    fn db(&self) -> &Self::DB {
        &self.db
    }

    fn evm_cfg(&self) -> &EvmCfg<Self::SpecId, Self::CustomCfg> {
        &self.evm_cfg
    }

    fn historical_client(&self) -> Option<&HttpClient> {
        self.historical_client.as_ref()
    }

    fn historical_height(&self) -> Option<u64> {
        self.historical_height
    }

    fn block_zero_at(&self, height: u64) -> Option<&DebankBlock> {
        self.rpc_block_zero.as_ref().filter(|_| height == 0)
    }

    fn upstream_client(&self) -> Option<&HttpClient> {
        self.upstream_client.as_ref()
    }

    fn forward_simulate(&self) -> bool {
        self.forward_simulate
    }

    fn forward_estimategas(&self) -> bool {
        self.forward_estimategas
    }

    fn token_collector(&self) -> Option<&TokenCollector> {
        self.token_collector.as_ref()
    }
}

impl<DBError, T> ToJsonRpcError for EVMError<DBError, T>
where
    DBError: std::error::Error,
    T: ToJsonRpcError + std::fmt::Display,
{
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match self {
            e => match e {
                EVMError::Database(e) => {
                    rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
                }
                EVMError::Header(e) => {
                    rpc_error_with_code(DebankErrorCode::InvalidParams as i32, e.to_string())
                }
                EVMError::Transaction(t) => t.to_rpc_error(),

                EVMError::Custom(str) if str.starts_with("unsupported precompile address: ") => {
                    if let Some(address) = str.split(": ").nth(1) {
                        if let Ok(_) = Address::from_str(address) {
                            return rpc_error_with_code(
                                DebankErrorCode::UnsupportedPrecompile as i32,
                                e.to_string(),
                            );
                        }
                    }
                    rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e.to_string())
                }
                _ => rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e.to_string()),
            },
        }
    }
}

impl<T: GetTransactionError, DBError> GetTransactionError for EVMError<DBError, T> {
    fn get_transaction_error(&self) -> Option<InvalidTransaction> {
        match self {
            EVMError::Transaction(t) => t.get_transaction_error(),
            _ => None,
        }
    }
}

impl ToJsonRpcError for InvalidTransaction {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match self {
            InvalidTransaction::LackOfFundForMaxFee { .. } => rpc_error_with_code(
                DebankErrorCode::BalanceExhausted as i32,
                "Insufficient funds".to_string(),
            ),
            InvalidTransaction::CallerGasLimitMoreThanBlock => rpc_error_with_code(
                DebankErrorCode::InvalidParams as i32,
                "Caller gas limit more than block".to_string(),
            ),
            InvalidTransaction::CallGasCostMoreThanGasLimit { .. } => rpc_error_with_code(
                DebankErrorCode::GasExhausted as i32,
                "Invalid gas limit".to_string(),
            ),
            InvalidTransaction::GasFloorMoreThanGasLimit { .. } => {
                rpc_error_with_code(DebankErrorCode::GasExhausted as i32, self.to_string())
            }
            InvalidTransaction::NonceOverflowInTransaction
            | InvalidTransaction::NonceTooHigh { .. }
            | InvalidTransaction::NonceTooLow { .. } => rpc_error_with_code(
                DebankErrorCode::NonceError as i32,
                "Invalid nonce".to_string(),
            ),
            e => rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e.to_string()),
        }
    }
}

impl GetHaltReason for HaltReason {
    fn get_halt_reason(&self) -> Option<HaltReason> {
        Some(self.clone())
    }
}

/// NoneEvmCustomConfig represents an EVM configuration without any additional customization.
#[derive(Debug, Clone)]
pub struct NoneEvmCustomConfig;
