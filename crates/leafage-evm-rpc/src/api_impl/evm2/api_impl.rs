use crate::api_impl::evm2::core::{GetTransactionError, ToJsonRpcError};
use crate::api_impl::evm2::mainnet::api::InvalidTransaction;
use crate::error::rpc_error_with_code;
use evm2::registry::HandlerError;
use leafage_evm_types::DebankErrorCode;

impl ToJsonRpcError for HandlerError {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match self {
            e => match e {
                HandlerError::Database(e) => {
                    rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
                }
                t if t.get_transaction_error().is_some() => InvalidTransaction(t).to_rpc_error(),
                _ => rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e.to_string()),
            },
        }
    }
}

impl GetTransactionError for HandlerError {
    fn get_transaction_error(&self) -> Option<InvalidTransaction<'_>> {
        match self {
            HandlerError::Database(_) | HandlerError::Fatal(_) | HandlerError::External(_) => None,
            t => Some(InvalidTransaction(t)),
        }
    }
}
