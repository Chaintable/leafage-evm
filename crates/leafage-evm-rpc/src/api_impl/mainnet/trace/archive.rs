//! Historical Apertum `trace_debankBlock` reads the block artifacts written
//! by Pipeline. This keeps replay semantics identical to Subnet-EVM, including
//! stateful precompiles that require the block's Warp predicate context.

use super::transaction::S3Config;
use crate::api_impl::core::{Api, ApiBase};
use crate::api_impl::mainnet::APERTUM_CHAIN_ID;
use crate::error::rpc_error_with_code;
use crate::pipeline::rpc::{DebankBlockOutput, TraceBlockOptions, TraceDebankApiServer};
use crate::pipeline::types::{BlockFile, PipelineHeader};
use alloy::primitives::B256;
use alloy::rlp::Decodable;
use anyhow::{anyhow, ensure, Context as _, Result};
use aws_sdk_s3::Client as S3Client;
use flate2::read::GzDecoder;
use jsonrpsee::core::{async_trait, RpcResult};
use leafage_evm_storage::BlockIndex;
use leafage_evm_types::{BlockId, BlockStorageDiff, DebankErrorCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn};

pub(crate) struct ApertumArchiveTrace<C> {
    api: Api<C>,
    s3: S3Config,
}

impl<C> ApertumArchiveTrace<C> {
    pub(crate) fn new(api: Api<C>, s3: S3Config) -> Self {
        Self { api, s3 }
    }
}

fn database_error(err: impl std::fmt::Display) -> jsonrpsee::types::ErrorObjectOwned {
    rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, err.to_string())
}

fn block_not_found(msg: impl Into<String>) -> jsonrpsee::types::ErrorObjectOwned {
    rpc_error_with_code(DebankErrorCode::BlockNotFound as i32, msg)
}

fn artifact_key(chain_id: &str, version: &str, suffix: &str) -> String {
    if version.is_empty() {
        format!("{chain_id}/{suffix}")
    } else {
        format!("{chain_id}/{version}/{suffix}")
    }
}

async fn get_object(
    client: &S3Client,
    bucket: &str,
    key: &str,
    stage: &'static str,
) -> Result<Vec<u8>> {
    let started_at = Instant::now();
    let result = async {
        let object = client
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|err| anyhow!("get s3://{bucket}/{key}: {err}"))?;
        Ok(object
            .body
            .collect()
            .await
            .map_err(|err| anyhow!("read s3://{bucket}/{key}: {err}"))?
            .into_bytes()
            .to_vec())
    }
    .await;
    super::record_trace_stage("trace_debankBlock", stage, started_at, result.is_ok());
    if let Err(err) = &result {
        warn!(
            target: "trace",
            stage,
            bucket,
            key,
            error = %err,
            "Apertum trace_debankBlock S3 read failed"
        );
    }
    result
}

fn decode_gzip_json<T: DeserializeOwned>(bytes: &[u8], name: &str) -> Result<T> {
    let mut decoder = GzDecoder::new(bytes);
    let mut json = Vec::new();
    decoder
        .read_to_end(&mut json)
        .with_context(|| format!("decompress {name}"))?;
    serde_json::from_slice(&json).with_context(|| format!("decode {name} JSON"))
}

fn decode_block_file(bytes: &[u8]) -> Result<BlockFile> {
    let mut decoder = GzDecoder::new(bytes);
    let mut json = Vec::new();
    decoder
        .read_to_end(&mut json)
        .context("decompress Pipeline block file")?;
    let mut value: Value =
        serde_json::from_slice(&json).context("decode Pipeline block-file JSON")?;
    normalize_optional_arrays(&mut value);
    serde_json::from_value(value).context("decode Pipeline block file")
}

