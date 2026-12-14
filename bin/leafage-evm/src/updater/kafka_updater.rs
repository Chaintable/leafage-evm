use super::msk_iam::{self, MskIamAuth};
use crate::bundle::{bundle_end, s3_read_bundle};
use crate::utils::{
    s3_get_block_diff, s3_get_block_info, s3_get_block_info_and_diff_by_hash,
    s3_get_block_info_and_diff_by_number,
    s3_get_block_info_and_diff_by_number_with_parent_state_root, KafkaAuthMode, KafkaS3Config,
    StateDiffKey,
};
use anyhow::{Context, Result};
use aws_sdk_s3::{config::timeout::TimeoutConfig, Client};
use futures::stream::StreamExt;
use jsonrpsee::http_client::{HttpClient, HttpClientBuilder};
use leafage_evm_storage::{
    BlockContext, EvmStorageRead, EvmStorageWrite,
};
use leafage_evm_types::{
    BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff, KafkaBlockChangeNotification,
    KafkaBlockContext, H256,
};
use rdkafka::{
    client::{ClientContext, OAuthToken},
    consumer::{Consumer, ConsumerContext, StreamConsumer},
    error::{KafkaError, KafkaResult},
    message::BorrowedMessage,
    types::RDKafkaErrorCode,
    util::Timeout,
    ClientConfig, Message, Offset, TopicPartitionList,
};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::{sync::watch, task::JoinSet, time};
use tracing::{debug, error, info, warn};

#[derive(Debug, Clone)]
struct BlockContextWithOffset {
    block_diff: BlockStorageDiff,
    block_info: BlockInfo,
}

/// Builds the librdkafka configuration for the updater consumer.
fn consumer_config(kafka_s3_cfg: &KafkaS3Config) -> ClientConfig {
    let mut config = ClientConfig::new();
    config
        .set("bootstrap.servers", &kafka_s3_cfg.brokers)
        .set("enable.partition.eof", "false")
        .set("session.timeout.ms", "6000")
        .set("enable.auto.commit", "false")
        // Never let librdkafka silently jump to the latest offset when the
        // fetch position has been expired by retention: that skips blocks and
        // leaves the tree with an unfillable parent-hash gap. Surface it as
        // `ERR__AUTO_OFFSET_RESET` instead; the loop then exits and the
        // restart catches up from S3 via `init_offset`.
        .set("auto.offset.reset", "error")
        .set(
            "group.id",
            format!("leafage-evm-group-{}", kafka_s3_cfg.s3_chain_id),
        );
    if kafka_s3_cfg.kafka_auth_mode == KafkaAuthMode::Iam {
        config
            .set("security.protocol", "SASL_SSL")
            .set("sasl.mechanism", "OAUTHBEARER")
            // OpenSSL is linked statically, so its built-in CA path does not
            // exist on the host: look for the system bundle instead.
            .set("ssl.ca.location", "probe");
    }
    config
}

/// The updater's Kafka consumer.
type KafkaConsumer = StreamConsumer<UpdaterContext>;

/// Consumer context that answers librdkafka's token refresh requests when
/// the consumer authenticates with MSK IAM.
#[derive(Default)]
struct UpdaterContext {
    msk_iam: Option<Arc<MskIamAuth>>,
}

impl ClientContext for UpdaterContext {
    const ENABLE_REFRESH_OAUTH_TOKEN: bool = true;

    fn generate_oauth_token(
        &self,
        _oauthbearer_config: Option<&str>,
    ) -> std::result::Result<OAuthToken, Box<dyn std::error::Error>> {
        let auth = self
            .msk_iam
            .as_ref()
            .ok_or("an OAUTHBEARER token was requested without MSK IAM")?;
        Ok(auth.token()?)
    }
}

impl ConsumerContext for UpdaterContext {}

/// Creates the updater's consumer. With MSK IAM, the AWS region and
/// credentials are resolved first, so a missing one fails the start; the
/// first token is set right away, and a task keeps it fresh (see
/// [`msk_iam`]).
async fn create_consumer(kafka_s3_cfg: &KafkaS3Config) -> Result<Arc<KafkaConsumer>> {
    let msk_iam = match kafka_s3_cfg.kafka_auth_mode {
        KafkaAuthMode::None => None,
        KafkaAuthMode::Iam => Some(Arc::new(
            MskIamAuth::new(&kafka_s3_cfg.kafka_aws_region, &kafka_s3_cfg.brokers).await?,
        )),
    };
    let consumer: Arc<KafkaConsumer> = Arc::new(
        consumer_config(kafka_s3_cfg).create_with_context(UpdaterContext {
            msk_iam: msk_iam.clone(),
        })?,
    );
    if let Some(auth) = msk_iam {
        auth.set_token(consumer.client())?;
        info!(target: "updater", "kafka consumer authenticates with AWS MSK IAM, region {}", auth.region());
        msk_iam::spawn_token_refresher(auth, Arc::downgrade(&consumer));
    }
    Ok(consumer)
}

/// What the caller must do after draining a chunk of the consumer stream,
/// in addition to applying the returned messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ChunkSignal {
    /// Nothing beyond applying the messages.
    None,
    /// librdkafka reported the fetch offset is out of range (expired by
    /// retention) and has paused the partition. Continuing would skip blocks,
    /// so the process must restart and let `init_offset` catch up from S3.
    ResetOffset,
    /// librdkafka raised a fatal error; the client is unusable from now on.
    Fatal,
}

/// Splits one `ready_chunks` batch into the messages to apply and the signal
/// derived from any error items librdkafka interleaved with them.
///
/// Error items are interleaved with messages in the same queue, so a broker
/// restart typically yields `[Err(transport), Ok(..), Ok(..)]`. Transport and
/// similar transient errors are only logged: librdkafka retries the fetch from
/// the same position, so the messages after the error are still contiguous and
/// must be applied, never dropped.
fn split_chunk<M>(chunk: Vec<KafkaResult<M>>) -> (Vec<M>, ChunkSignal) {
    let mut msgs = vec![];
    let mut signal = ChunkSignal::None;
    for message in chunk {
        match message {
            Ok(message) => msgs.push(message),
            Err(err) => {
                error!(target:"updater", "Failed to receive message: {:?}", err);
                let err_signal = match err {
                    KafkaError::MessageConsumptionFatal(_) => ChunkSignal::Fatal,
                    KafkaError::MessageConsumption(
                        RDKafkaErrorCode::AutoOffsetReset | RDKafkaErrorCode::OffsetOutOfRange,
                    ) => ChunkSignal::ResetOffset,
                    _ => ChunkSignal::None,
                };
                signal = signal.max(err_signal);
            }
        }
    }
    (msgs, signal)
}

