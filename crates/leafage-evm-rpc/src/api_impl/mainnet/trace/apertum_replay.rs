//! Subnet-EVM transaction replay, reusing the shared Pipeline inspector and diff recorder.
use super::apertum_precompiles::{
    stateful, ApertumPrecompiles, APERTUM_STATEFUL_PRECOMPILE_ACTIVATION,
};
use super::apertum_warp::{header_results, WarpContext};
use crate::api_impl::mainnet::{
    api::cfg_for_block, evm::create_main_evm_from_state, APERTUM_CHAIN_ID,
};
use crate::pipeline::blocks::FetchedBlock;
use crate::pipeline::build::{
    pipeline_block, pipeline_header, pipeline_transaction, receipt_envelope,
};
use crate::pipeline::chain::{ReplayOptions, ReplayOutput, ReplayTimings};
use crate::pipeline::changes::{check, RecordingDb, StorageSlots};
use crate::pipeline::convert::append_tx_traces;
use crate::pipeline::inspector::PipelineInspector;
use crate::pipeline::types::{addr_hex, BlockFile};
use alloy::consensus::{proofs::calculate_receipt_root, Transaction as _};
use alloy::eips::Typed2718;
use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::rpc::types::BlockTransactions;
use alloy_evm::FromRecoveredTx;
use anyhow::{anyhow, bail, Context as _, Result};
use leafage_evm_types::MainnetSpecId;
use revm::context::{BlockEnv, CfgEnv, TxEnv};
use revm::context_interface::cfg::gas_params::GasId;
use revm::database::CacheDB;
use revm::database::DatabaseCommitExt;
use revm::{DatabaseCommit, DatabaseRef, InspectEvm, SystemCallEvm};
use std::collections::BTreeSet;
use std::fmt::Debug;

pub(crate) struct ApertumBlock<D> {
    pub post_state: D,
    pub parent_state: Option<Box<dyn StorageSlots + Send>>,
    pub parent_state_root: B256,
    pub block: FetchedBlock,
}
pub(crate) struct ApertumReplayer<D: DatabaseRef> {
    db: Option<CacheDB<D>>,
    options: ReplayOptions,
}

fn access_list_entry_gas(
    address: Address,
    storage_keys: &[B256],
    warp_active: bool,
    warp: &mut WarpContext,
) -> Result<u64> {
    if warp_active && stateful(address) == Some(5) {
        warp.predicates
            .push(storage_keys.iter().flat_map(|key| key.0).collect());
        Ok(0)
    } else {
        2_400u64
            .checked_add(
                1_900u64
                    .checked_mul(storage_keys.len() as u64)
                    .context("access list gas overflow")?,
            )
            .context("access list gas overflow")
    }
}

