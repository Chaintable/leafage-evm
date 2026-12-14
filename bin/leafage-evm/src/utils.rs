use alloy_rlp::Decodable;
use anyhow::{Context, Result};
use aws_sdk_s3::Client;
use flate2::read;
use jsonrpsee::http_client::HttpClient;
use leafage_evm_rpc::EthApiClient;
use leafage_evm_types::{BlockInfo, BlockStorageDiff, DebankTransaction, H256};
use lru::LruCache;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::LazyLock;
use std::sync::RwLock;
use std::{io::Read, str::FromStr};
use tracing::{debug, trace};

pub(crate) const DEFAULT_S3_READ_TIMEOUT_SECS: u64 = 20;

static S3_BLOCK_CACHE: LazyLock<RwLock<LruCache<H256, BlockInfo>>> =
    LazyLock::new(|| RwLock::new(LruCache::new(NonZeroUsize::new(1024).unwrap())));

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct KafkaS3Config {
    pub topic: String,
    pub brokers: String,
    pub partition: i32,
    pub bucket_name: String,
    #[serde(default)]
    pub bundle_bucket_name: String,
    pub outer_bucket_name: String,
    /// No longer used: the updater keeps no offset between runs. Accepted
    /// so that existing configurations still parse; `standalone` removes
    /// the offset file an earlier version left there.
    #[serde(default)]
    pub offset_dir: String,
    pub s3_chain_id: String,
    #[serde(default)]
    pub version: String,
    /// AWS SDK operation timeout, including retries but excluding response body reads.
    #[serde(default = "default_s3_read_timeout_secs")]
    pub s3_read_timeout_secs: NonZeroU64,
    /// How the Kafka consumer authenticates to the brokers.
    #[serde(default)]
    pub kafka_auth_mode: KafkaAuthMode,
    /// AWS region that signs MSK IAM tokens. When empty, the AWS default
    /// chain's region (such as `AWS_REGION`), then the region in the MSK
    /// broker hostnames.
    #[serde(default)]
    pub kafka_aws_region: String,
}

/// How the Kafka consumer authenticates to the brokers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KafkaAuthMode {
    /// Plaintext, without authentication (MSK port 9092).
    #[default]
    None,
    /// AWS MSK IAM: SASL/OAUTHBEARER over TLS (MSK port 9098), signed with
    /// credentials from the AWS default chain.
    Iam,
}

fn default_s3_read_timeout_secs() -> NonZeroU64 {
    NonZeroU64::new(DEFAULT_S3_READ_TIMEOUT_SECS).unwrap()
}

impl Default for KafkaS3Config {
    fn default() -> Self {
        Self {
            topic: String::new(),
            brokers: String::new(),
            partition: 0,
            bucket_name: String::new(),
            bundle_bucket_name: String::new(),
            outer_bucket_name: String::new(),
            offset_dir: String::new(),
            s3_chain_id: String::new(),
            version: String::new(),
            s3_read_timeout_secs: default_s3_read_timeout_secs(),
            kafka_auth_mode: KafkaAuthMode::None,
            kafka_aws_region: String::new(),
        }
    }
}

/// Parse a [`KafkaS3Config`] CLI argument: an absolute file path or inline JSON.
pub fn parse_kafka_s3_config(arg: &str) -> Result<KafkaS3Config> {
    let kafka_s3_config: KafkaS3Config;
    if arg.starts_with("/") {
        let file = std::fs::File::open(arg)?;
        kafka_s3_config = serde_json::from_reader(file)?;
    } else {
        kafka_s3_config = serde_json::from_str(arg)?;
    }
    Ok(kafka_s3_config)
}

/// Parse an `eth_getBlockBy*` JSON response into [`BlockInfo`].
///
/// alloy 的 `Block` 把 header 字段 `#[serde(flatten)]` 到顶层，而
/// `alloy_consensus::Header::mix_hash`（即 `mixHash`）是必填字段（没有
/// `#[serde(default)]`，也没有 `prevRandao` 别名）。部分链的 RPC 不返回
/// `mixHash`，会导致 "missing field `mixHash`" 的反序列化错误。
///
/// 合并后 `mixHash` 实际承载的是 prevRandao：`block_env_from_block` 在
/// difficulty 为 0 时会读取 `header.mix_hash` 作为 prevrandao。因此当
/// `mixHash` 缺失时，优先复用 RPC 返回的 `prevRandao`（避免丢失真实随机值），
/// 否则才退回零哈希（与 alloy `Header::default()` 一致，对 difficulty 非 0 的
/// 链无影响）。
fn parse_block_info(mut block: Value) -> Result<BlockInfo> {
    if let Some(obj) = block.as_object_mut() {
        if !obj.contains_key("mixHash") {
            let mix_hash = obj
                .get("prevRandao")
                .cloned()
                .unwrap_or_else(|| serde_json::to_value(H256::ZERO).expect("zero hash serializes"));
            obj.insert("mixHash".to_string(), mix_hash);
        }
    }
    serde_json::from_value(block).context("rpc get block by hash parse failed")
}

