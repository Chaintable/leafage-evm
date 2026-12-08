use super::api_impl::NoneEvmCustomConfig;
use super::arc::archive_replay::ArcPipeline;
use super::bsc::trace::BscPipeline;
use super::mainnet::trace::{
    ApertumArchiveTrace, ApertumTraceS3Config, ApertumTraceTransaction, EthPipeline,
};
use super::mainnet::APERTUM_CHAIN_ID;
use super::tempo::api::TempoEvmCustomConfig;
use super::token_collector::TokenCollector;
use super::ApiImpl;
#[cfg(target_os = "linux")]
use super::{InterceptorConfig, InterceptorLayer};
use crate::api::{
    BlockxApiServer, DebankApiServer, EthApiServer, PreApiServer, TraceTransactionApiServer,
};
use crate::api_impl::core::{
    Api, ApiBase, ApiCore, EvmExecutor, GetHaltReason, GetTransactionError, MultiChainCfgEnv,
    ToJsonRpcError,
};
use crate::api_impl::historical_overload::{HistoricalOverloadHttpLayer, HistoricalOverloadRpc};
use crate::api_impl::hyper::HyperEvmConfig;
use crate::metrics::{HttpMetricLayer, RpcMetric};
use crate::pipeline::chain::PipelineChain;
use crate::pipeline::rpc::{TraceDebank, TraceDebankApiServer};
use jsonrpsee::server::{RpcServiceBuilder, ServerBuilder, ServerHandle};
use jsonrpsee::{
    http_client::{HttpClient, HttpClientBuilder},
    RpcModule,
};
use leafage_evm_chains::arc::ARC_MAINNET_CHAIN_ID;
use leafage_evm_chains::bsc::mainnet::BSC_MAINNET_CHAIN_ID;
use leafage_evm_chains::eth::mainnet::ETH_MAINNET_CHAIN_ID;
use leafage_evm_storage::{ApeYieldStorage, BlockIndex, EvmStorageRead};
use leafage_evm_types::{Address, DebankBlock, DebankErrorCode, DebankTransaction, PreErrorCode};
use std::time::Duration;
use tracing::{error, warn};

pub struct ApiBuilder<DB> {
    db: DB,
    cfg: MultiChainCfgEnv,
    ovm_address: Option<Address>,
    #[cfg(target_os = "linux")]
    interceptor_cfg: Option<InterceptorConfig>,
    historical_client: Option<HttpClient>,
    historical_height: Option<u64>,
    rpc_block_zero: Option<DebankBlock>,
    upstream_client: Option<HttpClient>,
    /// URL the upstream client was built for, kept so the HyperCore read-precompile
    /// forwarder can be built when the server starts.
    upstream_url: Option<String>,
    forward_simulate: bool,
    forward_estimategas: bool,
    forward_read_precompiles: bool,
    trace_block_client: Option<HttpClient>,
    trace_block_check_state: bool,
    trace_transaction_rpc: Option<HttpClient>,
    trace_transaction_s3: Option<ApertumTraceS3Config>,
    replay_blocks: Option<Vec<Vec<DebankTransaction>>>,
    warmup_erc20_addresses: Option<(Address, Vec<Address>)>,
    token_collector: Option<TokenCollector>,
    evm_exec_concurrency: usize,
    state_read_concurrency: usize,
    multicall_parallelism: usize,
}