/// Go encodes nil slices as `null`; normalize those to the empty arrays used
/// by the Rust response types before deserializing the persisted block file.
fn normalize_optional_arrays(value: &mut Value) {
    let Some(file) = value.as_object_mut() else {
        return;
    };
    for name in [
        "txs",
        "events",
        "traces",
        "error_events",
        "error_traces",
        "storage_contracts",
    ] {
        if file.get(name).is_some_and(Value::is_null) {
            file.insert(name.to_string(), Value::Array(Vec::new()));
        }
    }
    for name in ["traces", "error_traces"] {
        let Some(items) = file.get_mut(name).and_then(Value::as_array_mut) else {
            continue;
        };
        for trace in items {
            if trace
                .as_object()
                .and_then(|trace| trace.get("trace_address"))
                .is_some_and(Value::is_null)
            {
                trace["trace_address"] = Value::Array(Vec::new());
            }
        }
    }
}

fn decode_state_diff(bytes: &[u8]) -> Result<BlockStorageDiff> {
    let mut remaining = bytes;
    let state_diff =
        BlockStorageDiff::decode(&mut remaining).context("decode Pipeline state diff RLP")?;
    ensure!(
        remaining.is_empty(),
        "trailing bytes after Pipeline state diff RLP"
    );
    Ok(state_diff)
}

fn validate_artifacts(
    block_file: &BlockFile,
    header: &PipelineHeader,
    state_diff: Option<&BlockStorageDiff>,
    number: u64,
    hash: B256,
    parent_hash: B256,
    state_root: B256,
) -> Result<()> {
    ensure!(
        block_file
            .block
            .id
            .eq_ignore_ascii_case(&format!("{hash:#x}")),
        "Pipeline block-file hash {} does not match archive block {hash:#x}",
        block_file.block.id
    );
    ensure!(
        block_file.block.height == number,
        "Pipeline block-file height {} does not match archive height {number}",
        block_file.block.height
    );
    ensure!(
        block_file
            .block
            .parent_id
            .eq_ignore_ascii_case(&format!("{parent_hash:#x}")),
        "Pipeline block-file parent hash does not match archive block"
    );
    ensure!(
        header.hash == hash,
        "Pipeline header hash does not match archive block {hash:#x}"
    );
    ensure!(
        header.number == alloy::primitives::U256::from_limbs([number, 0, 0, 0]),
        "Pipeline header number does not match archive height {number}"
    );
    ensure!(
        header.parent_hash == parent_hash,
        "Pipeline header parent hash does not match archive block"
    );
    ensure!(
        header.state_root == state_root,
        "Pipeline header state root does not match archive block"
    );
    if let Some(state_diff) = state_diff {
        ensure!(
            state_diff.hash == state_root,
            "Pipeline state diff root does not match archive block"
        );
    }
    Ok(())
}