/// [`Updater`] is used to update the snapshot tree to the latest block
pub struct Updater<Tree> {
    rpc_client: Option<HttpClient>,
    kafka_s3_cfg: KafkaS3Config,
    state_diff_key: StateDiffKey,
    consumer: Arc<KafkaConsumer>,
    s3_client: Client,
    tree: Tree,
    max_diff_depth: usize,
    hash_to_blockctx: Mutex<HashMap<H256, BlockContextWithOffset>>,
    read_from_kafka: bool,
    init_task_queue_size: usize,
    /// Reorg buffer depth for S3 catch-up: the number of blocks below the
    /// Kafka head that are backfilled by following the exact parent-hash chain
    /// instead of the by-number index. 0 disables it (legacy behavior).
    catchup_safe_depth: usize,
    bundle_range_size_mib: u32,
    /// Bundle reads stop permanently after the first definitive miss in this
    /// process. Retries continue from the in-memory latest block, so they do
    /// not need to reread the already-applied bundle prefix.
    read_from_bundle: AtomicBool,
    /// A batch whose newest block is at most this old marks the node as
    /// caught up with the chain head (see [`Updater::start`]).
    catchup_max_lag: Duration,
}

impl<Tree> Updater<Tree>
where
    Tree: EvmStorageRead
        + EvmStorageWrite<Error = <Tree as EvmStorageRead>::Error>
        + Send
        + Sync
        + 'static,
{
    pub async fn new(
        tree: Tree,
        rpc_url: Option<impl AsRef<str>>,
        kafka_s3_cfg: KafkaS3Config,
        state_diff_key: StateDiffKey,
        max_diff_depth: usize,
        init_task_queue_size: usize,
        catchup_safe_depth: usize,
        bundle_range_size_mib: u32,
        catchup_max_lag: Duration,
    ) -> Result<Self> {
        let mut rpc_client = None;
        if let Some(rpc_url) = rpc_url {
            let client = HttpClientBuilder::default().build(rpc_url.as_ref())?;
            rpc_client = Some(client);
        }
        let consumer = create_consumer(&kafka_s3_cfg).await?;

        let s3_config = aws_config::from_env()
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(Duration::from_secs(kafka_s3_cfg.s3_read_timeout_secs.get()))
                    .build(),
            )
            .load()
            .await;
        let s3_client = aws_sdk_s3::Client::new(&s3_config);
        let read_from_bundle = !kafka_s3_cfg.bundle_bucket_name.is_empty();

        Ok(Self {
            state_diff_key,
            rpc_client,
            kafka_s3_cfg,
            consumer,
            s3_client,
            tree,
            max_diff_depth,
            hash_to_blockctx: Mutex::new(HashMap::default()),
            read_from_kafka: true,
            init_task_queue_size,
            catchup_safe_depth,
            bundle_range_size_mib,
            read_from_bundle: AtomicBool::new(read_from_bundle),
            catchup_max_lag,
        })
    }

    fn set_offset(&self, offset: i64) -> Result<()> {
        let mut tpl = TopicPartitionList::with_capacity(1);
        tpl.add_partition_offset(
            &self.kafka_s3_cfg.topic,
            self.kafka_s3_cfg.partition,
            Offset::Offset(offset),
        )?;
        self.consumer.assign(&tpl)?;
        self.consumer.seek(
            &self.kafka_s3_cfg.topic,
            self.kafka_s3_cfg.partition,
            Offset::Offset(offset),
            Timeout::Never,
        )?;
        Ok(())
    }

    #[inline]
    async fn get_block_info(&self, block_hash: H256) -> Result<BlockInfo> {
        if let Some(block_ctx) = self.hash_to_blockctx.lock().unwrap().get(&block_hash) {
            return Ok(block_ctx.block_info.clone());
        }
        s3_get_block_info(
            &self.s3_client,
            &self.kafka_s3_cfg.bucket_name,
            &self.kafka_s3_cfg.s3_chain_id,
            &self.kafka_s3_cfg.version,
            block_hash,
        )
        .await
        .context(format!("s3 get block info failed, {block_hash}"))
    }

    fn clear(&self, presist_block_num: u64, presist_block_hash: H256) {
        let mut blocks = self.hash_to_blockctx.lock().unwrap();
        blocks.remove(&presist_block_hash);
        blocks.retain(|_, block| block.block_info.header.number >= presist_block_num);
    }

    /// Apply a block, first making sure that it connects to the tree.
    ///
    /// The by-number index can name a block of an abandoned branch: its fork
    /// mark is written by another service and can be missing. Such a block
    /// connects, and so may its successors, until the first block of the
    /// canonical branch arrives and finds its parent absent. The blocks
    /// between that block and the tree are then read by hash, which names
    /// exactly one block, and applied oldest first: the tree takes them as a
    /// reorg, and the abandoned blocks stay a side branch that is never
    /// committed.
    async fn update_block_connected(
        &self,
        block_info: BlockInfo,
        block_diff: BlockStorageDiff,
    ) -> Result<()> {
        let mut missing = Vec::new();
        let mut parent_hash = block_info.header.parent_hash;
        // A block the tree has is taken again without its parent, which may
        // have left the tree since.
        while !self.tree.has_block(block_info.header.hash) && !self.tree.has_block(parent_hash) {
            // Deeper than the tree, the abandoned branch is in the database:
            // that takes a rewind, not a reorg.
            anyhow::ensure!(
                missing.len() < self.max_diff_depth,
                "block {} {} does not connect to the state tree within {} blocks",
                block_info.header.number,
                block_info.header.hash,
                self.max_diff_depth
            );
            let ancestor = s3_get_block_info_and_diff_by_hash(
                &self.s3_client,
                &self.kafka_s3_cfg.bucket_name,
                &self.kafka_s3_cfg.s3_chain_id,
                &self.kafka_s3_cfg.version,
                self.state_diff_key,
                parent_hash,
            )
            .await
            .with_context(|| format!("read the missing ancestor {parent_hash}"))?;
            parent_hash = ancestor.0.header.parent_hash;
            missing.push(ancestor);
        }
        if !missing.is_empty() {
            warn!(target:"updater", "block {} {} did not connect to the tree: applying {} ancestors read by hash, from block {}",
                block_info.header.number, block_info.header.hash, missing.len(), missing.last().unwrap().0.header.number);
        }
        for (ancestor_info, ancestor_diff) in missing.into_iter().rev() {
            info!(target:"updater", "update from s3 by hash, block number {}, hash {}, parent hash {}", ancestor_info.header.number, ancestor_info.header.hash, ancestor_info.header.parent_hash);
            self.tree.update_block(ancestor_info, ancestor_diff)?;
        }
        self.tree.update_block(block_info, block_diff)?;
        Ok(())
    }

    async fn prepare_update(&self, messages: &[impl Message]) -> Result<Vec<KafkaBlockContext>> {
        let mut msgs: Vec<(i64, KafkaBlockChangeNotification)> = vec![];
        let mut new_blocks = vec![];
        let mut get_block_info_join_set = JoinSet::new();
        let mut get_block_diff_join_set = JoinSet::new();

        // decode messages
        for msg in messages {
            let offset = msg.offset();
            let block_change_notification: KafkaBlockChangeNotification =
                msg.payload().unwrap().try_into()?;
            for new_block in block_change_notification.new_blocks.iter() {
                let client = self.s3_client.clone();
                let bucket_name = self.kafka_s3_cfg.bucket_name.clone();
                let s3_chain_id = self.kafka_s3_cfg.s3_chain_id.clone();
                let version = self.kafka_s3_cfg.version.clone();
                let hash = new_block.hash;
                get_block_info_join_set.spawn(async move {
                    s3_get_block_info(&client, &bucket_name, &s3_chain_id, &version, hash).await
                });
            }
            msgs.push((offset, block_change_notification));
        }

        let mut blockhash_to_block_info = HashMap::new();
        let mut blockhash_to_block_diff = HashMap::new();

        let hash_keyed = self.state_diff_key == StateDiffKey::BlockHash;

        // get block info first
        while let Some(res) = get_block_info_join_set.join_next().await {
            let block_info = res??;
            let block_hash = block_info.header.hash;
            blockhash_to_block_info.insert(block_hash, block_info.clone());

            // Block-hash-keyed chains have one object per block, so every
            // block is fetched. Elsewhere the parent is read only to decide
            // whether an object was written for this block at all.
            let diff_key = if hash_keyed {
                Some(block_hash)
            } else {
                let parent_hash = block_info.header.parent_hash;
                let parent_block_info =
                    if let Some(parent_block_info) = blockhash_to_block_info.get(&parent_hash) {
                        parent_block_info.clone()
                    } else {
                        let parent_block_info = self.get_block_info(parent_hash).await?;
                        blockhash_to_block_info.insert(parent_hash, parent_block_info.clone());
                        parent_block_info
                    };
                (parent_block_info.header.state_root != block_info.header.state_root)
                    .then_some(block_info.header.state_root)
            };

            if let Some(diff_key) = diff_key {
                let client = self.s3_client.clone();
                let bucket_name = self.kafka_s3_cfg.bucket_name.clone();
                let s3_chain_id = self.kafka_s3_cfg.s3_chain_id.clone();
                let version = self.kafka_s3_cfg.version.clone();
                get_block_diff_join_set.spawn(async move {
                    let diff =
                        s3_get_block_diff(&client, &bucket_name, &s3_chain_id, &version, diff_key)
                            .await?;
                    anyhow::Ok((block_hash, diff))
                });
            }
        }

        // get block diff
        while let Some(res) = get_block_diff_join_set.join_next().await {
            let (block_hash, block_diff) = res??;
            blockhash_to_block_diff.insert(block_hash, block_diff);
        }

        let mut block_contexts = Vec::new();
        for (offset, mut block_change_notification) in msgs.drain(..) {
            debug!(target:"updater", "get block_change_notification {:?}, offset {:?}", block_change_notification, offset);
            for new_block in block_change_notification.new_blocks.drain(..) {
                let block_info = blockhash_to_block_info[&new_block.hash].clone();
                let block_diff = match blockhash_to_block_diff.get(&new_block.hash) {
                    Some(block_diff) => block_diff.clone(),
                    None => {
                        anyhow::ensure!(
                            !hash_keyed,
                            "missing StateDiff for block {}",
                            new_block.hash
                        );
                        let parent_block_info = &blockhash_to_block_info[&new_block.parent_hash];
                        BlockStorageDiff {
                            hash: block_info.header.state_root,
                            parent_hash: parent_block_info.header.state_root,
                            ..Default::default()
                        }
                    }
                };

                let block_ctx_with_offset = BlockContextWithOffset {
                    block_diff,
                    block_info,
                };

                block_contexts.push((new_block.hash, block_ctx_with_offset));
                new_blocks.push(new_block);
            }
        }
        self.hash_to_blockctx.lock().unwrap().extend(block_contexts);
        Ok(new_blocks)
    }

    async fn update_range_from_s3(
        &self,
        start_block_number: u64,
        end_block_number: u64,
    ) -> Result<()> {
        let mut get_block_info_diff_join_set = JoinSet::new();
        let state_diff_key = self.state_diff_key;
        for block_number in start_block_number..=end_block_number {
            let rpc_client = self.rpc_client.clone();
            let client = self.s3_client.clone();
            let bucket_name = self.kafka_s3_cfg.bucket_name.clone();
            let outer_bucket_name = self.kafka_s3_cfg.outer_bucket_name.clone();
            let s3_chain_id = self.kafka_s3_cfg.s3_chain_id.clone();
            let version = self.kafka_s3_cfg.version.clone();
            get_block_info_diff_join_set.spawn(async move {
                (
                    block_number,
                    s3_get_block_info_and_diff_by_number(
                        &rpc_client,
                        &client,
                        &bucket_name,
                        &outer_bucket_name,
                        &s3_chain_id,
                        &version,
                        state_diff_key,
                        block_number,
                    )
                    .await,
                )
            });
        }
        let mut all_results = get_block_info_diff_join_set.join_all().await;
        all_results.sort_by_key(|(i, _)| *i);
        for (_, res) in all_results {
            match res {
                Ok((block_info, block_diff)) => {
                    info!(target:"updater", "update block number {}, hash {}, parent hash {}", block_info.header.number, block_info.header.hash, block_info.header.parent_hash);
                    self.update_block_connected(block_info, block_diff).await?;
                }
                Err(e) => {
                    error!(target: "etl", "Join error: {}", e);
                    return Err(anyhow::anyhow!("Failed to join tasks: {}", e));
                }
            }
        }
        info!(target:"updater", "update from s3, start block number {}, end block number {}", start_block_number, end_block_number);
        Ok(())
    }

    /// Catch up the stable by-number segment from compacted bundles first.
    /// After the first missing bundle, all remaining blocks and retries use
    /// the original per-block reads without probing bundle storage again.
    async fn update_stable_range_from_s3(
        &self,
        start_block_number: u64,
        end_block_number: u64,
        mut parent_state_root: H256,
    ) -> Result<()> {
        let mut next_block_number = start_block_number;

        while self.read_from_bundle.load(Ordering::Relaxed) && next_block_number <= end_block_number
        {
            let current_bundle_end = bundle_end(next_block_number).min(end_block_number);
            let last_bundle_block = s3_read_bundle(
                &self.s3_client,
                &self.kafka_s3_cfg.bundle_bucket_name,
                &self.kafka_s3_cfg.s3_chain_id,
                &self.kafka_s3_cfg.version,
                self.state_diff_key,
                next_block_number,
                current_bundle_end,
                self.bundle_range_size_mib,
                |block_info, block_diff| async move {
                    info!(target:"updater", "update bundle block number {}, hash {}, parent hash {}", block_info.header.number, block_info.header.hash, block_info.header.parent_hash);
                    self.update_block_connected(block_info, block_diff).await
                },
            )
            .await?;

            let Some(last_bundle_block) = last_bundle_block else {
                self.read_from_bundle.store(false, Ordering::Relaxed);
                info!(target: "updater",
                    "Bundle containing block {} is not available; switching to per-block reads for the rest of this catch-up",
                    next_block_number);
                break;
            };
            parent_state_root = last_bundle_block.header.state_root;

            info!(target: "updater",
                "Updated blocks {}..={} from bundle storage",
                next_block_number, current_bundle_end);
            if current_bundle_end == end_block_number {
                return Ok(());
            }
            next_block_number = current_bundle_end + 1;
        }

        // The first source block can follow a compacted block whose source
        // Header has already been deleted. Use the root retained from the DB
        // or last bundle for this hand-off block.
        if next_block_number <= end_block_number {
            let (block_info, block_diff) =
                s3_get_block_info_and_diff_by_number_with_parent_state_root(
                    &self.rpc_client,
                    &self.s3_client,
                    &self.kafka_s3_cfg.bucket_name,
                    &self.kafka_s3_cfg.outer_bucket_name,
                    &self.kafka_s3_cfg.s3_chain_id,
                    &self.kafka_s3_cfg.version,
                    self.state_diff_key,
                    next_block_number,
                    parent_state_root,
                )
                .await?;
            info!(target:"updater", "update first per-block number {}, hash {}, parent hash {}", block_info.header.number, block_info.header.hash, block_info.header.parent_hash);
            self.update_block_connected(block_info, block_diff).await?;
            if next_block_number == end_block_number {
                return Ok(());
            }
            next_block_number += 1;
        }

        let batch_size = std::cmp::max(1, self.init_task_queue_size as u64);
        while next_block_number <= end_block_number {
            let current_end = std::cmp::min(
                next_block_number.saturating_add(batch_size - 1),
                end_block_number,
            );
            self.update_range_from_s3(next_block_number, current_end)
                .await?;
            if current_end == end_block_number {
                break;
            }
            next_block_number = current_end + 1;
        }
        Ok(())
    }

    async fn update_from_s3(&self, messages: &Vec<BorrowedMessage<'_>>) -> Result<()> {
        let block_change_notification: KafkaBlockChangeNotification =
            messages[0].payload().unwrap().try_into()?;
        let target_block = block_change_notification
            .new_blocks
            .first()
            .ok_or_else(|| anyhow::anyhow!("No new blocks in the message"))?
            .clone();
        let last_applied_block = self
            .tree
            .state_at(BlockId::Number(BlockNumberOrTag::Latest))?
            .ok_or_else(|| anyhow::anyhow!("No latest block in StateTree"))?
            .block_info()?;
        let last_applied_number = last_applied_block.header.number;
        let tip_block_number = target_block.block_number.saturating_sub(1);

        // The by-number S3 index can resolve the wrong branch around the chain
        // tip during a reorg, which leaves the hand-off block disconnected from
        // the Kafka stream. So only trust by-number for the stable segment and
        // leave a `catchup_safe_depth` buffer below the Kafka head; that buffer
        // must exceed the chain's maximum reorg depth so the by-number hand-off
        // block is always canonical. The buffered tip is then backfilled along
        // the exact parent-hash links from Kafka (phase 2 below). A depth of 0
        // disables the buffer entirely, falling back to the legacy
        // by-number-only catch-up.
        let depth = self.catchup_safe_depth as u64;
        // Backfill the `depth` blocks immediately below the Kafka head (the tip
        // and the `depth - 1` blocks beneath it), so the by-number hand-off
        // block sits `depth` blocks below the tip — outside a reorg of depth
        // `<= depth`. Basing this on `tip` (not the Kafka head) keeps the flag
        // honest: `depth = 1` protects exactly the tip, `depth = 0` protects
        // nothing (legacy by-number-only catch-up).
        let by_number_target = tip_block_number
            .saturating_sub(depth)
            .max(last_applied_number)
            .min(tip_block_number);

        // Phase 1: by-number catch-up over the stable segment. Prefer compacted
        // bundles until their first definitive miss, then retain the legacy
        // per-block batching for the remainder.
        let start_block_number = last_applied_number + 1;
        info!(target:"updater", "update from s3 by number, start block number {}, target block number {}", start_block_number, by_number_target);
        if start_block_number <= by_number_target {
            self.update_stable_range_from_s3(
                start_block_number,
                by_number_target,
                last_applied_block.header.state_root,
            )
            .await?;
        }

        // Phase 2: backfill (by_number_target, tip] by walking the parent-hash
        // chain from the Kafka head, reading each block strictly by hash so a
        // tip reorg cannot swap in a sibling from the wrong branch.
        let mut backfill = Vec::new();
        if tip_block_number > by_number_target {
            let mut parent_hash = target_block.parent_hash;
            // A healthy parent-hash chain decrements the block number by one per
            // hop, so it reaches `by_number_target` within exactly this many
            // blocks. The bound guards against an unbounded walk (and S3 request
            // storm) should the chain data be corrupt or non-decreasing.
            let max_hops = tip_block_number - by_number_target;
            loop {
                let (block_info, block_diff) = s3_get_block_info_and_diff_by_hash(
                    &self.s3_client,
                    &self.kafka_s3_cfg.bucket_name,
                    &self.kafka_s3_cfg.s3_chain_id,
                    &self.kafka_s3_cfg.version,
                    self.state_diff_key,
                    parent_hash,
                )
                .await?;
                if block_info.header.number <= by_number_target {
                    break;
                }
                parent_hash = block_info.header.parent_hash;
                backfill.push((block_info, block_diff));
                if backfill.len() as u64 >= max_hops {
                    break;
                }
            }
        }
        // A reorg deeper than the buffer leaves the by-number hand-off block
        // on an abandoned branch: the oldest backfilled block then links to a
        // parent that is not in the tree, and the walk goes on below the
        // buffer (see `update_block_connected`).
        for (block_info, block_diff) in backfill.into_iter().rev() {
            info!(target:"updater", "update from s3 by hash, block number {}, hash {}, parent hash {}", block_info.header.number, block_info.header.hash, block_info.header.parent_hash);
            self.update_block_connected(block_info, block_diff).await?;
        }
        Ok(())
    }

    async fn update_from_kafka(&self, messages: &Vec<BorrowedMessage<'_>>) -> Result<()> {
        let new_blocks = self.prepare_update(messages).await?;
        let mut update_path = {
            let blocks = self.hash_to_blockctx.lock().unwrap();
            new_blocks
                .iter()
                .map(|new_block| blocks.get(&new_block.hash).cloned().unwrap())
                .collect::<Vec<_>>()
        };
        for block in update_path.drain(..) {
            let block_storage_diff = block.block_diff;
            let block_info = block.block_info;
            let block_hash = block_info.header.hash;
            let block_num = block_info.header.number;
            let new_accounts_num = block_storage_diff.new_accounts.len();
            let deleted_accounts_num = block_storage_diff.deleted_accounts.len();
            let new_codes_num = block_storage_diff.new_codes.len();
            self.update_block_connected(block_info, block_storage_diff)
                .await?;
            info!(target:"updater", "update block hash {}, block num {}, new accounts num {}, deleted accounts num {}, new codes num {}",
                                        block_hash, block_num, new_accounts_num, deleted_accounts_num, new_codes_num);
        }
        self.forget_committed()
    }

    /// Drop the contexts of the blocks the database has taken over.
    fn forget_committed(&self) -> Result<()> {
        let presist_block = self.tree.last_committed_block()?.unwrap();
        debug!(target:"updater", "clear up to block hash {}, block num {}", presist_block.header.hash, presist_block.header.number);
        self.clear(presist_block.header.number, presist_block.header.hash);
        Ok(())
    }

    async fn get_offset(&self) -> Result<(i64, i64)> {
        let (low, high) = self.consumer.fetch_watermarks(
            &self.kafka_s3_cfg.topic,
            self.kafka_s3_cfg.partition,
            Duration::from_secs(1),
        )?;
        if low == high {
            return Err(anyhow::anyhow!("No messages in the topic"));
        }
        return Ok((low, high - 1));
    }

    /// Start at the end of the Kafka stream: the blocks between the
    /// database's head and the first message come from S3 (see
    /// [`Self::update_from_s3`]). No offset is kept between runs. The head a
    /// node opens on is not always the block it last took from Kafka (a
    /// rewind, a schema v4 archive that lost its memtable, a snapshot), and
    /// an offset that does not follow the head fails every update.
    async fn init_offset(&mut self) {
        let (_, latest_offset) = loop {
            match self.get_offset().await {
                Ok(v) => break v,
                Err(e) => {
                    info!(target: "updater", "Waiting for messages in Kafka topic {}: {e}", self.kafka_s3_cfg.topic);
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        };
        info!(target: "updater", "kafka updater starts at offset {latest_offset}, catching up from s3/rpc");
        self.read_from_kafka = false;
        self.set_offset(latest_offset)
            .expect("Failed to set latest offset");
    }

    /// Whether the node has caught up with the chain head after applying
    /// `messages` (the batch just handed to [`Self::update_from_kafka`]).
    ///
    /// The newest block timestamp carried by the last message is compared with
    /// wall-clock time: once a batch is applied within `catchup_max_lag` of
    /// its block time the node is trailing the head by no more than the
    /// pipeline latency. A stalled chain (or a producer that omits the
    /// timestamp) never satisfies that, so fall back to the consumer position:
    /// the node is also caught up when the batch ends at the topic's high
    /// watermark.
    async fn is_caught_up(&self, messages: &[BorrowedMessage<'_>]) -> bool {
        let Some(last) = messages.last() else {
            return false;
        };
        let newest_block_ts = last
            .payload()
            .and_then(|payload| KafkaBlockChangeNotification::try_from(payload).ok())
            .map(|notification| {
                notification
                    .new_blocks
                    .iter()
                    .chain(notification.drop_blocks.iter())
                    .map(|block| block.timestamp)
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let lag = now.saturating_sub(newest_block_ts);
        if newest_block_ts > 0 && lag < self.catchup_max_lag.as_secs() {
            info!(target:"updater", "caught up with chain head: newest block timestamp {} is {}s old", newest_block_ts, lag);
            return true;
        }
        match self.get_offset().await {
            Result::Ok((_, latest_offset)) if last.offset() >= latest_offset => {
                info!(target:"updater", "caught up with chain head: offset {} reached the high watermark (newest block timestamp {} is {}s old)", last.offset(), newest_block_ts, lag);
                true
            }
            Result::Ok((_, latest_offset)) => {
                debug!(target:"updater", "not caught up: offset {} behind high watermark {}, newest block timestamp {} is {}s old", last.offset(), latest_offset, newest_block_ts, lag);
                false
            }
            Err(e) => {
                error!(target:"updater", "failed to fetch watermarks for catch-up check: {:?}", e);
                false
            }
        }
    }

    /// Starts the updater. Returns the stop handle and a receiver that turns
    /// `true` once the node has caught up with the chain head (see
    /// [`Self::is_caught_up`]); it never turns back to `false`.
    pub fn start(mut self) -> (watch::Sender<()>, watch::Receiver<bool>) {
        let (tx, mut rx) = watch::channel(());
        let (caught_up_tx, caught_up_rx) = watch::channel(false);
        tokio::spawn(async move {
            self.init_offset().await;
            let stream = self.consumer.stream();
            let mut chunk = stream.ready_chunks(std::cmp::max(1, self.max_diff_depth));
            loop {
                tokio::select! {
                    _ = rx.changed() => {
                        info!(target:"updater", "stop updater");
                        break;
                    }
                    messages = chunk.next() => {
                        let messages = messages.expect("kafka stream next failed");
                        let (msgs, signal) = split_chunk(messages);
                        match signal {
                            ChunkSignal::Fatal => {
                                error!(target:"updater", "fatal kafka consumer error, exiting");
                                std::process::exit(1);
                            }
                            ChunkSignal::ResetOffset => {
                                error!(target:"updater", "kafka fetch offset is out of range (expired by retention); exiting so the restart catches up from s3");
                                std::process::exit(1);
                            }
                            ChunkSignal::None => {}
                        }
                        if msgs.is_empty() {
                            continue
                        }
                        if !self.read_from_kafka {
                            loop {
                                if let Err(e) = self.update_from_s3(&msgs).await {
                                    error!(target:"updater", "Failed to update from S3: {:?}", e);
                                    time::sleep(time::Duration::from_secs(1)).await
                                } else {
                                    self.read_from_kafka = true;
                                    break;
                                }
                            }
                        }
                        if self.read_from_kafka {
                            loop {
                                if let Err(e) = self.update_from_kafka(&msgs).await {
                                    error!(target:"updater", "Failed to update: {:?}", e);
                                    self.forget_committed().expect("Failed to clear committed blocks");
                                    time::sleep(time::Duration::from_secs(1)).await
                                } else {
                                    break;
                                }
                            }
                            if !*caught_up_tx.borrow() && self.is_caught_up(&msgs).await {
                                let _ = caught_up_tx.send(true);
                            }
                        }

                    }
                }
            }
        });

        (tx, caught_up_rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::tests::{mock_client, MockS3};
    use flate2::{write::GzEncoder, Compression};
    use rdkafka::message::{OwnedMessage, Timestamp};
    use std::io::Write;
    use std::sync::Arc;

    struct UnusedTree;
    impl EvmStorageRead for UnusedTree {
        type Error = std::io::Error;
        type StateDB = leafage_evm_storage::StateDBWrapper<leafage_evm_storage::MDBXStateDB>;
        fn state_at(&self, _: BlockId) -> std::result::Result<Option<Self::StateDB>, Self::Error> {
            panic!("prepare_update must not read the database");
        }
    }
    impl EvmStorageWrite for UnusedTree {
        type Error = std::io::Error;
        fn update_block(
            &self,
            _: BlockInfo,
            _: BlockStorageDiff,
        ) -> std::result::Result<(), Self::Error> {
            panic!("prepare_update must not write the database");
        }
        fn last_committed_block(&self) -> std::result::Result<Option<BlockInfo>, Self::Error> {
            panic!("prepare_update must not read the database");
        }
    }

    fn gzip(value: &impl serde::Serialize) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(&serde_json::to_vec(value).unwrap())
            .unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test]
    async fn prepare_update_requires_each_block_hash_diff_before_caching_batch() {
        let mut objects = HashMap::new();
        let mut notification = KafkaBlockChangeNotification {
            change_type: 1,
            new_blocks: vec![],
            drop_blocks: vec![],
        };
        for number in 1..=2 {
            let mut block = BlockInfo::default();
            block.header.number = number;
            block.header.state_root = H256::ZERO;
            block.header.hash = H256::from([200 + number as u8; 32]);
            block.header.parent_hash = H256::from([199 + number as u8; 32]);
            notification.new_blocks.push(KafkaBlockContext {
                hash: block.header.hash,
                parent_hash: block.header.parent_hash,
                block_number: number,
                timestamp: 0,
            });
            objects.insert(
                format!("42161/v1/{}/block", block.header.hash),
                gzip(&block),
            );
            // Distinct payloads despite identical roots prove diffs are paired by block hash.
            let diff = BlockStorageDiff {
                deleted_accounts: vec![Default::default(); number as usize],
                ..Default::default()
            };
            objects.insert(
                format!("42161/v1/{}/stateDiff", block.header.hash),
                alloy_rlp::encode(diff),
            );
        }
        let state = MockS3::with_objects(objects);
        let source_objects = state.objects.clone();
        let requests = state.requests.clone();
        let (client, server) = mock_client(state).await;
        let updater = Updater {
            rpc_client: None,
            kafka_s3_cfg: KafkaS3Config {
                s3_chain_id: "42161".into(),
                version: "v1".into(),
                bucket_name: "source".into(),
                ..Default::default()
            },
            state_diff_key: StateDiffKey::BlockHash,
            consumer: test_consumer("statediff-test"),
            s3_client: client,
            tree: UnusedTree,
            max_diff_depth: 8,
            hash_to_blockctx: Mutex::new(HashMap::new()),
            read_from_kafka: true,
            init_task_queue_size: 2,
            catchup_safe_depth: 2,
            bundle_range_size_mib: 32,
            read_from_bundle: AtomicBool::new(false),
            catchup_max_lag: Duration::from_secs(10),
        };
        let messages = vec![OwnedMessage::new(
            Some(gzip(&notification)),
            None,
            "test".into(),
            Timestamp::NotAvailable,
            0,
            42,
            None,
        )];
        assert_eq!(
            updater.prepare_update(&messages).await.unwrap(),
            notification.new_blocks
        );
        {
            let contexts = updater.hash_to_blockctx.lock().unwrap();
            assert_eq!(contexts.len(), 2);
            for block in &notification.new_blocks {
                assert_eq!(
                    contexts[&block.hash].block_diff.deleted_accounts.len(),
                    block.block_number as usize
                );
            }
        }
        updater.hash_to_blockctx.lock().unwrap().clear();
        requests.lock().unwrap().clear();
        source_objects.lock().unwrap().remove(&format!(
            "42161/v1/{}/stateDiff",
            notification.new_blocks[1].hash
        ));
        assert!(updater.prepare_update(&messages).await.is_err());
        assert!(updater.hash_to_blockctx.lock().unwrap().is_empty());
        assert!(requests
            .lock()
            .unwrap()
            .iter()
            .all(|(key, _)| !key.contains(&H256::ZERO.to_string())));
        server.abort();
    }

    /// A tree that only knows which blocks it has: enough for the order
    /// blocks are applied in.
    #[derive(Default)]
    struct ChainTree {
        blocks: Mutex<Vec<H256>>,
    }
    impl EvmStorageRead for ChainTree {
        type Error = std::io::Error;
        type StateDB = leafage_evm_storage::StateDBWrapper<leafage_evm_storage::MDBXStateDB>;
        fn state_at(&self, _: BlockId) -> std::result::Result<Option<Self::StateDB>, Self::Error> {
            panic!("applying a block must not read the database");
        }
    }
    impl EvmStorageWrite for ChainTree {
        type Error = std::io::Error;
        fn update_block(
            &self,
            block: BlockInfo,
            _: BlockStorageDiff,
        ) -> std::result::Result<(), Self::Error> {
            let mut blocks = self.blocks.lock().unwrap();
            if blocks.contains(&block.header.hash) {
                return Ok(());
            }
            if !blocks.contains(&block.header.parent_hash) {
                return Err(std::io::Error::other("parent block hash not found"));
            }
            blocks.push(block.header.hash);
            Ok(())
        }
        fn last_committed_block(&self) -> std::result::Result<Option<BlockInfo>, Self::Error> {
            panic!("applying a block must not read the database");
        }
        fn has_block(&self, hash: H256) -> bool {
            self.blocks.lock().unwrap().contains(&hash)
        }
    }

    fn block(number: u64, hash: u8, parent: u8) -> BlockInfo {
        let mut block = BlockInfo::default();
        block.header.number = number;
        block.header.hash = H256::from([hash; 32]);
        block.header.parent_hash = H256::from([parent; 32]);
        block
    }

    /// An updater over `tree` whose S3 holds `blocks` under their hashes.
    async fn chain_updater(
        tree: ChainTree,
        blocks: &[BlockInfo],
        max_diff_depth: usize,
    ) -> (
        Updater<ChainTree>,
        Arc<Mutex<Vec<(String, Option<String>)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let mut objects = HashMap::new();
        for block in blocks {
            objects.insert(format!("56/v1/{}/block", block.header.hash), gzip(block));
            objects.insert(
                format!("56/v1/{}/stateDiff", block.header.hash),
                alloy_rlp::encode(BlockStorageDiff::default()),
            );
        }
        let state = MockS3::with_objects(objects);
        let requests = state.requests.clone();
        let (client, server) = mock_client(state).await;
        let updater = Updater {
            rpc_client: None,
            kafka_s3_cfg: KafkaS3Config {
                s3_chain_id: "56".into(),
                version: "v1".into(),
                bucket_name: "source".into(),
                ..Default::default()
            },
            state_diff_key: StateDiffKey::BlockHash,
            consumer: test_consumer("connect-test"),
            s3_client: client,
            tree,
            max_diff_depth,
            hash_to_blockctx: Mutex::new(HashMap::new()),
            read_from_kafka: true,
            init_task_queue_size: 2,
            catchup_safe_depth: 0,
            bundle_range_size_mib: 32,
            read_from_bundle: AtomicBool::new(false),
            catchup_max_lag: Duration::from_secs(10),
        };
        (updater, requests, server)
    }

    /// The by-number index named two blocks of an abandoned branch (11 and
    /// 12 below): the canonical block after them brings its branch along.
    #[tokio::test]
    async fn a_block_whose_parent_is_missing_brings_its_ancestors_by_hash() {
        let tree = ChainTree::default();
        // 380, then the abandoned 381 and 382.
        *tree.blocks.lock().unwrap() = vec![
            H256::from([10; 32]),
            H256::from([11; 32]),
            H256::from([12; 32]),
        ];
        let (c381, c382, c383) = (block(381, 21, 10), block(382, 22, 21), block(383, 23, 22));
        let (updater, requests, server) =
            chain_updater(tree, &[c381.clone(), c382.clone()], 8).await;

        updater
            .update_block_connected(c383.clone(), BlockStorageDiff::default())
            .await
            .unwrap();
        assert_eq!(
            updater.tree.blocks.lock().unwrap()[3..],
            [c381.header.hash, c382.header.hash, c383.header.hash]
        );

        // A block that connects reads nothing, and neither does one the tree
        // has, whatever became of its parent.
        requests.lock().unwrap().clear();
        updater
            .update_block_connected(block(384, 24, 23), BlockStorageDiff::default())
            .await
            .unwrap();
        updater
            .update_block_connected(block(380, 10, 9), BlockStorageDiff::default())
            .await
            .unwrap();
        assert!(requests.lock().unwrap().is_empty());
        assert_eq!(updater.tree.blocks.lock().unwrap().len(), 7);
        server.abort();
    }

    /// A branch that leaves the tree below its depth is not followed: the
    /// blocks it abandons are in the database.
    #[tokio::test]
    async fn ancestors_are_followed_no_deeper_than_the_tree() {
        let tree = ChainTree::default();
        *tree.blocks.lock().unwrap() = vec![H256::from([10; 32])];
        let chain = [block(381, 21, 10), block(382, 22, 21), block(383, 23, 22)];
        let (updater, _, server) = chain_updater(tree, &chain, 2).await;

        let err = updater
            .update_block_connected(block(384, 24, 23), BlockStorageDiff::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not connect"), "{err}");
        assert_eq!(updater.tree.blocks.lock().unwrap().len(), 1);

        // Within the depth it is.
        updater
            .update_block_connected(chain[2].clone(), BlockStorageDiff::default())
            .await
            .unwrap();
        assert_eq!(updater.tree.blocks.lock().unwrap().len(), 4);
        server.abort();
    }

    fn owned_message(offset: i64) -> OwnedMessage {
        OwnedMessage::new(
            None,
            None,
            "test".into(),
            Timestamp::NotAvailable,
            0,
            offset,
            None,
        )
    }

    fn offsets(msgs: &[OwnedMessage]) -> Vec<i64> {
        msgs.iter().map(|m| m.offset()).collect()
    }

    #[test]
    fn split_chunk_keeps_messages_after_transport_error() {
        // A broker restart interleaves a transport error with the backlog that
        // arrives once the connection is re-established.
        let chunk = vec![
            Err(KafkaError::MessageConsumption(
                RDKafkaErrorCode::BrokerTransportFailure,
            )),
            Ok(owned_message(1001)),
            Ok(owned_message(1002)),
        ];
        let (msgs, signal) = split_chunk(chunk);
        assert_eq!(offsets(&msgs), vec![1001, 1002]);
        assert_eq!(signal, ChunkSignal::None);

        let chunk = vec![
            Ok(owned_message(1001)),
            Err(KafkaError::MessageConsumption(
                RDKafkaErrorCode::BrokerTransportFailure,
            )),
            Ok(owned_message(1002)),
        ];
        let (msgs, signal) = split_chunk(chunk);
        assert_eq!(offsets(&msgs), vec![1001, 1002]);
        assert_eq!(signal, ChunkSignal::None);
    }

    #[test]
    fn split_chunk_signals_offset_reset_and_fatal_errors() {
        let chunk = vec![
            Ok(owned_message(1001)),
            Err(KafkaError::MessageConsumption(
                RDKafkaErrorCode::AutoOffsetReset,
            )),
        ];
        let (msgs, signal) = split_chunk(chunk);
        assert_eq!(offsets(&msgs), vec![1001]);
        assert_eq!(signal, ChunkSignal::ResetOffset);

        let chunk: Vec<KafkaResult<OwnedMessage>> = vec![Err(KafkaError::MessageConsumptionFatal(
            RDKafkaErrorCode::Fatal,
        ))];
        let (msgs, signal) = split_chunk(chunk);
        assert!(msgs.is_empty());
        assert_eq!(signal, ChunkSignal::Fatal);
    }

    fn test_consumer(group_id: &str) -> Arc<KafkaConsumer> {
        Arc::new(
            ClientConfig::new()
                .set("group.id", group_id)
                .create_with_context(UpdaterContext::default())
                .unwrap(),
        )
    }

    #[test]
    fn consumer_config_uses_plaintext_without_auth() {
        let config = consumer_config(&KafkaS3Config {
            brokers: "localhost:9092".into(),
            s3_chain_id: "1".into(),
            ..Default::default()
        });
        assert_eq!(config.get("security.protocol"), None);
        assert_eq!(config.get("sasl.mechanism"), None);
    }

    /// Creating the consumer proves librdkafka was built with TLS and
    /// SASL/OAUTHBEARER; setting a token proves the direct path works.
    #[tokio::test]
    async fn msk_iam_consumer_takes_a_token_without_polling() {
        let config = consumer_config(&KafkaS3Config {
            brokers: "b-1.demo.x.c4.kafka.ap-northeast-1.amazonaws.com:9098".into(),
            s3_chain_id: "56".into(),
            kafka_auth_mode: KafkaAuthMode::Iam,
            ..Default::default()
        });
        assert_eq!(config.get("security.protocol"), Some("SASL_SSL"));
        assert_eq!(config.get("sasl.mechanism"), Some("OAUTHBEARER"));
        assert_eq!(config.get("ssl.ca.location"), Some("probe"));
        let consumer: KafkaConsumer = config
            .create_with_context(UpdaterContext::default())
            .unwrap();
        let token = OAuthToken {
            token: "token".into(),
            principal_name: "leafage-evm".into(),
            lifetime_ms: (std::time::SystemTime::now() + Duration::from_secs(900))
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
        };
        msk_iam::set_token(consumer.client(), &token).unwrap();

        // A plaintext consumer has no OAUTHBEARER handle to take it.
        let plaintext: KafkaConsumer = consumer_config(&KafkaS3Config {
            brokers: "localhost:9092".into(),
            s3_chain_id: "56".into(),
            ..Default::default()
        })
        .create_with_context(UpdaterContext::default())
        .unwrap();
        assert!(msk_iam::set_token(plaintext.client(), &token).is_err());
    }

    #[test]
    fn consumer_config_refuses_silent_offset_reset() {
        let config = consumer_config(&KafkaS3Config {
            brokers: "localhost:9092".into(),
            s3_chain_id: "1".into(),
            ..Default::default()
        });
        assert_eq!(config.get("auto.offset.reset"), Some("error"));
        assert_eq!(config.get("enable.partition.eof"), Some("false"));
        assert_eq!(config.get("group.id"), Some("leafage-evm-group-1"));
    }
}
