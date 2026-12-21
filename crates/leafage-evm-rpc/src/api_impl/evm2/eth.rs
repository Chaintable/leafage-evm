use crate::api::EthApiServer;
use crate::api_impl::evm2::core::{Api, ApiCore};
use crate::api_impl::evm2::utils;
use crate::error::{block_lookup_err, database_rpc_err, internal_rpc_err, rpc_error_with_code};
use alloy::rpc::types::state::StateOverride;
use alloy::sol_types::{decode_revert_reason, SolValue};
use evm2::evm::{CacheDB, DatabaseRef, DbRef};
use jsonrpsee::core::RpcResult;
use leafage_evm_storage::{BlockContext, BlockIndex, Evm2State, EvmStorageRead};
use leafage_evm_types::{
    block_env_from_block_evm2 as block_env_from_block, calc_next_block_base_fee, evm2::RpcHalt,
    Address, BaseFeeParams, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockOverrides, Bytes,
    CallRequest, DebankErrorCode, Header, JsonStorageKey, MultiCallErrorCode, MultiCallResp,
    MultiCallStats, SingleCallResult, H256, KECCAK256_EMPTY, U256,
};
use serde_json::Value;
use std::error::Error;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::error;

/// The account an ERC-20 `balanceOf(address)` call asks about: the low 20
/// bytes of the word after the selector. `None` when the calldata is shorter
/// than that; it may be longer.
fn balance_of_account(data: &[u8]) -> Option<Address> {
    data.get(16..36).map(Address::from_slice)
}

