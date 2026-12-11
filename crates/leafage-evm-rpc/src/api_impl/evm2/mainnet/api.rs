use crate::api_impl::evm2::core::{GetHaltReason, ToJsonRpcError};
use crate::api_impl::evm2::types::HaltReason;
use crate::error::rpc_error_with_code;
use evm2::registry::HandlerError;
use leafage_evm_types::DebankErrorCode;

/// A transaction evm2 rejected, with revm's `InvalidTransaction` texts.
pub(crate) struct InvalidTransaction<'a>(pub &'a HandlerError);

impl std::fmt::Display for InvalidTransaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use HandlerError as E;
        match self.0 {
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
            E::InvalidChainId { .. } => write!(f, "InvalidChainId"),
            E::MissingChainId => write!(f, "MissingChainId"),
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
            HandlerError::GasLimitBelowFloor { .. } => {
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

impl GetHaltReason for HaltReason {
    fn get_halt_reason(&self) -> Option<HaltReason> {
        Some(self.clone())
    }
}