/// Historical default used only when no explicit addressing strategy is supplied.
pub const HYPEREVM_S3_CHAIN_ID: &str = "999";

/// Object addressing only; the roots inside a StateDiff remain state roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum StateDiffKey {
    StateRoot,
    BlockHash,
}

impl StateDiffKey {
    pub fn resolve(configured: Option<Self>, s3_chain_id: &str) -> Self {
        configured.unwrap_or(if s3_chain_id == HYPEREVM_S3_CHAIN_ID {
            Self::BlockHash
        } else {
            Self::StateRoot
        })
    }

    pub fn object_key(self, block_info: &BlockInfo) -> H256 {
        match self {
            Self::StateRoot => block_info.header.state_root,
            Self::BlockHash => block_info.header.hash,
        }
    }
}

impl std::fmt::Display for StateDiffKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StateRoot => "state-root",
            Self::BlockHash => "block-hash",
        })
    }
}

/// Read one block's [`BlockStorageDiff`] source object from S3, addressed by
/// `diff_key`: the block hash on block-hash-keyed chains, the state root
/// everywhere else. See [`StateDiffKey`].
pub async fn s3_get_block_diff(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    diff_key: H256,
) -> Result<BlockStorageDiff> {
    let s3_key = if version.is_empty() {
        format!("{}/{}/stateDiff", s3_chain_id, diff_key)
    } else {
        format!("{}/{}/{}/stateDiff", s3_chain_id, version, diff_key)
    };
    let s3_obj = s3_client
        .get_object()
        .bucket(bucket_name)
        .key(&s3_key)
        .send()
        .await?;
    let bytes = s3_obj.body.collect().await?.into_bytes();
    let mut payload = bytes.as_ref();
    let block_storage_diff = BlockStorageDiff::decode(&mut payload)?;
    anyhow::ensure!(
        payload.is_empty(),
        "StateDiff {s3_key} has trailing RLP bytes"
    );
    // Correlate with the commit-side logs in StateDBWrapper::update_block via
    // the state root. Enable with RUST_LOG=state_diff=debug (or =trace for
    // per-account / per-slot detail).
    debug!(target: "state_diff",
        "fetched stateDiff: key {}, root {}, parent_root {}, new_accounts {}, deleted_accounts {}, storage_accounts {}, storage_slots {}, new_codes {}",
        diff_key,
        block_storage_diff.hash,
        block_storage_diff.parent_hash,
        block_storage_diff.new_accounts.len(),
        block_storage_diff.deleted_accounts.len(),
        block_storage_diff.storage_diffs.len(),
        block_storage_diff.storage_diffs.iter().map(|d| d.diffs.len()).sum::<usize>(),
        block_storage_diff.new_codes.len(),
    );
    for account in &block_storage_diff.new_accounts {
        trace!(target: "state_diff",
            "fetched account: root {}, address {}, balance {}, nonce {}, code_hash {}",
            block_storage_diff.hash, account.address, account.balance, account.nonce, account.code_hash);
    }
    for address in &block_storage_diff.deleted_accounts {
        trace!(target: "state_diff",
            "fetched deleted account: root {}, address {}", block_storage_diff.hash, address);
    }
    for account_diff in &block_storage_diff.storage_diffs {
        for pair in &account_diff.diffs {
            trace!(target: "state_diff",
                "fetched storage: root {}, address {}, index {}, value {}",
                block_storage_diff.hash, account_diff.address, pair.index, pair.value);
        }
    }
    Ok(block_storage_diff)
}

pub async fn s3_get_block_info(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    block_hash: H256,
) -> Result<BlockInfo> {
    if let Some(block) = S3_BLOCK_CACHE.read().unwrap().peek(&block_hash) {
        return Ok(block.clone());
    }
    let s3_key = if version.is_empty() {
        format!("{}/{}/block", s3_chain_id, block_hash)
    } else {
        format!("{}/{}/{}/block", s3_chain_id, version, block_hash)
    };
    let s3_obj = s3_client
        .get_object()
        .bucket(bucket_name)
        .key(&s3_key)
        .send()
        .await
        .context(format!("{bucket_name}: {s3_key}"))?;
    let bytes = s3_obj.body.collect().await?.into_bytes();
    let mut gz = read::GzDecoder::new(&bytes[..]);
    let mut bytes = Vec::new();
    gz.read_to_end(&mut bytes)?;
    let block: BlockInfo = serde_json::from_slice(&bytes)?;
    S3_BLOCK_CACHE
        .write()
        .unwrap()
        .put(block_hash, block.clone());
    Ok(block)
}

