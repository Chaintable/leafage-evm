use crate::api_impl::evm2::core::{
    is_invalid_transaction, ApiBase, ChainCfg, EvmCfg, ToJsonRpcError,
};
use crate::api_impl::token_collector::TokenCollector;
use crate::error::rpc_error_with_code;
use alloy::primitives::keccak256;
use evm2::registry::HandlerError;
use jsonrpsee::http_client::HttpClient;
use leafage_evm_types::{Address, DebankBlock, DebankErrorCode};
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
        cfg: ChainCfg<SpecId>,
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
    SpecId: Send + Sync + 'static + Clone,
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

/// The RPC error of `err` for a chain whose own transaction errors are `T`.
pub(crate) fn rpc_error<T>(err: &HandlerError) -> jsonrpsee::types::ErrorObjectOwned
where
    T: ToJsonRpcError + std::error::Error + 'static,
{
    match err {
        e => match e {
            HandlerError::Database(e) => {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            }
            t if is_invalid_transaction(t) => InvalidTransaction(t).to_rpc_error(),
            HandlerError::External(_) => match e.external_ref::<T>() {
                Some(t) => t.to_rpc_error(),
                None => rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e.to_string()),
            },

            HandlerError::Fatal(str)
                if str
                    .to_string()
                    .starts_with("unsupported precompile address: ") =>
            {
                if let Some(address) = str.to_string().split(": ").nth(1) {
                    if let Ok(_) = Address::from_str(address) {
                        return rpc_error_with_code(
                            DebankErrorCode::UnsupportedPrecompile as i32,
                            str.to_string(),
                        );
                    }
                }
                rpc_error_with_code(DebankErrorCode::EvmFailed as i32, str.to_string())
            }
            // revm's custom errors print without evm2's "fatal error: ".
            HandlerError::Fatal(str) => {
                rpc_error_with_code(DebankErrorCode::EvmFailed as i32, str.to_string())
            }
            _ => rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e.to_string()),
        },
    }
}

/// A transaction evm2 rejected, with revm's `InvalidTransaction` texts.
///
/// TODO: the texts match revm's one to one; drop the `Display` and `Debug`
/// rewrites if the messages need not match revm.
pub(crate) struct InvalidTransaction<'a>(pub &'a HandlerError);

impl std::fmt::Display for InvalidTransaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use HandlerError as E;
        match self.0 {
            E::UnsupportedTransactionType(ty @ 1..=4) => {
                write!(f, "Eip{} is not supported", eip_of_tx_type(*ty))
            }
            E::InvalidChainId { .. } => write!(f, "invalid chain ID"),
            E::MissingChainId => write!(f, "missing chain ID"),
            E::RejectCallerWithCode => {
                write!(f, "reject transactions from senders with deployed code")
            }
            E::TxGasLimitGreaterThanCap { gas_limit, cap } => write!(
                f,
                "transaction gas limit ({gas_limit}) is greater than the cap ({cap})"
            ),
            E::CreateInitCodeSizeLimit { .. } => write!(f, "create initcode size limit"),
            E::FeeCapLessThanBaseFee { .. } => write!(f, "gas price is less than basefee"),
            E::EmptyAuthorizationList => write!(f, "empty authorization list"),
            E::BlobFeeCapLessThanBlobBaseFee {
                max_fee_per_blob_gas,
                blob_base_fee,
            } => write!(
                f,
                "blob gas price ({blob_base_fee}) is greater than max fee per blob gas ({max_fee_per_blob_gas})"
            ),
            E::EmptyBlobs => write!(f, "empty blobs"),
            E::TooManyBlobs { have, max } => write!(f, "too many blobs, have {have}, max {max}"),
            E::BlobVersionNotSupported => write!(f, "blob version not supported"),
            E::PriorityFeeGreaterThanMaxFee => write!(f, "priority fee is greater than max fee"),
            E::GasLimitBelowFloor { required, got } => {
                write!(f, "gas floor ({required}) exceeds the gas limit ({got})")
            }
            E::IntrinsicGasGreaterThanCap { required, cap } => {
                write!(f, "gas floor ({required}) exceeds the gas limit ({cap})")
            }
            e => write!(f, "{e}"),
        }
    }
}

