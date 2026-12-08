use crate::api::TraceTransactionApiServer;
use crate::api_impl::mainnet::APERTUM_CHAIN_ID;
use crate::error::{database_rpc_err, internal_rpc_err, rpc_error_with_code};
use crate::pipeline::types::{PipelineBlock, PipelineTrace, PipelineTransaction};
use alloy::primitives::{Address, B256};
use alloy::rpc::types::trace::parity::{
    Action, CallAction, CallOutput, CallType, CreateAction, CreateOutput, CreationMethod,
    LocalizedTransactionTrace, SelfdestructAction, TraceOutput, TransactionTrace,
};
use anyhow::{anyhow, bail, Context as _, Result};
use aws_sdk_s3::Client as S3Client;
use flate2::read::GzDecoder;
use jsonrpsee::core::client::ClientT;
use jsonrpsee::core::RpcResult;
use jsonrpsee::http_client::HttpClient;
use jsonrpsee::rpc_params;
use leafage_evm_types::DebankErrorCode;
use serde::Deserialize;
use serde_json::Value;
use std::io::Read;
use std::str::FromStr;
use std::time::Instant;
use tracing::{info, warn};

#[derive(Clone)]
pub(crate) struct S3Config {
    pub client: S3Client,
    pub bucket: String,
    pub(crate) nodex_bucket: Option<String>,
    pub chain_id: String,
    pub version: String,
}

#[derive(Clone)]
pub(crate) struct ApertumTraceTransaction {
    rpc: Option<HttpClient>,
    s3: Option<S3Config>,
}

impl ApertumTraceTransaction {
    pub(crate) fn new(rpc: Option<HttpClient>, s3: Option<S3Config>) -> Self {
        Self { rpc, s3 }
    }
}