impl<DB> ApiBuilder<DB>
where
    DB: EvmStorageRead + BlockIndex + Sync + Send + 'static,
{
    pub fn new(db: DB, cfg: MultiChainCfgEnv) -> Self {
        Self {
            db,
            cfg,
            ovm_address: None,
            #[cfg(target_os = "linux")]
            interceptor_cfg: None,
            historical_client: None,
            historical_height: None,
            rpc_block_zero: None,
            upstream_client: None,
            upstream_url: None,
            forward_simulate: false,
            forward_estimategas: false,
            forward_read_precompiles: false,
            trace_block_client: None,
            trace_block_check_state: true,
            trace_transaction_rpc: None,
            trace_transaction_s3: None,
            replay_blocks: None,
            warmup_erc20_addresses: None,
            token_collector: None,
            evm_exec_concurrency: 0,
            state_read_concurrency: 0,
            multicall_parallelism: 0,
        }
    }

    pub fn with_ovm_address(mut self, ovm_address: Option<Address>) -> Self {
        self.ovm_address = ovm_address;
        self
    }

    #[cfg(target_os = "linux")]
    pub fn with_interceptor_cfg(mut self, interceptor_cfg: Option<InterceptorConfig>) -> Self {
        self.interceptor_cfg = interceptor_cfg;
        self
    }

    pub fn with_rpc_block_zero(mut self, rpc_block_zero: Option<DebankBlock>) -> Self {
        self.rpc_block_zero = rpc_block_zero;
        self
    }

    pub fn with_historical_config(
        mut self,
        historical_rpc: Option<String>,
        historical_height: Option<u64>,
    ) -> Self {
        if let Some(url) = historical_rpc {
            if let Ok(http_client) = HttpClientBuilder::default()
                .request_timeout(Duration::from_secs(30))
                .max_response_size(u32::MAX)
                .build(&url)
            {
                self.historical_client = Some(http_client);
            }
        }
        self.historical_height = historical_height;
        self
    }

    pub fn with_upstream_config(
        mut self,
        upstream_url: Option<String>,
        forward_simulate: bool,
        forward_estimategas: bool,
        forward_read_precompiles: bool,
    ) -> Self {
        if let Some(url) = upstream_url {
            if let Ok(http_client) = HttpClientBuilder::default()
                .request_timeout(Duration::from_secs(30))
                .max_response_size(u32::MAX)
                .build(&url)
            {
                self.upstream_client = Some(http_client);
            }
            self.upstream_url = Some(url);
        }
        self.forward_simulate = forward_simulate;
        self.forward_estimategas = forward_estimategas;
        self.forward_read_precompiles = forward_read_precompiles;
        self
    }

    /// Upstream RPC serving full block bodies for `trace_debankBlock`. The
    /// method is only served by BSC and Ethereum mainnet archive nodes
    /// configured with one.
    /// `check_state` also compares every account and slot the replay changed
    /// with the archive state of the block, on top of the gas used and
    /// receipts root checks.
    pub fn with_trace_block_rpc(
        mut self,
        url: Option<String>,
        check_state: bool,
    ) -> std::io::Result<Self> {
        self.trace_block_check_state = check_state;
        if let Some(url) = url {
            let client = HttpClientBuilder::default()
                .request_timeout(Duration::from_secs(30))
                .max_response_size(u32::MAX)
                .build(&url)
                .map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("invalid trace block rpc {url:?}: {e}"),
                    )
                })?;
            self.trace_block_client = Some(client);
        }
        Ok(self)
    }

    /// Configure Apertum's historical trace RPCs. `trace_transaction` locates
    /// a transaction through the node RPC and reads its Pipeline block file
    /// from the outer S3 bucket. Archive `trace_debankBlock` also reads header
    /// and state-diff artifacts from the NodeX bucket.
    pub fn with_trace_transaction_config(
        mut self,
        rpc_url: Option<String>,
        s3_client: Option<aws_sdk_s3::Client>,
        s3_bucket: Option<String>,
        s3_nodex_bucket: Option<String>,
        s3_chain_id: String,
        version: String,
    ) -> std::io::Result<Self> {
        if let Some(url) = rpc_url {
            self.trace_transaction_rpc = Some(
                HttpClientBuilder::default()
                    .request_timeout(Duration::from_secs(30))
                    .max_response_size(u32::MAX)
                    .build(&url)
                    .map_err(|err| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("invalid trace transaction rpc {url:?}: {err}"),
                        )
                    })?,
            );
        }
        if let (Some(client), Some(bucket)) = (s3_client, s3_bucket) {
            self.trace_transaction_s3 = Some(ApertumTraceS3Config {
                client,
                bucket,
                nodex_bucket: s3_nodex_bucket,
                chain_id: s3_chain_id,
                version,
            });
        }
        Ok(self)
    }

    pub fn with_replay_blocks(mut self, blocks: Vec<Vec<DebankTransaction>>) -> Self {
        self.replay_blocks = Some(blocks);
        self
    }

    pub fn with_warmup_erc20_addresses(mut self, owner: Address, addresses: Vec<Address>) -> Self {
        self.warmup_erc20_addresses = Some((owner, addresses));
        self
    }

    pub fn with_token_collector(mut self, collector: TokenCollector) -> Self {
        self.token_collector = Some(collector);
        self
    }

    /// Cap concurrently executing EVM requests (call / multicall /
    /// estimateGas / simulate / trace). `0` keeps them unbounded.
    pub fn with_evm_exec_concurrency(mut self, permits: usize) -> Self {
        self.evm_exec_concurrency = permits;
        self
    }

    /// Cap concurrently executing state reads (getAddressCode /
    /// getStorageAt / nonce / balance and blockx_stateReadBatch).
    /// `0` keeps them unbounded. Deliberately a separate semaphore from
    /// the EVM limiter so disk-bound reads and CPU-bound execution
    /// cannot starve each other.
    pub fn with_state_read_concurrency(mut self, permits: usize) -> Self {
        self.state_read_concurrency = permits;
        self
    }

    /// Execute the calls of one contractMultiCall on this many worker
    /// threads (`0`/`1` keeps the serial loop). Clamped to the EVM exec
    /// concurrency when one is set, because a parallel multicall holds
    /// one exec permit per worker.
    pub fn with_multicall_parallelism(mut self, workers: usize) -> Self {
        self.multicall_parallelism = workers;
        self
    }
}