pub async fn s3_get_block_transactions(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    block_hash: H256,
) -> Result<Vec<DebankTransaction>> {
    let s3_key = if version.is_empty() {
        format!("{}/{}", s3_chain_id, block_hash)
    } else {
        format!("{}/{}/{}", s3_chain_id, version, block_hash)
    };
    let s3_obj = s3_client
        .get_object()
        .bucket(bucket_name)
        .key(&s3_key)
        .send()
        .await
        .context(format!("{bucket_name}: {s3_key}"))?;
    let bytes = s3_obj.body.collect().await?.into_bytes();
    let mut gz = read::GzDecoder::new(&bytes[..]);
    let mut bytes = Vec::new();
    gz.read_to_end(&mut bytes)?;
    let block_file: Value = serde_json::from_slice(&bytes)?;
    Ok(match block_file.get("txs").cloned() {
        None => Vec::new(),
        Some(txs) => serde_json::from_value(txs)?,
    })
}

pub async fn s3_get_block_transactions_by_number(
    rpc_client: &Option<HttpClient>,
    s3_client: &Client,
    outer_bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    number: u64,
) -> Result<Vec<DebankTransaction>> {
    let transactions = match rpc_client {
        Some(rpc) => {
            let block = rpc
                .get_block_by_number(number.into(), false)
                .await
                .context(format!("rpc get block by hash failed, {number}"))?;
            if block.is_none() {
                return Err(anyhow::anyhow!(
                    "rpc get block by hash returned none, {number}"
                ));
            }
            let block: BlockInfo = parse_block_info(block.unwrap())?;
            s3_get_block_transactions(
                s3_client,
                outer_bucket_name,
                s3_chain_id,
                version,
                block.header.hash,
            )
            .await
            .context(format!("s3 get transactions failed, {}", block.header.hash))?
        }
        None => {
            let block_hash = s3_get_block_hash_by_number(
                s3_client,
                outer_bucket_name,
                s3_chain_id,
                version,
                number,
            )
            .await?;
            s3_get_block_transactions(
                s3_client,
                outer_bucket_name,
                s3_chain_id,
                version,
                block_hash,
            )
            .await
            .context(format!("s3 get transactions failed, {block_hash}"))?
        }
    };
    Ok(transactions)
}

pub async fn s3_get_block_hash_by_number(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    number: u64,
) -> Result<H256> {
    #[derive(Clone, Debug, Default, Deserialize, Serialize)]
    #[serde(rename_all = "snake_case")]
    struct BlockValidation {
        pub validation_hash: i64,
        pub is_fork: bool,
    }
    let prefix = if version.is_empty() {
        format!("{}/{}/", s3_chain_id, number)
    } else {
        format!("{}/{}/{}/", s3_chain_id, version, number)
    };
    let list_output = s3_client
        .list_objects_v2()
        .bucket(bucket_name)
        .prefix(&prefix)
        .send()
        .await
        .context(format!(
            "Failed to list objects in bucket {bucket_name} with prefix {prefix}"
        ))?;
    // 只有一个对象，肯定没有fork，直接返回
    if list_output.contents().len() == 1 {
        let hash_str = list_output.contents()[0]
            .key()
            .unwrap()
            .strip_prefix(&prefix)
            .ok_or_else(|| anyhow::anyhow!("Failed to strip prefix {prefix} from key"))?;
        return H256::from_str(hash_str)
            .context(format!("Failed to parse block hash from key {hash_str}"));
    }
    for object in list_output.contents() {
        if let Some(key) = object.key() {
            let s3_obj = s3_client
                .get_object()
                .bucket(bucket_name)
                .key(key)
                .send()
                .await
                .context(format!("{bucket_name}: {key}"))?;
            let bytes = s3_obj.body.collect().await?.into_bytes();
            let mut gz = read::GzDecoder::new(&bytes[..]);
            let mut bytes = Vec::new();
            gz.read_to_end(&mut bytes)?;
            let block_validation: BlockValidation = serde_json::from_slice(&bytes)
                .context(format!("Failed to parse block validation"))?;
            if !block_validation.is_fork {
                let hash_str = key.strip_prefix(&prefix).ok_or_else(|| {
                    anyhow::anyhow!("Failed to strip prefix {prefix} from key {key}")
                })?;
                return H256::from_str(hash_str)
                    .context(format!("Failed to parse block hash from key {hash_str}"));
            }
        }
    }
    Err(anyhow::anyhow!(
        "No valid block hash found for number {number} in chain {s3_chain_id}"
    ))
}

/// Resolve a block number to its [`BlockInfo`], preferring the RPC client
/// when available and falling back to the S3 outer-bucket number index.
pub async fn s3_get_block_info_by_number(
    rpc_client: &Option<HttpClient>,
    s3_client: &Client,
    bucket_name: &str,
    outer_bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    number: u64,
) -> Result<BlockInfo> {
    match rpc_client {
        Some(rpc) => {
            let block = rpc
                .get_block_by_number(number.into(), false)
                .await
                .context(format!("rpc get block by hash failed, {number}"))?;
            if block.is_none() {
                return Err(anyhow::anyhow!(
                    "rpc get block by hash returned none, {number}"
                ));
            }
            parse_block_info(block.unwrap())
        }
        None => {
            let block_hash = s3_get_block_hash_by_number(
                s3_client,
                outer_bucket_name,
                s3_chain_id,
                version,
                number,
            )
            .await?;
            s3_get_block_info(s3_client, bucket_name, s3_chain_id, version, block_hash)
                .await
                .context(format!("s3 get block info failed, {block_hash}"))
        }
    }
}