#[async_trait::async_trait]
impl TraceTransactionApiServer for ApertumTraceTransaction {
    #[tracing::instrument(
        name = "apertum_trace_transaction",
        skip(self),
        fields(tx_hash = %tx_hash)
    )]
    async fn trace_transaction(&self, tx_hash: B256) -> RpcResult<Vec<Value>> {
        let request_started = Instant::now();
        let rpc = self.rpc.as_ref().ok_or_else(|| {
            internal_rpc_err("Apertum trace_transaction requires --rpc-addr for transaction lookup")
        })?;
        let s3 = self.s3.as_ref().ok_or_else(|| {
            internal_rpc_err(
                "Apertum trace_transaction requires --kafka-s3-config with the Pipeline block-file bucket",
            )
        })?;
        if s3.chain_id != APERTUM_CHAIN_ID.to_string() {
            return Err(internal_rpc_err(format!(
                "Apertum trace_transaction requires s3_chain_id {APERTUM_CHAIN_ID}, got {}",
                s3.chain_id
            )));
        }
        if s3.bucket.is_empty() {
            return Err(internal_rpc_err(
                "Apertum trace_transaction requires outer_bucket_name in --kafka-s3-config",
            ));
        }

        let rpc_started = Instant::now();
        let located_result: std::result::Result<Option<RpcTransactionLocation>, _> = rpc
            .request("eth_getTransactionByHash", rpc_params![tx_hash])
            .await;
        super::record_trace_stage(
            "trace_transaction",
            "rpc_lookup",
            rpc_started,
            located_result.is_ok(),
        );
        let located = located_result.map_err(|err| {
            warn!(target: "trace", tx_hash = %tx_hash, stage = "rpc_lookup", error = %err, "Apertum trace_transaction upstream lookup failed");
            internal_rpc_err(format!(
                "eth_getTransactionByHash failed while locating {tx_hash:#x}: {err}"
            ))
        })?;
        let located = located.ok_or_else(|| {
            rpc_error_with_code(
                DebankErrorCode::BlockNotFound as i32,
                format!("transaction {tx_hash:#x} was not found"),
            )
        })?;
        if located.hash != tx_hash {
            return Err(database_rpc_err(format!(
                "upstream returned transaction hash {:#x} for requested {tx_hash:#x}",
                located.hash
            )));
        }
        let block_hash = located.block_hash.ok_or_else(|| {
            rpc_error_with_code(
                DebankErrorCode::BlockNotFound as i32,
                format!("transaction {tx_hash:#x} is pending and has no block trace"),
            )
        })?;
        let block_number = parse_quantity(located.block_number.as_ref(), "transaction blockNumber")
            .map_err(|err| database_rpc_err(err.to_string()))?;
        let tx_position = parse_quantity(
            located.transaction_index.as_ref(),
            "transaction transactionIndex",
        )
        .map_err(|err| database_rpc_err(err.to_string()))?;

        let key = block_file_key(&s3.chain_id, &s3.version, block_hash);
        let s3_started = Instant::now();
        let response_result = s3
            .client
            .get_object()
            .bucket(&s3.bucket)
            .key(&key)
            .send()
            .await;
        super::record_trace_stage(
            "trace_transaction",
            "s3_get_block_file",
            s3_started,
            response_result.is_ok(),
        );
        let response = response_result.map_err(|err| {
            warn!(target: "trace", tx_hash = %tx_hash, stage = "s3_get_block_file", bucket = %s3.bucket, key = %key, error = %err, "Apertum trace_transaction S3 read failed");
            database_rpc_err(format!(
                    "failed to read Apertum Pipeline block file s3://{}/{}: {err}",
                    s3.bucket, key
                ))
        })?;
        let body_started = Instant::now();
        let body_result = response.body.collect().await;
        super::record_trace_stage(
            "trace_transaction",
            "s3_read_block_file_body",
            body_started,
            body_result.is_ok(),
        );
        let compressed = body_result.map_err(|err| {
            warn!(target: "trace", tx_hash = %tx_hash, stage = "s3_read_block_file_body", error = %err, "Apertum trace_transaction S3 body read failed");
            database_rpc_err(format!("failed to read Pipeline block-file body: {err}"))
        })?;
        let decode_started = Instant::now();
        let block_file_result = decode_block_file(&compressed.into_bytes());
        super::record_trace_stage(
            "trace_transaction",
            "decode_block_file",
            decode_started,
            block_file_result.is_ok(),
        );
        let block_file = block_file_result.map_err(|err| {
            warn!(target: "trace", tx_hash = %tx_hash, stage = "decode_block_file", error = %err, "Apertum trace_transaction block-file decode failed");
            database_rpc_err(format!("invalid Pipeline block file: {err:#}"))
        })?;

        let build_started = Instant::now();
        let traces_result =
            build_transaction_traces(block_file, tx_hash, block_hash, block_number, tx_position);
        super::record_trace_stage(
            "trace_transaction",
            "build_transaction_traces",
            build_started,
            traces_result.is_ok(),
        );
        let traces = traces_result.map_err(|err| {
            warn!(target: "trace", tx_hash = %tx_hash, stage = "build_transaction_traces", block_number, error = %err, "Apertum trace_transaction trace reconstruction failed");
            database_rpc_err(format!("invalid Pipeline traces for {tx_hash:#x}: {err:#}"))
        })?;
        let trace_count = traces.len();
        let response = traces
            .into_iter()
            .map(|(trace, pipeline_trace)| trace_transaction_json(trace, &pipeline_trace))
            .collect::<Result<Vec<_>>>()
            .map_err(|err| {
                internal_rpc_err(format!(
                    "failed to serialize traces for {tx_hash:#x}: {err:#}"
                ))
            })?;
        info!(
            target: "trace",
            tx_hash = %tx_hash,
            block_number,
            tx_position,
            trace_count,
            total_ms = request_started.elapsed().as_millis() as u64,
            "Apertum trace_transaction"
        );
        Ok(response)
    }
}

