use super::api_impl::ApiImpl;
use crate::api::{BlockxApiServer, DebankApiServer, EthApiServer, PreApiServer};
use crate::api_impl::evm2::core::{Api, ApiCore, MultiChainCfgEnv};
use crate::api_impl::historical_overload::{HistoricalOverloadHttpLayer, HistoricalOverloadRpc};
use crate::api_impl::tempo::api::TempoEvmCustomConfig;
use crate::api_impl::token_collector::TokenCollector;
#[cfg(target_os = "linux")]
use crate::api_impl::{InterceptorConfig, InterceptorLayer};
use crate::metrics::{HttpMetricLayer, RpcMetric};
use jsonrpsee::server::{RpcServiceBuilder, ServerBuilder, ServerHandle};
use jsonrpsee::{
    http_client::{HttpClient, HttpClientBuilder},
    RpcModule,
};
use leafage_evm_storage::{BlockIndex, Evm2State, EvmStorageRead};
use leafage_evm_types::{Address, DebankBlock, DebankTransaction};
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
    replay_blocks: Option<Vec<Vec<DebankTransaction>>>,
    warmup_erc20_addresses: Option<(Address, Vec<Address>)>,
    token_collector: Option<TokenCollector>,
    evm_exec_concurrency: usize,
    state_read_concurrency: usize,
    multicall_parallelism: usize,
}

impl<DB> ApiBuilder<DB>
where
    DB: EvmStorageRead<Evm2State> + BlockIndex + Sync + Send + 'static,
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
    DB: EvmStorageRead<Evm2State> + BlockIndex + Clone + Sync + Send + 'static,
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

        // trace_debankBlock replays blocks on the revm entry's executors.
        if self.trace_block_client.is_some() {
            warn!("trace_debankBlock is not served by the evm2 entry");
        }

        match self.cfg.clone() {
            #[cfg(test)]
            MultiChainCfgEnv::Test(env) => {
                run_chain_setup!(env, None::<tests::TestChain>)
            }
            MultiChainCfgEnv::Tempo(env) => {
                // Tempo: set virtual balance placeholder (no native token).
                // Writer returns this for all eth_getBalance calls.
                run_chain_setup!(
                    crate::api_impl::tempo::storage::TempoStorage(self.db, env.chain_id),
                    env,
                    Some(TempoEvmCustomConfig),
                    |_api| {}
                )
            }
            MultiChainCfgEnv::Mainnet(_)
            | MultiChainCfgEnv::Hyper(_)
            | MultiChainCfgEnv::Zksync(_)
            | MultiChainCfgEnv::Arc(_)
            | MultiChainCfgEnv::Arbitrum(_)
            | MultiChainCfgEnv::Op(_)
            | MultiChainCfgEnv::Base(_)
            | MultiChainCfgEnv::Bsc(_)
            | MultiChainCfgEnv::Cosmos(_)
            | MultiChainCfgEnv::Iotex(_)
            | MultiChainCfgEnv::Mantle(_)
            | MultiChainCfgEnv::Monad(_)
            | MultiChainCfgEnv::Moonbeam(_)
            | MultiChainCfgEnv::Polygon(_)
            | MultiChainCfgEnv::Rsk(_)
            | MultiChainCfgEnv::Hemi(_)
            | MultiChainCfgEnv::Citrea(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    format!(
                        "chain {} is not served by the evm2 entry",
                        self.cfg.chain_id()
                    ),
                ));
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
    A::DB: EvmStorageRead<Evm2State> + BlockIndex,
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

// Commented out until `TraceDebank` takes the evm2 entry's `Api`; it takes
// the revm entry's today.
// /// Serve `trace_debankBlock` for `chain` when an upstream for its block
// /// bodies is configured.
// fn merge_trace<C, P>(
//     rpc_module: &mut RpcModule<()>,
//     api: Api<C>,
//     chain: P,
//     block_client: Option<HttpClient>,
//     check_state: bool,
// ) -> std::io::Result<()>
// where
//     C: ApiBase,
//     C::DB: BlockIndex + EvmStorageRead<Evm2State> + Clone + Sync + Send + 'static,
//     P: PipelineChain<C::DB>,
// {
//     let Some(block_client) = block_client else {
//         return Ok(());
//     };
//     rpc_module
//         .merge(TraceDebankApiServer::into_rpc(TraceDebank::new(
//             api,
//             chain,
//             block_client,
//             check_state,
//         )))
//         .map_err(|e| {
//             std::io::Error::new(
//                 std::io::ErrorKind::Other,
//                 format!("Failed to merge rpc module: {}", e),
//             )
//         })
// }