/// Read the stateDiff object for an already-resolved [`BlockInfo`].
async fn s3_fetch_block_diff(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    state_diff_key: StateDiffKey,
    block_info: &BlockInfo,
) -> Result<BlockStorageDiff> {
    s3_get_block_diff(
        s3_client,
        bucket_name,
        s3_chain_id,
        version,
        state_diff_key.object_key(block_info),
    )
    .await
    .context(format!(
        "s3 get block diff failed, hash: {}, root: {}, number: {}",
        block_info.header.hash, block_info.header.state_root, block_info.header.number
    ))
}

/// Compute the [`BlockStorageDiff`] for an already-resolved [`BlockInfo`].
///
/// On block-hash-keyed chains the diff is always read from S3. Everywhere else
/// the parent is fetched (by hash) and the state roots compared: an unchanged
/// root yields an empty diff, otherwise the diff is read from S3.
async fn s3_resolve_block_diff(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    state_diff_key: StateDiffKey,
    block_info: &BlockInfo,
) -> Result<BlockStorageDiff> {
    // Every block has its own object here, so there is nothing to infer from
    // the parent and no reason to read its Header.
    if state_diff_key == StateDiffKey::BlockHash {
        return s3_fetch_block_diff(
            s3_client,
            bucket_name,
            s3_chain_id,
            version,
            state_diff_key,
            block_info,
        )
        .await;
    }
    let parent_block_info = s3_get_block_info(
        s3_client,
        bucket_name,
        s3_chain_id,
        version,
        block_info.header.parent_hash,
    )
    .await
    .context(format!(
        "s3 get parent block info failed, {}",
        block_info.header.parent_hash
    ))?;
    s3_resolve_block_diff_with_parent_state_root(
        s3_client,
        bucket_name,
        s3_chain_id,
        version,
        state_diff_key,
        block_info,
        parent_block_info.header.state_root,
    )
    .await
}

async fn s3_resolve_block_diff_with_parent_state_root(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    state_diff_key: StateDiffKey,
    block_info: &BlockInfo,
    parent_state_root: H256,
) -> Result<BlockStorageDiff> {
    if state_diff_key == StateDiffKey::BlockHash {
        return s3_fetch_block_diff(
            s3_client,
            bucket_name,
            s3_chain_id,
            version,
            state_diff_key,
            block_info,
        )
        .await;
    }
    if parent_state_root != block_info.header.state_root {
        s3_fetch_block_diff(
            s3_client,
            bucket_name,
            s3_chain_id,
            version,
            state_diff_key,
            block_info,
        )
        .await
    } else {
        Ok(BlockStorageDiff {
            hash: block_info.header.state_root,
            parent_hash: parent_state_root,
            ..Default::default()
        })
    }
}

pub async fn s3_get_block_info_and_diff_by_number(
    rpc_client: &Option<HttpClient>,
    s3_client: &Client,
    bucket_name: &str,
    outer_bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    state_diff_key: StateDiffKey,
    number: u64,
) -> Result<(BlockInfo, BlockStorageDiff)> {
    let block_info = s3_get_block_info_by_number(
        rpc_client,
        s3_client,
        bucket_name,
        outer_bucket_name,
        s3_chain_id,
        version,
        number,
    )
    .await?;

    let block_diff = s3_resolve_block_diff(
        s3_client,
        bucket_name,
        s3_chain_id,
        version,
        state_diff_key,
        &block_info,
    )
    .await?;
    Ok((block_info, block_diff))
}

/// Resolve a block by number when the caller already has its parent's state
/// root. This avoids reading the parent Header source object, which may have
/// been deleted after its bundle was compacted.
#[allow(clippy::too_many_arguments)]
pub async fn s3_get_block_info_and_diff_by_number_with_parent_state_root(
    rpc_client: &Option<HttpClient>,
    s3_client: &Client,
    bucket_name: &str,
    outer_bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    state_diff_key: StateDiffKey,
    number: u64,
    parent_state_root: H256,
) -> Result<(BlockInfo, BlockStorageDiff)> {
    let block_info = s3_get_block_info_by_number(
        rpc_client,
        s3_client,
        bucket_name,
        outer_bucket_name,
        s3_chain_id,
        version,
        number,
    )
    .await?;
    let block_diff = s3_resolve_block_diff_with_parent_state_root(
        s3_client,
        bucket_name,
        s3_chain_id,
        version,
        state_diff_key,
        &block_info,
        parent_state_root,
    )
    .await?;
    Ok((block_info, block_diff))
}

