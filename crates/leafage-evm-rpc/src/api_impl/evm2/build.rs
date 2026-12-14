use super::api_impl::ApiImpl;
use super::mainnet::api::EthereumSchedule;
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
    fixed_mainnet_spec: bool,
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
            fixed_mainnet_spec: false,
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

    /// Keep an explicitly selected spec even on Ethereum networks with a fork schedule.
    pub fn with_fixed_mainnet_spec(mut self, fixed: bool) -> Self {
        self.fixed_mainnet_spec = fixed;
        self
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
            MultiChainCfgEnv::Mainnet(env) => {
                let schedule = EthereumSchedule::for_chain(env.chain_id, self.fixed_mainnet_spec);
                run_chain_setup!(env, schedule)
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
            MultiChainCfgEnv::Hyper(_)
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
    use alloy::primitives::keccak256;
    use jsonrpsee::core::client::ClientT;
    use jsonrpsee::rpc_params;
    use leafage_evm_storage::{
        EvmStorageWrite, MultiStorage, RevmState, StateDBProvider, StateDBWrapper, StateTree,
        StateTreeConfig, StateTypes, StorageKind,
    };
    use leafage_evm_types::{
        AccountStorageDiff, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff,
        BsrbContext, BsrbRead, BsrbRequest, Bytes, CfgEnv, IndexValuePair, MainnetSpecId,
        NewAccount, NewCode, H256, U256,
    };
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn block_info(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
        let mut info = BlockInfo {
            inner: Block::empty(Default::default()),
            other: Default::default(),
        };
        info.inner.header.hash = hash;
        info.inner.header.inner.number = number;
        info.inner.header.inner.parent_hash = parent_hash;
        info.inner.header.inner.gas_limit = 30_000_000;
        info.inner.header.inner.excess_blob_gas = Some(0);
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
    /// An account too poor to pay most fees.
    const CAROL: Address = Address::repeat_byte(0x55);
    const BALANCE_READER: Address = Address::repeat_byte(0x66);
    const BLOBHASH_READER: Address = Address::repeat_byte(0x77);
    const COINBASE_READER: Address = Address::repeat_byte(0x88);
    /// No account, but storage slot 0 holds 5: the rows a non-archive store
    /// keeps for an account that self-destructed before Cancun.
    const STALE: Address = Address::repeat_byte(0x99);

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
        // return balance(caller)
        let balance_reader = Bytes::from_static(&[0x33, 0x31, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
        // return blobhash(0)
        let blobhash_reader = Bytes::from_static(&[0x5f, 0x49, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
        // return balance(coinbase)
        let coinbase_reader = Bytes::from_static(&[0x41, 0x31, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
        let history = alloy::eips::eip2935::HISTORY_STORAGE_CODE.clone();
        let mut genesis = BlockStorageDiff::default();
        for code in [
            &counter,
            &reverter,
            &balance_reader,
            &blobhash_reader,
            &coinbase_reader,
            &history,
        ] {
            genesis.new_codes.push(NewCode {
                code_hash: keccak256(code),
                code: code.clone(),
            });
        }
        genesis.new_accounts.extend([
            account(ALICE, 10u64.pow(18), None),
            account(COUNTER, 0, Some(&counter)),
            account(REVERTER, 0, Some(&reverter)),
            account(CAROL, 1_000, None),
            account(BALANCE_READER, 0, Some(&balance_reader)),
            account(BLOBHASH_READER, 0, Some(&blobhash_reader)),
            account(COINBASE_READER, 0, Some(&coinbase_reader)),
            account(
                delegation(0).recover_authority().unwrap(),
                10u64.pow(18),
                None,
            ),
            account(
                alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS,
                0,
                Some(&history),
            ),
        ]);
        genesis.storage_diffs.push(AccountStorageDiff {
            address: keccak256(STALE.as_slice()),
            diffs: vec![IndexValuePair {
                index: keccak256(H256::ZERO),
                value: U256::from(5),
            }],
        });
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

    /// An authorization delegating its signer to COUNTER. r = s = 1 is a
    /// valid signature, so each chain id has its own signer: the signer of
    /// chain id 0 exists at genesis, the signer of chain id 1 does not.
    fn delegation(chain_id: u64) -> alloy::eips::eip7702::SignedAuthorization {
        alloy::eips::eip7702::SignedAuthorization::new_unchecked(
            alloy::eips::eip7702::Authorization {
                chain_id: U256::from(chain_id),
                address: COUNTER,
                nonce: 0,
            },
            0,
            U256::from(1),
            U256::from(1),
        )
    }

    /// Requests that fail checks revm settings can skip: a wrong chain id,
    /// a gas limit below the EIP-7623 floor, and code starting with 0xEF.
    fn skippable_check_requests() -> [(&'static str, jsonrpsee::core::params::ArrayParams); 3] {
        [
            (
                "eth_call",
                rpc_params![
                    json!({"from": ALICE, "to": COUNTER, "chainId": "0x2"}),
                    "latest"
                ],
            ),
            (
                "eth_call",
                rpc_params![
                    json!({
                        "from": ALICE, "to": BOB, "gas": "0x59d8",
                        "data": format!("0x{}", "ff".repeat(100)),
                    }),
                    "latest"
                ],
            ),
            (
                "eth_call",
                // return 0xef as the runtime code
                rpc_params![
                    json!({"from": ALICE, "data": "0x60ef5f5360015ff3"}),
                    "latest"
                ],
            ),
        ]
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

    type Client = jsonrpsee::http_client::HttpClient;

    /// An evm2 builder and a revm builder serving Ethereum mainnet over the
    /// same state with the same settings.
    ///
    /// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
    struct Pair {
        evm2: (Client, ServerHandle, std::path::PathBuf),
        revm: (Client, ServerHandle, std::path::PathBuf),
    }

    impl Pair {
        async fn serve(label: &str, cfg: CfgEnv<MainnetSpecId>) -> Self {
            let (evm2_tree, evm2_path) = tree::<Evm2State>(&format!("{label}-evm2"));
            let (revm_tree, revm_path) = tree::<RevmState>(&format!("{label}-revm"));
            let revm_cfg = crate::api_impl::MultiChainCfgEnv::Mainnet(cfg);

            let serve = |addr: &str| {
                (
                    addr.to_string(),
                    Duration::from_secs(10),
                    "build-test".to_string(),
                )
            };
            let (evm2_addr, timeout, version) = serve(&free_addr());
            // The revm builder keeps the configured spec on every block.
            let evm2 = ApiBuilder::new(evm2_tree, revm_cfg.clone().try_into().unwrap())
                .with_fixed_mainnet_spec(true)
                .build_and_run(&evm2_addr, 100, timeout, false, false, version, 100, 1024)
                .await
                .unwrap();
            let (revm_addr, timeout, version) = serve(&free_addr());
            let revm = crate::api_impl::ApiBuilder::new(revm_tree, revm_cfg)
                .build_and_run(&revm_addr, 100, timeout, false, false, version, 100, 1024)
                .await
                .unwrap();

            let client = |addr: &str| {
                jsonrpsee::http_client::HttpClientBuilder::default()
                    .build(format!("http://{addr}"))
                    .unwrap()
            };
            Self {
                evm2: (client(&evm2_addr), evm2, evm2_path),
                revm: (client(&revm_addr), revm, revm_path),
            }
        }

        /// Sends `params` to both builders, checks they return the same
        /// response, and returns it. Errors are compared by code only: evm2
        /// keeps its own invalid-transaction texts.
        async fn compare(
            &self,
            method: &str,
            params: jsonrpsee::core::params::ArrayParams,
        ) -> Result<Value, String> {
            let random_ids = matches!(method, "simulateTransactions" | "pre_traceMany");
            let send = |client: &Client, params| {
                let client = client.clone();
                async move {
                    client
                        .request::<Value, _>(method, params)
                        .await
                        .map(|mut value| {
                            normalize(&mut value, random_ids.then(HashMap::new).as_mut());
                            value
                        })
                        .map_err(|e| match e {
                            jsonrpsee::core::ClientError::Call(err) => {
                                format!("code {}", err.code())
                            }
                            e => e.to_string(),
                        })
                }
            };
            let evm2_res = send(&self.evm2.0, params.clone()).await;
            let revm_res = send(&self.revm.0, params).await;
            assert_eq!(evm2_res, revm_res, "{method}");
            evm2_res
        }

        /// [`Self::compare`] for a request that must succeed, with every
        /// transaction of a simulation, call of a multicall and transaction of
        /// a trace batch succeeding too.
        async fn expect_ok(
            &self,
            method: &str,
            params: jsonrpsee::core::params::ArrayParams,
        ) -> Value {
            let res = self.compare(method, params).await;
            let value = res.unwrap_or_else(|e| panic!("{method}: {e}"));
            match method {
                "simulateTransactions" | "contractMultiCall" => {
                    assert_eq!(value["stats"]["success"], json!(true), "{method}: {value}");
                    for result in value["results"].as_array().unwrap() {
                        assert_eq!(result["code"], json!(0), "{method}: {value}");
                    }
                }
                "pre_traceMany" => {
                    for result in value.as_array().unwrap() {
                        assert_eq!(result["error"]["code"], json!(0), "{method}: {value}");
                    }
                }
                _ => {}
            }
            value
        }

        fn stop(self) {
            for (_, server, path) in [self.evm2, self.revm] {
                server.stop().unwrap();
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }

    /// The same requests to Ethereum mainnet served by the evm2 builder and
    /// by the revm builder return the same responses, except for the known
    /// differences checked at the end.
    ///
    /// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
    #[tokio::test(flavor = "multi_thread")]
    async fn evm2_builder_serves_like_revm_builder() {
        let pair = Pair::serve("mainnet", mainnet_cfg()).await;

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
        let blob_hash = json!(format!("0x01{}", "ab".repeat(31)));
        let dynamic_fee =
            json!({"maxFeePerGas": "0x64", "maxPriorityFeePerGas": "0x1", "gas": "0xc350"});
        let with = |base: &Value, extra: &Value| {
            let mut v = base.clone();
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            v
        };
        let read_balance = |from: Address| json!({"from": from, "to": BALANCE_READER});
        let blob = json!({
            "blobVersionedHashes": [blob_hash],
            "maxFeePerBlobGas": "0xa",
        });
        let authorization = json!({"authorizationList": [{
            "chainId": "0x1", "address": BOB, "nonce": "0x0",
            "yParity": "0x0", "r": "0x1", "s": "0x1",
        }]});
        let history_read = json!({
            "from": ALICE,
            "to": alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS,
            "data": format!("0x{:064x}", 2),
        });
        let delegate = json!({"authorizationList": [delegation(1)]});
        let call_authority =
            json!({"from": ALICE, "to": delegation(1).recover_authority().unwrap()});
        let existing = delegation(0).recover_authority().unwrap();
        let access_list =
            json!({"accessList": [{"address": COUNTER, "storageKeys": [H256::ZERO]}]});
        let create = json!({"from": ALICE, "data": "0x00"});
        let requests = [
            ("eth_chainId", rpc_params![]),
            ("eth_blockNumber", rpc_params![]),
            ("getLatestBlock", rpc_params![]),
            ("eth_getBalance", rpc_params![ALICE, "latest"]),
            ("getAddressCode", rpc_params![COUNTER]),
            ("getStorageAt", rpc_params![COUNTER, "0x0"]),
            ("eth_call", rpc_params![count.clone(), "latest"]),
            ("estimateGas", rpc_params![transfer.clone()]),
            ("estimateGas", rpc_params![count.clone()]),
            (
                "simulateTransactions",
                rpc_params![vec![transfer.clone(), count.clone(), count.clone()]],
            ),
            ("blockx_stateReadBatch", rpc_params![state_reads]),
            // Each transaction type.
            (
                "eth_call",
                rpc_params![with(&count, &dynamic_fee), "latest"],
            ),
            (
                "eth_call",
                rpc_params![with(&count, &access_list), "latest"],
            ),
            (
                "eth_call",
                rpc_params![
                    with(
                        &with(&json!({"from": ALICE, "to": BLOBHASH_READER}), &blob),
                        &dynamic_fee
                    ),
                    "latest"
                ],
            ),
            (
                "eth_call",
                rpc_params![with(&count, &authorization), "latest"],
            ),
            ("estimateGas", rpc_params![with(&count, &dynamic_fee)]),
            (
                "estimateGas",
                rpc_params![with(&with(&count, &blob), &dynamic_fee)],
            ),
            ("estimateGas", rpc_params![with(&count, &authorization)]),
            (
                "pre_traceMany",
                rpc_params![
                    vec![with(&count, &dynamic_fee), with(&count, &authorization)],
                    "latest"
                ],
            ),
            // The caller's balance after the upfront charge: a max fee above
            // the paid price, a value above the balance, and a fee and value
            // the caller cannot pay.
            (
                "eth_call",
                rpc_params![with(&read_balance(ALICE), &dynamic_fee), "latest"],
            ),
            (
                "eth_call",
                rpc_params![
                    with(&read_balance(CAROL), &json!({"value": "0x1388"})),
                    "latest"
                ],
            ),
            (
                "eth_call",
                rpc_params![
                    with(
                        &read_balance(CAROL),
                        &json!({"value": "0x1f4", "gasPrice": "0xa", "gas": "0xc350"})
                    ),
                    "latest"
                ],
            ),
            // State and block overrides.
            (
                "eth_call",
                rpc_params![
                    with(&read_balance(CAROL), &dynamic_fee),
                    "latest",
                    json!({CAROL.to_string(): {"balance": "0x1000000"}}),
                    json!({"baseFee": "0x2"})
                ],
            ),
            (
                "contractMultiCall",
                rpc_params![
                    vec![with(&read_balance(CAROL), &dynamic_fee), count.clone()],
                    Value::Null,
                    json!({"number": "0x5"}),
                    json!({CAROL.to_string(): {"balance": "0x1000000"}})
                ],
            ),
            // Blob hashes without a blob fee make a non-blob transaction,
            // whose BLOBHASH reads zero.
            (
                "eth_call",
                rpc_params![
                    json!({"from": ALICE, "to": BLOBHASH_READER, "blobVersionedHashes": [blob_hash]}),
                    "latest"
                ],
            ),
            // EIP-2935: a block override runs the parent-hash write first.
            (
                "simulateTransactions",
                rpc_params![
                    vec![history_read.clone()],
                    Value::Null,
                    json!({"number": "0x3"})
                ],
            ),
            // The blob fee on top of the execution fee.
            (
                "eth_call",
                rpc_params![
                    with(&with(&read_balance(ALICE), &blob), &dynamic_fee),
                    "latest"
                ],
            ),
            // The refund of unused gas and the beneficiary's tip, read by the
            // next transactions.
            (
                "simulateTransactions",
                rpc_params![
                    vec![
                        with(&count, &dynamic_fee),
                        read_balance(ALICE),
                        json!({"from": ALICE, "to": COINBASE_READER})
                    ],
                    Value::Null,
                    json!({"baseFee": "0x2"})
                ],
            ),
            // A contract creation.
            ("eth_call", rpc_params![create.clone(), "latest"]),
            ("estimateGas", rpc_params![create.clone()]),
            // The delegation stays for the next transaction.
            (
                "simulateTransactions",
                rpc_params![vec![
                    with(&call_authority, &delegate),
                    call_authority.clone()
                ]],
            ),
            // An existing signer refunds part of the authorization cost.
            (
                "simulateTransactions",
                rpc_params![vec![
                    with(
                        &json!({"from": ALICE, "to": existing}),
                        &json!({
                            "authorizationList": [delegation(0)],
                            "maxFeePerGas": "0x64", "maxPriorityFeePerGas": "0x1",
                            "gas": "0x186a0",
                        })
                    ),
                    read_balance(ALICE)
                ]],
            ),
            // The access list's gas.
            ("estimateGas", rpc_params![with(&count, &access_list)]),
            (
                "simulateTransactions",
                rpc_params![vec![with(&count, &access_list), count.clone()]],
            ),
        ];
        for (method, params) in requests {
            pair.expect_ok(method, params).await;
        }
        // Batches with a reverting item: each item's code, the others succeeding.
        let mixed = [
            (
                "contractMultiCall",
                rpc_params![vec![
                    transfer.clone(),
                    count.clone(),
                    revert.clone(),
                    sentinel,
                    count.clone()
                ]],
                [0, 0, -39000, 0, 0].as_slice(),
            ),
            (
                "pre_traceMany",
                rpc_params![vec![count.clone(), revert.clone()], "latest"],
                [0, 1002].as_slice(),
            ),
        ];
        for (method, params, expected) in mixed {
            let value = pair
                .compare(method, params)
                .await
                .unwrap_or_else(|e| panic!("{method}: {e}"));
            let (items, code) = match method {
                "pre_traceMany" => (&value, "/error/code"),
                _ => (&value["results"], "/code"),
            };
            let codes: Vec<i64> = items
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.pointer(code).and_then(Value::as_i64).unwrap())
                .collect();
            assert_eq!(codes, expected, "{method}: {value}");
        }
        let failures = [
            ("eth_call", rpc_params![revert.clone(), "latest"]),
            ("estimateGas", rpc_params![revert.clone()]),
        ];
        for (method, params) in failures.into_iter().chain(skippable_check_requests()) {
            let res = pair.compare(method, params).await;
            assert!(res.is_err(), "{method}: {res:?}");
        }
        // The delegated signer runs COUNTER's code.
        let res = pair
            .compare(
                "eth_call",
                rpc_params![with(&call_authority, &delegate), "latest"],
            )
            .await;
        assert_eq!(res, Ok(json!(format!("0x{:064x}", 1))));

        // Known differences. With a fee the caller cannot pay, evm2 tops the
        // balance up to the most the transaction can cost (gas limit times
        // the effective gas price, plus blob gas times max blob fee) and then
        // charges the paid price; revm charges what it can and leaves zero.
        // Only the blob fee is charged below its cap.
        let blob_gas = 131_072u64;
        for (request, evm2_balance) in [
            (with(&read_balance(CAROL), &dynamic_fee), 0),
            (
                with(&with(&read_balance(CAROL), &blob), &dynamic_fee),
                blob_gas * 10 - blob_gas,
            ),
        ] {
            for (client, balance) in [(&pair.evm2.0, evm2_balance), (&pair.revm.0, 0)] {
                let res = client
                    .request::<Value, _>("eth_call", rpc_params![request.clone(), "latest"])
                    .await;
                assert_eq!(res.unwrap(), json!(format!("0x{balance:064x}")));
            }
        }
        // Dynamic fees are priced like reth's eth_call: without a priority fee
        // evm2 pays the base fee (zero here), revm the max fee.
        let max_fee_only = with(
            &read_balance(ALICE),
            &json!({"maxFeePerGas": "0x64", "gas": "0xc350"}),
        );
        for (client, balance) in [
            (&pair.evm2.0, 10u64.pow(18)),
            (&pair.revm.0, 10u64.pow(18) - 50_000 * 100),
        ] {
            let res = client
                .request::<Value, _>("eth_call", rpc_params![max_fee_only.clone(), "latest"])
                .await;
            assert_eq!(res.unwrap(), json!(format!("0x{balance:064x}")));
        }
        // A max fee below the base fee is rejected by evm2; revm runs it.
        let below_base_fee = rpc_params![
            with(&count, &json!({"maxFeePerGas": "0x1"})),
            "latest",
            Value::Null,
            json!({"baseFee": "0x2"})
        ];
        let err = pair
            .evm2
            .0
            .request::<Value, _>("eth_call", below_base_fee.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("base fee"), "{err}");
        pair.revm
            .0
            .request::<Value, _>("eth_call", below_base_fee)
            .await
            .unwrap();
        // A blob or set-code request with no recipient is rejected; revm runs
        // it as a contract creation.
        for (extra, expected) in [
            (
                with(&blob, &dynamic_fee),
                "blob transaction is a create transaction",
            ),
            (
                authorization.clone(),
                "EIP-7702 authorization list has invalid fields",
            ),
        ] {
            let mut request = with(&create, &extra);
            // Leave room for the creation's intrinsic gas.
            request.as_object_mut().unwrap().remove("gas");
            let err = pair
                .evm2
                .0
                .request::<Value, _>("eth_call", rpc_params![request.clone(), "latest"])
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{err}");
            pair.revm
                .0
                .request::<Value, _>("eth_call", rpc_params![request, "latest"])
                .await
                .unwrap();
        }
        pair.stop();
    }

    /// With fee charging off both builders skip the balance check, leave the
    /// caller's balance as it is, and pay no refund or tip.
    ///
    /// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
    #[tokio::test(flavor = "multi_thread")]
    async fn evm2_builder_without_fee_charge_serves_like_revm_builder() {
        let mut cfg = mainnet_cfg();
        cfg.disable_balance_check = false;
        cfg.disable_fee_charge = true;
        let pair = Pair::serve("no-fee", cfg).await;

        let read_balance = |from: Address| {
            json!({
                "from": from, "to": BALANCE_READER,
                "maxFeePerGas": "0x64", "maxPriorityFeePerGas": "0x1", "gas": "0xc350",
            })
        };
        let res = pair
            .compare("eth_call", rpc_params![read_balance(ALICE), "latest"])
            .await;
        assert_eq!(res, Ok(json!(format!("0x{:064x}", 10u64.pow(18)))));
        for (method, params) in [
            // A fee the caller cannot pay.
            ("eth_call", rpc_params![read_balance(CAROL), "latest"]),
            (
                "simulateTransactions",
                rpc_params![
                    vec![
                        read_balance(ALICE),
                        read_balance(ALICE),
                        json!({"from": ALICE, "to": COINBASE_READER})
                    ],
                    Value::Null,
                    json!({"baseFee": "0x2"})
                ],
            ),
        ] {
            pair.expect_ok(method, params).await;
        }
        pair.stop();
    }

    /// With the chain id, EIP-7623 and EIP-3541 checks off both builders
    /// serve the requests these checks reject.
    ///
    /// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
    #[tokio::test(flavor = "multi_thread")]
    async fn evm2_builder_without_skippable_checks_serves_like_revm_builder() {
        let mut cfg = mainnet_cfg();
        cfg.tx_chain_id_check = false;
        cfg.disable_eip7623 = true;
        cfg.disable_eip3541 = true;
        let pair = Pair::serve("no-checks", cfg).await;
        for (method, params) in skippable_check_requests() {
            pair.expect_ok(method, params).await;
        }
        pair.stop();
    }

    /// Calls are run like reth's eth_call where Leafage used to differ: a
    /// zero gas price sees a zero base fee, a request without a gas limit
    /// may use only the gas its caller can pay, a caller that cannot pay the
    /// gas limit pays only the gas used, the native token sentinel reads the
    /// request's state overrides, and code put on an account the store does
    /// not have reads its storage as zero.
    #[tokio::test(flavor = "multi_thread")]
    async fn evm2_builder_runs_calls_like_reth() {
        let pair = Pair::serve("reth-calls", mainnet_cfg()).await;
        let evm2 = &pair.evm2.0;
        let revm = &pair.revm.0;
        let word = |value: U256| json!(format!("0x{value:064x}"));

        // return basefee
        let basefee_reader = Address::repeat_byte(0xb0);
        let overrides = json!({basefee_reader.to_string(): {"code": "0x485f5260205ff3"}});
        let read_basefee = |fees: Value| {
            let mut request = json!({"from": ALICE, "to": basefee_reader});
            request
                .as_object_mut()
                .unwrap()
                .extend(fees.as_object().unwrap().clone());
            rpc_params![
                request,
                "latest",
                overrides.clone(),
                json!({"baseFee": "0x7"})
            ]
        };
        for (client, fees, basefee) in [
            (evm2, json!({}), 0),
            (
                evm2,
                json!({"maxFeePerGas": "0x0", "maxPriorityFeePerGas": "0x0"}),
                0,
            ),
            (evm2, json!({"gasPrice": "0x7"}), 7),
            (revm, json!({}), 7),
        ] {
            let res = client
                .request::<Value, _>("eth_call", read_basefee(fees))
                .await
                .unwrap();
            assert_eq!(res, word(U256::from(basefee)));
        }

        // CAROL's 1,000 wei pays 1,000 gas at a price of 1, too little for a call.
        let count = json!({"from": CAROL, "to": COUNTER, "gasPrice": "0x1"});
        let err = evm2
            .request::<Value, _>("eth_call", rpc_params![count.clone(), "latest"])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Invalid gas limit"), "{err}");
        revm.request::<Value, _>("eth_call", rpc_params![count.clone(), "latest"])
            .await
            .unwrap();
        let mut with_gas = count.clone();
        with_gas["gas"] = json!("0xc350");
        evm2.request::<Value, _>("eth_call", rpc_params![with_gas, "latest"])
            .await
            .unwrap();

        // ALICE's 1 ETH cannot pay 200,000 gas at 10^13 wei but pays the gas used.
        let price = 10u64.pow(13);
        let res = evm2
            .request::<Value, _>(
                "simulateTransactions",
                rpc_params![vec![
                    json!({
                        "from": ALICE, "to": COUNTER,
                        "gasPrice": format!("{price:#x}"), "gas": "0x30d40",
                    }),
                    json!({"from": ALICE, "to": BALANCE_READER}),
                ]],
            )
            .await
            .unwrap();
        let gas_used = res["results"][0]["gas_used"].as_u64().unwrap();
        assert_eq!(
            res["results"][1]["traces"][0]["output"],
            json!(format!(
                "0x{:064x}",
                U256::from(10u64.pow(18) - gas_used * price)
            )),
            "{res}"
        );

        // A multicall discards each call's state, the lent fee included.
        let res = evm2
            .request::<Value, _>(
                "contractMultiCall",
                rpc_params![vec![
                    json!({
                        "from": ALICE, "to": COUNTER,
                        "gasPrice": format!("{price:#x}"), "gas": "0x30d40",
                    }),
                    json!({"from": ALICE, "to": BALANCE_READER}),
                ]],
            )
            .await
            .unwrap();
        assert_eq!(
            res["results"][1]["result"],
            word(U256::from(10u64.pow(18))),
            "{res}"
        );

        // The sentinel reads the overridden balance, as the contracts do.
        let sentinel = json!({
            "to": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "data": format!("0x70a08231000000000000000000000000{}", alloy::hex::encode(ALICE)),
        });
        let multicall = rpc_params![
            vec![sentinel, json!({"from": ALICE, "to": BALANCE_READER})],
            Value::Null,
            Value::Null,
            json!({ALICE.to_string(): {"balance": "0x5"}})
        ];
        let res = evm2
            .request::<Value, _>("contractMultiCall", multicall.clone())
            .await
            .unwrap();
        for result in res["results"].as_array().unwrap() {
            assert_eq!(result["result"], word(U256::from(5)), "{res}");
        }
        let res = revm
            .request::<Value, _>("contractMultiCall", multicall)
            .await
            .unwrap();
        assert_eq!(res["results"][0]["result"], word(U256::from(10u64.pow(18))));

        // return sload(0)
        let read_slot = rpc_params![
            json!({"from": ALICE, "to": STALE}),
            "latest",
            json!({STALE.to_string(): {"code": "0x5f545f5260205ff3"}})
        ];
        for (client, value) in [(evm2, 0), (revm, 5)] {
            let res = client
                .request::<Value, _>("eth_call", read_slot.clone())
                .await
                .unwrap();
            assert_eq!(res, word(U256::from(value)));
        }
        pair.stop();
    }

    /// Without an explicit spec, Ethereum mainnet calls run under the fork of
    /// their block: the test blocks are at timestamp 0, before PUSH0.
    #[tokio::test(flavor = "multi_thread")]
    async fn evm2_mainnet_follows_the_fork_schedule() {
        let (tree, path) = tree::<Evm2State>("fork-schedule");
        let addr = free_addr();
        let server = ApiBuilder::new(
            tree,
            crate::api_impl::MultiChainCfgEnv::Mainnet(mainnet_cfg())
                .try_into()
                .unwrap(),
        )
        .build_and_run(
            &addr,
            100,
            Duration::from_secs(10),
            false,
            false,
            "build-test".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();
        let client = jsonrpsee::http_client::HttpClientBuilder::default()
            .build(format!("http://{addr}"))
            .unwrap();
        // push0 push0 return
        let push0 = Address::repeat_byte(0xb1);
        let call = |blocks: Value| {
            rpc_params![
                json!({"from": ALICE, "to": push0}),
                "latest",
                json!({push0.to_string(): {"code": "0x5f5ff3"}}),
                blocks
            ]
        };
        let err = client
            .request::<Value, _>("eth_call", call(Value::Null))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Halted"), "{err}");
        let osaka = alloy_hardforks::ethereum::mainnet::MAINNET_OSAKA_TIMESTAMP;
        let res = client
            .request::<Value, _>("eth_call", call(json!({"time": format!("{osaka:#x}")})))
            .await
            .unwrap();
        assert_eq!(res, json!("0x"));
        server.stop().unwrap();
        let _ = std::fs::remove_dir_all(path);
    }

    /// A chain the evm2 entry does not serve fails to build.
    #[tokio::test(flavor = "multi_thread")]
    async fn unmigrated_chain_is_rejected() {
        let (tree, path) = tree::<Evm2State>("unmigrated");
        let res = ApiBuilder::new(tree, MultiChainCfgEnv::Hyper(mainnet_cfg().into()))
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