/// Bind a non-blocking TCP listener with an explicit accept-queue `backlog`.
///
/// jsonrpsee's `build(addr)` binds via tokio's `TcpListener::bind`, which uses a
/// fixed default backlog (~1024). The effective accept queue is
/// `min(backlog, net.core.somaxconn)`; when it's exceeded during a connection
/// burst the kernel drops the completing handshake (`ListenOverflows`) and the
/// client sees `dial …: i/o timeout`. Binding the socket ourselves lets the
/// backlog be raised up to `somaxconn`.
fn bind_listener(addr: &str, backlog: u32) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Socket, Type};

    let sockaddr: std::net::SocketAddr = addr.parse().map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid listen address {addr:?} (expected IP:port): {e}"),
        )
    })?;
    let socket = Socket::new(Domain::for_address(sockaddr), Type::STREAM, None)?;
    // jsonrpsee/tokio require the std listener to be non-blocking.
    socket.set_nonblocking(true)?;
    // Allow a fast rebind on restart instead of failing on a lingering socket.
    socket.set_reuse_address(true)?;
    socket.bind(&sockaddr.into())?;
    // The kernel clamps this to net.core.somaxconn.
    socket.listen(backlog.min(i32::MAX as u32) as i32)?;
    Ok(socket.into())
}