impl std::fmt::Debug for InvalidTransaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use HandlerError as E;
        match self.0 {
            E::InvalidNonce { expected, got } if got > expected => {
                write!(f, "NonceTooHigh {{ tx: {got}, state: {expected} }}")
            }
            E::InvalidNonce { expected, got } => {
                write!(f, "NonceTooLow {{ tx: {got}, state: {expected} }}")
            }
            E::UnsupportedTransactionType(ty @ 1..=4) => {
                write!(f, "Eip{}NotSupported", eip_of_tx_type(*ty))
            }
            E::InvalidChainId { .. } => write!(f, "InvalidChainId"),
            E::MissingChainId => write!(f, "MissingChainId"),
            E::IntrinsicGasTooLow { required, got } => write!(
                f,
                "CallGasCostMoreThanGasLimit {{ initial_gas: {required}, gas_limit: {got} }}"
            ),
            E::GasLimitBelowFloor { required, got }
            | E::IntrinsicGasGreaterThanCap {
                required,
                cap: got,
            } => write!(
                f,
                "GasFloorMoreThanGasLimit {{ gas_floor: {required}, gas_limit: {got} }}"
            ),
            E::GasLimitMoreThanBlock { .. } => write!(f, "CallerGasLimitMoreThanBlock"),
            E::TxGasLimitGreaterThanCap { gas_limit, cap } => write!(
                f,
                "TxGasLimitGreaterThanCap {{ gas_limit: {gas_limit}, cap: {cap} }}"
            ),
            E::InsufficientFunds { fee, balance } => {
                write!(f, "LackOfFundForMaxFee {{ fee: {fee:?}, balance: {balance:?} }}")
            }
            E::RejectCallerWithCode => write!(f, "RejectCallerWithCode"),
            E::NonceOverflow => write!(f, "NonceOverflowInTransaction"),
            E::CreateInitCodeSizeLimit { .. } => write!(f, "CreateInitCodeSizeLimit"),
            E::FeeCapLessThanBaseFee { .. } => write!(f, "GasPriceLessThanBasefee"),
            E::EmptyAuthorizationList => write!(f, "EmptyAuthorizationList"),
            E::BlobFeeCapLessThanBlobBaseFee {
                max_fee_per_blob_gas,
                blob_base_fee,
            } => write!(
                f,
                "BlobGasPriceGreaterThanMax {{ block_blob_gas_price: {}, tx_max_fee_per_blob_gas: {} }}",
                blob_base_fee.saturating_to::<u128>(),
                max_fee_per_blob_gas.saturating_to::<u128>()
            ),
            E::EmptyBlobs => write!(f, "EmptyBlobs"),
            E::TooManyBlobs { have, max } => write!(f, "TooManyBlobs {{ max: {max}, have: {have} }}"),
            E::BlobVersionNotSupported => write!(f, "BlobVersionNotSupported"),
            E::PriorityFeeGreaterThanMaxFee => write!(f, "PriorityFeeGreaterThanMaxFee"),
            e => write!(f, "Str({:?})", e.to_string()),
        }
    }
}

/// The EIP of a typed transaction, as revm names its unsupported types.
fn eip_of_tx_type(ty: u8) -> u16 {
    match ty {
        1 => 2930,
        2 => 1559,
        3 => 4844,
        _ => 7702,
    }
}

impl ToJsonRpcError for InvalidTransaction<'_> {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match self.0 {
            HandlerError::InsufficientFunds { .. } => rpc_error_with_code(
                DebankErrorCode::BalanceExhausted as i32,
                "Insufficient funds".to_string(),
            ),
            HandlerError::GasLimitMoreThanBlock { .. } => rpc_error_with_code(
                DebankErrorCode::InvalidParams as i32,
                "Caller gas limit more than block".to_string(),
            ),
            HandlerError::IntrinsicGasTooLow { .. } => rpc_error_with_code(
                DebankErrorCode::GasExhausted as i32,
                "Invalid gas limit".to_string(),
            ),
            HandlerError::GasLimitBelowFloor { .. }
            | HandlerError::IntrinsicGasGreaterThanCap { .. } => {
                rpc_error_with_code(DebankErrorCode::GasExhausted as i32, self.to_string())
            }
            HandlerError::NonceOverflow | HandlerError::InvalidNonce { .. } => rpc_error_with_code(
                DebankErrorCode::NonceError as i32,
                "Invalid nonce".to_string(),
            ),
            _ => rpc_error_with_code(DebankErrorCode::EvmFailed as i32, self.to_string()),
        }
    }
}

