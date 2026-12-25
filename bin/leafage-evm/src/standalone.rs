use crate::bundle::BundleReadArgs;
use crate::initializer::initialize_check;
use crate::pprof::PProf;
use crate::register::register_build;
use crate::runner::run_until_ctrl_c;
use crate::updater::updater_build;
use crate::utils::{
    parse_kafka_s3_config, EtcdRegisterConfig, KafkaS3Config, NodeTypeArg, StateDiffKey,
};
use crate::warm::{build_deferred_warmup, DeferredWarmupJob, WarmupConfig, WarmupOutcome};
use anyhow::{anyhow, bail, Result};
use clap::Parser;
use leafage_evm_chains::arbitrum::{ArbitrumEvmConfig, ArbitrumHardfork};
use leafage_evm_chains::arc::{ArcChainConfig, ARC_MAINNET_CHAIN_ID};
use leafage_evm_chains::base::BaseHardfork;
use leafage_evm_chains::celo::{
    CeloCfgEnv, CeloEvmConfig, CeloExecutionMode, CELO_CHAIN_ID, MAX_CODE_SIZE,
};
use leafage_evm_chains::citrea::CitreaHardfork;
use leafage_evm_chains::conflux::ConfluxHardfork;
use leafage_evm_chains::hemi::HemiHardfork;
#[cfg(target_os = "linux")]
use leafage_evm_rpc::InterceptorConfig;
use leafage_evm_rpc::{build_op_custom_config, ApiBuilder, HotspotCollector, MultiChainCfgEnv};
use leafage_evm_storage::{
    ArchiveSchema, Evm2State, MultiStorage, RevmState, StateDBProvider, StateDBWrapper, StateTree,
    StateTreeConfig,
};
use leafage_evm_types::{
    Address, BlockId, BlockNumberOrTag, CfgEnv, DebankBlock, MainnetSpecId, OpSpecId,
};
use metrics::gauge;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::time;
use tracing::{error, info};

/// `leafage-evm standalone` command
#[derive(Debug, Parser)]
pub struct Command {
    /// The path to Cfg config to use for this node.
    ///
    /// If not specified, the default config [eth] will be used.
    #[arg(long, value_parser = parse_chain_cfg, default_value = "1")]
    chain_cfg: u64,