impl<D> ApertumReplayer<D>
where
    D: DatabaseRef + Debug,
    D::Error: Send + Sync + 'static,
{
    pub(crate) fn new(parent_state: D, options: ReplayOptions) -> Self {
        Self {
            db: Some(CacheDB::new(parent_state)),
            options,
        }
    }
    pub(crate) fn rebase(&mut self, state: D) {
        let mut db = CacheDB::new(state);
        if let Some(old) = self.db.take() {
            db.cache.contracts = old.cache.contracts;
        }
        self.db = Some(db);
    }
    pub(crate) fn replay(&mut self, input: ApertumBlock<D>) -> Result<ReplayOutput> {
        let db = self.db.take().context("an earlier replay failed")?;
        let (output, db) = self.replay_one(db, input)?;
        self.db = Some(db);
        Ok(output)
    }
    fn replay_one(
        &self,
        db: CacheDB<D>,
        input: ApertumBlock<D>,
    ) -> Result<(ReplayOutput, CacheDB<D>)> {
        let options = self.options;
        let ApertumBlock {
            post_state,
            parent_state,
            parent_state_root,
            block: FetchedBlock { block, ommers },
        } = input;
        anyhow::ensure!(
            ommers.is_empty() && block.uncles.is_empty(),
            "Apertum has no ommers"
        );
        anyhow::ensure!(
            block
                .withdrawals
                .as_ref()
                .is_none_or(|items| items.is_empty()),
            "Apertum replay does not support Ethereum withdrawals"
        );
        let header = &block.header;
        let number = header.number;
        let BlockTransactions::Full(transactions) = &block.transactions else {
            bail!("block {number} was returned without transaction bodies");
        };
        let started = std::time::Instant::now();
        let mut timings = ReplayTimings::default();
        let env = BlockEnv {
            number: U256::from(number),
            beneficiary: header.beneficiary,
            timestamp: U256::from(header.timestamp),
            gas_limit: header.gas_limit,
            basefee: header.base_fee_per_gas.unwrap_or_default(),
            difficulty: U256::ZERO,
            prevrandao: Some(header.difficulty.into()),
            ..Default::default()
        };
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        cfg.chain_id = APERTUM_CHAIN_ID;
        let cfg = cfg_for_block(&cfg, &env);
        let mut db = RecordingDb::new(db, options.check_state || options.state_diff, true);
        // The same EIP-4788 system call used by the shared Ethereum replay;
        // Subnet-EVM runs it before transactions when the root is present.
        if let Some(root) = header.parent_beacon_block_root {
            let output = {
                let mut evm = create_main_evm_from_state(
                    env.clone(),
                    cfg.clone(),
                    &db.db,
                    revm::inspector::NoOpInspector,
                );
                evm.system_call(alloy::eips::eip4788::BEACON_ROOTS_ADDRESS, root.0.into())
                    .map_err(|err| anyhow!("beacon root system call: {err}"))?
            };
            db.commit(output.state);
        }
        let mut block_file = BlockFile {
            block: pipeline_block(header),
            ..Default::default()
        };
        let mut log_index = 0;
        let mut storage_contracts = BTreeSet::new();
        let mut receipts = Vec::new();
        let mut gas_used = 0u64;
        let predicates = header_results(&header.extra_data).map_err(anyhow::Error::msg)?;
        for (index, tx) in transactions.iter().enumerate() {
            let sender = tx.inner.signer();
            let envelope = tx.inner.inner();
            anyhow::ensure!(
                envelope.ty() <= 2,
                "unsupported Apertum transaction type {}",
                envelope.ty()
            );
            let mut warp = WarpContext {
                granite: header.timestamp >= 1_763_568_000,
                failures: predicates
                    .get(&(*envelope.tx_hash(), {
                        let mut address = [0; 20];
                        address[0] = 2;
                        address[19] = 5;
                        Address::from(address)
                    }))
                    .cloned()
                    .unwrap_or_default(),
                ..Default::default()
            };
            let warp_active = header.timestamp >= APERTUM_STATEFUL_PRECOMPILE_ACTIVATION;
            let mut ordinary_access_gas = 0u64;
            if let Some(list) = envelope.access_list() {
                for item in &list.0 {
                    ordinary_access_gas = ordinary_access_gas
                        .checked_add(access_list_entry_gas(
                            item.address,
                            &item.storage_keys,
                            warp_active,
                            &mut warp,
                        )?)
                        .context("access list gas overflow")?;
                }
            }
            let predicate_gas = if warp_active {
                warp.intrinsic_gas().map_err(anyhow::Error::msg)?
            } else {
                0
            };
            let access_gas = ordinary_access_gas
                .checked_add(predicate_gas)
                .context("predicate gas overflow")?;
            let mut tx_cfg = cfg.clone();
            // Replace only intrinsic access-list charges. Keeping the original
            // transaction and gas limit preserves sender reservations, BALANCE,
            // warm storage and EIP-150; calldata and CREATE costs stay standard.
            tx_cfg.gas_params.override_gas([
                (
                    GasId::tx_base_stipend(),
                    21_000u64
                        .checked_add(access_gas)
                        .context("intrinsic gas overflow")?,
                ),
                (GasId::tx_access_list_address_cost(), 0),
                (GasId::tx_access_list_storage_key_cost(), 0),
            ]);
            let mut inspector = PipelineInspector::new();
            let output = {
                let evm = create_main_evm_from_state(env.clone(), tx_cfg, &db.db, &mut inspector);
                let provider =
                    ApertumPrecompiles::for_context(evm.precompiles.clone(), &evm.ctx, warp);
                let mut evm = evm.with_precompiles(provider);
                evm.inspect_tx(TxEnv::from_recovered_tx(envelope, sender))
                    .map_err(|err| anyhow!("transaction {}: {err}", envelope.tx_hash()))?
            };
            let used = output.result.tx_gas_used();
            gas_used = gas_used.checked_add(used).context("block gas overflow")?;
            anyhow::ensure!(gas_used <= header.gas_limit, "block gas exceeds limit");
            receipts.push(receipt_envelope(
                envelope.tx_type(),
                &output.result,
                gas_used,
            ));
            block_file.txs.push(pipeline_transaction(
                envelope,
                sender,
                &output.result,
                envelope.effective_gas_price(header.base_fee_per_gas),
                index,
            ));
            db.commit(output.state);
            // Subnet-EVM credits the entire effective fee to the beneficiary,
            // while the Ethereum handler only credits the priority fee.
            db.increment_balances([(
                header.beneficiary,
                u128::from(used) * u128::from(header.base_fee_per_gas.unwrap_or_default()),
            )])
            .map_err(|err| anyhow!("credit base fee: {err}"))?;
            if options.traces {
                let (arena, sstore) = inspector.into_traces();
                append_tx_traces(
                    envelope.tx_hash(),
                    &arena,
                    &sstore,
                    &mut log_index,
                    &mut storage_contracts,
                    &mut block_file,
                );
            }
        }
        let RecordingDb {
            db, changes, error, ..
        } = db;
        if let Some(err) = error {
            return Err(err).context("record state changes");
        }
        timings.execute = started.elapsed();
        let started = std::time::Instant::now();
        let check = |result: Result<()>| check(options.strict, result);
        check(if gas_used != header.gas_used {
            Err(anyhow!(
                "block {number}: replay used {} gas, header says {}",
                gas_used,
                header.gas_used
            ))
        } else {
            Ok(())
        })?;
        let receipts_root = calculate_receipt_root(&receipts);
        check(if receipts_root != header.receipts_root {
            Err(anyhow!(
                "block {number}: replay receipts root {receipts_root}, header says {}",
                header.receipts_root
            ))
        } else {
            Ok(())
        })?;
        if options.check_state {
            if let Some(changes) = &changes {
                check(changes.verify(&post_state))?;
            }
        }

        timings.verify = started.elapsed();
        let started = std::time::Instant::now();
        let state_diff = match &changes {
            Some(_) if !options.state_diff => None,
            None => None,
            Some(_) if header.state_root == parent_state_root => Some(Bytes::new()),
            Some(changes) => {
                let parent_state = parent_state
                    .as_deref()
                    .map(|state| state as &dyn StorageSlots);
                let diff = changes.to_storage_diff(
                    &db,
                    parent_state,
                    header.state_root,
                    parent_state_root,
                )?;
                Some(alloy::rlp::encode(diff).into())
            }
        };
        block_file.storage_contracts = storage_contracts.iter().map(addr_hex).collect();
        timings.diff = started.elapsed();
        let output = ReplayOutput {
            block_file,
            header: pipeline_header(&block),
            state_diff,
            timings,
        };
        Ok((output, db))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::consensus::{Signed, TxEnvelope, TxLegacy};
    use alloy::primitives::{Address, Signature};
    use alloy::rpc::types::{Block, Header, Transaction};
    use revm::database::InMemoryDB;
    use revm::state::AccountInfo;

    fn fixture(to: Address) -> (InMemoryDB, ApertumBlock<InMemoryDB>, Address) {
        let sender = Address::repeat_byte(0x11);
        let beneficiary = Address::repeat_byte(0x33);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo {
                balance: U256::from(1_000_000),
                ..Default::default()
            },
        );
        let envelope = TxEnvelope::Legacy(Signed::new_unhashed(
            TxLegacy {
                chain_id: Some(APERTUM_CHAIN_ID),
                nonce: 0,
                gas_price: 3,
                gas_limit: 100_000,
                to: to.into(),
                value: U256::from(7),
                ..Default::default()
            },
            Signature::test_signature(),
        ));
        let receipt = alloy::consensus::ReceiptEnvelope::Legacy(
            alloy::consensus::ReceiptWithBloom::from(alloy::consensus::Receipt {
                status: true.into(),
                cumulative_gas_used: 21_000,
                logs: vec![],
            }),
        );
        let mut header: Header = Header::default();
        header.inner.number = 1;
        header.inner.timestamp = 1_738_225_580;
        header.inner.gas_limit = 12_000_000;
        header.inner.gas_used = 21_000;
        header.inner.base_fee_per_gas = Some(2);
        header.inner.beneficiary = beneficiary;
        header.inner.receipts_root = calculate_receipt_root(&[receipt]);
        header.inner.state_root = B256::repeat_byte(2);
        let block = Block {
            header,
            transactions: BlockTransactions::Full(vec![Transaction {
                inner: alloy::consensus::transaction::Recovered::new_unchecked(envelope, sender),
                block_hash: None,
                block_number: Some(1),
                transaction_index: Some(0),
                effective_gas_price: Some(3),
                block_timestamp: None,
            }]),
            ..Default::default()
        };
        let mut post_state = db.clone();
        post_state.insert_account_info(
            sender,
            AccountInfo {
                balance: U256::from(936_993),
                nonce: 1,
                ..Default::default()
            },
        );
        post_state.insert_account_info(
            to,
            AccountInfo {
                balance: U256::from(7),
                ..Default::default()
            },
        );
        post_state.insert_account_info(
            beneficiary,
            AccountInfo {
                balance: U256::from(63_000),
                ..Default::default()
            },
        );
        let input = ApertumBlock {
            post_state,
            parent_state: None,
            parent_state_root: B256::repeat_byte(1),
            block: FetchedBlock {
                block,
                ommers: vec![],
            },
        };
        (db, input, beneficiary)
    }
    fn options() -> ReplayOptions {
        ReplayOptions {
            strict: true,
            check_state: true,
            state_diff: true,
            traces: true,
        }
    }
    #[test]
    fn warp_access_list_uses_regular_gas_until_precompile_activation() {
        let mut address = [0; 20];
        address[0] = 2;
        address[19] = 5;
        let address = Address::from(address);
        let keys = [B256::repeat_byte(0xff)];
        let mut warp = WarpContext::default();
        assert_eq!(
            access_list_entry_gas(address, &keys, false, &mut warp).unwrap(),
            4_300
        );
        assert!(warp.predicates.is_empty());
        assert_eq!(
            access_list_entry_gas(address, &keys, true, &mut warp).unwrap(),
            0
        );
        assert_eq!(warp.predicates, vec![keys[0].0.to_vec()]);
    }
    #[test]
    fn apertum_replay_transfer_validates_receipts_state_and_full_fee() {
        let (state, block, beneficiary) = fixture(Address::repeat_byte(0x22));
        let mut replay = ApertumReplayer::new(state, options());
        let output = replay.replay(block).unwrap();
        assert_eq!(output.block_file.txs.len(), 1);
        assert_eq!(output.block_file.txs[0].gas_used, 21_000);
        assert_eq!(output.block_file.traces.len(), 1);
        assert_eq!(
            replay
                .db
                .as_ref()
                .unwrap()
                .basic_ref(beneficiary)
                .unwrap()
                .unwrap()
                .balance,
            U256::from(63_000)
        );
        let bytes = output.state_diff.unwrap();
        let diff: leafage_evm_types::BlockStorageDiff =
            alloy::rlp::Decodable::decode(&mut bytes.as_ref()).unwrap();
        assert_eq!(diff.hash, B256::repeat_byte(2));
        assert_eq!(diff.parent_hash, B256::repeat_byte(1));
    }
    #[test]
    fn apertum_replay_rejects_wrong_receipts() {
        let (state, mut block, _) = fixture(Address::repeat_byte(0x22));
        block.block.block.header.inner.receipts_root = B256::ZERO;
        let err = ApertumReplayer::new(state, options())
            .replay(block)
            .err()
            .unwrap();
        assert!(err.to_string().contains("receipts root"), "{err:#}");
    }
    #[test]
    fn apertum_replay_invalid_stateful_call_is_not_treated_as_success() {
        let mut address = [0; 20];
        address[0] = 2;
        address[19] = 5;
        let (state, block, _) = fixture(Address::from(address));
        let err = ApertumReplayer::new(state, options())
            .replay(block)
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("replay used 100000 gas"),
            "{err:#}"
        );
    }
}