/// Keep Parity fields and add the generic fields read by
/// blockchain-node-manager's S3 verifier when rebuilding Pipeline traces.
fn trace_transaction_json(
    trace: LocalizedTransactionTrace,
    pipeline_trace: &PipelineTrace,
) -> Result<Value> {
    let is_selfdestruct = matches!(&trace.trace.action, Action::Selfdestruct(_));
    let has_error = trace.trace.error.is_some();
    let mut value = serde_json::to_value(trace).context("serializing Parity trace")?;
    if is_selfdestruct || has_error {
        let kind = action_kind(&value);
        let action = value
            .get_mut("action")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| anyhow!("serialized trace has no action object"))?;
        if is_selfdestruct {
            if let Some(address) = action.get("address").cloned() {
                action.insert("from".to_string(), address);
            }
            if let Some(refund_address) = action.get("refundAddress").cloned() {
                action.insert("to".to_string(), refund_address);
            }
            if let Some(balance) = action.get("balance").cloned() {
                action.insert("value".to_string(), balance);
            }
        }
        action.insert("gas".to_string(), quantity_value(pipeline_trace.gas_limit));
        if has_error && matches!(kind, Some(ActionKind::Create)) {
            action.insert(
                "to".to_string(),
                Value::String(pipeline_trace.to_addr.clone()),
            );
        }

        let result_fields = match kind {
            Some(ActionKind::Call) => [
                Some(("gasUsed", quantity_value(pipeline_trace.gas_used))),
                Some(("output", serde_json::to_value(&pipeline_trace.output)?)),
                None,
            ],
            Some(ActionKind::Create) => [
                Some(("gasUsed", quantity_value(pipeline_trace.gas_used))),
                Some(("code", serde_json::to_value(&pipeline_trace.output)?)),
                Some(("address", Value::String(pipeline_trace.to_addr.clone()))),
            ],
            Some(ActionKind::Selfdestruct) => [
                Some(("gasUsed", quantity_value(pipeline_trace.gas_used))),
                Some(("output", serde_json::to_value(&pipeline_trace.output)?)),
                None,
            ],
            None => [None, None, None],
        };
        let result = value
            .as_object_mut()
            .ok_or_else(|| anyhow!("serialized trace is not an object"))?
            .entry("result")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if result.is_null() {
            *result = Value::Object(serde_json::Map::new());
        }
        let result_object = result
            .as_object_mut()
            .ok_or_else(|| anyhow!("serialized trace result is not an object"))?;
        for (key, field_value) in result_fields.into_iter().flatten() {
            result_object.insert(key.to_string(), field_value);
        }
    }
    Ok(value)
}

#[derive(Clone, Copy)]
enum ActionKind {
    Call,
    Create,
    Selfdestruct,
}

fn action_kind(value: &Value) -> Option<ActionKind> {
    match value.get("type")?.as_str()? {
        "call" => Some(ActionKind::Call),
        "create" => Some(ActionKind::Create),
        "suicide" => Some(ActionKind::Selfdestruct),
        _ => None,
    }
}