/// NoneEvmCustomConfig represents an EVM configuration without any additional customization.
#[derive(Debug, Clone)]
pub struct NoneEvmCustomConfig;

#[cfg(test)]
mod tests {
    use super::rpc_error;
    use super::InvalidTransaction;
    use crate::api_impl::core::ToJsonRpcError as RevmToJsonRpcError;
    use crate::api_impl::evm2::core::is_invalid_transaction;
    use crate::api_impl::evm2::core::test_executor::NoTransactionError;
    use alloy::primitives::U256;
    use evm2::registry::HandlerError as E;
    use revm::context::result::InvalidTransaction as R;

    /// The revm error for the transaction evm2 rejects with `err`; `None`
    /// for the errors that are not invalid transactions.
    fn revm_error(err: &E) -> Option<R> {
        Some(match err.clone() {
            E::Database(_) | E::Fatal(_) | E::External(_) | E::WrongTransactionType { .. } => {
                return None
            }
            E::UnsupportedTransactionType(ty) => match ty {
                1 => R::Eip2930NotSupported,
                2 => R::Eip1559NotSupported,
                3 => R::Eip4844NotSupported,
                4 => R::Eip7702NotSupported,
                _ => return None,
            },
            E::InvalidNonce { expected, got } if got > expected => R::NonceTooHigh {
                tx: got,
                state: expected,
            },
            E::InvalidNonce { expected, got } => R::NonceTooLow {
                tx: got,
                state: expected,
            },
            E::InvalidChainId { .. } => R::InvalidChainId,
            E::MissingChainId => R::MissingChainId,
            E::IntrinsicGasTooLow { required, got } => R::CallGasCostMoreThanGasLimit {
                initial_gas: required,
                gas_limit: got,
            },
            E::GasLimitBelowFloor { required, got } => R::GasFloorMoreThanGasLimit {
                gas_floor: required,
                gas_limit: got,
            },
            E::InsufficientFunds { fee, balance } => R::LackOfFundForMaxFee {
                fee: Box::new(fee),
                balance: Box::new(balance),
            },
            E::RejectCallerWithCode => R::RejectCallerWithCode,
            E::NonceOverflow => R::NonceOverflowInTransaction,
            E::GasLimitMoreThanBlock { .. } => R::CallerGasLimitMoreThanBlock,
            E::TxGasLimitGreaterThanCap { gas_limit, cap } => {
                R::TxGasLimitGreaterThanCap { gas_limit, cap }
            }
            // revm reports EIP-8037's cap on the intrinsic gas as a gas floor.
            E::IntrinsicGasGreaterThanCap { required, cap } => R::GasFloorMoreThanGasLimit {
                gas_floor: required,
                gas_limit: cap,
            },
            E::CreateInitCodeSizeLimit { .. } => R::CreateInitCodeSizeLimit,
            E::FeeCapLessThanBaseFee { .. } => R::GasPriceLessThanBasefee,
            E::EmptyAuthorizationList => R::EmptyAuthorizationList,
            E::BlobFeeCapLessThanBlobBaseFee {
                max_fee_per_blob_gas,
                blob_base_fee,
            } => R::BlobGasPriceGreaterThanMax {
                block_blob_gas_price: blob_base_fee.to(),
                tx_max_fee_per_blob_gas: max_fee_per_blob_gas.to(),
            },
            E::EmptyBlobs => R::EmptyBlobs,
            E::TooManyBlobs { have, max } => R::TooManyBlobs { max, have },
            E::BlobVersionNotSupported => R::BlobVersionNotSupported,
            E::PriorityFeeGreaterThanMaxFee => R::PriorityFeeGreaterThanMaxFee,
        })
    }