// Run explicitly with an archive-capable RPC. No credentials or RPC URLs are
// compiled into the binary. This test executes real canonical transactions and
// checks their receipts and touched post-state, instead of trusting stored traces.
#[cfg(test)]
mod real_block_tests {
    use super::*;
    use jsonrpsee::{
        core::client::ClientT,
        http_client::{HttpClient, HttpClientBuilder},
        rpc_params,
    };
    use revm::{bytecode::Bytecode, state::AccountInfo};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    #[derive(Debug)]
    struct RpcError(String);
    impl std::fmt::Display for RpcError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for RpcError {}
    impl revm::database_interface::DBErrorMarker for RpcError {}
    #[derive(Clone, Debug)]
    struct RpcState {
        client: Arc<HttpClient>,
        runtime: tokio::runtime::Handle,
        hash: B256,
        codes: Arc<Mutex<HashMap<B256, Bytecode>>>,
    }
    impl RpcState {
        fn read<T: serde::de::DeserializeOwned>(
            &self,
            method: &str,
            params: jsonrpsee::core::params::ArrayParams,
        ) -> std::result::Result<T, RpcError> {
            self.runtime
                .block_on(self.client.request(method, params))
                .map_err(|e| RpcError(format!("{method} at {}: {e}", self.hash)))
        }
        fn at(&self) -> serde_json::Value {
            serde_json::json!({"blockHash":self.hash,"requireCanonical":true})
        }
    }
    impl DatabaseRef for RpcState {
        type Error = RpcError;
        fn basic_ref(
            &self,
            address: Address,
        ) -> std::result::Result<Option<AccountInfo>, RpcError> {
            let balance: U256 = self.read("eth_getBalance", rpc_params![address, self.at()])?;
            let nonce: alloy::primitives::U64 =
                self.read("eth_getTransactionCount", rpc_params![address, self.at()])?;
            let bytes: Bytes = self.read("eth_getCode", rpc_params![address, self.at()])?;
            if balance.is_zero() && nonce.is_zero() && bytes.is_empty() {
                return Ok(None);
            }
            let code = Bytecode::new_raw(bytes);
            let hash = code.hash_slow();
            self.codes.lock().unwrap().insert(hash, code.clone());
            Ok(Some(AccountInfo {
                balance,
                nonce: nonce.to(),
                code_hash: hash,
                code: Some(code),
                ..Default::default()
            }))
        }
        fn code_by_hash_ref(&self, hash: B256) -> std::result::Result<Bytecode, RpcError> {
            self.codes
                .lock()
                .unwrap()
                .get(&hash)
                .cloned()
                .ok_or_else(|| RpcError(format!("code not loaded: {hash}")))
        }
        fn storage_ref(
            &self,
            address: Address,
            index: U256,
        ) -> std::result::Result<U256, RpcError> {
            self.read(
                "eth_getStorageAt",
                rpc_params![address, format!("{index:#066x}"), self.at()],
            )
        }
        fn block_hash_ref(&self, number: u64) -> std::result::Result<B256, RpcError> {
            let value: serde_json::Value = self.read(
                "eth_getBlockByNumber",
                rpc_params![format!("{number:#x}"), false],
            )?;
            serde_json::from_value(value["hash"].clone()).map_err(|e| RpcError(e.to_string()))
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires APERTUM_ARCHIVE_RPC and APERTUM_REPLAY_BLOCK_HASH"]
    async fn apertum_real_block_replay_validates_receipts_and_post_state() {
        let rpc = std::env::var("APERTUM_ARCHIVE_RPC").expect("APERTUM_ARCHIVE_RPC required");
        let hash: B256 = std::env::var("APERTUM_REPLAY_BLOCK_HASH")
            .expect("APERTUM_REPLAY_BLOCK_HASH required")
            .parse()
            .unwrap();
        let client = Arc::new(
            HttpClientBuilder::default()
                .request_timeout(std::time::Duration::from_secs(45))
                .max_response_size(32 * 1024 * 1024)
                .build(&rpc)
                .unwrap(),
        );
        let chain: alloy::primitives::U64 =
            client.request("eth_chainId", rpc_params![]).await.unwrap();
        assert_eq!(chain.to::<u64>(), APERTUM_CHAIN_ID);
        let mut fetched = crate::pipeline::blocks::fetch_blocks(&client, &[hash])
            .await
            .unwrap();
        let block = fetched.remove(0);
        assert!(block.block.header.number > 0);
        let parent = block.block.header.parent_hash;
        let parent_block: alloy::rpc::types::Block = client
            .request("eth_getBlockByHash", rpc_params![parent, false])
            .await
            .unwrap();
        let parent_state_root = parent_block.header.state_root;
        let parent_state = RpcState {
            client: client.clone(),
            runtime: tokio::runtime::Handle::current(),
            hash: parent,
            codes: Arc::new(Mutex::new(HashMap::new())),
        };
        let post_state = RpcState {
            hash,
            ..parent_state.clone()
        };
        let output = tokio::task::spawn_blocking(move || {
            ApertumReplayer::new(
                parent_state,
                ReplayOptions {
                    strict: true,
                    check_state: true,
                    state_diff: true,
                    traces: true,
                },
            )
            .replay(ApertumBlock {
                post_state,
                parent_state: None,
                parent_state_root,
                block,
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(output.header.hash, hash);
        let diff_bytes = output
            .state_diff
            .as_ref()
            .expect("archive replay should produce a Pipeline state diff");
        let diff: leafage_evm_types::BlockStorageDiff =
            alloy::rlp::Decodable::decode(&mut diff_bytes.as_ref()).unwrap();
        assert_eq!(diff.hash, output.header.state_root);
        assert_eq!(diff.parent_hash, parent_state_root);
        if let Ok(path) = std::env::var("APERTUM_REPLAY_REPORT") {
            let json = serde_json::json!({"blockHash":hash,"height":output.block_file.block.height,"transactions":output.block_file.txs.len(),"traces":output.block_file.traces.len(),"errorTraces":output.block_file.error_traces.len(),"gasUsed":output.block_file.block.gas_used,"stateDiffBytes":diff_bytes.len(),"checks":{"receiptRoot":true,"gasUsed":true,"touchedPostState":true,"stateDiff":true},"blockFile":output.block_file});
            std::fs::write(path, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
        }
    }
}