    /// The type of evm to use for this node.
    /// Default: mainnet
    #[arg(
        long,
        value_parser = [
            "mainnet",
            "apertum",
            "hyper",
            "zksync",
            "arc",
            "arbitrum",
            "ape",
            "op",
            "base",
            "bsc",
            "cosmos",
            "mantlev2",
            "tempo",
            "citrea",
            "celo",
            "iotex",
            "moonbeam",
            "moonriver",
            "polygon",
            "rsk",
            "hemi",
            "monad",
            "conflux",
        ],
        default_value = "mainnet"
    )]
    evm_type: String,

    /// Chain-specific EVM parameters as JSON, including Arbitrum execution_mode
    /// and Celo execution_mode ("l1" for historical mainnet, "l2" by default).
    /// OP supports op_spec_id (an OP fork name such as "Jovian"; omitted keeps Karst (Osaka rules);
    /// chains with a built-in fork schedule, OP Mainnet 10, Soneium 1868, Unichain 130,
    /// Cyber 7560, Fraxtal 252, Mode 34443, BOB 60808, World Chain 480, Manta Pacific 169
    /// and Katana 747474, follow it per block instead),
    /// plus limit_contract_code_size and limit_contract_initcode_size overrides in bytes;
    /// initcode also accepts "unlimited" and otherwise defaults to 2 * code size.
    ///
    /// # Example
    /// --evm-type=cosmos
    /// --evm-custom-config={"native_token":"0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}
    #[arg(long)]
    evm_custom_config: Option<String>,

    /// Execution specification ID, using the selected EVM type's numbering.
    /// For OP, use op_spec_id in --evm-custom-config instead.
    ///
    /// Mainnet-derived evm-types use the legacy revm 36 `SpecId` numbering
    /// (e.g. 17 = Cancun, 18 = Prague, 19 = Osaka, 20 = Amsterdam).
    /// For evm-type mainnet, Ethereum mainnet and Sepolia follow the block's
    /// fork schedule unless an explicit spec is supplied.
    #[arg(long, default_value = "255")]
    spec_id: u8,

    /// Maximum gas limit for RPC methods
    /// [default: 100000000]
    #[arg(long, default_value_t = 100000000)]
    pub rpc_gas_cap: u64,

    /// The path to the database to use for this node.
    #[arg(long, value_name = "PATH")]
    db_path: PathBuf,

    /// Accepted so existing deployment args keep parsing; RocksDB is the
    /// only database backend, and `rocksdb` the only value.
    #[arg(long = "db-type", hide = true, value_parser = ["rocksdb"])]
    _db_type: Option<String>,

    /// The size of the database cache in MB.
    /// Default: 2048
    ///
    /// This limit is used for the rocksdb cache.
    #[arg(long, default_value = "2048")]
    db_cache: usize,

    /// The address for rpc client.
    #[arg(long, value_name = "URL")]
    rpc_addr: Option<String>,

    /// addr to listen on
    /// Default: 8545  
    ///
    /// This addr is used for the HTTP-RPC server
    #[arg(long, default_value = "0.0.0.0:8545")]
    listen_addr: String,

    /// The maximum number of concurrent connections.
    /// Default: 5000
    ///
    /// This limit is used for the HTTP-RPC server
    #[arg(long, default_value = "5000")]
    max_connections: u32,

    /// Maximum number of concurrently executing EVM requests
    /// (eth_call / multicall / estimateGas / simulate / trace).
    /// Default: 0 (unbounded, same as before)
    ///
    /// EVM execution is CPU-bound; without a cap a load spike can put
    /// hundreds of executions on the blocking pool at once and inflate
    /// tail latency through CPU oversubscription. A value around 2-4x
    /// the core count keeps excess requests queued on the async side
    /// (cheap and cancellable) instead.
    #[arg(long, default_value = "0")]
    evm_exec_concurrency: usize,

    /// Maximum number of concurrently executing state reads
    /// (getAddressCode / getStorageAt / nonce / balance and
    /// blockx_stateReadBatch).
    /// Default: 0 (unbounded, same as before)
    ///
    /// State reads are disk-bound and currently the only path that can
    /// fill the blocking pool without any admission while EVM execution
    /// is capped by --evm-exec-concurrency. A separate semaphore keeps
    /// reads and execution from starving each other. The production
    /// value must come from load-testing the target instance type, not
    /// from guessing off max_connections or the EVM limiter.
    #[arg(long, default_value = "0")]
    state_read_concurrency: usize,

    /// Worker threads executing the calls of one contractMultiCall in
    /// parallel. Default: 0 (serial, same as before).
    ///
    /// Results match serial execution apart from each call's wall-clock
    /// time_cost; under fast_fail
    /// the execution is speculative (calls past the first failure may
    /// run and be discarded). Each parallel multicall holds this many
    /// --evm-exec-concurrency permits, and the value is clamped to that
    /// limit. Clients can opt out per request with use_parallel=false.
    #[arg(long, default_value = "0")]
    multicall_parallelism: usize,

    /// The TCP accept-queue backlog for the HTTP-RPC listener.
    /// Default: 4096
    ///
    /// The kernel caps the effective queue at `min(this, net.core.somaxconn)`.
    /// A too-small backlog drops completing handshakes under connection bursts
    /// (kernel `ListenOverflows`), which upstream proxies observe as
    /// `dial ...: i/o timeout`. Keep this <= the pod's `net.core.somaxconn`.
    #[arg(long, default_value = "4096")]
    listen_backlog: u32,

    /// The depth limit of the diff tree.
    /// Default: 64 for eth mainnet
    ///
    /// This limit is finalized block number - current block number.
    #[arg(long, default_value = "64")]
    diff_depth_limit: usize,

    /// The reorg buffer depth for S3 catch-up.
    ///
    /// During S3 catch-up the by-number index can resolve a wrong branch
    /// around the chain tip while a reorg is in flight, leaving the hand-off
    /// block disconnected from the Kafka stream. With a non-zero value, the
    /// last `catchup_safe_depth` blocks below the Kafka head are backfilled by
    /// following the exact parent-hash chain instead of the by-number index.
    /// Set it above the chain's maximum reorg depth (e.g. 64 for Moonriver).
    ///
    /// Default: 0 (disabled; identical to the legacy by-number-only behavior).
    #[arg(long, default_value = "0")]
    catchup_safe_depth: usize,

    /// The size of the account cache.
    /// Default: 200000
    ///
    /// This limit is used for the account cache.
    #[arg(long, default_value = "200000")]
    account_cache_size: usize,

    /// The size of the storage cache.
    /// Default: 2000000
    ///
    /// This limit is used for the storage cache.
    #[arg(long, default_value = "2000000")]
    storage_cache_size: usize,

    /// The size of the code cache.
    /// Default: 200000
    ///
    /// This limit is used for the code cache.
    #[arg(long, default_value = "200000")]
    code_cache_size: usize,

    /// The interval to fetch block and update the snapshot tree.
    /// Default: 100 milliseconds
    ///
    /// This interval is used to fetch block from rpc client.
    #[arg(long, value_parser = parse_duration, default_value = "100")]
    update_interval: std::time::Duration,

    /// The timeout for rpc server.
    /// Default: 10 seconds
    ///
    /// This timeout is used to set the timeout for rpc server.
    #[arg(long, value_parser = parse_duration, default_value = "10000")]
    rpc_timeout: std::time::Duration,

    /// The address for prometheus server.
    /// Default: ""
    ///
    /// This address is used for the prometheus server.
    #[arg(long, default_value = "")]
    prometheus_addr: String,

    /// Whether to presist the history of the state
    /// Default: false
    ///
    /// This flag is used to enable the history of the state.
    #[arg(long, default_value_t = false)]
    archive: bool,

    /// The kafka s3 config path
    /// Default: None
    ///
    /// This config is used to set the kafka s3 config.
    #[arg(long, value_parser = parse_kafka_s3_config,  value_name = "KAFKA_S3_CONFIG_PATH")]
    kafka_s3_config: Option<KafkaS3Config>,

    /// S3 StateDiff key. Omitted: block-hash for S3 chain 999, state-root otherwise.
    #[arg(long = "statediff-key", value_enum)]
    state_diff_key: Option<StateDiffKey>,

    #[command(flatten)]
    bundle_read: BundleReadArgs,

    /// The etcd register config path
    /// Default: None
    ///
    /// This config is used to set the etcd register config.
    #[arg(long, value_parser = parse_etcd_config, value_name = "ETCD_CONFIG_PATH")]
    etcd_config: Option<EtcdRegisterConfig>,

    /// The meta for node self
    /// Default: None
    ///
    /// This meta is used to set the meta for node self.
    #[arg(long, default_value = "")]
    meta: String,

    #[cfg(target_os = "linux")]
    /// The interceptor config path
    /// Default: None
    ///
    /// This config is used to set the interceptor config.
    ///
    #[arg(long, value_parser = parse_interceptor_config, value_name = "INTERCEPTOR_CONFIG_PATH")]
    interceptor_config: Option<InterceptorConfig>,

    /// The genesis number for the chain.
    /// Default: 0
    ///
    /// For some forked chains , the genesis block number is not 0, e.g. op-bedrock.
    #[arg(long, default_value = "0")]
    genesis_number: u64,

    /// JSON block metadata for missing height zero in getBlockByHeight and eth_getBlockByNumber.
    /// Requires a nonzero genesis number.
    #[arg(long, value_parser = parse_rpc_block_zero, value_name = "JSON")]
    rpc_block_zero: Option<DebankBlock>,

    /// The size of the task queue for the s3 updater.
    /// Default: 256
    ///
    /// This size is used to limit the number of async tasks in the queue.
    #[arg(long, default_value = "256")]
    init_task_queue_size: usize,

    /// Address for OVM
    /// Default: None
    ///
    /// This address is used to set the OVM address for the node.
    #[arg(long, value_parser = parse_ovm_address, value_name = "OVM_ADDRESS")]
    ovm_address: Option<Address>,

    /// Historical RPC endpoint for forwarding pre-fork requests
    #[arg(long, value_name = "URL")]
    historical_rpc: Option<String>,

    /// Fork height threshold for historical RPC forwarding
    #[arg(long)]
    historical_height: Option<u64>,

    /// Upstream RPC URL for forwarding requests
    #[arg(long, value_name = "URL")]
    upstream_url: Option<String>,

    /// Whether to forward simulateTransactions requests to the upstream RPC
    #[arg(long, default_value_t = false)]
    forward_simulate: bool,

    /// Whether to forward estimateGas requests to the upstream RPC
    #[arg(long, default_value_t = false)]
    forward_estimategas: bool,

    /// Resolve HyperEVM's HyperCore read precompiles (0x800..=0x814) through --upstream-url
    /// during simulateTransactions instead of treating them as empty accounts.
    ///
    /// The state behind those precompiles lives in HyperCore and never reaches the EVM
    /// archive, so a simulated call that reads it can only be answered by a node that
    /// holds it, typically a local hl-node (for example http://localhost:3001/evm).
    /// Unlike --forward-simulate this keeps execution, tracing and state overrides local;
    /// only the read-precompile calls themselves are forwarded.
    #[arg(long, default_value_t = false)]
    forward_read_precompiles: bool,

    /// Execute with the evm2 engine instead of revm. For Ethereum mainnet only.
    ///
    /// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
    #[arg(long, default_value_t = false)]
    use_evm2_engine: bool,

    /// Upstream RPC of the chain serving full block bodies. Enables
    /// `trace_debankBlock` on BSC, Ethereum, Arc and Apertum mainnet archive nodes, which
    /// replays a block on the archive state to regenerate its pipeline traces
    /// and events.
    #[arg(long, value_name = "URL")]
    trace_block_rpc: Option<String>,

    /// Skip comparing the state changes of a `trace_debankBlock` replay with
    /// the archive; only the gas used and receipts root are checked then.
    #[arg(long, default_value_t = false)]
    trace_block_skip_state_check: bool,

    /// The wait timeout for stoping the server.
    /// Default: 5 seconds
    ///
    /// This timeout is used to wait for the etcd unregister to complete.
    #[arg(long, default_value = "5")]
    stop_wait_timeout: u64,

    /// The max lag (seconds) behind the chain head for the node to count as
    /// caught up.
    /// Default: 10 seconds
    ///
    /// The node registers itself to etcd only after the Kafka updater has
    /// caught up with the chain head: a batch is applied whose newest block
    /// timestamp is at most this old, or the batch reached the topic's high
    /// watermark. This keeps a freshly started replica out of the consistency
    /// checker's ready ratio while it backfills. The readiness probe is not
    /// affected.
    #[arg(long, default_value = "10")]
    catchup_max_lag_secs: u64,

    /// Whether to normalize the state key
    /// Default: false
    ///
    /// This flag is used to enable the normalize state key.
    /// only avax chain need to enable this flag.
    #[arg(long, default_value_t = false)]
    normalize_state_key: bool,

    /// The address for readiness probe server.
    /// Default: ""
    ///
    /// This address is used for the readiness probe server.
    #[arg(long, default_value = "")]
    readiness_addr: String,

    /// Disable local hotspot collection and pre-registration working-set warmup.
    /// Default: false
    #[arg(long, default_value_t = false)]
    disable_warmup: bool,

    /// The address for pprof server.
    /// Default: ""
    ///
    /// This address is used for the pprof server.
    #[arg(long, default_value = "")]
    pprof_addr: String,

    /// Keep jemalloc heap-profile sampling on from startup.
    /// Default: false
    ///
    /// When `MALLOC_CONF` enables `prof`, every sampled allocation records a
    /// stack trace, which costs CPU on a busy node. Sampling is therefore
    /// switched off at startup unless this flag is set; it can be switched at
    /// runtime on the pprof server with `POST /debug/pprof/allocs/activate`
    /// and `POST /debug/pprof/allocs/deactivate`.
    #[arg(long)]
    heap_profiling: bool,

    /// Disables db automatic compactions.
    /// Default: false
    #[arg(long, default_value = "false")]
    disable_auto_compactions: bool,

    /// Use ZSTD-with-dict compression at deep levels for the three large
    /// archive CFs (BlockHashToBlockInfo, AddressToAccount, AddressToStorage).
    /// Default: false (uniform LZ4 — same as the pre-refactor build).
    ///
    /// When enabled, archive disk usage shrinks by ~15-20% over time as
    /// compaction rewrites deep levels, at the cost of ~2× compaction CPU and
    /// ~3× cold-read decompression latency on deep-level reads. RocksDB
    /// records compression type per SST, so existing data remains readable
    /// regardless of this flag — toggling only affects newly written SSTs.
    /// Archive-only (RocksDB archive mode). Schema v3 archives always use
    /// ZSTD, whatever this flag says.
    #[arg(long, default_value = "false")]
    archive_zstd_compression: bool,

    /// Iterator timeout in seconds for archive mode.
    /// Default: 0 (disabled)
    /// When > 0, StateDB iterators will be tracked and logged when they exceed this timeout.
    /// At 2x timeout, iterators are force-released to unblock RocksDB compaction.
    #[arg(long, default_value = "0")]
    iterator_timeout_secs: u64,

    /// Size (MB) of the in-memory content-addressed code cache
    /// (code_hash → code) for archive reads. Serves debank_getAddressCode /
    /// eth_getCode / multicall code loads at any block height without
    /// touching the HashToCode CF. 0 disables.
    /// Archive-only (RocksDB archive mode).
    #[arg(long, env = "ARCHIVE_CODE_CACHE_MB", default_value = "256")]
    archive_code_cache_mb: u64,

    /// Number of contract codes from which a schema v4 archive saves its
    /// table from code hash to code in `code.map` and maps the file, instead
    /// of holding the table in memory (16 bytes per code).
    /// Default: 0 (never)
    ///
    /// For a chain with codes by the ten million or more, e.g. 20000000 on
    /// opbnb; see docs/ArchiveSchemaV4.md. Other archives ignore it.
    #[arg(long, env = "ARCHIVE_V4_CODE_MAP_MIN_CODES", default_value = "0")]
    archive_v4_code_map_min_codes: u64,

    /// Gas estimation buffer percentage (100 = no buffer, 120 = +20% buffer)
    /// Default: 100
    ///
    /// This adds a safety margin to gas estimates to reduce the risk of out-of-gas errors.
    #[arg(long, default_value = "100")]
    estimate_gas_buffer: u64,

    /// Path override for the local JSON hotspot profile (`<db-path>/hotspots.json` by default).
    #[arg(long, default_value = "")]
    hotspot_profile_path: String,

    /// The node type to register to etcd.
    /// Default: auto (derive from --archive)
    ///
    /// `auto` registers archive nodes as archive and all others as state.
    /// `state` / `archive` override that explicitly, regardless of --archive.
    #[arg(long, value_enum, default_value_t = NodeTypeArg::Auto)]
    node_type: NodeTypeArg,

    /// Use the inverted (descending) block-height key encoding for archive
    /// account/storage reads and writes.
    /// Default: false (legacy ascending encoding)
    ///
    /// The descending encoding turns historical reads into forward seeks that
    /// use the prefix bloom (much faster `eth_call`). It is a different on-disk
    /// key layout: only enable this against an archive DB built (via
    /// `archive-init` / re-sync) with the same flag — mixing layouts silently
    /// returns wrong values. Has no effect in state-node (non-archive) mode.
    #[arg(long, default_value_t = false)]
    inverted_block_encoding: bool,

    /// Schema of a new RocksDB archive (`--archive` on an empty `--db-path`):
    /// v1 (ascending block tail), v2 (inverted tail), v3 (RocksDB
    /// user-defined timestamps) or v4 (page files outside RocksDB, see
    /// docs/ArchiveSchemaV4.md). An existing archive keeps its own schema.
    #[arg(long, default_value = "v3")]
    archive_schema: ArchiveSchema,
}

