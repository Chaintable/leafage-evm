use crate::bundle::s3_read_bundle;
use crate::utils::{s3_get_block_info_and_diff_by_number_for_genesis, KafkaS3Config, StateDiffKey};
use anyhow::Result;
use aws_sdk_s3::{config::timeout::TimeoutConfig, Client};
use jsonrpsee::http_client::{HttpClient, HttpClientBuilder};
use leafage_evm_storage::EvmStorageWrite;
use leafage_evm_types::{BlockInfo, BlockStorageDiff};
use std::time::Duration;
use tracing::info;

/// [`Initializer`] is used to initialize the storage to the genesis block
pub struct Initializer<DB> {
    rpc_client: Option<HttpClient>,
    s3_client: Client,
    db: DB,
    kafka_s3_cfg: KafkaS3Config,
    state_diff_key: StateDiffKey,
    genesis_number: u64,
}

impl<DB> Initializer<DB>
where
    DB: EvmStorageWrite + Send + Sync + 'static,
{
    pub async fn new(
        db: DB,
        rpc_url: Option<impl AsRef<str>>,
        kafka_s3_cfg: KafkaS3Config,
        state_diff_key: StateDiffKey,
        genesis_number: u64,
    ) -> Result<Self> {
        let mut rpc_client = None;
        if let Some(rpc_url) = rpc_url {
            let client = HttpClientBuilder::default().build(rpc_url.as_ref())?;
            rpc_client = Some(client);
        }
        let s3_config = aws_config::from_env()
            .timeout_config(
                TimeoutConfig::builder()
                    .operation_timeout(Duration::from_secs(kafka_s3_cfg.s3_read_timeout_secs.get()))
                    .build(),
            )
            .load()
            .await;
        let s3_client = aws_sdk_s3::Client::new(&s3_config);
        Ok(Self {
            state_diff_key,
            rpc_client,
            s3_client,
            db,
            kafka_s3_cfg,
            genesis_number,
        })
    }

    async fn load_genesis(&self) -> Result<(BlockInfo, BlockStorageDiff)> {
        if !self.kafka_s3_cfg.bundle_bucket_name.is_empty() {
            let mut block = None;
            let _ = s3_read_bundle(
                &self.s3_client,
                &self.kafka_s3_cfg.bundle_bucket_name,
                &self.kafka_s3_cfg.s3_chain_id,
                &self.kafka_s3_cfg.version,
                self.state_diff_key,
                self.genesis_number,
                self.genesis_number,
                32,
                |block_info, block_diff| {
                    block = Some((block_info, block_diff));
                    std::future::ready(Ok(()))
                },
            )
            .await?;
            let Some(block) = block else {
                return Err(anyhow::anyhow!("Get genesis block missing from s3 bundle"));
            };
            info!(target: "initializer","loaded genesis block {} from bundle storage",self.genesis_number);
            Ok(block)
        } else {
            s3_get_block_info_and_diff_by_number_for_genesis(
                &self.rpc_client,
                &self.s3_client,
                &self.kafka_s3_cfg.bucket_name,
                &self.kafka_s3_cfg.outer_bucket_name,
                &self.kafka_s3_cfg.s3_chain_id,
                &self.kafka_s3_cfg.version,
                self.state_diff_key,
                self.genesis_number,
            )
            .await
        }
    }

    pub async fn init(
        &mut self,
        tempo: bool,
        projection: Option<&leafage_evm_storage::tempo_projection::Baseline>,
    ) -> Result<()> {
        let (mut first_block_info, first_block_diff) = self.load_genesis().await?;
        if tempo {
            leafage_evm_storage::tempo_projection::clear_coverage(&mut first_block_info);
        }
        if let Some(baseline) = projection {
            anyhow::ensure!(
                first_block_info.header.number == 0,
                "initialize a non-genesis Tempo baseline from a complete snapshot"
            );
            baseline.validate_diff(&first_block_info, &first_block_diff)?;
            if baseline.anchor.block_number == 0 {
                baseline.check_block(&first_block_info)?;
            }
        }
        self.db
            .update_block(first_block_info.clone(), first_block_diff)?;
        info!(target: "initializer", "initialized genesis block, num {}, hash {}", first_block_info.header.number,first_block_info.header.hash);
        Ok(())
    }
}
