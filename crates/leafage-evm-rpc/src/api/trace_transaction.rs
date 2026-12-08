use alloy::primitives::B256;
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use serde_json::Value;

/// Historical transaction traces read from the Pipeline block-file store.
#[rpc(server)]
pub trait TraceTransactionApi {
    #[method(name = "trace_transaction")]
    async fn trace_transaction(&self, tx_hash: B256) -> RpcResult<Vec<Value>>;
}