impl<DB> ApiBuilder<DB>
where
    DB: EvmStorageRead + BlockIndex + Clone + Sync + Send + 'static,
{
    pub async fn build_and_run(
        mut self,
        addr: &str,
        max_connects: u32,
        rpc_timeout: Duration,
        is_archive: bool,
        normalize_state_key: bool,
        version: String,
        estimate_gas_buffer: u64,
        listen_backlog: u32,
    ) -> std::io::Result<ServerHandle> {
        let exec_limiter = (self.evm_exec_concurrency > 0).then(|| {
            std::sync::Arc::new(tokio::sync::Semaphore::new(self.evm_exec_concurrency))
        });
        let state_read_limiter = (self.state_read_concurrency > 0).then(|| {
            std::sync::Arc::new(tokio::sync::Semaphore::new(self.state_read_concurrency))
        });
        // A parallel multicall holds one exec permit per worker, so more
        // workers than permits would deadlock on acquire_many.
        let multicall_parallelism = if self.evm_exec_concurrency > 0 {
            self.multicall_parallelism.min(self.evm_exec_concurrency)
        } else {
            self.multicall_parallelism
        };

        let http_middleware = tower::ServiceBuilder::new()
            .layer(HttpMetricLayer)
            .layer(HistoricalOverloadHttpLayer)
            .timeout(rpc_timeout);
        #[cfg(target_os = "linux")]
        let http_middleware = http_middleware.layer(InterceptorLayer::new(
            &self.interceptor_cfg.unwrap_or_default(),
        ));

        let rpc_middleware = RpcServiceBuilder::new()
            .layer_fn(|service| HistoricalOverloadRpc::new(service))
            .layer_fn(|service| RpcMetric { service });
        // Bind the listener ourselves so we can set the accept-queue backlog
        // (jsonrpsee's `build(addr)` uses tokio's default of ~1024). The kernel
        // caps the effective queue at `min(backlog, net.core.somaxconn)`, so a
        // too-small app backlog silently drops completing handshakes under
        // bursts (ListenOverflows) -> the proxy sees `dial ...: i/o timeout`.
        let listener = bind_listener(addr, listen_backlog)?;
        let server = ServerBuilder::default()
            .max_connections(max_connects)
            .http_only()
            .max_response_body_size(u32::MAX)
            .set_http_middleware(http_middleware)
            .set_rpc_middleware(rpc_middleware)
            .build_from_tcp(listener)?;
        let mut rpc_module = RpcModule::new(());
        macro_rules! run_chain_setup {
            ($cfg:expr, $custom_evm_cfg: expr) => {
                run_chain_setup!($cfg, $custom_evm_cfg, |_api| {})
            };
            ($cfg:expr, $custom_evm_cfg: expr, |$api:ident| $extra:block) => {
                run_chain_setup!(self.db, $cfg, $custom_evm_cfg, |$api| $extra)
            };
            ($db:expr, $cfg:expr, $custom_evm_cfg: expr, |$api:ident| $extra:block) => {{
                let mut api_impl = ApiImpl::new(
                    $db,
                    $cfg,
                    $custom_evm_cfg,
                    self.ovm_address.clone(),
                    self.historical_client.clone(),
                    self.historical_height,
                    is_archive,
                    normalize_state_key,
                    version.clone(),
                    estimate_gas_buffer,
                    self.token_collector.clone(),
                    exec_limiter.clone(),
                    state_read_limiter.clone(),
                );
                api_impl.evm_cfg.zksync = self.cfg.is_zksync();
                api_impl.upstream_client = self.upstream_client.clone();
                api_impl.forward_simulate = self.forward_simulate;
                api_impl.forward_estimategas = self.forward_estimategas;
                api_impl.evm_cfg.multicall_parallelism = multicall_parallelism;
                api_impl.rpc_block_zero = self.rpc_block_zero;
                let api = Api::new(api_impl);
                warmup_api(
                    &api,
                    self.replay_blocks.take(),
                    self.warmup_erc20_addresses.take(),
                )
                .await;
                let $api = api.clone();
                $extra
                register_api(&mut rpc_module, api)?;
            }};
        }

        // trace_debankBlock uses the selected chain's mainnet replay.
        let mut trace_block_client = self.trace_block_client.take();
        let traced_chain = match &self.cfg {
            MultiChainCfgEnv::Arc((env, _)) => env.chain_id == ARC_MAINNET_CHAIN_ID,
            MultiChainCfgEnv::Bsc(env) => env.chain_id == BSC_MAINNET_CHAIN_ID,
            MultiChainCfgEnv::Mainnet(env) => env.chain_id == ETH_MAINNET_CHAIN_ID,
            _ => false,
        };
        if trace_block_client.is_some() && !(is_archive && traced_chain) {
            warn!("trace_debankBlock needs a supported mainnet archive database, not serving it");
            trace_block_client = None;
        }

        match self.cfg.clone() {
            MultiChainCfgEnv::Mainnet(env) => {
                if env.chain_id == APERTUM_CHAIN_ID {
                    run_chain_setup!(env, None::<NoneEvmCustomConfig>, |api| {
                        rpc_module
                            .merge(TraceTransactionApiServer::into_rpc(
                                ApertumTraceTransaction::new(
                                    self.trace_transaction_rpc.clone(),
                                    self.trace_transaction_s3.clone(),
                                ),
                            ))
                            .map_err(|e| {
                                std::io::Error::new(
                                    std::io::ErrorKind::Other,
                                    format!("Failed to merge trace_transaction rpc module: {e}"),
                                )
                            })?;
                        if is_archive {
                            if let Some(s3) = self
                                .trace_transaction_s3
                                .clone()
                                .filter(|s3| s3.nodex_bucket.is_some())
                            {
                                rpc_module
                                    .merge(TraceDebankApiServer::into_rpc(
                                        ApertumArchiveTrace::new(api.clone(), s3),
                                    ))
                                    .map_err(|e| {
                                        std::io::Error::new(
                                            std::io::ErrorKind::Other,
                                            format!(
                                                "Failed to merge Apertum archive trace RPC: {e}"
                                            ),
                                        )
                                    })?;
                            }
                        }
                    })
                } else {
                    run_chain_setup!(env, None::<NoneEvmCustomConfig>, |api| {
                        merge_trace(
                            &mut rpc_module,
                            api,
                            EthPipeline,
                            trace_block_client.take(),
                            self.trace_block_check_state,
                        )?;
                    })
                }
            }
            MultiChainCfgEnv::Hyper(env) => {
                let custom_cfg = HyperEvmConfig::from_upstream(
                    self.forward_read_precompiles,
                    self.upstream_url.as_deref(),
                    tokio::runtime::Handle::current(),
                );
                run_chain_setup!(env, Some(custom_cfg))
            }
            MultiChainCfgEnv::Zksync(env) => {
                run_chain_setup!(env, None::<NoneEvmCustomConfig>)
            }
            MultiChainCfgEnv::Arc((env, custom_evm_cfg)) => {
                run_chain_setup!(env, Some(custom_evm_cfg), |api| {
                    merge_trace(
                        &mut rpc_module,
                        api,
                        ArcPipeline,
                        trace_block_client.take(),
                        self.trace_block_check_state,
                    )?;
                })
            }
            MultiChainCfgEnv::Arbitrum((env, custom_evm_cfg)) => {
                if custom_evm_cfg.as_ref().is_some_and(|cfg| cfg.ape_yield) {
                    // ApeChain: resolve balances from the writer's yield slots.
                    run_chain_setup!(
                        ApeYieldStorage(self.db),
                        env,
                        custom_evm_cfg,
                        |_api| {}
                    )
                } else {
                    run_chain_setup!(env, custom_evm_cfg)
                }
            }
            MultiChainCfgEnv::Op(env) => run_chain_setup!(env, None::<NoneEvmCustomConfig>),
            MultiChainCfgEnv::Celo(leafage_evm_chains::celo::CeloCfgEnv::L2(env)) => {
                run_chain_setup!(env, Some(leafage_evm_chains::celo::CeloConfig))
            }
            MultiChainCfgEnv::Celo(leafage_evm_chains::celo::CeloCfgEnv::L1(env)) => {
                let mut api_impl = ApiImpl::new(
                    self.db,
                    env,
                    Some(leafage_evm_chains::celo::l1::CeloL1Config),
                    self.ovm_address,
                    self.historical_client.clone(),
                    self.historical_height,
                    is_archive,
                    normalize_state_key,
                    version.clone(),
                    estimate_gas_buffer,
                    self.token_collector.clone(),
                    exec_limiter.clone(),
                    state_read_limiter.clone(),
                );
                api_impl.evm_cfg.zksync = self.cfg.is_zksync();
                api_impl.upstream_client = self.upstream_client.clone();
                api_impl.forward_simulate = self.forward_simulate;
                api_impl.forward_estimategas = self.forward_estimategas;
                api_impl.evm_cfg.multicall_parallelism = multicall_parallelism;
                api_impl.rpc_block_zero = self.rpc_block_zero;
                let api = Api::new(api_impl);
                warmup_api(
                    &api,
                    self.replay_blocks.take(),
                    self.warmup_erc20_addresses.take(),
                )
                .await;
                register_api(&mut rpc_module, api.clone())?;
                super::celo::l1::rpc::register(&mut rpc_module, api)?;
            }
            MultiChainCfgEnv::Base(env) => {
                run_chain_setup!(env, None::<NoneEvmCustomConfig>)
            }
            MultiChainCfgEnv::Bsc(env) => {
                run_chain_setup!(env, None, |api| {
                    merge_trace(
                        &mut rpc_module,
                        api,
                        BscPipeline,
                        trace_block_client.take(),
                        self.trace_block_check_state,
                    )?;
                })
            }
            MultiChainCfgEnv::Cosmos((env, custom_evm_cfg)) => {
                run_chain_setup!(env, custom_evm_cfg)
            }
            MultiChainCfgEnv::Iotex(env) => run_chain_setup!(env, None::<NoneEvmCustomConfig>),
            MultiChainCfgEnv::Mantle(env) => run_chain_setup!(env, None),
            MultiChainCfgEnv::Monad(env) => {
                run_chain_setup!(env, None::<NoneEvmCustomConfig>)
            }
            MultiChainCfgEnv::Moonbeam(env) => {
                run_chain_setup!(env, None::<NoneEvmCustomConfig>)
            }
            MultiChainCfgEnv::Polygon(env) => {
                run_chain_setup!(env, None::<NoneEvmCustomConfig>)
            }
            MultiChainCfgEnv::Rsk(env) => run_chain_setup!(env, None::<NoneEvmCustomConfig>),
            MultiChainCfgEnv::Hemi(env) => {
                run_chain_setup!(env, None::<NoneEvmCustomConfig>)
            }
            MultiChainCfgEnv::Tempo(env) => {
                // Tempo: set virtual balance placeholder (no native token).
                // Writer returns this for all eth_getBalance calls.
                let mut api_impl = ApiImpl::new(
                    super::tempo::storage::TempoStorage(self.db),
                    env,
                    Some(TempoEvmCustomConfig),
                    self.ovm_address.clone(),
                    self.historical_client.clone(),
                    self.historical_height,
                    is_archive,
                    normalize_state_key,
                    version.clone(),
                    estimate_gas_buffer,
                    self.token_collector.clone(),
                    exec_limiter.clone(),
                    state_read_limiter.clone(),
                );
                api_impl.evm_cfg.zksync = self.cfg.is_zksync();
                api_impl.upstream_client = self.upstream_client.clone();
                api_impl.forward_simulate = self.forward_simulate;
                api_impl.forward_estimategas = self.forward_estimategas;
                api_impl.evm_cfg.multicall_parallelism = multicall_parallelism;
                api_impl.rpc_block_zero = self.rpc_block_zero;
                let api = Api::new(api_impl);
                warmup_api(
                    &api,
                    self.replay_blocks.take(),
                    self.warmup_erc20_addresses.take(),
                )
                .await;
                register_api(&mut rpc_module, api)?;
            }
            MultiChainCfgEnv::Citrea(env) => {
                run_chain_setup!(env, None::<NoneEvmCustomConfig>)
            }
        };

        let handle = server.start(rpc_module);
        Ok(handle)
    }
}