fn parse_duration(arg: &str) -> Result<std::time::Duration, std::num::ParseIntError> {
    let millis = arg.parse()?;
    Ok(std::time::Duration::from_millis(millis))
}

fn parse_chain_cfg(arg: &str) -> Result<u64> {
    if arg.is_empty() || arg == "eth" {
        return Ok(1);
    }
    if arg == "seth" {
        return Ok(11155111);
    }
    if arg == "polygon" {
        return Ok(137);
    }
    if arg == "linea" {
        return Ok(59144);
    }
    if arg == "op" {
        return Ok(10);
    }
    if arg == "tempo" {
        return Ok(4217);
    }
    if arg == "arc" {
        return Ok(ARC_MAINNET_CHAIN_ID);
    }
    if arg == "monad" {
        return Ok(leafage_evm_chains::monad::MONAD_MAINNET_CHAIN_ID);
    }
    if arg.parse::<u64>().is_ok() {
        return Ok(arg.parse().unwrap());
    } else {
        bail!("invalid chain cfg: {}", arg);
    }
}

fn parse_etcd_config(arg: &str) -> Result<EtcdRegisterConfig> {
    let etcd_config: EtcdRegisterConfig;
    if arg.starts_with("/") {
        let file = std::fs::File::open(arg)?;
        etcd_config = serde_json::from_reader(file)?;
    } else {
        etcd_config = serde_json::from_str(arg)?;
    }
    Ok(etcd_config)
}

#[cfg(target_os = "linux")]
fn parse_interceptor_config(arg: &str) -> Result<InterceptorConfig> {
    let interceptor_config: InterceptorConfig;
    if arg.starts_with("/") {
        let file = std::fs::File::open(arg)?;
        interceptor_config = serde_json::from_reader(file)?;
    } else {
        interceptor_config = serde_json::from_str(arg)?;
    }
    Ok(interceptor_config)
}

fn parse_rpc_block_zero(arg: &str) -> Result<DebankBlock> {
    let block: DebankBlock = serde_json::from_str(arg)?;
    if block.height != 0 {
        bail!("--rpc-block-zero requires block height 0");
    }
    Ok(block)
}

fn parse_ovm_address(arg: &str) -> Result<Address> {
    if arg.is_empty() {
        bail!("ovm address cannot be empty");
    }
    let address = Address::from_str(arg)?;
    Ok(address)
}

/// Resolve `--spec-id` to a typed EVM spec; `u8::MAX` (CLI default) → keep evm-type's built-in spec.
fn resolve_spec<T: TryFrom<u8>>(spec_id: u8, default: T, type_label: &str) -> Result<T> {
    if spec_id == u8::MAX {
        return Ok(default);
    }
    T::try_from(spec_id)
        .map_err(|_| anyhow!("invalid --spec-id {} for {} evm-type", spec_id, type_label))
}

/// Map a `--spec-id` in the legacy revm 36 `SpecId` numbering to the current `SpecId`.
///
/// revm 39 dropped FRONTIER_THAWING / DAO_FORK / CONSTANTINOPLE / MUIR_GLACIER /
/// ARROW_GLACIER / GRAY_GLACIER and shifted the remaining discriminants. Deployed
/// manifests still carry the old numbers, so the CLI keeps that numbering; removed
/// forks map to the retained fork whose execution rules revm already applied to them.
///
/// CONSTANTINOPLE (7) has no equivalent: revm 36 enabled SHL/SHR/SAR/EXTCODEHASH there
/// but gated CREATE2 on PETERSBURG, so it is rejected (use 8) instead of silently
/// changing behavior.
fn legacy_mainnet_spec(spec_id: u8) -> Option<MainnetSpecId> {
    use MainnetSpecId::*;
    Some(match spec_id {
        0 | 1 => FRONTIER,
        2 | 3 => HOMESTEAD,
        4 => TANGERINE,
        5 => SPURIOUS_DRAGON,
        6 => BYZANTIUM,
        8 => PETERSBURG,
        9 | 10 => ISTANBUL,
        11 => BERLIN,
        12..=14 => LONDON,
        15 => MERGE,
        16 => SHANGHAI,
        17 => CANCUN,
        18 => PRAGUE,
        19 => OSAKA,
        20 => AMSTERDAM,
        _ => return None,
    })
}

/// Resolve `--spec-id` (legacy mainnet numbering) for evm-types whose spec is derived from
/// [`MainnetSpecId`]; `u8::MAX` (CLI default) → keep evm-type's built-in spec.
fn resolve_mainnet_spec<T: From<MainnetSpecId>>(
    spec_id: u8,
    default: T,
    type_label: &str,
) -> Result<T> {
    if spec_id == u8::MAX {
        return Ok(default);
    }
    legacy_mainnet_spec(spec_id)
        .map(T::from)
        .ok_or_else(|| anyhow!("invalid --spec-id {} for {} evm-type", spec_id, type_label))
}

impl Command {
    fn resolved_state_diff_key(&self) -> StateDiffKey {
        StateDiffKey::resolve(
            self.state_diff_key,
            self.kafka_s3_config
                .as_ref()
                .map_or("", |config| config.s3_chain_id.as_str()),
        )
    }

