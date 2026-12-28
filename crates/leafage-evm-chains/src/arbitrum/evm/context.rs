use alloy::primitives::{Address, Bytes, B256, U256};
use std::collections::{HashMap, VecDeque};

use super::multigas::{ArbMultiGas, ArbResourceKind};
use super::poster_gas::ArbPosterCharge;
use crate::arbitrum::tx::ArbitrumRetryTx;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArbitrumCallContext {
    pub depth: usize,
    pub callers_caller: Address,
}

impl Default for ArbitrumCallContext {
    fn default() -> Self {
        Self {
            depth: 1,
            callers_caller: Address::ZERO,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ArbitrumTxFeeContext {
    settlement_gas_price: u128,
    poster_pricing_gas_price: u128,
    tip_recipient: Option<Address>,
}

impl ArbitrumTxFeeContext {
    pub(crate) fn new(settlement_gas_price: u128, poster_pricing_gas_price: u128) -> Self {
        Self {
            settlement_gas_price,
            poster_pricing_gas_price,
            tip_recipient: None,
        }
    }

    pub(crate) fn settlement_gas_price(self) -> u128 {
        self.settlement_gas_price
    }

    pub(crate) fn poster_pricing_gas_price(self) -> u128 {
        self.poster_pricing_gas_price
    }

    pub(crate) fn tip_recipient(self) -> Option<Address> {
        self.tip_recipient
    }

    fn set_tip_recipient(&mut self, recipient: Address) {
        self.tip_recipient = Some(recipient);
    }
}

/// Nitro's `RecentWasms` LRU carried by this execution context. The first
/// insertion fixes capacity for the context lifetime, and get-on-hit updates
/// recency. A configured size of zero still retains one entry because geth's
/// `BasicLRU` clamps it to one.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct RecentWasms {
    capacity: Option<usize>,
    most_recent_first: VecDeque<B256>,
}

impl RecentWasms {
    fn clear(&mut self) {
        self.capacity = None;
        self.most_recent_first.clear();
    }

    fn insert(&mut self, code_hash: B256, retain: u16) -> bool {
        if let Some(index) = self
            .most_recent_first
            .iter()
            .position(|existing| *existing == code_hash)
        {
            self.most_recent_first.remove(index);
            self.most_recent_first.push_front(code_hash);
            return true;
        }

        let capacity = *self
            .capacity
            .get_or_insert_with(|| usize::from(retain).max(1));
        if self.most_recent_first.len() >= capacity {
            self.most_recent_first.pop_back();
        }
        self.most_recent_first.push_front(code_hash);
        false
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ArbitrumExecutionContext {
    current_call: ArbitrumCallContext,
    classic_frames: Vec<ClassicFrameContext>,
    current_l2_block_number: Option<U256>,
    current_l2_basefee: Option<u64>,
    tx_fee_context: Option<ArbitrumTxFeeContext>,
    current_poster_charge: Option<ArbPosterCharge>,
    current_arbos_version: u64,
    multi_gas_arbos_version: Option<u64>,
    multi_gas: ArbMultiGas,
    multi_gas_unattributed: u64,
    activated_wasm_modules: HashMap<B256, Bytes>,
    recent_wasms: RecentWasms,
    stylus_pages_open: u16,
    stylus_pages_ever: u16,
    open_contract_frames: HashMap<Address, u32>,
    scheduled_retryables: VecDeque<ArbitrumRetryTx>,
    ape_yield: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ClassicFrameContext {
    pub memory_size: usize,
    pub has_return_data: bool,
    pub preserve_return_data: bool,
}

impl ArbitrumExecutionContext {
    #[inline]
    pub(crate) fn ensure_classic_frame(&mut self, depth: usize) {
        if self.classic_frames.len() <= depth {
            self.classic_frames.resize_with(depth + 1, Default::default);
        }
    }

    pub(crate) fn reset_classic_frame(&mut self, depth: usize) {
        self.ensure_classic_frame(depth);
        self.classic_frames[depth] = ClassicFrameContext::default();
    }

    pub(crate) fn classic_frame(&self, depth: usize) -> &ClassicFrameContext {
        &self.classic_frames[depth]
    }

    pub(crate) fn classic_frame_mut(&mut self, depth: usize) -> &mut ClassicFrameContext {
        &mut self.classic_frames[depth]
    }

    pub(crate) fn classic_memory_write(&mut self, depth: usize, offset: usize, len: usize) {
        if len != 0 {
            let frame = self.classic_frame_mut(depth);
            frame.memory_size = frame.memory_size.max(offset.saturating_add(len));
        }
    }

    #[inline]
    pub(crate) fn classic_memory_write_ensured(&mut self, depth: usize, offset: usize, len: usize) {
        if len != 0 {
            self.ensure_classic_frame(depth);
            self.classic_memory_write(depth, offset, len);
        }
    }

    pub fn set_current_l2_context(&mut self, block_number: U256, basefee: u64) {
        self.current_l2_block_number = Some(block_number);
        self.current_l2_basefee = Some(basefee);
    }

    pub fn current_l2_block_number(&self) -> Option<U256> {
        self.current_l2_block_number
    }

    pub fn current_l2_basefee(&self) -> Option<u64> {
        self.current_l2_basefee
    }

    pub(crate) fn begin_tx_fee_context(
        &mut self,
        settlement_gas_price: u128,
        poster_pricing_gas_price: u128,
    ) {
        self.tx_fee_context = Some(ArbitrumTxFeeContext::new(
            settlement_gas_price,
            poster_pricing_gas_price,
        ));
    }

    pub(crate) fn tx_fee_context(&self) -> Option<ArbitrumTxFeeContext> {
        self.tx_fee_context
    }

    pub(crate) fn set_tx_tip_recipient(&mut self, recipient: Address) -> bool {
        let Some(context) = self.tx_fee_context.as_mut() else {
            return false;
        };
        context.set_tip_recipient(recipient);
        true
    }

    pub(crate) fn clear_tx_fee_context(&mut self) {
        self.tx_fee_context = None;
    }

    pub fn set_current_poster_charge(&mut self, charge: ArbPosterCharge) {
        self.current_poster_charge = Some(charge);
    }

    pub fn current_poster_charge(&self) -> Option<ArbPosterCharge> {
        self.current_poster_charge
    }

    pub fn clear_current_poster_charge(&mut self) {
        self.current_poster_charge = None;
    }

    pub fn set_current_arbos_version(&mut self, arbos_version: u64) {
        self.current_arbos_version = arbos_version;
    }

    pub fn current_arbos_version(&self) -> u64 {
        self.current_arbos_version
    }

    pub fn set_ape_yield(&mut self, ape_yield: bool) {
        self.ape_yield = ape_yield;
    }

    /// ApeChain native yield is enabled for this execution.
    pub fn ape_yield(&self) -> bool {
        self.ape_yield
    }

    pub(crate) fn begin_multi_gas(&mut self, arbos_version: u64, intrinsic: ArbMultiGas) {
        self.multi_gas_arbos_version = (arbos_version >= 60).then_some(arbos_version);
        self.multi_gas = if self.multi_gas_arbos_version.is_some() {
            intrinsic
        } else {
            ArbMultiGas::default()
        };
        self.multi_gas_unattributed = 0;
    }

    pub(crate) fn clear_multi_gas(&mut self) {
        self.multi_gas_arbos_version = None;
        self.multi_gas = ArbMultiGas::default();
        self.multi_gas_unattributed = 0;
    }

    pub(crate) fn multi_gas_arbos_version(&self) -> Option<u64> {
        self.multi_gas_arbos_version
    }

    pub(crate) fn multi_gas(&self) -> ArbMultiGas {
        self.multi_gas
    }

    pub(crate) fn restore_multi_gas(&mut self, multi_gas: ArbMultiGas) {
        self.multi_gas = multi_gas;
    }

    pub(crate) fn multi_gas_total(&self) -> u64 {
        self.multi_gas.total()
    }

    pub(crate) fn record_multi_gas(&mut self, resource: ArbResourceKind, amount: u64) {
        if self.multi_gas_arbos_version.is_some() {
            self.multi_gas.record(resource, amount);
        }
    }

    pub(crate) fn record_multi_gas_cost(&mut self, cost: ArbMultiGas) {
        if self.multi_gas_arbos_version.is_some() {
            self.multi_gas.add(cost);
        }
    }

    pub(crate) fn leave_multi_gas_unattributed(&mut self, amount: u64) {
        if self.multi_gas_arbos_version.is_some() {
            self.multi_gas_unattributed = self.multi_gas_unattributed.saturating_add(amount);
        }
    }

    pub(crate) fn attribute_wasm_computation(
        &mut self,
        starting_multi_gas: u64,
        starting_gas: u64,
        remaining_gas: u64,
    ) {
        if self.multi_gas_arbos_version.is_none() {
            return;
        }
        let used_gas = starting_gas.saturating_sub(remaining_gas);
        let accounted_gas = self.multi_gas.total().saturating_sub(starting_multi_gas);
        self.multi_gas.record(
            ArbResourceKind::WasmComputation,
            used_gas.saturating_sub(accounted_gas),
        );
    }

    pub(crate) fn finalize_multi_gas(&mut self, gross_gas_used: u64) {
        if self.multi_gas_arbos_version.is_none() {
            return;
        }
        let accounted_gas = gross_gas_used.saturating_sub(self.multi_gas_unattributed);
        let residual = accounted_gas.saturating_sub(self.multi_gas.total());
        self.multi_gas
            .record(ArbResourceKind::Computation, residual);
    }

    pub fn set_current_call(&mut self, depth: usize, callers_caller: Address) {
        self.current_call = ArbitrumCallContext {
            depth,
            callers_caller,
        };
    }

    pub fn current_call(&self) -> ArbitrumCallContext {
        self.current_call
    }

    pub fn insert_activated_wasm_module(&mut self, module_hash: B256, module: Bytes) {
        self.activated_wasm_modules.insert(module_hash, module);
    }

    pub fn activated_wasm_module(&self, module_hash: B256) -> Option<&Bytes> {
        self.activated_wasm_modules.get(&module_hash)
    }

    /// Inserts `code_hash`, returning true when it was already present. This is
    /// deliberately outside revm's journal: a reverted/OOG child still warms a
    /// later Stylus call in the same transaction, matching Nitro.
    pub fn insert_recent_wasm(&mut self, code_hash: B256, retain: u16) -> bool {
        self.recent_wasms.insert(code_hash, retain)
    }

    pub fn stylus_pages_open(&self) -> u16 {
        self.stylus_pages_open
    }

    pub fn stylus_pages_ever(&self) -> u16 {
        self.stylus_pages_ever
    }

    pub fn set_stylus_pages_open(&mut self, pages: u16) {
        self.stylus_pages_open = pages;
        self.stylus_pages_ever = self.stylus_pages_ever.max(pages);
    }

    pub fn remaining_stylus_page_limit(&self, page_limit: u16) -> u16 {
        page_limit.saturating_sub(self.stylus_pages_open)
    }

    /// Tracks every open non-DELEGATECALL/CALLCODE contract frame, matching
    /// nitro's per-transaction `TxProcessor.Programs` counter.
    pub fn enter_contract_frame(&mut self, address: Address) {
        *self.open_contract_frames.entry(address).or_insert(0) += 1;
    }

    pub fn exit_contract_frame(&mut self, address: Address) {
        if let Some(open) = self.open_contract_frames.get_mut(&address) {
            *open = open.saturating_sub(1);
            if *open == 0 {
                self.open_contract_frames.remove(&address);
            }
        }
    }

    /// nitro `reentrant := p.Programs[acting] > 1` (`tx_processor.go:139`). The
    /// current frame has already been counted when Stylus execution begins.
    pub fn contract_is_reentrant(&self, address: Address) -> bool {
        self.open_contract_frames
            .get(&address)
            .is_some_and(|open| *open > 1)
    }

    pub fn open_contract_frame_count(&self, address: Address) -> u32 {
        self.open_contract_frames
            .get(&address)
            .copied()
            .unwrap_or_default()
    }

    pub fn clear_open_contract_frames(&mut self) {
        self.open_contract_frames.clear();
    }

    pub(crate) fn schedule_retryable(&mut self, retryable: ArbitrumRetryTx) {
        self.scheduled_retryables.push_back(retryable);
    }

    pub fn take_scheduled_retryables(&mut self) -> VecDeque<ArbitrumRetryTx> {
        core::mem::take(&mut self.scheduled_retryables)
    }

    pub(crate) fn clear_scheduled_retryables(&mut self) {
        self.scheduled_retryables.clear();
    }

    /// Resets all transaction-scoped state while preserving block-level settings
    /// (`current_l2_block_number`, `current_l2_basefee`, `current_arbos_version`,
    /// `ape_yield`) so a single [`super::ArbitrumEvm`] can execute independent
    /// read-only calls in a multicall without cross-call leakage.
    pub fn reset_for_next_tx(&mut self) {
        self.current_call = ArbitrumCallContext::default();
        self.classic_frames.clear();
        self.tx_fee_context = None;
        self.current_poster_charge = None;
        self.clear_multi_gas();
        self.activated_wasm_modules.clear();
        self.recent_wasms.clear();
        self.stylus_pages_open = 0;
        self.stylus_pages_ever = 0;
        self.open_contract_frames.clear();
        self.scheduled_retryables.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_contract_frames_answer_the_reentrancy_question() {
        let mut context = ArbitrumExecutionContext::default();
        let program = Address::with_last_byte(7);

        assert!(!context.contract_is_reentrant(program));
        context.enter_contract_frame(program);
        assert!(!context.contract_is_reentrant(program));
        context.enter_contract_frame(program);
        assert!(context.contract_is_reentrant(program));

        context.exit_contract_frame(program);
        assert!(!context.contract_is_reentrant(program));
        assert_eq!(context.open_contract_frame_count(program), 1);
        context.exit_contract_frame(program);
        assert_eq!(context.open_contract_frame_count(program), 0);

        // An unbalanced exit must not underflow into a permanently-open frame.
        context.exit_contract_frame(program);
        assert_eq!(context.open_contract_frame_count(program), 0);

        context.enter_contract_frame(program);
        context.clear_open_contract_frames();
        assert_eq!(context.open_contract_frame_count(program), 0);
    }

    #[test]
    fn recent_wasms_matches_nitro_lru_recency_and_eviction() {
        let mut context = ArbitrumExecutionContext::default();
        let first = B256::from([1; 32]);
        let second = B256::from([2; 32]);
        let third = B256::from([3; 32]);

        assert!(!context.insert_recent_wasm(first, 2));
        assert!(!context.insert_recent_wasm(second, 2));
        assert!(context.insert_recent_wasm(first, 2));
        assert!(!context.insert_recent_wasm(third, 2));
        assert!(!context.insert_recent_wasm(second, 2), "second was LRU");
    }

    #[test]
    fn recent_wasms_clamps_zero_capacity_and_freezes_first_size() {
        let mut zero = ArbitrumExecutionContext::default();
        let first = B256::from([1; 32]);
        assert!(!zero.insert_recent_wasm(first, 0));
        assert!(zero.insert_recent_wasm(first, 0));

        let mut fixed = ArbitrumExecutionContext::default();
        let second = B256::from([2; 32]);
        assert!(!fixed.insert_recent_wasm(first, 1));
        assert!(!fixed.insert_recent_wasm(second, 100));
        assert!(!fixed.insert_recent_wasm(first, 100));
    }
}