#[async_trait]
impl<C> TraceDebankApiServer for ApertumArchiveTrace<C>
where
    C: ApiBase,
    C::DB: BlockIndex + Clone + Send + Sync + 'static,
{
    #[tracing::instrument(
        name = "apertum_trace_debank_block",
        skip(self),
        fields(block_id = ?block_id)
    )]
    async fn debank_block(
        &self,
        block_id: BlockId,
        options: Option<TraceBlockOptions>,
    ) -> RpcResult<DebankBlockOutput> {
        let request_started = Instant::now();
        if self.s3.chain_id != APERTUM_CHAIN_ID.to_string() {
            return Err(rpc_error_with_code(
                DebankErrorCode::InternalError as i32,
                format!(
                    "Apertum trace_debankBlock requires s3_chain_id {APERTUM_CHAIN_ID}, got {}",
                    self.s3.chain_id
                ),
            ));
        }

        let db = Arc::new(self.api.inner.db().clone());
        let info = db
            .get_block_by_id_arc(block_id)
            .map_err(database_error)?
            .ok_or_else(|| block_not_found(format!("block {block_id:?} is not in the archive")))?;

        let chain_id = &self.s3.chain_id;
        let version = &self.s3.version;
        let block_hash = info.header.hash;
        let block_hash_text = format!("{block_hash:#x}");
        let block_file_key = artifact_key(chain_id, version, &block_hash_text);
        let nodex_bucket = self.s3.nodex_bucket.as_deref().ok_or_else(|| {
            database_error("Apertum trace_debankBlock requires the Pipeline NodeX S3 bucket")
        })?;
        let header_key = artifact_key(chain_id, version, &format!("{block_hash_text}/block"));
        let block_file_future = get_object(
            &self.s3.client,
            &self.s3.bucket,
            &block_file_key,
            "s3_block_file",
        );
        let header_future = get_object(&self.s3.client, nodex_bucket, &header_key, "s3_header");
        let state_diff_requested = options.unwrap_or_default().state_diff;
        let (block_file_bytes, header_bytes, state_diff_bytes) = if state_diff_requested {
            let state_root = format!("{:#x}", info.header.state_root);
            let state_diff_key =
                artifact_key(chain_id, version, &format!("{state_root}/stateDiff"));
            let state_diff_future = get_object(
                &self.s3.client,
                nodex_bucket,
                &state_diff_key,
                "s3_state_diff",
            );
            let (block_file, header, state_diff) =
                tokio::try_join!(block_file_future, header_future, state_diff_future)
                    .map_err(database_error)?;
            (block_file, header, Some(state_diff))
        } else {
            let (block_file, header) =
                tokio::try_join!(block_file_future, header_future).map_err(database_error)?;
            (block_file, header, None)
        };

        let block_number = info.header.number;
        let block_hash = info.header.hash;
        let parent_hash = info.header.parent_hash;
        let state_root = info.header.state_root;
        let parent_state_root = if state_diff_requested && block_number > 0 {
            let parent = db
                .get_block_by_id_arc(BlockId::Hash(parent_hash.into()))
                .map_err(database_error)?
                .ok_or_else(|| {
                    block_not_found(format!(
                        "parent of block {block_number} is not in the archive"
                    ))
                })?;
            Some(parent.header.state_root)
        } else {
            None
        };

        let validation_started = Instant::now();
        let output_result = tokio::task::spawn_blocking(move || {
            let block_file = decode_block_file(&block_file_bytes)?;
            let header: PipelineHeader = decode_gzip_json(&header_bytes, "Pipeline header")?;
            let state_diff = state_diff_bytes
                .as_deref()
                .map(decode_state_diff)
                .transpose()?;
            validate_artifacts(
                &block_file,
                &header,
                state_diff.as_ref(),
                block_number,
                block_hash,
                parent_hash,
                state_root,
            )?;
            if let (Some(state_diff), Some(parent_state_root)) = (&state_diff, parent_state_root) {
                ensure!(
                    state_diff.parent_hash == parent_state_root,
                    "Pipeline state diff parent root does not match archived parent state"
                );
            }
            Ok::<_, anyhow::Error>(DebankBlockOutput {
                validation_hash: block_file.validation_hash(),
                block_file,
                header,
                state_diff: state_diff_bytes.map(Into::into),
            })
        })
        .await
        .map_err(|err| database_error(format!("decode Apertum Pipeline artifacts: {err}")))
        .and_then(|result| result.map_err(database_error));
        super::record_trace_stage(
            "trace_debankBlock",
            "decode_validate_artifacts",
            validation_started,
            output_result.is_ok(),
        );
        let output = output_result.map_err(|err| {
            warn!(
                target: "trace",
                block_number,
                block_hash = %format!("{block_hash:#x}"),
                error = %err,
                "Apertum trace_debankBlock artifact validation failed"
            );
            err
        })?;
        info!(
            target: "trace",
            block_number,
            block_hash = %format!("{block_hash:#x}"),
            state_diff = state_diff_requested,
            total_ms = request_started.elapsed().as_millis() as u64,
            "Apertum trace_debankBlock"
        );
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Bloom, B64};
    use aws_sdk_s3::config::{Credentials, Region};
    use axum::{
        extract::State,
        http::{StatusCode, Uri},
        Router,
    };
    use flate2::{write::GzEncoder, Compression};
    use leafage_evm_types::{CfgEnv, MainnetSpecId};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    fn gzip_json(value: Value) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&serde_json::to_vec(&value).unwrap())
            .unwrap();
        encoder.finish().unwrap()
    }

    fn header(hash: B256, parent_hash: B256, state_root: B256, number: u64) -> PipelineHeader {
        PipelineHeader {
            number: alloy::primitives::U256::from_limbs([number, 0, 0, 0]),
            hash,
            parent_hash,
            nonce: B64::ZERO,
            mix_hash: B256::ZERO,
            sha3_uncles: B256::ZERO,
            logs_bloom: Bloom::ZERO,
            state_root,
            miner: "0x0000000000000000000000000000000000000000".into(),
            difficulty: alloy::primitives::U256::ZERO,
            extra_data: Default::default(),
            gas_limit: alloy::primitives::U64::from_limbs([1]),
            gas_used: alloy::primitives::U64::ZERO,
            timestamp: alloy::primitives::U64::from_limbs([1]),
            transactions_root: B256::ZERO,
            receipts_root: B256::ZERO,
            base_fee_per_gas: None,
            withdrawals_root: None,
            blob_gas_used: None,
            excess_blob_gas: None,
            parent_beacon_block_root: None,
            requests_hash: None,
        }
    }

    #[derive(Clone)]
    struct MockBlocks {
        blocks: std::collections::HashMap<B256, leafage_evm_types::BlockInfo>,
    }

    impl BlockIndex for MockBlocks {
        type Error = std::convert::Infallible;

        fn get_block_by_id(
            &self,
            block_id: BlockId,
        ) -> std::result::Result<Option<leafage_evm_types::BlockInfo>, Self::Error> {
            Ok(block_id
                .as_block_hash()
                .and_then(|hash| self.blocks.get(&hash))
                .cloned())
        }
    }

    #[derive(Clone)]
    struct MockS3 {
        objects: Arc<std::collections::HashMap<String, Vec<u8>>>,
        requested_keys: Arc<Mutex<Vec<String>>>,
    }

    async fn mock_s3(uri: Uri, State(state): State<MockS3>) -> (StatusCode, Vec<u8>) {
        let key = uri.path().trim_start_matches('/').to_string();
        state.requested_keys.lock().unwrap().push(key.clone());
        match state.objects.get(&key) {
            Some(bytes) => (StatusCode::OK, bytes.clone()),
            None => (StatusCode::NOT_FOUND, Vec::new()),
        }
    }

    #[test]
    fn decodes_writer_gzip_artifacts_and_null_slices() {
        let hash = B256::repeat_byte(0x11);
        let parent_hash = B256::repeat_byte(0x22);
        let state_root = B256::repeat_byte(0x33);
        let block_file = gzip_json(serde_json::json!({
            "block": {"id": format!("{hash:#x}"), "height": 42, "parent_id": format!("{parent_hash:#x}")},
            "txs": null,
            "events": null,
            "traces": null,
            "error_events": null,
            "error_traces": null,
            "storage_contracts": null
        }));
        let decoded = decode_block_file(&block_file).unwrap();
        assert_eq!(decoded.block.id, format!("{hash:#x}"));
        assert!(decoded.txs.is_empty());
        assert!(decoded.events.is_empty());
        assert!(decoded.traces.is_empty());

        let header_bytes =
            gzip_json(serde_json::to_value(header(hash, parent_hash, state_root, 42)).unwrap());
        let decoded_header: PipelineHeader =
            decode_gzip_json(&header_bytes, "test header").unwrap();
        validate_artifacts(
            &decoded,
            &decoded_header,
            None,
            42,
            hash,
            parent_hash,
            state_root,
        )
        .unwrap();
        let mismatched_parent = B256::repeat_byte(0x99);
        assert!(validate_artifacts(
            &decoded,
            &decoded_header,
            None,
            42,
            hash,
            mismatched_parent,
            state_root,
        )
        .is_err());
    }

    #[test]
    fn decodes_state_diff_rlp_and_rejects_trailing_bytes() {
        let diff = BlockStorageDiff {
            hash: B256::repeat_byte(0x44),
            parent_hash: B256::repeat_byte(0x55),
            ..Default::default()
        };
        let encoded = alloy::rlp::encode(&diff);
        let decoded = decode_state_diff(&encoded).unwrap();
        assert_eq!(decoded, diff);

        let mut with_trailing = encoded;
        with_trailing.push(0);
        assert!(decode_state_diff(&with_trailing).is_err());
    }

    #[test]
    fn artifact_keys_match_pipeline_writer_layout() {
        assert_eq!(artifact_key("2786", "v-test", "0xabc"), "2786/v-test/0xabc");
        assert_eq!(artifact_key("2786", "", "0xabc/block"), "2786/0xabc/block");
    }

    #[tokio::test]
    async fn debank_block_reads_writer_artifacts_from_both_s3_buckets() {
        use crate::api_impl::api_impl::{ApiImpl, NoneEvmCustomConfig};

        let hash = B256::repeat_byte(0x11);
        let parent_hash = B256::repeat_byte(0x22);
        let state_root = B256::repeat_byte(0x33);
        let parent_state_root = B256::repeat_byte(0x44);
        let mut current = leafage_evm_types::BlockInfo::default();
        current.header.number = 42;
        current.header.hash = hash;
        current.header.parent_hash = parent_hash;
        current.header.state_root = state_root;
        let mut parent = leafage_evm_types::BlockInfo::default();
        parent.header.number = 41;
        parent.header.hash = parent_hash;
        parent.header.state_root = parent_state_root;

        let mut block_file_json = serde_json::json!({
            "block": {
                "id": format!("{hash:#x}"),
                "height": 42,
                "parent_id": format!("{parent_hash:#x}")
            },
            "txs": null,
            "events": null,
            "traces": null,
            "error_events": null,
            "error_traces": null,
            "storage_contracts": null
        });
        let block_file_bytes = gzip_json(std::mem::take(&mut block_file_json));
        let header_bytes =
            gzip_json(serde_json::to_value(header(hash, parent_hash, state_root, 42)).unwrap());
        let state_diff = BlockStorageDiff {
            hash: state_root,
            parent_hash: parent_state_root,
            ..Default::default()
        };
        let state_diff_bytes = alloy::rlp::encode(&state_diff);
        let objects = std::collections::HashMap::from([
            (format!("outer/2786/v-test/{hash:#x}"), block_file_bytes),
            (format!("nodex/2786/v-test/{hash:#x}/block"), header_bytes),
            (
                format!("nodex/2786/v-test/{state_root:#x}/stateDiff"),
                state_diff_bytes.clone(),
            ),
        ]);
        let requested_keys = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback(mock_s3).with_state(MockS3 {
            objects: Arc::new(objects),
            requested_keys: requested_keys.clone(),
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
        let api_impl = ApiImpl::new(
            MockBlocks {
                blocks: std::collections::HashMap::from([(hash, current), (parent_hash, parent)]),
            },
            CfgEnv::new_with_spec(MainnetSpecId::CANCUN),
            None::<NoneEvmCustomConfig>,
            None,
            None,
            None,
            true,
            false,
            "test".to_string(),
            0,
            None,
            None,
            None,
        );
        let trace = ApertumArchiveTrace::new(
            Api {
                inner: Arc::new(api_impl),
            },
            S3Config {
                client: S3Client::from_conf(s3_config),
                bucket: "outer".to_string(),
                nodex_bucket: Some("nodex".to_string()),
                chain_id: APERTUM_CHAIN_ID.to_string(),
                version: "v-test".to_string(),
            },
        );

        let output = trace
            .debank_block(
                BlockId::Hash(hash.into()),
                Some(TraceBlockOptions { state_diff: true }),
            )
            .await
            .unwrap();
        server.abort();

        assert_eq!(output.block_file.block.id, format!("{hash:#x}"));
        assert_eq!(output.header.hash, hash);
        assert_eq!(
            output.state_diff.unwrap().as_ref(),
            state_diff_bytes.as_slice()
        );
        assert_eq!(output.validation_hash, output.block_file.validation_hash());
        let mut requested_keys = requested_keys.lock().unwrap().clone();
        requested_keys.sort();
        assert_eq!(
            requested_keys,
            vec![
                format!("nodex/2786/v-test/{hash:#x}/block"),
                format!("nodex/2786/v-test/{state_root:#x}/stateDiff"),
                format!("outer/2786/v-test/{hash:#x}"),
            ]
        );
    }
}