impl<C> Api<C>
where
    C: ApiCore,
    C::DB: EvmStorageRead<Evm2State> + BlockIndex,
{
    fn base_fee_inner(&self, block_id: BlockId) -> RpcResult<u64> {
        let state = self.resolve_state(block_id)?;
        let block = state
            .block_info_arc()
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let base_fee = calc_next_block_base_fee(
            block.header.gas_used,
            block.header.gas_limit,
            block.header.base_fee_per_gas.unwrap_or_default(),
            BaseFeeParams::ethereum(),
        );
        Ok(base_fee)
    }

    async fn base_fee_impl(&self, block_id: BlockId) -> RpcResult<u64> {
        let this = self.clone();
        utils::spawn_blocking_with_cancel(move |_token| this.base_fee_inner(block_id))
            .await
            .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn call_inner(
        &self,
        request: CallRequest,
        block_id: BlockId,
        state_override: Option<StateOverride>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<Bytes> {
        if let Some(collector) = self.inner.hotspot_collector() {
            collector.maybe_collect_call(request.to.and_then(|txkind| txkind.to().copied()));
        }

        let state = self.resolve_state(block_id)?;
        let block = state
            .block_info_arc()
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let mut block_env = block_env_from_block(&block);
        let mut db = CacheDB::new(DbRef::new(self.inner.wrap_storage(state.clone())));
        if let Some(overrides) = block_overrides {
            super::utils::apply_block_overrides(
                overrides,
                &mut db,
                &mut block_env,
                block.header.clone(),
            );
        }
        let has_state_overrides = state_override.as_ref().is_some_and(|o| !o.is_empty());
        if let Some(state_override) = state_override {
            super::utils::apply_state_overrides(state_override, &mut db)?;
        }
        let mut evm = self.inner.new_evm(block_env, db);
        let tx = self.inner.create_txn_env(&block, request, &mut evm)?;
        let res = self
            .inner
            .transact(&mut evm, tx)
            .map_err(|e| self.inner.rpc_error(&e))?;
        if !has_state_overrides {
            if let Some(collector) = self.inner.hotspot_collector() {
                if collector.should_sample_next() {
                    type CallDb<T> = CacheDB<DbRef<leafage_evm_storage::EvmStorageWrapper<T>>>;
                    let erased: &(dyn evm2::evm::NonStaticAny + 'static) = evm.database();
                    if let Some(cache_db) = erased.downcast_ref::<
                        CallDb<<<C as super::core::ApiBase>::DB as EvmStorageRead<Evm2State>>::StateDB>,
                    >() {
                        let (contracts, slots) =
                            super::utils::sample_evm2_cache_db(cache_db, 24, 48);
                        collector.record_sampled_execution(
                            contracts,
                            slots,
                            self.inner.evm_cfg().normalize_state_key,
                        );
                    }
                }
            }
        }
        if res.is_success() {
            Ok(res.output.0.into())
        } else if res.is_revert() {
            Err(rpc_error_with_code(
                DebankErrorCode::EvmRevert as i32,
                format!(
                    "Reverted: {:?}",
                    decode_revert_reason(&res.output).unwrap_or("execution revert".to_string())
                ),
            ))
        } else {
            Err(rpc_error_with_code(
                RpcHalt::debank_code(&res) as i32,
                format!("Halted: {} {}", RpcHalt::halt_text(&res), res.tx_gas_used()),
            ))
        }
    }

    async fn call_impl(
        &self,
        request: CallRequest,
        block_id: BlockId,
        state_override: Option<StateOverride>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<Bytes> {
        let limiter = self.inner.evm_cfg().exec_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.call_inner(request, block_id, state_override, block_overrides)
        })
        .await
        .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn eth_erc20_handle<StateDB>(
        block_header: &Header,
        state: StateDB,
        request: CallRequest,
    ) -> SingleCallResult
    where
        StateDB: DatabaseRef,
        StateDB::Error: Error,
    {
        if let Some(data) = request.input.input() {
            if data.len() < 4 {
                return SingleCallResult {
                    code: MultiCallErrorCode::CodeTxArgs as i32, // tx arg error
                    err: "tx input less than 4 bytes".to_string(),
                    from_cache: false,
                    result: Default::default(),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            }
            // balanceOf
            if data[0..4] == [0x70, 0xa0, 0x82, 0x31] {
                let Some(user_addr) = balance_of_account(data) else {
                    return SingleCallResult {
                        code: MultiCallErrorCode::CodeTxArgs as i32, // tx arg error
                        err: "".to_string(),
                        from_cache: false,
                        result: Default::default(),
                        gas_used: 0,
                        time_cost: 0.0,
                    };
                };

                // get address's native balance
                let res = Self::get_balance_from_state(state, user_addr)
                    .map(|u256| u256)
                    .unwrap_or_default();

                return SingleCallResult {
                    code: MultiCallErrorCode::Success as i32,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from(res.abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x18, 0x16, 0x0d, 0xdd] {
                // totalSupply
                return SingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from(U256::from(1u32).abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x31, 0x3c, 0xe5, 0x67] {
                // decimals
                return SingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from(U256::from(18u32).abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x06, 0xfd, 0xde, 0x03]
                || data[0..4] == [0x95, 0xd8, 0x9b, 0x41]
            {
                // name, symbol. abi encoded of the string "ETH"
                return SingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from("ETH".abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x6c, 0x4b, 0x6e, 0x28] {
                let block_num = U256::from(block_header.number);
                let block_hash = block_header.hash;
                return SingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from((block_num, block_hash).abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else {
                return SingleCallResult {
                    code: MultiCallErrorCode::NativeMethodNotFound as i32,
                    err: "method not found".to_string(),
                    from_cache: false,
                    result: Default::default(),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            }
        } else {
            return SingleCallResult {
                code: MultiCallErrorCode::CodeTxArgs as i32, // tx arg error
                err: "tx input missing".to_string(),
                from_cache: false,
                result: Bytes::default(),
                gas_used: 0,
                time_cost: 0.0,
            };
        }
    }

    async fn multi_call_impl(
        &self,
        requests: Vec<CallRequest>,
        block_id: BlockId,
        fast_fail: Option<bool>,
        _: Option<bool>,
        _: Option<bool>,
    ) -> RpcResult<MultiCallResp> {
        let limiter = self.inner.evm_cfg().exec_limiter.clone();
        let this = self.clone();

        utils::spawn_blocking_limited_with_cancel(limiter, move |token| {
            this.multi_call_impl_inner(requests, block_id, fast_fail.unwrap_or_default(), token)
        })
        .await
        .inspect_err(|err| error!("Failed to spawn eth_multi_call result: {:?}", err))
        .map_err(|_| internal_rpc_err("multi call failed"))?
    }

    fn multi_call_impl_inner(
        &self,
        requests: Vec<CallRequest>,
        block_id: BlockId,
        fast_fail: bool,
        cancellation_token: CancellationToken,
    ) -> RpcResult<MultiCallResp> {
        let state = self.resolve_state(block_id)?;
        let block = state
            .block_info_arc()
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let state = self.inner.wrap_storage(state.clone());
        let block_env = block_env_from_block(&block);
        let mut evm = self
            .inner
            .new_evm(block_env, CacheDB::new(DbRef::new(state.clone())));
        let mut stats = MultiCallStats {
            block_num: block.header.number,
            block_time: block.header.timestamp,
            block_hash: block.header.hash,
            success: true,
            cache_enabled: false,
        };
        // run in sequence
        let mut results: Vec<SingleCallResult> = vec![];
        let hotspot_collector = self.inner.hotspot_collector();
        for request in requests {
            if let Some(collector) = hotspot_collector {
                collector.maybe_collect_call(request.to.and_then(|txkind| txkind.to().copied()));
            }

            if cancellation_token.is_cancelled() {
                return Err(internal_rpc_err(
                    "multicall cancelled by caller".to_string(),
                ));
            }
            let start = std::time::Instant::now();
            if fast_fail
                && !results.is_empty()
                && results.last().unwrap().code != MultiCallErrorCode::Success as i32
            {
                let mut res = results.last().unwrap().clone();
                res.code = MultiCallErrorCode::EVMFastFailed as i32;
                results.push(res);
                continue;
            }
            if let Some(txkind) = request.to {
                if let Some(address) = txkind.to() {
                    if *address == *utils::NATIVE_TOKEN_SENTINEL {
                        let mut res = Self::eth_erc20_handle(&block.header, state.clone(), request);
                        if res.code != MultiCallErrorCode::Success as i32 {
                            stats.success = false;
                        }
                        res.time_cost = start.elapsed().as_secs_f64();
                        results.push(res);
                        continue;
                    }
                }
            }
            let tx = self.inner.create_txn_env(&block, request, &mut evm)?;

            let mut res: SingleCallResult = self
                .inner
                .transact(&mut evm, tx)
                .map_err(|e| self.inner.rpc_error(&e))?
                .into();
            res.time_cost = start.elapsed().as_secs_f64();
            if res.code != MultiCallErrorCode::Success as i32 {
                stats.success = false;
            }
            results.push(res);
        }

        let rsp = MultiCallResp { results, stats };
        Ok(rsp)
    }

    fn block_number_inner(&self) -> RpcResult<U256> {
        let block_id = BlockId::Number(BlockNumberOrTag::Latest);
        let state = self.resolve_state(block_id)?;
        let block = state
            .block_info_arc()
            .map_err(|e| database_rpc_err(e.to_string()))?;
        Ok(U256::from(block.header.number))
    }

    async fn block_number_impl(&self) -> RpcResult<U256> {
        let this = self.clone();
        utils::spawn_blocking_with_cancel(move |_token| this.block_number_inner())
            .await
            .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn get_balance_inner(&self, address: Address, block_id: BlockId) -> RpcResult<U256> {
        let state = self.resolve_state(block_id)?;
        Self::get_balance_from_state(self.inner.wrap_storage(state), address)
    }

    async fn get_balance_impl(&self, address: Address, block_id: BlockId) -> RpcResult<U256> {
        // The virtual balance answers without any state read: don't
        // spend a state-read permit or a blocking-pool slot on it.
        if let Some(vb) = self.inner.virtual_balance() {
            return Ok(vb);
        }
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.get_balance_inner(address, block_id)
        })
        .await
        .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn block_zero_fallback(&self, block_id: BlockId) -> Option<Arc<BlockInfo>> {
        let BlockId::Number(BlockNumberOrTag::Number(height)) = block_id else {
            return None;
        };
        let metadata = self.inner.block_zero_at(height)?;
        let mut block = BlockInfo::new(Block::empty(Default::default()));
        let header = &mut block.inner.header;
        header.hash = metadata.id;
        header.inner.number = metadata.height;
        header.inner.parent_hash = metadata.parent_id;
        header.inner.timestamp = metadata.timestamp;
        header.inner.beneficiary = metadata.miner;
        header.inner.base_fee_per_gas = Some(metadata.base_fee_per_gas);
        header.inner.gas_limit = metadata.gas_limit;
        header.inner.gas_used = metadata.gas_used;
        Some(Arc::new(block))
    }

    fn get_block_by_id_inner(&self, block_id: BlockId, _full: bool) -> RpcResult<Option<Value>> {
        let block = self
            .inner
            .db()
            .get_block_by_id_arc(block_id)
            .map_err(|e| block_lookup_err(block_id, e))?
            .or_else(|| self.block_zero_fallback(block_id))
            .ok_or_else(|| self.block_unavailable_err(block_id))?;
        let value = serde_json::to_value(block).map_err(|e| internal_rpc_err(e.to_string()))?;
        Ok(Some(value))
    }

    async fn get_block_by_id_impl(
        &self,
        block_id: BlockId,
        full: bool,
    ) -> RpcResult<Option<Value>> {
        let this = self.clone();
        utils::spawn_blocking_with_cancel(move |_token| this.get_block_by_id_inner(block_id, full))
            .await
            .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn get_code_inner(&self, address: Address, block_number: BlockId) -> RpcResult<Bytes> {
        if let Some(collector) = self.inner.hotspot_collector() {
            collector.collect_code_read(address);
        }
        let state = self.resolve_state(block_number)?;
        let state = self.inner.wrap_storage(state);
        let account = state
            .get_account(&address)
            .map_err(|e| database_rpc_err(e.to_string()))?;
        if account.is_none() {
            return Ok(Bytes::new());
        } else {
            let account = account.unwrap();
            if account.code_hash.is_zero() || account.code_hash == KECCAK256_EMPTY {
                return Ok(Bytes::new());
            }
            let code = state
                .get_code_by_hash(&account.code_hash)
                .map_err(|e| database_rpc_err(e.to_string()))?;
            Ok(code.original_bytes())
        }
    }

    async fn get_code_impl(&self, address: Address, block_number: BlockId) -> RpcResult<Bytes> {
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.get_code_inner(address, block_number)
        })
        .await
        .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn get_storage_at_inner(
        &self,
        address: Address,
        index: H256,
        block_number: BlockId,
    ) -> RpcResult<H256> {
        if let Some(collector) = self.inner.hotspot_collector() {
            collector.collect_storage_read(
                address,
                index,
                self.inner.evm_cfg().normalize_state_key,
            );
        }
        let state = self.resolve_state(block_number)?;
        let state = self.inner.wrap_storage(state);
        let storage = state
            .get_storage(&address, &U256::from_be_bytes(index.into()))
            .map_err(|e| {
                database_rpc_err(format!(
                    "Failed to get storage at {:?} {:?}: {:?}",
                    address, index, e
                ))
            })?;
        let value: [u8; 32] = storage.to_be_bytes();
        Ok(value.into())
    }

    async fn get_storage_at_impl(
        &self,
        address: Address,
        index: H256,
        block_number: BlockId,
    ) -> RpcResult<H256> {
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.get_storage_at_inner(address, index, block_number)
        })
        .await
        .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn get_transaction_count_inner(
        &self,
        address: Address,
        block_number: BlockId,
    ) -> RpcResult<U256> {
        let state = self.resolve_state(block_number)?;
        let state = self.inner.wrap_storage(state);
        let account = state
            .get_account(&address)
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let nonce = account.map(|a| a.nonce);
        Ok(U256::from(nonce.unwrap_or_default()))
    }

    async fn get_transaction_count_impl(
        &self,
        address: Address,
        block_number: BlockId,
    ) -> RpcResult<U256> {
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.get_transaction_count_inner(address, block_number)
        })
        .await
        .map_err(|e| internal_rpc_err(e.to_string()))?
    }

    fn chain_id_impl(&self) -> RpcResult<U256> {
        Ok(U256::from(self.inner.evm_cfg().cfg.chain_id))
    }
}

#[async_trait::async_trait]
impl<C> EthApiServer for Api<C>
where
    C: ApiCore,
    C::DB: EvmStorageRead<Evm2State> + BlockIndex,
{
    async fn call(
        &self,
        request: CallRequest,
        block_id: BlockId,
        state_override: Option<StateOverride>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<Bytes> {
        self.call_impl(request, block_id, state_override, block_overrides)
            .await
    }

    async fn multi_call(
        &self,
        requests: Vec<CallRequest>,
        block_id: BlockId,
        fast_fail: Option<bool>,
        use_parallel: Option<bool>,
        disable_cache: Option<bool>,
    ) -> RpcResult<MultiCallResp> {
        self.multi_call_impl(requests, block_id, fast_fail, use_parallel, disable_cache)
            .await
    }

    async fn block_number(&self) -> RpcResult<U256> {
        self.block_number_impl().await
    }

    async fn get_balance(&self, address: Address, block_id: BlockId) -> RpcResult<U256> {
        self.get_balance_impl(address, block_id).await
    }

    async fn get_block_by_number(
        &self,
        block_number: BlockNumberOrTag,
        full: bool,
    ) -> RpcResult<Option<Value>> {
        self.get_block_by_id_impl(BlockId::Number(block_number), full)
            .await
    }

    async fn get_block_by_hash(&self, block_hash: H256, full: bool) -> RpcResult<Option<Value>> {
        self.get_block_by_id_impl(BlockId::Hash(block_hash.into()), full)
            .await
    }

    async fn get_code(&self, address: Address, block_number: BlockId) -> RpcResult<Bytes> {
        self.get_code_impl(address, block_number).await
    }

    async fn get_storage_at(
        &self,
        address: Address,
        position: JsonStorageKey,
        block_number: BlockId,
    ) -> RpcResult<H256> {
        self.get_storage_at_impl(address, position.as_b256(), block_number)
            .await
    }

    async fn get_transaction_count(
        &self,
        address: Address,
        block_number: BlockId,
    ) -> RpcResult<U256> {
        self.get_transaction_count_impl(address, block_number).await
    }

    async fn chain_id(&self) -> RpcResult<U256> {
        self.chain_id_impl()
    }

    async fn base_fee(&self, block_number: Option<BlockId>) -> RpcResult<u64> {
        self.base_fee_impl(block_number.unwrap_or(BlockId::Number(BlockNumberOrTag::Latest)))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balance_of_account_reads_the_argument_word() {
        let account = Address::repeat_byte(0xab);
        let mut data = vec![0x70, 0xa0, 0x82, 0x31];
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(account.as_slice());
        assert_eq!(balance_of_account(&data), Some(account));

        // Calldata past the argument word used to panic.
        data.extend_from_slice(&[0xff; 32]);
        assert_eq!(balance_of_account(&data), Some(account));

        assert_eq!(balance_of_account(&data[..35]), None);
        assert_eq!(balance_of_account(&data[..4]), None);
    }
}