    /// Every invalid transaction evm2 reports gives the RPC error of the revm
    /// error for the same transaction, and gas estimation prints it as revm.
    #[test]
    fn invalid_transactions_match_revm() {
        let errors = [
            E::UnsupportedTransactionType(1),
            E::UnsupportedTransactionType(2),
            E::UnsupportedTransactionType(3),
            E::UnsupportedTransactionType(4),
            E::InvalidNonce {
                expected: 5,
                got: 7,
            },
            E::InvalidNonce {
                expected: 5,
                got: 3,
            },
            E::InvalidChainId {
                expected: 1,
                got: 2,
            },
            E::MissingChainId,
            E::IntrinsicGasTooLow {
                required: 21_000,
                got: 20_000,
            },
            E::GasLimitBelowFloor {
                required: 30_000,
                got: 25_000,
            },
            E::InsufficientFunds {
                fee: U256::from(9),
                balance: U256::from(4),
            },
            E::RejectCallerWithCode,
            E::NonceOverflow,
            E::GasLimitMoreThanBlock {
                gas_limit: 40_000_000,
                block_gas_limit: U256::from(30_000_000),
            },
            E::TxGasLimitGreaterThanCap {
                gas_limit: 20_000_000,
                cap: 16_777_216,
            },
            E::IntrinsicGasGreaterThanCap {
                required: 17_000_000,
                cap: 16_777_216,
            },
            E::CreateInitCodeSizeLimit {
                limit: 49_152,
                got: 50_000,
            },
            E::FeeCapLessThanBaseFee {
                max_fee_per_gas: U256::from(1),
                base_fee: U256::from(7),
            },
            E::EmptyAuthorizationList,
            E::BlobFeeCapLessThanBlobBaseFee {
                max_fee_per_blob_gas: U256::from(2),
                blob_base_fee: U256::from(3),
            },
            E::EmptyBlobs,
            E::TooManyBlobs { have: 7, max: 6 },
            E::BlobVersionNotSupported,
            E::PriorityFeeGreaterThanMaxFee,
        ];
        for err in errors {
            let revm = revm_error(&err).unwrap();
            assert!(is_invalid_transaction(&err), "{err:?}");
            let got = rpc_error::<NoTransactionError>(&err);
            let want = RevmToJsonRpcError::to_rpc_error(&revm);
            assert_eq!(
                (got.code(), got.message()),
                (want.code(), want.message()),
                "{err:?}"
            );
            assert_eq!(
                format!("{:?}", InvalidTransaction(&err)),
                format!("{revm:?}")
            );
        }
    }

    /// Database, internal and chain errors are not invalid transactions.
    #[test]
    fn other_errors_are_not_invalid_transactions() {
        let errors = [
            E::Database(evm2::DatabaseError::new(std::fmt::Error, true)),
            E::Fatal("unsupported precompile address".into()),
            E::WrongTransactionType { expected: 2 },
            E::external(std::fmt::Error),
        ];
        for err in errors {
            assert!(revm_error(&err).is_none(), "{err:?}");
            assert!(!is_invalid_transaction(&err), "{err:?}");
        }
    }

    /// Fatal errors give the RPC error of revm's custom error with the same
    /// message.
    #[test]
    fn fatal_errors_match_revm() {
        use revm::context::result::EVMError;
        for msg in [
            "Arbitrum Classic: stopped",
            "unsupported precompile address: 0x0000000000000000000000000000000000000100",
            "unsupported precompile address: not-an-address",
        ] {
            let got = rpc_error::<NoTransactionError>(&E::Fatal(msg.to_string().into()));
            let want = RevmToJsonRpcError::to_rpc_error(
                &EVMError::<std::convert::Infallible, R>::Custom(msg.to_string()),
            );
            assert_eq!(
                (got.code(), got.message()),
                (want.code(), want.message()),
                "{msg}"
            );
        }
    }
}