    fn build_chain_cfg_env(&self) -> Result<MultiChainCfgEnv> {
        let chain_id = self.chain_cfg;
        let evm_type = self.evm_type.clone();
        let custom_evm_cfg = self.evm_custom_config.clone();
        let gas_cap = self.rpc_gas_cap;
        if self.forward_read_precompiles && evm_type != "hyper" {
            bail!("--forward-read-precompiles is only supported with --evm-type=hyper");
        }
        match evm_type.as_str() {
            "apertum" => {
                const APERTUM_CHAIN_ID: u64 = 2786;
                if chain_id != APERTUM_CHAIN_ID {
                    bail!(
                        "apertum evm-type only supports --chain-cfg {APERTUM_CHAIN_ID}, got {chain_id}"
                    );
                }
                if self.spec_id != u8::MAX {
                    bail!(
                        "apertum follows its on-chain hardfork schedule; --spec-id is not supported"
                    );
                }
                let mut chain_cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Mainnet(chain_cfg))
            }
            "mainnet" => {
                let spec = resolve_mainnet_spec(self.spec_id, MainnetSpecId::OSAKA, "mainnet")?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec);
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Mainnet(chain_cfg))
            }
            "hyper" => {
                // HyperEVM executes mainnet rules; its chain-specific read precompiles are
                // layered on by the hyper API implementation.
                let spec = resolve_mainnet_spec(self.spec_id, MainnetSpecId::OSAKA, "hyper")?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec);
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Hyper(chain_cfg))
            }
            "zksync" => {
                let spec = resolve_mainnet_spec(self.spec_id, MainnetSpecId::OSAKA, "zksync")?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec);
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Zksync(chain_cfg))
            }
            "arc" => {
                let arc_config = ArcChainConfig::mainnet();
                if chain_id != arc_config.chain_id() {
                    bail!(
                        "arc evm-type only supports --chain-cfg {}, got {}",
                        arc_config.chain_id(),
                        chain_id
                    );
                }
                if self.spec_id != u8::MAX {
                    bail!(
                        "arc evm-type does not accept --spec-id; its spec follows the Arc hardfork schedule"
                    );
                }
                let mut chain_cfg = CfgEnv::new_with_spec(arc_config.ethereum_spec());
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = arc_config.chain_id();
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Arc((chain_cfg, arc_config)))
            }
            "arbitrum" | "ape" => {
                // RPC execution replaces this fallback with the target block's
                // ArbOS-derived hardfork whenever Nitro header metadata is available.
                let spec =
                    resolve_mainnet_spec(self.spec_id, ArbitrumHardfork::Prague, "arbitrum")?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec);
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                let mut custom_evm_cfg: Option<ArbitrumEvmConfig> = custom_evm_cfg
                    .map(|str| {
                        serde_json::from_str(&str).map_err(|err| {
                            anyhow!("cannot parse arbitrum custom evm config: {}", err)
                        })
                    })
                    .transpose()?;
                if evm_type == "ape" {
                    // ApeChain is an Arbitrum Orbit chain with native yield.
                    if self.normalize_state_key || self.ovm_address.is_some() {
                        bail!(
                            "ape evm-type supports neither --normalize-state-key nor --ovm-address"
                        );
                    }
                    custom_evm_cfg
                        .get_or_insert_with(Default::default)
                        .ape_yield = true;
                }
                Ok(MultiChainCfgEnv::Arbitrum((chain_cfg, custom_evm_cfg)))
            }
            "celo" => {
                if chain_id != CELO_CHAIN_ID {
                    bail!("celo evm-type only supports --chain-cfg {CELO_CHAIN_ID}");
                }
                if self.spec_id != u8::MAX {
                    bail!(
                        "celo evm-type follows its mainnet fork schedule; --spec-id is not supported"
                    );
                }
                let custom: CeloEvmConfig =
                    serde_json::from_str(custom_evm_cfg.as_deref().unwrap_or("{}"))?;
                let mut cfg = CfgEnv::new_with_spec(OpSpecId::JOVIAN);
                cfg.chain_id = chain_id;
                cfg.disable_balance_check = true;
                cfg.disable_eip3607 = true;
                cfg.disable_block_gas_limit = true;
                cfg.disable_base_fee = true;
                cfg.tx_gas_limit_cap = Some(gas_cap);
                cfg.limit_contract_code_size = Some(MAX_CODE_SIZE);
                Ok(MultiChainCfgEnv::Celo(match custom.execution_mode {
                    CeloExecutionMode::L1 => {
                        CeloCfgEnv::L1(cfg.with_spec_and_mainnet_gas_params(MainnetSpecId::LONDON))
                    }
                    CeloExecutionMode::L2 => CeloCfgEnv::L2(cfg),
                }))
            }
            "op" => {
                if self.spec_id != u8::MAX {
                    bail!(
                        "--spec-id is not supported for op; use op_spec_id in --evm-custom-config"
                    );
                }
                let mut chain_cfg = build_op_custom_config(custom_evm_cfg.as_deref())?;
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Op(chain_cfg))
            }
            "base" => {
                // Base forked from the OP stack; execution is OP-equivalent
                // (Beryl precompiles are layered on separately).
                let mut chain_cfg = CfgEnv::new_with_spec(BaseHardfork::from(OpSpecId::KARST));
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Base(chain_cfg))
            }
            "bsc" => {
                let mut chain_cfg = CfgEnv::default();
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Bsc(chain_cfg))
            }
            "cosmos" => {
                let mut chain_cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA.into());
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                let custom_evm_cfg = custom_evm_cfg
                    .map(|str| {
                        serde_json::from_str(&str).map_err(|err| {
                            anyhow!("cannot parse cosmos custom evm config: {}", err)
                        })
                    })
                    .transpose()?;
                Ok(MultiChainCfgEnv::Cosmos((chain_cfg, custom_evm_cfg)))
            }
            "iotex" => {
                let spec = resolve_mainnet_spec(self.spec_id, MainnetSpecId::OSAKA, "iotex")?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec.into());
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Iotex(chain_cfg))
            }
            "rsk" => {
                // RSK's instruction set is Cancun minus the blob opcodes, see `RskHardfork`.
                let spec = resolve_mainnet_spec(self.spec_id, MainnetSpecId::CANCUN, "rsk")?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec.into());
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Rsk(chain_cfg))
            }
            "polygon" => {
                let spec = resolve_spec(
                    self.spec_id,
                    leafage_evm_chains::polygon::PolygonHardfork::default(),
                    "polygon",
                )?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec);
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Polygon(chain_cfg))
            }
            "monad" => {
                let spec = resolve_spec(
                    self.spec_id,
                    leafage_evm_chains::monad::MonadHardfork::default(),
                    "monad",
                )?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec);
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Monad(chain_cfg))
            }
            // Moonbeam and Moonriver share an identical EVM and precompile set;
            // they differ only by chain id (passed via --chain-cfg) and native
            // token metadata, which leafage does not need. Both map to the same
            // MoonbeamHardfork executor.
            "moonbeam" | "moonriver" => {
                let spec = resolve_mainnet_spec(self.spec_id, MainnetSpecId::OSAKA, &evm_type)?;
                let mut chain_cfg = CfgEnv::new_with_spec(spec.into());
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Moonbeam(chain_cfg))
            }
            "mantlev2" => {
                let mut chain_cfg = CfgEnv::new_with_spec(OpSpecId::KARST.into());
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Mantle(chain_cfg))
            }
            "tempo" => {
                let mut chain_cfg = CfgEnv::new_with_spec(
                    leafage_evm_chains::tempo::hardfork::TempoHardfork::default(),
                );
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Tempo(chain_cfg))
            }
            "citrea" => {
                let mut chain_cfg =
                    CfgEnv::new_with_spec(CitreaHardfork::from(MainnetSpecId::OSAKA));
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Citrea(chain_cfg))
            }
            "hemi" => {
                let mut chain_cfg = CfgEnv::new_with_spec(HemiHardfork::from(OpSpecId::KARST));
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Hemi(chain_cfg))
            }
            "conflux" => {
                // Conflux eSpace: on mainnet (1030) the version follows the
                // epoch, other chain ids run the latest one, see `ConfluxHardfork`.
                if self.spec_id != u8::MAX {
                    bail!("conflux follows its hardfork schedule; --spec-id is not supported");
                }
                let mut chain_cfg = CfgEnv::new_with_spec(ConfluxHardfork::default());
                chain_cfg.disable_balance_check = true;
                chain_cfg.disable_eip3607 = true;
                chain_cfg.disable_block_gas_limit = true;
                chain_cfg.disable_base_fee = true;
                chain_cfg.chain_id = chain_id;
                chain_cfg.tx_gas_limit_cap = Some(gas_cap);
                Ok(MultiChainCfgEnv::Conflux(chain_cfg))
            }
            _ => bail!("Unsupported evm type"),
        }
    }
    async fn start(
        &mut self,
        chain_cfg: MultiChainCfgEnv,
    ) -> Result<(
        tokio::sync::watch::Sender<()>,
        jsonrpsee::server::ServerHandle,
        tokio::sync::watch::Sender<()>,
        tokio::task::JoinHandle<()>,
        Box<dyn FnOnce() + Send>,
        Option<HotspotCollector>,
        MultiStorage,
    )> {
        info!(target:"updater", "{:?}", self);
        info!(target:"updater", "start leafage server at {}, max_connections: {}, update_interval {:?}", self.listen_addr, self.max_connections, self.update_interval);
        if !self.prometheus_addr.is_empty() {
            // Latency buckets (seconds) so RPC and HTTP call times export as
            // Prometheus `_bucket`/`_count`/`_sum` histograms instead of the
            // exporter's default summary rendering. RPC latency is grouped by
            // `method_name`; HTTP latency is grouped by `http_method`.
            const LATENCY_BUCKETS: &[f64] = &[
                0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
                10.0,
            ];
            metrics_exporter_prometheus::PrometheusBuilder::new()
                .with_http_listener(self.prometheus_addr.parse::<std::net::SocketAddr>()?)
                .add_global_label("chain_id", format!("{}", chain_cfg.chain_id()))
                .set_buckets_for_metric(
                    metrics_exporter_prometheus::Matcher::Full("leafage_rpc_call_time".to_string()),
                    LATENCY_BUCKETS,
                )?
                .set_buckets_for_metric(
                    metrics_exporter_prometheus::Matcher::Full(
                        "leafage_http_call_time".to_string(),
                    ),
                    LATENCY_BUCKETS,
                )?
                // blockx_stateReadBatch stage latencies and state-read
                // admission queue wait; buckets must be registered per
                // metric name or the exporter renders summaries.
                .set_buckets_for_metric(
                    metrics_exporter_prometheus::Matcher::Full(
                        "leafage_state_batch_latency_seconds".to_string(),
                    ),
                    LATENCY_BUCKETS,
                )?
                .set_buckets_for_metric(
                    metrics_exporter_prometheus::Matcher::Full(
                        "leafage_state_read_queue_wait_seconds".to_string(),
                    ),
                    LATENCY_BUCKETS,
                )?
                .set_buckets_for_metric(
                    metrics_exporter_prometheus::Matcher::Full(
                        "leafage_state_batch_size".to_string(),
                    ),
                    &[1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0],
                )?
                .install()?;
            let labels = [("role", "replica".to_string())];
            let gauge = gauge!("pipeline_node_info", &labels);
            gauge.set(1.0);
        }
        let ready = Arc::new(AtomicBool::new(false));
        if !self.readiness_addr.is_empty() {
            let readiness_addr = self.readiness_addr.parse::<std::net::SocketAddr>()?;
            info!(target: "updater", "starting readiness server on {}", readiness_addr);

            let handle = ready.clone();

            tokio::spawn(async move {
                let app = axum::Router::new().route(
                    "/",
                    axum::routing::get(move || async move {
                        if handle.load(std::sync::atomic::Ordering::SeqCst) {
                            (axum::http::StatusCode::OK, "ready")
                        } else {
                            (axum::http::StatusCode::SERVICE_UNAVAILABLE, "not ready")
                        }
                    }),
                );

                let listener = tokio::net::TcpListener::bind(readiness_addr)
                    .await
                    .expect("Failed to bind readiness server");

                axum::serve(listener, app)
                    .await
                    .expect("Failed to serve readiness");
            });
        }

        match crate::pprof::set_heap_profiling(self.heap_profiling).await {
            Ok(Some(on)) => info!("jemalloc heap profiling {}", if on { "on" } else { "off" }),
            Ok(None) if self.heap_profiling => {
                error!("--heap-profiling needs prof:true in MALLOC_CONF; heap profiling stays off")
            }
            Ok(None) => {}
            Err(err) => error!("could not switch jemalloc heap profiling: {err:#}"),
        }

        if !self.pprof_addr.is_empty() {
            let pprof_server = PProf::new(self.pprof_addr.parse()?);
            tokio::spawn(async move {
                pprof_server
                    .start()
                    .await
                    .expect("Failed to start pprof server");
            });
        }

        let mut etcd_config = self.etcd_config.clone();
        if etcd_config.is_some() && !self.meta.is_empty() {
            etcd_config.as_mut().unwrap().meta = self.meta.clone();
        }

        let state_diff_key = self.resolved_state_diff_key();
        if let Some(kafka_s3_config) = &self.kafka_s3_config {
            info!(target: "updater", %state_diff_key, "resolved S3 StateDiff addressing");
            info!(target:"updater", "kafka s3 config: {:?}", kafka_s3_config);
            // The updater keeps no Kafka offset between runs. Remove the one
            // an earlier version saved, so that a downgrade does not resume
            // from it.
            let offset_dir = if kafka_s3_config.offset_dir.is_empty() {
                format!("{}/offset", self.db_path.to_str().unwrap_or_default())
            } else {
                kafka_s3_config.offset_dir.clone()
            };
            let offset_file = format!("{offset_dir}/offset");
            match std::fs::remove_file(&offset_file) {
                Ok(()) => {
                    info!(target: "updater", "removed the offset file {offset_file} of an earlier version")
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            info!(target:"updater", "no kafka s3 config");
        }

        // The storage layer reads these from the environment
        if self.archive {
            std::env::set_var(
                "ROCKSDB_ITERATOR_TIMEOUT_SECS",
                self.iterator_timeout_secs.to_string(),
            );
            std::env::set_var(
                "ARCHIVE_CODE_CACHE_MB",
                self.archive_code_cache_mb.to_string(),
            );
            std::env::set_var(
                "ARCHIVE_V4_CODE_MAP_MIN_CODES",
                self.archive_v4_code_map_min_codes.to_string(),
            );
        }

        let new_archive = self.archive
            && crate::archive_udt::prepare_archive_schema(
                &self.db_path,
                self.archive_schema,
                self.inverted_block_encoding,
            )?;
        let db = MultiStorage::open(
            self.db_path.as_path(),
            self.db_cache,
            self.archive,
            self.disable_auto_compactions,
            self.archive_zstd_compression,
        )?;

        // Stamp the block-height encoding marker on an archive DB that predates
        // it, so later opens detect the layout from the DB instead of relying on
        // the flag (a wrong flag silently returns garbage). A DB that already
        // carries a marker is left untouched: the open above aligned the
        // process-wide flag to it, and the marker is the source of truth.
        //
        // The marker records what --inverted-block-encoding asserts, so passing
        // the flag against an unmarked *legacy* DB makes that mistake sticky.
        // A new archive records its --archive-schema.
        if self.inverted_block_encoding || new_archive {
            if let MultiStorage::RocksDBArchive(rdb) = &db {
                let marker = rdb
                    .read_encoding_marker()
                    .map_err(|e| anyhow!("failed to read block encoding marker: {e}"))?;
                if marker.is_none() {
                    let inverted = leafage_evm_storage::inverted_block_encoding();
                    rdb.write_encoding_marker(inverted)
                        .map_err(|e| anyhow!("failed to write block encoding marker: {e}"))?;
                    info!(
                        inverted,
                        "archive db carried no block encoding marker; recorded it"
                    );
                }
            }
        }

        // check if db shoud be initialized
        initialize_check(
            StateDBWrapper(
                db.db_at(BlockId::Number(BlockNumberOrTag::Latest))?
                    .unwrap(),
            ),
            self.rpc_addr.clone(),
            self.kafka_s3_config.clone(),
            state_diff_key,
            self.genesis_number,
        )
        .await?;

        let shutdown_db = db.clone();
        let hotspot_collector = if self.disable_warmup {
            None
        } else {
            let (profile_path, legacy_fallback) = if !self.hotspot_profile_path.is_empty() {
                let custom_path = PathBuf::from(&self.hotspot_profile_path);
                if let Some(parent) = custom_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent)?;
                }
                (custom_path, None)
            } else {
                (
                    self.db_path.join("hotspots.json"),
                    Some(self.db_path.join("tokens.json")),
                )
            };
            Some(
                HotspotCollector::new_with_legacy_fallback(profile_path, legacy_fallback).await?,
            )
        };

        // A chain's migration to evm2 moves it from the revm entry to the
        // evm2 entry; the two read the same database.
        macro_rules! serve {
            ($state:ty, $builder:ty, $cfg:expr) => {{
        let tree: Arc<StateTree<_, $state>> = Arc::new(StateTree::new(
            db,
            StateTreeConfig::new(
                self.diff_depth_limit,
                self.account_cache_size,
                self.storage_cache_size,
                self.code_cache_size,
                true,
            ),
        )?);
        if let Some(ref diff_collector) = hotspot_collector {
            let diff_collector = diff_collector.clone();
            tree.set_commit_observer(Arc::new(move |block_num, diff| {
                diff_collector.collect_block_diff(block_num, diff);
            }));
        }

        if (self.forward_simulate || self.forward_estimategas || self.forward_read_precompiles)
            && self.upstream_url.is_none()
        {
            bail!(
                "--upstream-url must be provided when --forward-simulate, --forward-estimategas or --forward-read-precompiles is enabled"
            );
        }

        let mut rpc_builder = <$builder>::new(tree.clone(), $cfg)
            .with_ethereum_forks(self.spec_id == u8::MAX)
            .with_ovm_address(self.ovm_address)
            .with_rpc_block_zero(self.rpc_block_zero.clone())
            .with_historical_config(self.historical_rpc.clone(), self.historical_height)
            .with_upstream_config(
                self.upstream_url.clone(),
                self.forward_simulate,
                self.forward_estimategas,
                self.forward_read_precompiles,
            )
            .with_trace_block_rpc(
                self.trace_block_rpc.clone(),
                !self.trace_block_skip_state_check,
            )?
            .with_evm_exec_concurrency(self.evm_exec_concurrency)
            .with_state_read_concurrency(self.state_read_concurrency)
            .with_multicall_parallelism(self.multicall_parallelism);
        if let Some(ref collector) = hotspot_collector {
            rpc_builder = rpc_builder.with_hotspot_collector(collector.clone());
        }

        #[cfg(target_os = "linux")]
        {
            rpc_builder = rpc_builder.with_interceptor_cfg(self.interceptor_config.clone());
        }

        let warm_db = shutdown_db.clone();
        let rpc_handle = rpc_builder
            .build_and_run(
                &self.listen_addr,
                self.max_connections,
                self.rpc_timeout,
                self.archive,
                self.normalize_state_key,
                self.kafka_s3_config.clone().unwrap_or_default().version,
                self.estimate_gas_buffer,
                self.listen_backlog,
            )
            .await?;

        let warmup_job: Option<DeferredWarmupJob> =
            hotspot_collector.as_ref().map(|collector| {
                build_deferred_warmup(
                    warm_db,
                    tree.clone(),
                    collector.clone(),
                    WarmupConfig {
                        normalize_state_key: self.normalize_state_key,
                        zksync: chain_cfg.is_zksync(),
                        ovm_address: self
                            .ovm_address
                            .map(|a| leafage_evm_rpc::hash_account_address(&a)),
                        diff_depth_limit: self.diff_depth_limit,
                    },
                )
            });

        let (updater_handle, caught_up) = updater_build(
            tree.clone(),
            self.rpc_addr.clone(),
            self.kafka_s3_config.clone(),
            state_diff_key,
            self.update_interval,
            self.diff_depth_limit,
            self.init_task_queue_size,
            self.catchup_safe_depth,
            self.bundle_read.bundle_range_size_mib,
            std::time::Duration::from_secs(self.catchup_max_lag_secs),
        )
        .await?;
        let detach_tree = tree.clone();
        let detach_observer: Box<dyn FnOnce() + Send> = Box::new(move || {
            detach_tree.clear_commit_observer();
        });
        (rpc_handle, updater_handle, caught_up, warmup_job, detach_observer)
            }};
        }
        let (rpc_handle, updater_handle, mut caught_up, warmup_job, detach_observer) =
            if self.use_evm2_engine || leafage_evm_rpc::evm2::runs_on_evm2(&chain_cfg) {
                serve!(
                    Evm2State,
                    leafage_evm_rpc::evm2::ApiBuilder<_>,
                    chain_cfg.clone().try_into()?
                )
            } else {
                serve!(RevmState, ApiBuilder<_>, chain_cfg.clone())
            };

        // Register to etcd only once the updater has caught up with the chain
        // head AND local working-set hydration has finished, so a backfilling or
        // cold replica is neither counted by the consistency checker nor routed
        // live traffic by the gateway. The readiness probe is left alone on
        // purpose: the rpc StatefulSets create pods in order, so gating readiness
        // on catch-up would serialize scale-ups.
        let (registry_handle, mut registry_stop) = tokio::sync::watch::channel(());
        let chain_id = chain_cfg.chain_id();
        let version = self.kafka_s3_config.clone().unwrap_or_default().version;
        let node_type = self.node_type.resolve(self.archive);
        let has_etcd = etcd_config.is_some();
        let registry_task = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = registry_stop.changed() => {
                    info!(target:"register", "stopped before catching up, skip warmup and etcd registration");
                    return;
                }
                res = caught_up.wait_for(|caught_up| *caught_up) => {
                    if res.is_err() {
                        info!(target:"register", "updater stopped before catching up, skip warmup and etcd registration");
                        return;
                    }
                }
            }

            let warmup_note = if let Some(warmup_job) = warmup_job {
                const WARMUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);
                let warmup_cancel = Arc::new(AtomicBool::new(false));
                let mut warmup_fut = warmup_job(warmup_cancel.clone());
                tokio::select! {
                    biased;
                    _ = registry_stop.changed() => {
                        warmup_cancel.store(true, std::sync::atomic::Ordering::Release);
                        let _ = time::timeout(std::time::Duration::from_secs(2), &mut warmup_fut).await;
                        info!(target:"register", "stopped during startup warmup, skip etcd registration");
                        return;
                    }
                    res = time::timeout(WARMUP_DEADLINE, &mut warmup_fut) => {
                        match res {
                            Ok(WarmupOutcome::Cancelled) => {
                                info!(target:"register", "startup warmup cancelled, skip etcd registration");
                                return;
                            }
                            Ok(WarmupOutcome::Degraded { ref reason, ref stats }) => {
                                tracing::warn!(
                                    target:"register",
                                    elapsed_ms = stats.elapsed_ms,
                                    "startup warmup degraded ({reason}), proceeding with degraded registration"
                                );
                                "warmup degraded"
                            }
                            Ok(WarmupOutcome::Completed(ref stats)) => {
                                info!(
                                    target:"register",
                                    mode = stats.mode,
                                    elapsed_ms = stats.elapsed_ms,
                                    "startup warmup completed, proceeding to etcd registration"
                                );
                                "warmed up"
                            }
                            Err(_) => {
                                warmup_cancel.store(true, std::sync::atomic::Ordering::Release);
                                tokio::spawn(async move {
                                    let _ = warmup_fut.await;
                                });
                                tracing::warn!(
                                    target:"register",
                                    deadline_secs = WARMUP_DEADLINE.as_secs(),
                                    "startup warmup reached deadline, cancelling remaining batches and proceeding to etcd registration"
                                );
                                "warmup timed out"
                            }
                        }
                    }
                }
            } else {
                info!(target:"register", "startup warmup disabled via --disable-warmup");
                "warmup disabled"
            };

            if registry_stop.has_changed().unwrap_or(true) {
                info!(target:"register", "stopped before etcd registration, skip etcd registration");
                return;
            }

            let unregister = loop {
                match register_build(
                    chain_id,
                    version.clone(),
                    etcd_config.clone(),
                    node_type,
                )
                .await
                {
                    Ok(handle) => break handle,
                    Err(e) => {
                        error!(target:"register", "etcd registration failed, retrying in 5s: {e}");
                    }
                }
                tokio::select! {
                    biased;
                    _ = registry_stop.changed() => {
                        info!(target:"register", "stopped while retrying etcd registration");
                        return;
                    }
                    _ = time::sleep(std::time::Duration::from_secs(5)) => {}
                }
            };
            if has_etcd {
                info!(target:"updater", "leafage server caught up ({warmup_note}) and registered to etcd");
            } else {
                info!(target:"updater", "leafage server caught up ({warmup_note}; etcd registration disabled)");
            }
            let _ = registry_stop.changed().await;
            let _ = unregister.send(());
        });

        ready.store(true, std::sync::atomic::Ordering::SeqCst);
        info!(target:"updater", "leafage server started");

        Ok((
            updater_handle,
            rpc_handle,
            registry_handle,
            registry_task,
            detach_observer,
            hotspot_collector,
            shutdown_db,
        ))
    }

    pub async fn run(&mut self) -> Result<()> {
        if self.rpc_block_zero.is_some() && self.genesis_number == 0 {
            bail!("--rpc-block-zero requires --genesis-number greater than 0");
        }

        // Fix the versioned-key encoding mode before any archive DB access.
        leafage_evm_storage::set_inverted_block_encoding(self.inverted_block_encoding);
        let (
            updater_handle,
            rpc_handle,
            resgitry_handle,
            registry_task,
            detach_observer,
            hotspot_collector,
            shutdown_db,
        ) = self.start(self.build_chain_cfg_env()?).await?;
        run_until_ctrl_c(async move {
            info!("stopping leafage server...");
            let _ = updater_handle.send(());
            let _ = resgitry_handle.send(());
            if time::timeout(std::time::Duration::from_secs(5), registry_task)
                .await
                .is_err()
            {
                tracing::warn!(target: "register", "timed out waiting for registry task shutdown");
            }
            // The registration has no lease: the key is deleted. Keep serving
            // while that happens and the callers that still know this node
            // finish.
            info!(
                "unregistering from etcd, stopping the rpc server in {} seconds...",
                self.stop_wait_timeout
            );
            time::sleep(std::time::Duration::from_secs(
                self.stop_wait_timeout as u64,
            ))
            .await;
            let _ = rpc_handle.stop();
            let _ = time::timeout(std::time::Duration::from_secs(2), rpc_handle.stopped()).await;
            detach_observer();
            if let Some(hotspot_collector) = hotspot_collector {
                if let Err(err) = hotspot_collector.shutdown().await {
                    error!(target: "hotspot_collector", "hotspot collector shutdown error: {err:#}");
                }
            }
            shutdown_db.on_shutdown();
            Ok(())
        })
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod chain_config_tests {
    use super::*;

    fn command(args: &[&str]) -> Command {
        Command::try_parse_from(
            ["standalone", "--db-path=/unused", "--evm-type=op"]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .unwrap()
    }

    #[test]
    fn warmup_cli_flags_default_enabled_support_disable_and_reject_legacy_flags() {
        let default_cmd = command(&[]);
        assert!(!default_cmd.disable_warmup);
        assert!(default_cmd.hotspot_profile_path.is_empty());

        let disabled_cmd = command(&[
            "--disable-warmup",
            "--hotspot-profile-path=/tmp/custom_hotspots.json",
        ]);
        assert!(disabled_cmd.disable_warmup);
        assert_eq!(
            disabled_cmd.hotspot_profile_path,
            "/tmp/custom_hotspots.json"
        );

        assert!(Command::try_parse_from([
            "standalone",
            "--db-path=/unused",
            "--evm-type=op",
            "--warmup-tokens=50000",
        ])
        .is_err());
        assert!(Command::try_parse_from([
            "standalone",
            "--db-path=/unused",
            "--evm-type=op",
            "--warmup-blocks=16",
        ])
        .is_err());
        assert!(Command::try_parse_from([
            "standalone",
            "--db-path=/unused",
            "--evm-type=op",
            "--token-collector-path=/tmp/tokens.json",
        ])
        .is_err());
    }

    fn config(args: &[&str]) -> CfgEnv<OpSpecId> {
        let MultiChainCfgEnv::Op(cfg) = command(args).build_chain_cfg_env().unwrap() else {
            panic!("expected OP configuration")
        };
        cfg
    }

    #[test]
    fn apertum_selects_chain_scheduled_evm_rules() {
        let parse = |args: &[&str]| {
            Command::try_parse_from(
                ["standalone", "--db-path=/unused", "--evm-type=apertum"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap()
            .build_chain_cfg_env()
        };
        let MultiChainCfgEnv::Mainnet(cfg) = parse(&["--chain-cfg=2786"]).unwrap() else {
            panic!("expected mainnet-compatible EVM configuration");
        };
        assert_eq!(cfg.chain_id, 2786);
        assert_eq!(cfg.spec, MainnetSpecId::CANCUN);
        assert!(parse(&["--chain-cfg=1"]).is_err());
        assert!(parse(&["--chain-cfg=2786", "--spec-id=17"]).is_err());
    }

    #[test]
    fn evm2_is_off_unless_requested() {
        let parse = |args: &[&str]| {
            Command::try_parse_from(
                ["standalone", "--db-path=/unused", "--chain-cfg=1"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap()
        };
        assert!(!parse(&[]).use_evm2_engine);
        assert!(parse(&["--use-evm2-engine"]).use_evm2_engine);
        let cfg = parse(&[]).build_chain_cfg_env().unwrap();
        assert!(!leafage_evm_rpc::evm2::runs_on_evm2(&cfg));
    }

    #[test]
    fn celo_selects_mainnet_l2_without_fixed_fork_overrides() {
        let parse = |args: &[&str]| {
            Command::try_parse_from(
                ["standalone", "--db-path=/unused", "--evm-type=celo"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap()
            .build_chain_cfg_env()
        };
        let MultiChainCfgEnv::Celo(CeloCfgEnv::L2(cfg)) = parse(&["--chain-cfg=42220"]).unwrap()
        else {
            panic!("expected Celo configuration");
        };
        assert_eq!(cfg.limit_contract_code_size, Some(MAX_CODE_SIZE));
        assert!(parse(&[]).is_err());
        assert!(parse(&["--chain-cfg=42220", "--spec-id=18"]).is_err());
        assert!(parse(&["--chain-cfg=42220", "--evm-custom-config={}"]).is_ok());
    }

    #[test]
    fn op_uses_custom_config_and_rejects_global_spec_id() {
        assert_eq!(config(&[]).spec, OpSpecId::KARST);
        let rise = config(&[
            "--evm-custom-config",
            r#"{"op_spec_id":"Jovian","limit_contract_code_size":262144}"#,
        ]);
        assert_eq!(rise.spec, OpSpecId::JOVIAN);
        assert_eq!(rise.limit_contract_code_size, Some(262144));
        assert!(command(&["--evm-custom-config", r#"{"op_spec_id":108}"#])
            .build_chain_cfg_env()
            .is_err());
        // The global selector must not silently override or be ignored by OP config.
        for id in ["18", "108"] {
            for json in ["{}", r#"{"op_spec_id":"Jovian"}"#] {
                let err = command(&["--spec-id", id, "--evm-custom-config", json])
                    .build_chain_cfg_env()
                    .err()
                    .unwrap();
                assert!(err.to_string().contains("use op_spec_id"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_command(args: &[&str]) -> Command {
        let mut argv = vec![
            "standalone-test",
            "--db-path",
            "/dev/null/leafage-arc-must-not-open",
        ];
        argv.extend_from_slice(args);
        Command::try_parse_from(argv).expect("command should parse")
    }

    #[tokio::test]
    async fn rpc_block_zero_requires_nonzero_genesis_and_zero_height() {
        let mut block = serde_json::to_value(DebankBlock {
            timestamp: 1_636_333_200,
            ..Default::default()
        })
        .unwrap();
        block["process_start_timestamp"] = 0.into();
        let json = block.to_string();

        let command = parse_command(&["--genesis-number", "1", "--rpc-block-zero", &json]);
        assert_eq!(command.rpc_block_zero.unwrap().timestamp, 1_636_333_200);

        let error = parse_command(&["--rpc-block-zero", &json])
            .run()
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("--genesis-number greater than 0"));

        block["height"] = 1.into();
        assert!(parse_rpc_block_zero(&block.to_string()).is_err());
        assert!(parse_rpc_block_zero("{}").is_err());
    }

    #[test]
    fn arc_alias_and_numeric_chain_id_build_mainnet_config() {
        for chain_cfg_arg in ["arc", "5042"] {
            let command = parse_command(&["--evm-type", "arc", "--chain-cfg", chain_cfg_arg]);
            let chain_cfg = command
                .build_chain_cfg_env()
                .expect("Arc mainnet config should build");
            assert!(leafage_evm_rpc::evm2::runs_on_evm2(&chain_cfg));

            let MultiChainCfgEnv::Arc((cfg, arc_config)) = chain_cfg else {
                panic!("expected Arc chain config");
            };
            assert_eq!(cfg.chain_id, ARC_MAINNET_CHAIN_ID);
            assert_eq!(cfg.spec, MainnetSpecId::OSAKA);
            assert!(cfg.disable_balance_check);
            assert!(cfg.disable_eip3607);
            assert!(cfg.disable_block_gas_limit);
            assert!(cfg.disable_base_fee);
            assert_eq!(arc_config, ArcChainConfig::mainnet());
        }
    }

    #[test]
    fn arc_rejects_non_mainnet_chain_cfg_and_spec_id() {
        for args in [
            &["--evm-type", "arc", "--chain-cfg", "5043"][..],
            &["--evm-type", "arc"][..],
            &["--evm-type", "arc", "--chain-cfg", "arc", "--spec-id", "20"][..],
        ] {
            let error = parse_command(args)
                .build_chain_cfg_env()
                .expect_err("Arc must reject parameters it cannot honor");
            assert!(error.to_string().contains("arc"), "{args:?}: {error}");
        }
    }

    #[tokio::test]
    async fn arc_startup_reaches_runtime_initialization() {
        // Startup sets the archive block encoding.
        let _guard = crate::ARCHIVE_TEST_LOCK.lock().await;
        let mut command = parse_command(&[
            "--evm-type",
            "arc",
            "--chain-cfg",
            "arc",
            "--prometheus-addr",
            "not-a-socket-address",
        ]);
        let error = command
            .run()
            .await
            .expect_err("invalid metrics address should stop startup");
        assert!(error.downcast_ref::<std::net::AddrParseError>().is_some());
    }

    #[test]
    fn zksync_evm_type_builds_zksync_config() {
        let command = parse_command(&["--evm-type", "zksync", "--chain-cfg", "324"]);
        let chain_cfg = command
            .build_chain_cfg_env()
            .expect("ZKsync config should build");

        let MultiChainCfgEnv::Zksync(cfg) = chain_cfg else {
            panic!("expected Zksync chain config");
        };
        assert_eq!(cfg.chain_id, 324);
        assert_eq!(cfg.spec, MainnetSpecId::OSAKA);
        assert!(cfg.disable_balance_check);
        assert!(cfg.disable_eip3607);
        assert!(cfg.disable_block_gas_limit);
        assert!(cfg.disable_base_fee);
    }

    #[test]
    fn hyper_evm_type_builds_hyper_config() {
        let command = parse_command(&["--evm-type", "hyper", "--chain-cfg", "999"]);
        let chain_cfg = command
            .build_chain_cfg_env()
            .expect("HyperEVM config should build");

        let MultiChainCfgEnv::Hyper(cfg) = chain_cfg else {
            panic!("expected Hyper chain config");
        };
        assert_eq!(cfg.chain_id, 999);
        assert_eq!(cfg.spec, MainnetSpecId::OSAKA);
        assert!(cfg.disable_balance_check);
        assert!(cfg.disable_eip3607);
        assert!(cfg.disable_block_gas_limit);
        assert!(cfg.disable_base_fee);
    }

    #[test]
    fn forward_read_precompiles_requires_hyper_evm_type() {
        let command = parse_command(&[
            "--evm-type",
            "mainnet",
            "--chain-cfg",
            "999",
            "--forward-read-precompiles",
        ]);
        let error = command
            .build_chain_cfg_env()
            .expect_err("forwarding read precompiles on mainnet must be rejected");
        assert!(error.to_string().contains("--evm-type=hyper"), "{error}");

        let command = parse_command(&[
            "--evm-type",
            "hyper",
            "--chain-cfg",
            "999",
            "--forward-read-precompiles",
        ]);
        assert!(matches!(
            command.build_chain_cfg_env().unwrap(),
            MultiChainCfgEnv::Hyper(_)
        ));
    }

    #[test]
    fn upstream_url_and_forwarding_options() {
        let command = parse_command(&[
            "--upstream-url",
            "http://127.0.0.1:8545",
            "--forward-simulate",
            "--forward-estimategas",
            "--forward-read-precompiles",
        ]);
        assert_eq!(
            command.upstream_url.as_deref(),
            Some("http://127.0.0.1:8545")
        );
        assert!(command.forward_simulate);
        assert!(command.forward_estimategas);
        assert!(command.forward_read_precompiles);
    }

    #[test]
    fn archive_v4_code_map_min_codes_is_an_option_and_a_variable() {
        const FLAG: &str = "--archive-v4-code-map-min-codes";
        assert_eq!(parse_command(&[]).archive_v4_code_map_min_codes, 0);
        assert_eq!(
            parse_command(&[FLAG, "20000000"]).archive_v4_code_map_min_codes,
            20_000_000
        );
        for invalid in ["20M", "-1", ""] {
            let argv = ["standalone-test", "--db-path", "/dev/null", FLAG, invalid];
            assert!(Command::try_parse_from(argv).is_err(), "{invalid:?}");
        }
        // The name the storage layer reads.
        let command = <Command as clap::CommandFactory>::command();
        let arg = command
            .get_arguments()
            .find(|a| a.get_long() == Some(&FLAG[2..]))
            .unwrap();
        assert_eq!(
            arg.get_env(),
            Some("ARCHIVE_V4_CODE_MAP_MIN_CODES".as_ref())
        );
    }

    #[test]
    fn legacy_spec_id_keeps_revm36_numbering() {
        assert_eq!(legacy_mainnet_spec(1), Some(MainnetSpecId::FRONTIER));
        assert_eq!(legacy_mainnet_spec(7), None);
        assert_eq!(legacy_mainnet_spec(8), Some(MainnetSpecId::PETERSBURG));
        assert_eq!(legacy_mainnet_spec(12), Some(MainnetSpecId::LONDON));
        assert_eq!(legacy_mainnet_spec(14), Some(MainnetSpecId::LONDON));
        assert_eq!(legacy_mainnet_spec(15), Some(MainnetSpecId::MERGE));
        assert_eq!(legacy_mainnet_spec(17), Some(MainnetSpecId::CANCUN));
        assert_eq!(legacy_mainnet_spec(18), Some(MainnetSpecId::PRAGUE));
        assert_eq!(legacy_mainnet_spec(19), Some(MainnetSpecId::OSAKA));
        assert_eq!(legacy_mainnet_spec(20), Some(MainnetSpecId::AMSTERDAM));
        assert_eq!(legacy_mainnet_spec(21), None);
        assert_eq!(
            resolve_mainnet_spec(18, ArbitrumHardfork::Prague, "arbitrum").unwrap(),
            ArbitrumHardfork::from(MainnetSpecId::PRAGUE)
        );
        assert_eq!(
            resolve_mainnet_spec(u8::MAX, MainnetSpecId::OSAKA, "mainnet").unwrap(),
            MainnetSpecId::OSAKA
        );
    }
}

#[cfg(test)]
mod statediff_key_tests {
    use super::*;

    #[test]
    fn standalone_cli_preserves_s3_chain_defaults() {
        for (chain_cfg, s3_chain_id, expected) in [
            ("1", "999", StateDiffKey::BlockHash),
            ("999", "1", StateDiffKey::StateRoot),
            ("999", "42161", StateDiffKey::StateRoot),
        ] {
            let kafka_s3_config = serde_json::json!({
                "topic": "test", "brokers": "localhost:9092", "partition": 0,
                "bucket_name": "source", "outer_bucket_name": "outer",
                "s3_chain_id": s3_chain_id
            })
            .to_string();
            let command = Command::try_parse_from([
                "standalone",
                "--db-path",
                "/tmp/test",
                "--chain-cfg",
                chain_cfg,
                "--kafka-s3-config",
                &kafka_s3_config,
            ])
            .unwrap();
            assert!(command.state_diff_key.is_none());
            assert_eq!(command.resolved_state_diff_key(), expected);
            let config = serde_json::to_value(command.kafka_s3_config.unwrap()).unwrap();
            assert!(config.get("state_diff_key").is_none());
        }
    }

    #[test]
    fn standalone_cli_overrides_s3_chain_defaults() {
        for s3_chain_id in ["1", "42161", "999"] {
            let kafka_s3_config = serde_json::json!({
                "topic": "test", "brokers": "localhost:9092", "partition": 0,
                "bucket_name": "source", "outer_bucket_name": "outer",
                "s3_chain_id": s3_chain_id
            })
            .to_string();
            for (value, expected) in [
                ("state-root", StateDiffKey::StateRoot),
                ("block-hash", StateDiffKey::BlockHash),
            ] {
                let command = Command::try_parse_from([
                    "standalone",
                    "--db-path",
                    "/tmp/test",
                    "--kafka-s3-config",
                    &kafka_s3_config,
                    "--statediff-key",
                    value,
                ])
                .unwrap();
                assert_eq!(command.state_diff_key, Some(expected));
                assert_eq!(command.resolved_state_diff_key(), expected);
            }
        }
    }

    #[test]
    fn standalone_cli_accepts_only_explicit_key_strategies_without_kafka() {
        let base = ["standalone", "--db-path", "/tmp/test"];
        for (value, expected) in [
            ("state-root", StateDiffKey::StateRoot),
            ("block-hash", StateDiffKey::BlockHash),
        ] {
            let command =
                Command::try_parse_from(base.into_iter().chain(["--statediff-key", value]))
                    .unwrap();
            assert!(command.kafka_s3_config.is_none());
            assert_eq!(command.state_diff_key, Some(expected));
            assert_eq!(command.resolved_state_diff_key(), expected);
        }
        for invalid in ["auto", "hash", "block_hash", ""] {
            assert!(
                Command::try_parse_from(base.into_iter().chain(["--statediff-key", invalid]))
                    .is_err()
            );
        }
    }

    /// Deployments still pass `--db-type=rocksdb`; anything else must fail to
    /// parse rather than be silently ignored.
    #[test]
    fn db_type_accepts_only_rocksdb() {
        let base = ["standalone", "--db-path", "/tmp/test"];
        for args in [&["--db-type=rocksdb"][..], &["--db-type", "rocksdb"]] {
            assert!(Command::try_parse_from(base.iter().chain(args)).is_ok());
        }
        for invalid in ["mdbx", ""] {
            assert!(Command::try_parse_from(base.iter().chain(&["--db-type", invalid])).is_err());
        }
    }
}