async fn warmup_api<A>(
    api: &Api<A>,
    blocks: Option<Vec<Vec<DebankTransaction>>>,
    erc20_addresses: Option<(Address, Vec<Address>)>,
) where
    A: ApiCore,
    A::DB: EvmStorageRead + BlockIndex,
    A::TransactionError: ToJsonRpcError + GetTransactionError,
    A::EvmHaltReason: std::fmt::Debug + Clone + GetHaltReason,
    DebankErrorCode: From<<A as EvmExecutor>::EvmHaltReason>,
{
    if let Some(blocks) = blocks {
        if let Err(err) = api.replay_blocks(blocks).await {
            error!("Error while replaying blocks: {}", err);
        }
    }
    if let Some((owner, erc20_addresses)) = erc20_addresses {
        if let Err(err) = api.warmup_erc20_address(&owner, &erc20_addresses).await {
            error!("Error while warmup erc20 address: {}", err);
        }
    }
}

/// Serve `trace_debankBlock` for `chain` when an upstream for its block
/// bodies is configured.
fn merge_trace<C, P>(
    rpc_module: &mut RpcModule<()>,
    api: Api<C>,
    chain: P,
    block_client: Option<HttpClient>,
    check_state: bool,
) -> std::io::Result<()>
where
    C: ApiBase,
    C::DB: BlockIndex + EvmStorageRead + Clone + Sync + Send + 'static,
    P: PipelineChain<C::DB>,
{
    let Some(block_client) = block_client else {
        return Ok(());
    };
    rpc_module
        .merge(TraceDebankApiServer::into_rpc(TraceDebank::new(
            api,
            chain,
            block_client,
            check_state,
        )))
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("Failed to merge rpc module: {}", e),
            )
        })
}

fn register_api<A>(rpc_module: &mut RpcModule<()>, api: Api<A>) -> std::io::Result<()>
where
    A: ApiCore,
    <A as ApiBase>::DB: BlockIndex + EvmStorageRead,
    <A as EvmExecutor>::EvmHaltReason: GetHaltReason,
    DebankErrorCode: From<<A as EvmExecutor>::EvmHaltReason>,
    PreErrorCode: From<<A as EvmExecutor>::EvmHaltReason>,
{
    rpc_module
        .merge(DebankApiServer::into_rpc(api.clone()))
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("Failed to merge rpc module: {}", e),
            )
        })?;
    rpc_module
        .merge(PreApiServer::into_rpc(api.clone()))
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("Failed to merge rpc module: {}", e),
            )
        })?;
    rpc_module
        .merge(EthApiServer::into_rpc(api.clone()))
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("Failed to merge rpc module: {}", e),
            )
        })?;
    rpc_module
        .merge(BlockxApiServer::into_rpc(api.clone()))
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("Failed to merge rpc module: {}", e),
            )
        })?;
    Ok(())
}