/// Resolve a block to its [`BlockInfo`] and [`BlockStorageDiff`] strictly by
/// hash, following the by-hash S3 layout instead of the by-number index. Used
/// to backfill the chain tip along the exact parent-hash links carried by
/// Kafka, so a reorg near the tip cannot make the by-number index resolve a
/// sibling on the wrong branch.
pub async fn s3_get_block_info_and_diff_by_hash(
    s3_client: &Client,
    bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    state_diff_key: StateDiffKey,
    hash: H256,
) -> Result<(BlockInfo, BlockStorageDiff)> {
    let block_info = s3_get_block_info(s3_client, bucket_name, s3_chain_id, version, hash).await?;
    let block_diff = s3_resolve_block_diff(
        s3_client,
        bucket_name,
        s3_chain_id,
        version,
        state_diff_key,
        &block_info,
    )
    .await?;
    Ok((block_info, block_diff))
}

pub async fn s3_get_block_info_and_diff_by_number_for_genesis(
    rpc_client: &Option<HttpClient>,
    s3_client: &Client,
    bucket_name: &str,
    outer_bucket_name: &str,
    s3_chain_id: &str,
    version: &str,
    state_diff_key: StateDiffKey,
    number: u64,
) -> Result<(BlockInfo, BlockStorageDiff)> {
    let block_info = s3_get_block_info_by_number(
        rpc_client,
        s3_client,
        bucket_name,
        outer_bucket_name,
        s3_chain_id,
        version,
        number,
    )
    .await?;
    let block_diff = s3_fetch_block_diff(
        s3_client,
        bucket_name,
        s3_chain_id,
        version,
        state_diff_key,
        &block_info,
    )
    .await?;
    Ok((block_info, block_diff))
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct EtcdRegisterConfig {
    pub endpoints: Vec<String>,
    pub keep_alive_interval_ms: u64,
    #[serde(default)]
    pub meta: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInfo {
    pub state_type: u64,
    pub address: String,
    pub port: u64,
    pub node_type: u64,
}

#[derive(Debug, Clone)]
#[repr(u64)]
#[allow(dead_code)]
pub enum StateType {
    Latest = 1,
    Delay = 2,
    Offline = 3,
}

#[derive(Debug, Clone, Copy)]
#[repr(u64)]
pub enum NodeType {
    State = 1,
    Archive = 2,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_rlp::Encodable;
    use aws_sdk_s3::config::{Credentials, Region};
    use axum::{
        body::Body,
        extract::State,
        http::{Request, Response},
        Router,
    };
    use std::sync::{Arc, Mutex};

    #[test]
    fn s3_timeout_config_defaults_and_rejects_zero() {
        let mut json = serde_json::json!({
            "topic": "blocks", "brokers": "localhost:9092", "partition": 0,
            "bucket_name": "source", "outer_bucket_name": "outer", "s3_chain_id": "4663"
        });
        let config = parse_kafka_s3_config(&json.to_string()).unwrap();
        assert_eq!(
            config.s3_read_timeout_secs.get(),
            DEFAULT_S3_READ_TIMEOUT_SECS
        );
        assert_eq!(
            KafkaS3Config::default().s3_read_timeout_secs.get(),
            DEFAULT_S3_READ_TIMEOUT_SECS
        );

        json["s3_read_timeout_secs"] = serde_json::json!(120);
        let config = parse_kafka_s3_config(&json.to_string()).unwrap();
        assert_eq!(config.s3_read_timeout_secs.get(), 120);

        json["s3_read_timeout_secs"] = serde_json::json!(0);
        assert!(parse_kafka_s3_config(&json.to_string()).is_err());
    }

    #[test]
    fn kafka_auth_defaults_to_none_and_parses_iam() {
        let mut json = serde_json::json!({
            "topic": "blocks", "brokers": "localhost:9092", "partition": 0,
            "bucket_name": "source", "outer_bucket_name": "outer", "s3_chain_id": "56"
        });
        let config = parse_kafka_s3_config(&json.to_string()).unwrap();
        assert_eq!(config.kafka_auth_mode, KafkaAuthMode::None);
        assert!(config.kafka_aws_region.is_empty());

        json["kafka_auth_mode"] = serde_json::json!("iam");
        json["kafka_aws_region"] = serde_json::json!("ap-northeast-1");
        let config = parse_kafka_s3_config(&json.to_string()).unwrap();
        assert_eq!(config.kafka_auth_mode, KafkaAuthMode::Iam);
        assert_eq!(config.kafka_aws_region, "ap-northeast-1");

        json["kafka_auth_mode"] = serde_json::json!("none");
        let config = parse_kafka_s3_config(&json.to_string()).unwrap();
        assert_eq!(config.kafka_auth_mode, KafkaAuthMode::None);

        json["kafka_auth_mode"] = serde_json::json!("scram");
        assert!(parse_kafka_s3_config(&json.to_string()).is_err());
    }

    /// The registration never had a lease; a config that still carries the
    /// removed `lease_ttl_s` keeps parsing.
    #[test]
    fn etcd_config_ignores_the_removed_lease_ttl() {
        let config: EtcdRegisterConfig = serde_json::from_str(
            r#"{"endpoints": ["http://etcd:2379"], "keep_alive_interval_ms": 1000, "lease_ttl_s": 10}"#,
        )
        .unwrap();
        assert_eq!(config.endpoints, ["http://etcd:2379"]);
        assert_eq!(config.keep_alive_interval_ms, 1000);
        assert!(config.meta.is_empty());
    }

    type DiffServerState = (Vec<u8>, Arc<Mutex<Vec<String>>>);

    fn test_hash(value: u8) -> H256 {
        H256::from([value; 32])
    }

    async fn serve_diff(
        State((body, requests)): State<DiffServerState>,
        request: Request<Body>,
    ) -> Response<Body> {
        requests
            .lock()
            .unwrap()
            .push(request.uri().path().to_owned());
        Response::builder()
            .header("content-length", body.len())
            .body(Body::from(body))
            .unwrap()
    }

    /// Drive `s3_resolve_block_diff_with_parent_state_root` against a stub S3
    /// serving `diff`, returning the resolved diff and the request paths.
    /// Stand up a stub S3 serving `body` for every key, returning a client
    /// pointed at it, the recorded request paths, and the server handle.
    async fn diff_stub(
        body: Vec<u8>,
    ) -> (Client, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(serve_diff)
            .with_state((body, requests.clone()));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let config = aws_sdk_s3::Config::builder()
            .behavior_version_latest()
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .endpoint_url(format!("http://{address}"))
            .force_path_style(true)
            .build();
        (Client::from_conf(config), requests, server)
    }

    async fn resolve_against_stub(
        s3_chain_id: &str,
        block_info: &BlockInfo,
        parent_state_root: H256,
        diff: &BlockStorageDiff,
    ) -> (BlockStorageDiff, Vec<String>) {
        let mut body = Vec::new();
        diff.encode(&mut body);
        let (client, requests, server) = diff_stub(body).await;

        let actual = s3_resolve_block_diff_with_parent_state_root(
            &client,
            "source",
            s3_chain_id,
            "",
            StateDiffKey::resolve(None, s3_chain_id),
            block_info,
            parent_state_root,
        )
        .await
        .unwrap();
        server.abort();
        let paths = requests.lock().unwrap().clone();
        (actual, paths)
    }

    /// Exercise the actual genesis, number catch-up, resumed hand-off and
    /// parent-hash backfill entry points against versioned Classic objects.
    #[tokio::test]
    async fn classic_block_hash_keys_cover_all_source_read_paths() {
        use crate::bundle::tests::{mock_client, MockS3};
        use flate2::{write::GzEncoder, Compression};
        use std::{collections::HashMap, io::Write};
        let mut objects = HashMap::new();
        let mut blocks = Vec::new();
        for number in 0..3 {
            let mut block = BlockInfo::default();
            block.header.number = number;
            block.header.state_root = H256::ZERO;
            block.header.hash = test_hash(110 + number as u8);
            block.header.parent_hash = test_hash(109 + number as u8);
            let mut gz = GzEncoder::new(Vec::new(), Compression::default());
            gz.write_all(&serde_json::to_vec(&block).unwrap()).unwrap();
            objects.insert(
                format!("42161/v1/{}/block", block.header.hash),
                gz.finish().unwrap(),
            );
            let diff = BlockStorageDiff {
                deleted_accounts: vec![Default::default()],
                ..Default::default()
            };
            objects.insert(
                format!("42161/v1/{}/stateDiff", block.header.hash),
                alloy_rlp::encode(&diff),
            );
            blocks.push(block);
        }
        let state = MockS3::with_objects(objects);
        let requests = state.requests.clone();
        let (client, server) = mock_client(state).await;
        let rpc_blocks = blocks.clone();
        let rpc_app = Router::new().fallback(move |axum::Json(request): axum::Json<Value>| {
            let blocks = rpc_blocks.clone();
            async move {
                let number = u64::from_str_radix(request["params"][0].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                axum::Json(serde_json::json!({"jsonrpc":"2.0", "id":request["id"], "result":blocks[number as usize]}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc = Some(
            jsonrpsee::http_client::HttpClientBuilder::default()
                .build(format!("http://{}", listener.local_addr().unwrap()))
                .unwrap(),
        );
        let rpc_server = tokio::spawn(async move {
            axum::serve(listener, rpc_app).await.unwrap();
        });
        let mode = StateDiffKey::BlockHash;
        let genesis = s3_get_block_info_and_diff_by_number_for_genesis(
            &rpc, &client, "source", "outer", "42161", "v1", mode, 0,
        )
        .await
        .unwrap();
        let normal = s3_get_block_info_and_diff_by_number(
            &rpc, &client, "source", "outer", "42161", "v1", mode, 1,
        )
        .await
        .unwrap();
        let resumed = s3_get_block_info_and_diff_by_number_with_parent_state_root(
            &rpc,
            &client,
            "source",
            "outer",
            "42161",
            "v1",
            mode,
            2,
            H256::ZERO,
        )
        .await
        .unwrap();
        let by_hash = s3_get_block_info_and_diff_by_hash(
            &client,
            "source",
            "42161",
            "v1",
            mode,
            blocks[1].header.hash,
        )
        .await
        .unwrap();
        for (block, diff) in [genesis, normal, resumed, by_hash] {
            assert_eq!(block.header.state_root, H256::ZERO);
            assert_eq!(diff.hash, H256::ZERO);
            assert_eq!(diff.parent_hash, H256::ZERO);
            assert_eq!(diff.deleted_accounts.len(), 1);
        }
        let diff_keys: Vec<_> = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.ends_with("/stateDiff"))
            .map(|(key, _)| key.clone())
            .collect();
        assert_eq!(
            diff_keys,
            [0, 1, 2, 1].map(|n| format!("42161/v1/{}/stateDiff", blocks[n].header.hash))
        );
        server.abort();
        rpc_server.abort();
    }

    #[tokio::test]
    async fn block_hash_missing_or_malformed_diff_never_becomes_empty() {
        use crate::bundle::tests::{mock_client, MockS3};
        use std::collections::HashMap;
        let mut block = BlockInfo::default();
        block.header.hash = test_hash(120);
        let key = format!("42161/v1/{}/stateDiff", block.header.hash);
        let mut trailing = alloy_rlp::encode(BlockStorageDiff::default());
        trailing.push(0);
        for payload in [None, Some(vec![]), Some(vec![0xff]), Some(trailing)] {
            // A valid state-root object is deliberately present: it must never
            // be used as a fallback for an absent or corrupt block-hash object.
            let mut objects = HashMap::from([(
                format!("42161/v1/{}/stateDiff", H256::ZERO),
                alloy_rlp::encode(BlockStorageDiff::default()),
            )]);
            if let Some(payload) = payload {
                objects.insert(key.clone(), payload);
            }
            let state = MockS3::with_objects(objects);
            let requests = state.requests.clone();
            let (client, server) = mock_client(state).await;
            let result = s3_resolve_block_diff_with_parent_state_root(
                &client,
                "source",
                "42161",
                "v1",
                StateDiffKey::BlockHash,
                &block,
                H256::ZERO,
            )
            .await;
            server.abort();
            assert!(result.is_err());
            assert!(requests
                .lock()
                .unwrap()
                .iter()
                .all(|(requested, _)| requested == &key));
        }
    }

    #[tokio::test]
    async fn explicit_state_root_overrides_hyperevm_default() {
        let mut block = BlockInfo::default();
        block.header.hash = test_hash(130);
        block.header.state_root = test_hash(131);
        let diff = BlockStorageDiff {
            hash: block.header.state_root,
            ..Default::default()
        };
        let (client, requests, server) = diff_stub(alloy_rlp::encode(&diff)).await;
        let key = StateDiffKey::resolve(Some(StateDiffKey::StateRoot), "999");
        assert_eq!(
            s3_resolve_block_diff_with_parent_state_root(
                &client,
                "source",
                "999",
                "",
                key,
                &block,
                H256::ZERO
            )
            .await
            .unwrap(),
            diff
        );
        assert_eq!(
            *requests.lock().unwrap(),
            vec![format!("/source/999/{}/stateDiff", block.header.state_root)]
        );
        requests.lock().unwrap().clear();
        let unchanged = s3_resolve_block_diff_with_parent_state_root(
            &client,
            "source",
            "999",
            "",
            key,
            &block,
            block.header.state_root,
        )
        .await
        .unwrap();
        assert_eq!(unchanged.hash, block.header.state_root);
        assert_eq!(unchanged.parent_hash, block.header.state_root);
        assert!(requests.lock().unwrap().is_empty());
        server.abort();
    }

    /// Only chain 999 switches layout. Everything else — including ids that
    /// merely resemble it — keeps the state root.
    #[test]
    fn only_chain_999_is_keyed_by_block_hash() {
        let mut block_info = BlockInfo::default();
        block_info.header.state_root = test_hash(2);
        block_info.header.hash = test_hash(3);

        for s3_chain_id in ["1", "56", "137", "9999", "99", "0999", " 999", "999a", ""] {
            assert!(
                StateDiffKey::resolve(None, s3_chain_id) == StateDiffKey::StateRoot,
                "{s3_chain_id:?} must keep the state-root layout"
            );
            assert_eq!(
                StateDiffKey::resolve(None, s3_chain_id).object_key(&block_info),
                block_info.header.state_root,
                "{s3_chain_id:?} must key the diff by state root"
            );
        }

        assert_eq!(StateDiffKey::resolve(None, "999"), StateDiffKey::BlockHash);
        assert_eq!(
            StateDiffKey::resolve(None, "999").object_key(&block_info),
            block_info.header.hash,
            "chain 999 must key the diff by block hash"
        );
    }

    /// The genesis path has no parent to compare against, so it always
    /// fetches — but on a legacy chain still under the state-root key. This is
    /// the read that a cold start performs first.
    #[tokio::test]
    async fn legacy_chain_keys_the_genesis_diff_by_state_root() {
        let block_root = test_hash(2);
        let mut block_info = BlockInfo::default();
        block_info.header.state_root = block_root;
        block_info.header.hash = test_hash(3);
        let expected = BlockStorageDiff {
            hash: block_root,
            ..Default::default()
        };
        let mut body = Vec::new();
        expected.encode(&mut body);
        let (client, requests, server) = diff_stub(body).await;

        let actual = s3_fetch_block_diff(
            &client,
            "source",
            "1",
            "",
            StateDiffKey::StateRoot,
            &block_info,
        )
        .await
        .unwrap();

        server.abort();
        assert_eq!(actual, expected);
        assert_eq!(
            *requests.lock().unwrap(),
            vec![format!("/source/1/{block_root}/stateDiff")]
        );
    }

    /// Chains other than HyperEVM keep the legacy layout: the object is keyed
    /// by state root, and a known parent root avoids reading the parent Header.
    #[tokio::test]
    async fn legacy_chain_keys_the_diff_by_state_root() {
        let parent_root = test_hash(1);
        let block_root = test_hash(2);
        // Distinct from the state roots, so a by-hash key would be visible.
        let block_hash = test_hash(3);
        let mut block_info = BlockInfo::default();
        block_info.header.state_root = block_root;
        block_info.header.hash = block_hash;
        let expected = BlockStorageDiff {
            hash: block_root,
            parent_hash: parent_root,
            ..Default::default()
        };

        let (actual, paths) = resolve_against_stub("1", &block_info, parent_root, &expected).await;

        assert_eq!(actual, expected);
        assert_eq!(paths, vec![format!("/source/1/{block_root}/stateDiff")]);
    }

    /// And they still skip the fetch entirely when the root has not moved.
    #[tokio::test]
    async fn legacy_chain_skips_the_fetch_when_the_state_root_is_unchanged() {
        let block_root = test_hash(2);
        let mut block_info = BlockInfo::default();
        block_info.header.state_root = block_root;
        block_info.header.hash = test_hash(3);

        let (actual, paths) =
            resolve_against_stub("1", &block_info, block_root, &BlockStorageDiff::default()).await;

        assert_eq!(
            actual,
            BlockStorageDiff {
                hash: block_root,
                parent_hash: block_root,
                ..Default::default()
            }
        );
        assert!(paths.is_empty(), "expected no S3 request, got {paths:?}");
    }

    /// HyperEVM reports a zero state root on every block, so an equal-root test
    /// would match every one of them. Its diffs are keyed by block hash and
    /// fetched unconditionally.
    #[tokio::test]
    async fn hyperevm_fetches_the_diff_by_hash_even_when_the_state_root_is_unchanged() {
        let block_root = H256::ZERO;
        let block_hash = test_hash(3);
        let mut block_info = BlockInfo::default();
        block_info.header.state_root = block_root;
        block_info.header.hash = block_hash;
        let expected = BlockStorageDiff {
            hash: block_root,
            parent_hash: block_root,
            ..Default::default()
        };

        let (actual, paths) =
            resolve_against_stub(HYPEREVM_S3_CHAIN_ID, &block_info, block_root, &expected).await;

        assert_eq!(actual, expected);
        // Exactly one request, for the diff: no parent Header read.
        assert_eq!(paths, vec![format!("/source/999/{block_hash}/stateDiff")]);
    }
}

/// CLI selector for the node type registered to etcd. `Auto` (the default)
/// preserves the historical behavior of deriving the type from `--archive`;
/// `State`/`Archive` override it explicitly.
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
pub enum NodeTypeArg {
    /// Derive from `--archive`: archive nodes register as archive, all
    /// others as state.
    #[default]
    Auto,
    /// Register as a state node (node_type = 1) regardless of `--archive`.
    State,
    /// Register as an archive node (node_type = 2) regardless of `--archive`.
    Archive,
}

impl NodeTypeArg {
    /// Resolve to the concrete [`NodeType`] written to etcd, falling back to
    /// `is_archive` when `Auto`.
    pub fn resolve(self, is_archive: bool) -> NodeType {
        match self {
            NodeTypeArg::Auto if is_archive => NodeType::Archive,
            NodeTypeArg::Auto => NodeType::State,
            NodeTypeArg::State => NodeType::State,
            NodeTypeArg::Archive => NodeType::Archive,
        }
    }
}