fn quantity_value(value: i64) -> Value {
    Value::String(format!("{:#x}", value as u64))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RpcTransactionLocation {
    hash: B256,
    block_hash: Option<B256>,
    block_number: Option<Value>,
    transaction_index: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct PipelineBlockFile {
    block: PipelineBlock,
    #[serde(default)]
    txs: Vec<PipelineTransaction>,
    #[serde(default)]
    traces: Vec<PipelineTrace>,
    #[serde(default)]
    error_traces: Vec<PipelineTrace>,
}

fn block_file_key(chain_id: &str, version: &str, block_hash: B256) -> String {
    if version.is_empty() {
        format!("{chain_id}/{block_hash:#x}")
    } else {
        format!("{chain_id}/{version}/{block_hash:#x}")
    }
}

fn decode_block_file(compressed: &[u8]) -> Result<PipelineBlockFile> {
    let mut decoder = GzDecoder::new(compressed);
    let mut json = Vec::new();
    decoder
        .read_to_end(&mut json)
        .context("decompressing gzip block file")?;
    serde_json::from_slice(&json).context("decoding block-file JSON")
}

fn parse_quantity(value: Option<&Value>, name: &str) -> Result<u64> {
    let value = value.ok_or_else(|| anyhow!("upstream transaction is missing {name}"))?;
    let (text, radix) = match value {
        Value::String(text) => text
            .strip_prefix("0x")
            .map_or((text.as_str(), 10), |hex| (hex, 16)),
        Value::Number(number) => {
            return number
                .as_u64()
                .ok_or_else(|| anyhow!("invalid {name}: {number}"))
        }
        _ => bail!("invalid {name}: {value}"),
    };
    u64::from_str_radix(text, radix).with_context(|| format!("invalid {name}: {value}"))
}

fn parse_address(value: &str, name: &str) -> Result<Address> {
    Address::from_str(value).with_context(|| format!("invalid {name}: {value}"))
}

fn same_hash(left: &str, right: B256) -> bool {
    left.eq_ignore_ascii_case(&format!("{right:#x}"))
}

fn build_transaction_traces(
    block_file: PipelineBlockFile,
    tx_hash: B256,
    block_hash: B256,
    block_number: u64,
    tx_position: u64,
) -> Result<Vec<(LocalizedTransactionTrace, PipelineTrace)>> {
    let file_hash = B256::from_str(&block_file.block.id)
        .with_context(|| format!("invalid block id {}", block_file.block.id))?;
    if file_hash != block_hash {
        bail!("block file hash {file_hash:#x} does not match transaction block {block_hash:#x}");
    }
    if block_file.block.height != block_number {
        bail!(
            "block file height {} does not match transaction block {block_number}",
            block_file.block.height
        );
    }
    let indexed_tx = block_file
        .txs
        .iter()
        .find(|tx| same_hash(&tx.id, tx_hash))
        .ok_or_else(|| anyhow!("transaction {tx_hash:#x} is missing from block-file txs"))?;
    if indexed_tx.idx < 0 || indexed_tx.idx as u64 != tx_position {
        bail!(
            "block-file transaction index {} does not match upstream index {tx_position}",
            indexed_tx.idx
        );
    }

    let mut traces: Vec<_> = block_file
        .traces
        .into_iter()
        .chain(block_file.error_traces)
        .filter(|trace| same_hash(&trace.tx_id, tx_hash))
        .collect();
    if traces.is_empty() {
        bail!("block file contains no traces for transaction {tx_hash:#x}");
    }
    traces.sort_by(|left, right| left.trace_address.cmp(&right.trace_address));
    traces
        .into_iter()
        .map(|trace| {
            let pipeline_trace = trace.clone();
            let trace_address = trace
                .trace_address
                .iter()
                .map(|index| usize::try_from(*index).context("negative trace-address index"))
                .collect::<Result<Vec<_>>>()?;
            let subtraces = usize::try_from(trace.subtraces).context("negative subtrace count")?;
            let from = parse_address(&trace.from_addr, "from_addr")?;
            let to = parse_address(&trace.to_addr, "to_addr")?;
            let gas = u64::try_from(trace.gas_limit).context("negative gas_limit")?;
            let gas_used = u64::try_from(trace.gas_used).context("negative gas_used")?;
            let value = trace.value;
            let error = (!trace.error.is_empty()).then_some(trace.error);

            let (action, result) = match trace.call_create_type.as_str() {
                "call" | "empty" => {
                    let call_type = match trace.call_type.as_str() {
                        "" if trace.call_create_type == "empty" => CallType::None,
                        "" | "call" => CallType::Call,
                        "callcode" => CallType::CallCode,
                        "delegatecall" => CallType::DelegateCall,
                        "staticcall" => CallType::StaticCall,
                        "authcall" => CallType::AuthCall,
                        other => bail!("unsupported Pipeline call_type {other:?}"),
                    };
                    let action = Action::Call(CallAction {
                        from,
                        call_type,
                        gas,
                        input: trace.input,
                        to,
                        value,
                    });
                    let result = error.is_none().then_some(TraceOutput::Call(CallOutput {
                        gas_used,
                        output: trace.output,
                    }));
                    (action, result)
                }
                "create" => {
                    let action = Action::Create(CreateAction {
                        from,
                        gas,
                        init: trace.input,
                        value,
                        creation_method: CreationMethod::Create,
                    });
                    let result = error.is_none().then_some(TraceOutput::Create(CreateOutput {
                        address: to,
                        code: trace.output,
                        gas_used,
                    }));
                    (action, result)
                }
                "suicide" => (
                    Action::Selfdestruct(SelfdestructAction {
                        address: from,
                        balance: value,
                        refund_address: to,
                    }),
                    None,
                ),
                other => bail!("unsupported Pipeline trace type {other:?}"),
            };

            Ok((
                LocalizedTransactionTrace {
                    trace: TransactionTrace {
                        action,
                        error,
                        result,
                        subtraces,
                        trace_address,
                    },
                    block_hash: Some(block_hash),
                    block_number: Some(block_number),
                    transaction_hash: Some(tx_hash),
                    transaction_position: Some(tx_position),
                },
                pipeline_trace,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_s3::config::{Credentials, Region};
    use axum::{
        extract::State,
        http::{StatusCode, Uri},
        routing::post,
        Json, Router,
    };
    use flate2::{write::GzEncoder, Compression};
    use jsonrpsee::http_client::HttpClientBuilder;
    use serde_json::json;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    const TX_HASH: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BLOCK_HASH: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[derive(Clone)]
    struct MockS3 {
        data: Arc<Vec<u8>>,
        requested_key: Arc<Mutex<Option<String>>>,
    }

    async fn mock_rpc(Json(request): Json<Value>) -> Json<Value> {
        Json(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {
                "hash": TX_HASH,
                "blockHash": BLOCK_HASH,
                "blockNumber": "0x2a",
                "transactionIndex": "0x1"
            }
        }))
    }

    async fn mock_s3(uri: Uri, State(state): State<MockS3>) -> (StatusCode, Vec<u8>) {
        let Some((bucket, key)) = uri.path().trim_start_matches('/').split_once('/') else {
            return (StatusCode::NOT_FOUND, Vec::new());
        };
        if bucket != "pipeline" {
            return (StatusCode::NOT_FOUND, Vec::new());
        }
        *state.requested_key.lock().unwrap() = Some(key.to_string());
        (StatusCode::OK, state.data.as_ref().clone())
    }

    fn gzip_block_file() -> Vec<u8> {
        let block_file = json!({
            "block": {
                "id": BLOCK_HASH,
                "height": 42,
                "parent_id": "0x0000000000000000000000000000000000000000000000000000000000000000",
                "base_fee_per_gas": 0,
                "miner": "0x0000000000000000000000000000000000000000",
                "gas_limit": 30000000,
                "gas_used": 12000,
                "timestamp": 1738225579,
                "process_start_timestamp": 0
            },
            "txs": [{
                "id": TX_HASH,
                "from_addr": "0x1111111111111111111111111111111111111111",
                "to_addr": "0x2222222222222222222222222222222222222222",
                "gas_limit": 21000,
                "gas_price": 1,
                "gas_used": 12000,
                "status": true,
                "max_fee_per_gas": 1,
                "max_priority_fee_per_gas": 0,
                "input": "0x12345678",
                "nonce": 0,
                "idx": 1,
                "value": "0x5"
            }],
            "traces": [
                {
                    "id": "root-trace",
                    "from_addr": "0x1111111111111111111111111111111111111111",
                    "gas_limit": 21000,
                    "input": "0x12345678",
                    "to_addr": "0x2222222222222222222222222222222222222222",
                    "value": "0x5",
                    "gas_used": 12000,
                    "output": "0xabcdef",
                    "type": "call",
                    "call_type": "call",
                    "tx_id": TX_HASH,
                    "parent_trace_id": "",
                    "pos_in_parent_trace": 0,
                    "self_storage_change": false,
                    "storage_change": false,
                    "subtraces": 2,
                    "trace_address": [],
                    "error": ""
                },
                {
                    "id": "create-trace",
                    "from_addr": "0x1111111111111111111111111111111111111111",
                    "gas_limit": 100000,
                    "input": "0x6000",
                    "to_addr": "0x3333333333333333333333333333333333333333",
                    "value": "0x0",
                    "gas_used": 60000,
                    "output": "0x6001",
                    "type": "create",
                    "call_type": "",
                    "tx_id": TX_HASH,
                    "parent_trace_id": "root-trace",
                    "pos_in_parent_trace": 1,
                    "self_storage_change": false,
                    "storage_change": false,
                    "subtraces": 0,
                    "trace_address": [1],
                    "error": ""
                }
            ],
            "error_traces": [{
                "id": "failed-trace",
                "from_addr": "0x1111111111111111111111111111111111111111",
                "gas_limit": 50000,
                "input": "0x",
                "to_addr": "0x4444444444444444444444444444444444444444",
                "value": 0,
                "gas_used": 50000,
                "output": "0x",
                "type": "call",
                "call_type": "delegatecall",
                "tx_id": TX_HASH,
                "parent_trace_id": "root-trace",
                "pos_in_parent_trace": 0,
                "self_storage_change": false,
                "storage_change": false,
                "subtraces": 0,
                "trace_address": [0],
                "error": "execution reverted"
            }]
        });
        let json = serde_json::to_vec(&block_file).unwrap();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&json).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn trace_transaction_reads_pipeline_blockfile_and_returns_parity_traces() {
        let requested_key = Arc::new(Mutex::new(None));
        let app = Router::new()
            .route("/", post(mock_rpc))
            .fallback(mock_s3)
            .with_state(MockS3 {
                data: Arc::new(gzip_block_file()),
                requested_key: requested_key.clone(),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let endpoint = format!("http://{address}");
        let s3_config = aws_sdk_s3::Config::builder()
            .behavior_version_latest()
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .endpoint_url(&endpoint)
            .force_path_style(true)
            .build();
        let api = ApertumTraceTransaction::new(
            Some(HttpClientBuilder::default().build(&endpoint).unwrap()),
            Some(S3Config {
                client: S3Client::from_conf(s3_config),
                bucket: "pipeline".to_string(),
                nodex_bucket: None,
                chain_id: APERTUM_CHAIN_ID.to_string(),
                version: "v-test".to_string(),
            }),
        );
        let module = TraceTransactionApiServer::into_rpc(api.clone());
        assert!(module
            .method_names()
            .any(|method| method == "trace_transaction"));

        let traces = api
            .trace_transaction(B256::from_str(TX_HASH).unwrap())
            .await
            .unwrap();
        server.abort();

        assert_eq!(
            requested_key.lock().unwrap().as_deref(),
            Some(format!("2786/v-test/{BLOCK_HASH}").as_str())
        );
        assert_eq!(traces.len(), 3);
        assert_eq!(traces[0]["traceAddress"], json!([]));
        assert_eq!(traces[1]["traceAddress"], json!([0]));
        assert_eq!(traces[1]["error"], "execution reverted");
        assert_eq!(traces[1]["action"]["gas"], "0xc350");
        assert_eq!(traces[1]["result"]["gasUsed"], "0xc350");
        assert_eq!(traces[1]["result"]["output"], "0x");
        assert_eq!(traces[2]["traceAddress"], json!([1]));
        assert_eq!(traces[0]["type"], "call");
        assert_eq!(traces[2]["type"], "create");
        assert_eq!(traces[0]["blockHash"], BLOCK_HASH);
        assert_eq!(traces[0]["blockNumber"], 42);
        assert_eq!(traces[0]["transactionPosition"], 1);
    }

    #[test]
    fn selfdestruct_trace_keeps_parity_fields_and_adds_nodectl_aliases() {
        let from: Address = "0x3333333333333333333333333333333333333333"
            .parse()
            .unwrap();
        let to: Address = "0x4444444444444444444444444444444444444444"
            .parse()
            .unwrap();
        let trace = LocalizedTransactionTrace {
            trace: TransactionTrace {
                action: Action::Selfdestruct(SelfdestructAction {
                    address: from,
                    balance: alloy::primitives::U256::from(7),
                    refund_address: to,
                }),
                error: None,
                result: None,
                subtraces: 0,
                trace_address: vec![0],
            },
            block_hash: Some(B256::ZERO),
            block_number: Some(1),
            transaction_hash: Some(B256::ZERO),
            transaction_position: Some(0),
        };

        let pipeline_trace = PipelineTrace {
            from_addr: from.to_string(),
            gas_limit: 0,
            to_addr: to.to_string(),
            value: alloy::primitives::U256::from(7),
            gas_used: 0,
            ..Default::default()
        };
        let value = trace_transaction_json(trace, &pipeline_trace).unwrap();
        assert_eq!(value["type"], "suicide");
        assert_eq!(value["action"]["address"], from.to_string());
        assert_eq!(value["action"]["refundAddress"], to.to_string());
        assert_eq!(value["action"]["from"], from.to_string());
        assert_eq!(value["action"]["to"], to.to_string());
        assert_eq!(value["action"]["value"], "0x7");
        assert_eq!(value["action"]["gas"], "0x0");
        assert_eq!(value["result"]["gasUsed"], "0x0");
    }

    #[test]
    fn block_file_key_matches_pipeline_version_layout() {
        let hash = B256::from_str(BLOCK_HASH).unwrap();
        assert_eq!(
            block_file_key("2786", "", hash),
            format!("2786/{BLOCK_HASH}")
        );
        assert_eq!(
            block_file_key("2786", "v1", hash),
            format!("2786/v1/{BLOCK_HASH}")
        );
    }
}