fn register_api<A>(rpc_module: &mut RpcModule<()>, api: Api<A>) -> std::io::Result<()>
where
    A: ApiCore,
    A::DB: BlockIndex + EvmStorageRead<Evm2State>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::evm2::core::test_executor::NoTransactionError;
    use crate::api_impl::evm2::core::{ChainCfg, EvmExecutor, GasFeeHandler, Spec, Tx};
    use alloy::consensus::transaction::Recovered;
    use alloy::consensus::TxLegacy;
    use alloy::primitives::{keccak256, TxKind};
    use evm2::config::ExecutionConfig;
    use evm2::ethereum::TxEnvelope;
    use evm2::precompile::PrecompileProvider;
    use evm2::registry::TxRegistry;
    use evm2::{BaseEvmTypes, Precompiles, SpecId, TxResult, Version};
    use jsonrpsee::core::client::ClientT;
    use jsonrpsee::core::RpcResult;
    use jsonrpsee::rpc_params;
    use leafage_evm_storage::{
        EvmStorageWrite, MultiStorage, RevmState, StateDBProvider, StateDBWrapper, StateTree,
        StateTreeConfig, StateTypes, StorageKind,
    };
    use leafage_evm_types::{
        Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff, BsrbContext, BsrbRead,
        BsrbRequest, Bytes, CallRequest, CfgEnv, MainnetSpecId, NewAccount, NewCode, H256, U256,
    };
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::Arc;

    /// The custom config of the test chain, an Ethereum chain on evm2.
    pub(super) struct TestChain;

    impl<DB: Sync + Send + 'static> EvmExecutor for ApiImpl<DB, SpecId, TestChain> {
        type Types = BaseEvmTypes;
        type TransactionError = NoTransactionError;

        fn evm_config(
            &self,
            _block_env: &evm2::env::BlockEnvExt,
        ) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
            let cfg = &self.evm_cfg.cfg;
            let mut version = Version::new(cfg.spec);
            cfg.apply(&mut version);
            (
                cfg.spec,
                ExecutionConfig::for_spec_and_version(cfg.spec, version),
            )
        }

        fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
            evm2::ethereum::ethereum_tx_registry(spec)
        }

        fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
            Box::new(Precompiles::base(spec))
        }

        /// A legacy transaction, as the revm mainnet entry builds for a
        /// request with no fee fields.
        fn create_txn_env(
            &self,
            block: &BlockInfo,
            request: CallRequest,
            evm: &mut crate::api_impl::evm2::core::Evm<Self>,
        ) -> RpcResult<Recovered<Tx<Self>>> {
            let request = request.inner;
            let caller = request.from.unwrap_or_default();
            let nonce = evm
                .read_account_info(&caller)
                .map_err(|e| crate::error::database_rpc_err(e.to_string()))?
                .map(|account| account.nonce)
                .unwrap_or_default();
            let cap = self
                .evm_cfg
                .cfg
                .tx_gas_limit_cap
                .filter(|&cap| cap != 0)
                .unwrap_or(block.header.gas_limit);
            let tx = TxLegacy {
                chain_id: Some(self.evm_cfg.cfg.chain_id),
                nonce,
                gas_price: request.gas_price.unwrap_or_default(),
                gas_limit: request.gas.map_or(cap, |gas| gas.min(cap)),
                to: request.to.unwrap_or(TxKind::Create),
                value: request.value.unwrap_or_default(),
                input: request.input.into_input().unwrap_or_default(),
            };
            Ok(Recovered::new_unchecked(TxEnvelope::Legacy(tx), caller))
        }
    }

    impl<DB: Sync + Send + 'static> GasFeeHandler for ApiImpl<DB, SpecId, TestChain> {}

    impl<DB: Sync + Send + 'static> ApiCore for ApiImpl<DB, SpecId, TestChain> {}

    fn block_info(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
        let mut info = BlockInfo {
            inner: Block::empty(Default::default()),
            other: Default::default(),
        };
        info.inner.header.hash = hash;
        info.inner.header.inner.number = number;
        info.inner.header.inner.parent_hash = parent_hash;
        info.inner.header.inner.gas_limit = 30_000_000;
        info
    }

    fn account(address: Address, balance: u64, code: Option<&Bytes>) -> NewAccount {
        NewAccount {
            address: keccak256(address.as_slice()),
            balance: U256::from(balance),
            nonce: u64::from(code.is_some()),
            code_hash: code.map(keccak256).unwrap_or(H256::ZERO),
        }
    }

    const ALICE: Address = Address::repeat_byte(0x11);
    const BOB: Address = Address::repeat_byte(0x22);
    const COUNTER: Address = Address::repeat_byte(0x33);
    const REVERTER: Address = Address::repeat_byte(0x44);

    /// A state tree over a new database: genesis holds the test accounts,
    /// and blocks 1 and 2 are applied the way the updater applies them.
    fn tree<T: StateTypes>(label: &str) -> (Arc<StateTree<MultiStorage, T>>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "leafage-evm2-build-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        let db = MultiStorage::open(&path, 64, StorageKind::Rocksdb, false, false, false).unwrap();

        // slot0 += 1; return slot0
        let counter = Bytes::from_static(&[
            0x60, 0x00, 0x54, 0x60, 0x01, 0x01, 0x80, 0x60, 0x00, 0x55, 0x60, 0x00, 0x52, 0x60,
            0x20, 0x60, 0x00, 0xf3,
        ]);
        // revert(0, 0)
        let reverter = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd]);
        let mut genesis = BlockStorageDiff::default();
        for code in [&counter, &reverter] {
            genesis.new_codes.push(NewCode {
                code_hash: keccak256(code),
                code: code.clone(),
            });
        }
        genesis.new_accounts.extend([
            account(ALICE, 10u64.pow(18), None),
            account(COUNTER, 0, Some(&counter)),
            account(REVERTER, 0, Some(&reverter)),
        ]);
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(block_info(0, H256::repeat_byte(0xa0), H256::ZERO), genesis)
        .unwrap();

        let tree: StateTree<MultiStorage, T> =
            StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap();
        let mut parent = H256::repeat_byte(0xa0);
        for number in 1..=2u8 {
            let hash = H256::repeat_byte(0xa0 + number);
            tree.update_block(
                block_info(number.into(), hash, parent),
                BlockStorageDiff::default(),
            )
            .unwrap();
            parent = hash;
        }
        (Arc::new(tree), path)
    }

    /// `value` with the fields that differ between runs made comparable:
    /// measured time is dropped, and with `ids` the random transaction hash
    /// of a simulation and the trace ids derived from it become their order
    /// of first appearance, which keeps parent references checkable.
    fn normalize(value: &mut Value, ids: Option<&mut HashMap<String, usize>>) {
        let mut ids = ids;
        match value {
            Value::Object(map) => {
                map.remove("time_cost");
                for (key, v) in map.iter_mut() {
                    let random = ["tx_id", "id", "parent_trace_id", "transactionHash"];
                    match (ids.as_deref_mut(), v) {
                        (Some(ids), Value::String(s)) if random.contains(&key.as_str()) => {
                            if !s.is_empty() {
                                let n = ids.len();
                                *s = format!("#{}", *ids.entry(s.clone()).or_insert(n));
                            }
                        }
                        (ids, v) => normalize(v, ids),
                    }
                }
            }
            Value::Array(items) => {
                for v in items {
                    normalize(v, ids.as_deref_mut());
                }
            }
            _ => {}
        }
    }

    fn free_addr() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().to_string()
    }

    fn mainnet_cfg() -> CfgEnv<MainnetSpecId> {
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
        cfg.disable_balance_check = true;
        cfg.disable_eip3607 = true;
        cfg.disable_block_gas_limit = true;
        cfg.disable_base_fee = true;
        cfg.chain_id = 1;
        cfg.tx_gas_limit_cap = Some(100_000_000);
        cfg
    }

    /// The same requests to an Ethereum chain served by the evm2 builder and
    /// by the revm builder return the same responses.
    #[tokio::test(flavor = "multi_thread")]
    async fn evm2_builder_serves_like_revm_builder() {
        let (evm2_tree, evm2_path) = tree::<Evm2State>("evm2");
        let (revm_tree, revm_path) = tree::<RevmState>("revm");
        let mut cfg = ChainCfg::from(mainnet_cfg());
        let evm2_cfg = ChainCfg {
            spec: SpecId::OSAKA,
            chain_id: cfg.chain_id,
            tx_gas_limit_cap: cfg.tx_gas_limit_cap.take(),
            enabled_features: cfg.enabled_features,
            disabled_features: cfg.disabled_features,
            max_code_size: None,
            max_initcode_size: None,
            max_blobs_per_tx: None,
        };

        let serve = |addr: &str| {
            (
                addr.to_string(),
                Duration::from_secs(10),
                "build-test".to_string(),
            )
        };
        let (evm2_addr, timeout, version) = serve(&free_addr());
        let evm2 = ApiBuilder::new(evm2_tree, MultiChainCfgEnv::Test(evm2_cfg))
            .build_and_run(&evm2_addr, 100, timeout, false, false, version, 100, 1024)
            .await
            .unwrap();
        let (revm_addr, timeout, version) = serve(&free_addr());
        let revm = crate::api_impl::ApiBuilder::new(
            revm_tree,
            crate::api_impl::MultiChainCfgEnv::Mainnet(mainnet_cfg()),
        )
        .build_and_run(&revm_addr, 100, timeout, false, false, version, 100, 1024)
        .await
        .unwrap();

        let client = |addr: &str| {
            jsonrpsee::http_client::HttpClientBuilder::default()
                .build(format!("http://{addr}"))
                .unwrap()
        };
        let (evm2_client, revm_client) = (client(&evm2_addr), client(&revm_addr));

        let transfer = json!({"from": ALICE, "to": BOB, "value": "0x1"});
        let count = json!({"from": ALICE, "to": COUNTER});
        let revert = json!({"from": ALICE, "to": REVERTER});
        let sentinel = json!({
            "to": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "data": format!("0x70a08231000000000000000000000000{}", alloy::hex::encode(ALICE)),
        });
        let state_reads = Bytes::from(
            BsrbRequest {
                context: BsrbContext::Number(2),
                reads: vec![
                    BsrbRead::Balance { address: ALICE },
                    BsrbRead::Nonce { address: COUNTER },
                    BsrbRead::AddressCode { address: COUNTER },
                    BsrbRead::StorageAt {
                        address: COUNTER,
                        slot: H256::ZERO,
                    },
                ],
            }
            .encode(),
        );
        let requests = [
            ("eth_chainId", rpc_params![]),
            ("eth_blockNumber", rpc_params![]),
            ("getLatestBlock", rpc_params![]),
            ("eth_getBalance", rpc_params![ALICE, "latest"]),
            ("getAddressCode", rpc_params![COUNTER]),
            ("getStorageAt", rpc_params![COUNTER, "0x0"]),
            ("eth_call", rpc_params![count.clone(), "latest"]),
            ("eth_call", rpc_params![revert.clone(), "latest"]),
            (
                "contractMultiCall",
                rpc_params![vec![
                    transfer.clone(),
                    count.clone(),
                    revert.clone(),
                    sentinel,
                    count.clone()
                ]],
            ),
            ("estimateGas", rpc_params![transfer.clone()]),
            ("estimateGas", rpc_params![count.clone()]),
            ("estimateGas", rpc_params![revert.clone()]),
            (
                "simulateTransactions",
                rpc_params![vec![transfer.clone(), count.clone(), count.clone()]],
            ),
            (
                "pre_traceMany",
                rpc_params![vec![count.clone(), revert.clone()], "latest"],
            ),
            ("blockx_stateReadBatch", rpc_params![state_reads]),
        ];
        for (method, params) in requests {
            let random_ids = matches!(method, "simulateTransactions" | "pre_traceMany");
            let send = |client: &jsonrpsee::http_client::HttpClient, params| {
                let client = client.clone();
                async move {
                    client
                        .request::<Value, _>(method, params)
                        .await
                        .map(|mut value| {
                            normalize(&mut value, random_ids.then(HashMap::new).as_mut());
                            value
                        })
                        .map_err(|e| e.to_string())
                }
            };
            let evm2_res = send(&evm2_client, params.clone()).await;
            let revm_res = send(&revm_client, params).await;
            assert_eq!(evm2_res, revm_res, "{method}");
        }

        evm2.stop().unwrap();
        revm.stop().unwrap();
        let _ = std::fs::remove_dir_all(evm2_path);
        let _ = std::fs::remove_dir_all(revm_path);
    }

    /// A chain the evm2 entry does not serve fails to build.
    #[tokio::test(flavor = "multi_thread")]
    async fn unmigrated_chain_is_rejected() {
        let (tree, path) = tree::<Evm2State>("unmigrated");
        let res = ApiBuilder::new(tree, MultiChainCfgEnv::Mainnet(mainnet_cfg().into()))
            .build_and_run(
                &free_addr(),
                100,
                Duration::from_secs(10),
                false,
                false,
                "build-test".to_string(),
                100,
                1024,
            )
            .await;
        assert_eq!(
            res.map(|_| ()).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        let _ = std::fs::remove_dir_all(path);
    }
}
