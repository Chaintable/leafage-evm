use alloy::primitives::keccak256;
use anyhow::Context;
use leafage_evm_storage::to_normalize_state_key;
use leafage_evm_types::{Address, BlockStorageDiff, H256, KECCAK256_EMPTY, U256};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

const PROFILE_VERSION: u32 = 2;
const NATIVE_ADDRESS: [u8; 20] = [0xee; 20];
const RETAINED_ACCOUNTS: usize = 16_384;
const PRUNE_ACCOUNTS_AT: usize = RETAINED_ACCOUNTS * 2;
const RETAINED_SLOTS: usize = 16_384;
const PRUNE_SLOTS_AT: usize = RETAINED_SLOTS * 2;
const MAX_PROFILE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DIFF_NEW_ACCOUNTS_PER_BLOCK: usize = 64;
const MAX_DIFF_OWNERS_PER_BLOCK: usize = 128;
const MAX_DIFF_SLOTS_PER_BLOCK: usize = 256;
const MAX_RPC_BATCH_PER_TURN: usize = 64;
const MAX_DIFF_BATCH_PER_TURN: usize = 32;
const INITIAL_FLUSH_DELAY: Duration = Duration::from_secs(15);
const PERIODIC_FLUSH_INTERVAL: Duration = Duration::from_secs(60);
const DECAY_HALF_LIFE_SECS: u64 = 1_800;
const DECAY_BLOCKS_INTERVAL: u64 = 4_800;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default)]
pub struct CollectorStats {
    pub loaded_from_disk: bool,
    pub account_count: usize,
    pub raw_address_count: usize,
    pub slot_count: usize,
}

#[derive(Clone, Debug, Default)]
pub struct WarmupPlan {
    pub account_keys: Vec<H256>,
    pub raw_accounts: Vec<Address>,
    pub slot_keys: Vec<(H256, H256)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedProfile {
    #[serde(default = "default_v1")]
    version: u32,
    #[serde(default)]
    saved_at: u64,
    /// Deserialized when migrating a legacy v1 `{ "tokens": [...] }` seed file
    /// (retaining up to `RETAINED_ACCOUNTS` = `16,384` valid addresses); omitted
    /// when writing v2 `hotspots.json`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tokens: Vec<Address>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    accounts: Vec<PersistedAccount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    slots: Vec<PersistedSlot>,
}

fn default_v1() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAccount {
    key: H256,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    addr: Option<Address>,
    #[serde(default)]
    rpc: u32,
    #[serde(default)]
    write: u32,
    #[serde(default)]
    ts: u64,
}

/// Compact indexed slot tuple: `(account_idx_in_accounts, slot_key, rpc_score, write_score, last_seen_ts)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSlot(usize, H256, u32, u32, u64);

#[derive(Debug, Clone)]
struct AccountEntry {
    raw_addr: Option<Address>,
    rpc_score: u32,
    write_score: u32,
    last_seen_s: u64,
}

#[derive(Debug, Clone, Copy)]
struct SlotEntry {
    rpc_score: u32,
    write_score: u32,
    last_seen_s: u64,
}

struct CompactBlockDiff {
    block_number: u64,
    new_accounts: Vec<H256>,
    touched_owners: Vec<H256>,
    slots: Vec<(H256, H256)>,
}

impl CompactBlockDiff {
    fn from_diff(block_number: u64, diff: &BlockStorageDiff) -> Option<Self> {
        let mut new_accounts = Vec::new();
        for acc in &diff.new_accounts {
            if !acc.code_hash.is_zero()
                && acc.code_hash != KECCAK256_EMPTY
                && !acc.address.is_zero()
            {
                new_accounts.push(acc.address);
                if new_accounts.len() >= MAX_DIFF_NEW_ACCOUNTS_PER_BLOCK {
                    break;
                }
            }
        }

        let mut touched_owners = Vec::new();
        let mut slots = Vec::new();
        for storage_diff in &diff.storage_diffs {
            if storage_diff.diffs.is_empty() || storage_diff.address.is_zero() {
                continue;
            }
            if touched_owners.len() < MAX_DIFF_OWNERS_PER_BLOCK {
                touched_owners.push(storage_diff.address);
            }
            let rem = MAX_DIFF_SLOTS_PER_BLOCK.saturating_sub(slots.len());
            if rem > 0 {
                for pair in storage_diff.diffs.iter().take(rem.min(32)) {
                    slots.push((storage_diff.address, pair.index));
                }
            }
            if touched_owners.len() >= MAX_DIFF_OWNERS_PER_BLOCK
                && slots.len() >= MAX_DIFF_SLOTS_PER_BLOCK
            {
                break;
            }
        }

        if new_accounts.is_empty() && touched_owners.is_empty() && slots.is_empty() {
            None
        } else {
            Some(Self {
                block_number,
                new_accounts,
                touched_owners,
                slots,
            })
        }
    }
}

enum RpcEvent {
    Call(Address),
    CodeRead(Address),
    StorageRead {
        address: Address,
        raw_slot: H256,
        normalize_state_key: bool,
    },
    StorageBatch {
        code_addrs: Vec<Address>,
        storage_keys: Vec<(Address, H256)>,
        normalize_state_key: bool,
    },
    SampledExecution {
        contracts: Vec<Address>,
        slots: Vec<(Address, U256, bool)>,
        normalize_state_key: bool,
    },
}

enum ControlEvent {
    HashedHotKeys {
        accounts: Vec<(H256, u32)>,
        slots: Vec<((H256, H256), u32)>,
        reply: oneshot::Sender<()>,
    },
    ResolvedImpls {
        addresses: Vec<Address>,
        reply: oneshot::Sender<()>,
    },
    BuildPlan {
        tail_diffs: Vec<(u64, Arc<BlockStorageDiff>)>,
        max_accounts: usize,
        max_slots: usize,
        reply: oneshot::Sender<WarmupPlan>,
    },
}

struct SharedCounters {
    loaded_from_disk: AtomicBool,
    closed: AtomicBool,
    account_count: AtomicUsize,
    raw_address_count: AtomicUsize,
    slot_count: AtomicUsize,
    sample_seq: AtomicU64,
}

struct CollectorSenders {
    rpc_tx: mpsc::Sender<RpcEvent>,
    diff_tx: mpsc::Sender<CompactBlockDiff>,
    ctrl_tx: mpsc::Sender<ControlEvent>,
}

#[derive(Clone)]
pub struct HotspotCollector {
    senders: Arc<RwLock<Option<CollectorSenders>>>,
    counters: Arc<SharedCounters>,
    actor_join: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<Result<(), String>>>>>,
    shutdown_res: Arc<tokio::sync::OnceCell<Result<(), String>>>,
}

#[inline]
pub fn hash_account_address(address: &Address) -> H256 {
    keccak256(address.as_slice())
}

#[inline]
pub fn hash_storage_slot_u256(slot: U256, normalize_state_key: bool) -> H256 {
    let bytes = if normalize_state_key {
        to_normalize_state_key(slot)
    } else {
        slot.to_be_bytes()
    };
    keccak256(bytes)
}

#[inline]
pub fn hash_storage_slot_b256(slot: H256, normalize_state_key: bool) -> H256 {
    if normalize_state_key {
        let mut bytes: [u8; 32] = slot.into();
        bytes[0] &= 0xfe;
        keccak256(bytes)
    } else {
        keccak256(slot.as_slice())
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[inline]
fn is_valid_target(addr: &Address) -> bool {
    !addr.is_zero() && addr.as_slice() != &NATIVE_ADDRESS
}

#[inline]
fn shift_decay(val: u32, steps: u32) -> u32 {
    if steps == 0 {
        val
    } else if steps >= 32 {
        0
    } else {
        val >> steps
    }
}

struct CollectorState {
    file_path: PathBuf,
    accounts: HashMap<H256, AccountEntry>,
    slots: HashMap<(H256, H256), SlotEntry>,
    raw_address_count: usize,
    loaded_from_disk: bool,
    /// Set when an existing file on disk is unreadable, malformed, or written by
    /// a newer unsupported schema version (`> 2`) so we never destructively clobber it.
    preserve_existing_file: bool,
    dirty: bool,
    first_dirty_written: bool,
    last_decay_s: u64,
    blocks_since_decay: u64,
    last_committed_block: u64,
    counters: Arc<SharedCounters>,
}

impl CollectorState {
    fn new(file_path: PathBuf, counters: Arc<SharedCounters>) -> Self {
        let now = unix_now_secs();
        Self {
            file_path,
            accounts: HashMap::new(),
            slots: HashMap::new(),
            raw_address_count: 0,
            loaded_from_disk: false,
            preserve_existing_file: false,
            dirty: false,
            first_dirty_written: false,
            last_decay_s: now,
            blocks_since_decay: 0,
            last_committed_block: 0,
            counters,
        }
    }

    fn load_from_str(&mut self, source_path: &Path, content: &str, is_legacy_fallback: bool) {
        let raw_val: serde_json::Value = match serde_json::from_str(content) {
            Ok(v) => v,
            Err(err) => {
                if is_legacy_fallback {
                    warn!(
                        target: "hotspot_collector",
                        "ignoring malformed legacy hotspot seed {:?}: {}",
                        source_path,
                        err
                    );
                } else {
                    warn!(
                        target: "hotspot_collector",
                        "preserving malformed hotspot profile {:?} without overwriting: {}",
                        source_path,
                        err
                    );
                    self.preserve_existing_file = true;
                }
                return;
            }
        };

        let file_version = raw_val.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
        let now = unix_now_secs();

        if file_version == 0 || file_version > PROFILE_VERSION as u64 {
            if is_legacy_fallback {
                warn!(
                    target: "hotspot_collector",
                    version = file_version,
                    "seeding tokens array from unsupported legacy profile version at {:?}",
                    source_path
                );
            } else {
                warn!(
                    target: "hotspot_collector",
                    version = file_version,
                    "preserving unsupported hotspot profile version at {:?} in read-only mode",
                    source_path
                );
                self.preserve_existing_file = true;
            }
            if let Some(tokens) = raw_val.get("tokens").and_then(|t| t.as_array()) {
                for item in tokens.iter().take(RETAINED_ACCOUNTS) {
                    if let Ok(addr) = serde_json::from_value::<Address>(item.clone()) {
                        if is_valid_target(&addr) {
                            let _ = self.insert_initial_raw_account(addr, 4, 0, now);
                        }
                    }
                }
            }
            self.loaded_from_disk = !self.accounts.is_empty();
            if is_legacy_fallback && self.loaded_from_disk {
                self.dirty = true;
            }
            self.counters
                .loaded_from_disk
                .store(self.loaded_from_disk, Ordering::Release);
            self.publish_counts();
            return;
        }

        let parsed: PersistedProfile = match serde_json::from_value(raw_val) {
            Ok(p) => p,
            Err(err) => {
                if is_legacy_fallback {
                    warn!(
                        target: "hotspot_collector",
                        "ignoring undecodable legacy hotspot seed {:?}: {}",
                        source_path,
                        err
                    );
                } else {
                    warn!(
                        target: "hotspot_collector",
                        "preserving undecodable hotspot profile {:?}: {}",
                        source_path,
                        err
                    );
                    self.preserve_existing_file = true;
                }
                return;
            }
        };

        let elapsed_halvings = if parsed.saved_at > 0 && now > parsed.saved_at {
            ((now - parsed.saved_at) / DECAY_HALF_LIFE_SECS).min(32) as u32
        } else {
            0
        };

        let mut index_to_key: Vec<Option<H256>> = Vec::with_capacity(parsed.accounts.len());
        for row in parsed.accounts.into_iter().take(PRUNE_ACCOUNTS_AT) {
            if row.key.is_zero() {
                index_to_key.push(None);
                continue;
            }
            if let Some(addr) = row.addr {
                if !is_valid_target(&addr) || hash_account_address(&addr) != row.key {
                    index_to_key.push(None);
                    continue;
                }
            }
            let rpc = shift_decay(row.rpc, elapsed_halvings);
            let write = shift_decay(row.write, elapsed_halvings);
            index_to_key.push(Some(row.key));
            if rpc == 0 && write == 0 && row.addr.is_none() {
                continue;
            }
            let entry = self.accounts.entry(row.key).or_insert(AccountEntry {
                raw_addr: None,
                rpc_score: 0,
                write_score: 0,
                last_seen_s: row.ts.min(now),
            });
            if entry.raw_addr.is_none() && row.addr.is_some() {
                entry.raw_addr = row.addr;
                self.raw_address_count += 1;
            }
            entry.rpc_score = entry.rpc_score.saturating_add(rpc);
            entry.write_score = entry.write_score.saturating_add(write);
            entry.last_seen_s = entry.last_seen_s.max(row.ts.min(now));
        }

        let token_ts = if parsed.saved_at > 0 {
            parsed.saved_at.min(now)
        } else {
            now
        };
        for addr in parsed.tokens.into_iter().take(RETAINED_ACCOUNTS) {
            if !is_valid_target(&addr) {
                continue;
            }
            let key = hash_account_address(&addr);
            if let Some(existing) = self.accounts.get_mut(&key) {
                if existing.raw_addr.is_none() {
                    existing.raw_addr = Some(addr);
                    self.raw_address_count += 1;
                }
                if parsed.version == 1 && existing.rpc_score == 0 && existing.write_score == 0 {
                    existing.rpc_score = 4;
                }
            } else if self.accounts.len() < RETAINED_ACCOUNTS {
                let seed_rpc = if parsed.version == 1 {
                    4
                } else {
                    shift_decay(4, elapsed_halvings).max(1)
                };
                let _ = self.insert_initial_raw_account(addr, seed_rpc, 0, token_ts);
            }
        }

        for PersistedSlot(owner_idx, slot_key, rpc, write, ts) in
            parsed.slots.into_iter().take(PRUNE_SLOTS_AT)
        {
            let Some(Some(addr_key)) = index_to_key.get(owner_idx).copied() else {
                continue;
            };
            let d_rpc = shift_decay(rpc, elapsed_halvings);
            let d_write = shift_decay(write, elapsed_halvings);
            if d_rpc == 0 && d_write == 0 {
                continue;
            }
            if !self.accounts.contains_key(&addr_key) {
                self.accounts.insert(
                    addr_key,
                    AccountEntry {
                        raw_addr: None,
                        rpc_score: d_rpc.min(1),
                        write_score: d_write.max(1),
                        last_seen_s: ts.min(now),
                    },
                );
            }
            let entry = self.slots.entry((addr_key, slot_key)).or_insert(SlotEntry {
                rpc_score: 0,
                write_score: 0,
                last_seen_s: ts.min(now),
            });
            entry.rpc_score = entry.rpc_score.saturating_add(d_rpc);
            entry.write_score = entry.write_score.saturating_add(d_write);
            entry.last_seen_s = entry.last_seen_s.max(ts.min(now));
        }

        self.maybe_prune();
        self.loaded_from_disk = !self.accounts.is_empty() || !self.slots.is_empty();
        if is_legacy_fallback && self.loaded_from_disk {
            self.dirty = true;
        }
        self.counters
            .loaded_from_disk
            .store(self.loaded_from_disk, Ordering::Release);
        self.publish_counts();
        info!(
            target: "hotspot_collector",
            version = parsed.version,
            legacy_seed = is_legacy_fallback,
            accounts = self.accounts.len(),
            raw_addresses = self.raw_address_count,
            slots = self.slots.len(),
            "loaded local hotspot profile from {:?}",
            source_path
        );
    }

    fn insert_initial_raw_account(
        &mut self,
        addr: Address,
        rpc_score: u32,
        write_score: u32,
        ts: u64,
    ) -> H256 {
        let key = hash_account_address(&addr);
        let entry = self.accounts.entry(key).or_insert(AccountEntry {
            raw_addr: None,
            rpc_score: 0,
            write_score: 0,
            last_seen_s: ts,
        });
        if entry.raw_addr.is_none() {
            entry.raw_addr = Some(addr);
            self.raw_address_count += 1;
        }
        entry.rpc_score = entry.rpc_score.max(rpc_score);
        entry.write_score = entry.write_score.max(write_score);
        entry.last_seen_s = entry.last_seen_s.max(ts);
        key
    }

    #[inline]
    fn publish_counts(&self) {
        self.counters
            .account_count
            .store(self.accounts.len(), Ordering::Relaxed);
        self.counters
            .raw_address_count
            .store(self.raw_address_count, Ordering::Relaxed);
        self.counters
            .slot_count
            .store(self.slots.len(), Ordering::Relaxed);
    }

    fn touch_raw_account(
        &mut self,
        addr: Address,
        rpc_delta: u32,
        write_delta: u32,
        now: u64,
    ) -> Option<H256> {
        if !is_valid_target(&addr) {
            return None;
        }
        let key = hash_account_address(&addr);
        let entry = self.accounts.entry(key).or_insert(AccountEntry {
            raw_addr: None,
            rpc_score: 0,
            write_score: 0,
            last_seen_s: now,
        });
        if entry.raw_addr.is_none() {
            entry.raw_addr = Some(addr);
            self.raw_address_count += 1;
        }
        entry.rpc_score = entry.rpc_score.saturating_add(rpc_delta);
        entry.write_score = entry.write_score.saturating_add(write_delta);
        entry.last_seen_s = now;
        self.dirty = true;
        Some(key)
    }

    fn touch_hashed_account(&mut self, key: H256, write_delta: u32, now: u64) {
        if key.is_zero() {
            return;
        }
        let entry = self.accounts.entry(key).or_insert(AccountEntry {
            raw_addr: None,
            rpc_score: 0,
            write_score: 0,
            last_seen_s: now,
        });
        entry.write_score = entry.write_score.saturating_add(write_delta);
        entry.last_seen_s = now;
        self.dirty = true;
    }

    fn touch_slot(
        &mut self,
        addr_key: H256,
        slot_key: H256,
        rpc_delta: u32,
        write_delta: u32,
        now: u64,
    ) {
        if addr_key.is_zero() {
            return;
        }
        let entry = self.slots.entry((addr_key, slot_key)).or_insert(SlotEntry {
            rpc_score: 0,
            write_score: 0,
            last_seen_s: now,
        });
        entry.rpc_score = entry.rpc_score.saturating_add(rpc_delta);
        entry.write_score = entry.write_score.saturating_add(write_delta);
        entry.last_seen_s = now;
        self.dirty = true;
    }

    fn apply_rpc_event(&mut self, ev: RpcEvent) {
        let now = unix_now_secs();
        self.maybe_decay_by_time(now);
        match ev {
            RpcEvent::Call(to) => {
                self.touch_raw_account(to, 4, 0, now);
            }
            RpcEvent::CodeRead(addr) => {
                self.touch_raw_account(addr, 3, 0, now);
            }
            RpcEvent::StorageRead {
                address,
                raw_slot,
                normalize_state_key,
            } => {
                if let Some(addr_key) = self.touch_raw_account(address, 3, 0, now) {
                    let slot_key = hash_storage_slot_b256(raw_slot, normalize_state_key);
                    self.touch_slot(addr_key, slot_key, 4, 0, now);
                }
            }
            RpcEvent::StorageBatch {
                code_addrs,
                storage_keys,
                normalize_state_key,
            } => {
                for addr in code_addrs {
                    self.touch_raw_account(addr, 2, 0, now);
                }
                for (address, raw_slot) in storage_keys {
                    if let Some(addr_key) = self.touch_raw_account(address, 2, 0, now) {
                        let slot_key = hash_storage_slot_b256(raw_slot, normalize_state_key);
                        self.touch_slot(addr_key, slot_key, 3, 0, now);
                    }
                }
            }
            RpcEvent::SampledExecution {
                contracts,
                slots,
                normalize_state_key,
            } => {
                for addr in contracts {
                    self.touch_raw_account(addr, 3, 0, now);
                }
                for (addr, slot_u256, is_nonzero) in slots {
                    let slot_weight = if is_nonzero { 6 } else { 1 };
                    let acct_weight = if is_nonzero { 2 } else { 1 };
                    if let Some(addr_key) = self.touch_raw_account(addr, acct_weight, 0, now) {
                        let slot_key = hash_storage_slot_u256(slot_u256, normalize_state_key);
                        self.touch_slot(addr_key, slot_key, slot_weight, 0, now);
                    }
                }
            }
        }
        self.maybe_prune();
        self.publish_counts();
    }

    fn apply_compact_diff(&mut self, diff: CompactBlockDiff) {
        if diff.block_number > 0 && diff.block_number <= self.last_committed_block {
            return;
        }
        if diff.block_number > 0 {
            self.last_committed_block = diff.block_number;
        }
        let now = unix_now_secs();
        self.maybe_decay_by_time(now);
        self.blocks_since_decay += 1;
        if self.blocks_since_decay >= DECAY_BLOCKS_INTERVAL {
            self.decay_scores_by(1);
            self.blocks_since_decay = 0;
            self.last_decay_s = now;
        }

        for addr_key in diff.new_accounts {
            self.touch_hashed_account(addr_key, 2, now);
        }
        for owner_key in diff.touched_owners {
            self.touch_hashed_account(owner_key, 1, now);
        }
        for (owner_key, slot_key) in diff.slots {
            self.touch_slot(owner_key, slot_key, 0, 1, now);
        }

        self.maybe_prune();
        self.publish_counts();
    }

    fn apply_hashed_hot_keys(&mut self, accounts: &[(H256, u32)], slots: &[((H256, H256), u32)]) {
        let now = unix_now_secs();
        self.maybe_decay_by_time(now);
        for &(addr_key, touches) in accounts {
            self.touch_hashed_account(addr_key, touches.max(1), now);
        }
        for &((addr_key, slot_key), touches) in slots {
            if !self.accounts.contains_key(&addr_key) {
                self.touch_hashed_account(addr_key, 1, now);
            }
            self.touch_slot(addr_key, slot_key, 0, touches.max(1), now);
        }
        self.maybe_prune();
        self.publish_counts();
    }

    fn apply_resolved_impls(&mut self, addrs: Vec<Address>) {
        let now = unix_now_secs();
        self.maybe_decay_by_time(now);
        for addr in addrs {
            self.touch_raw_account(addr, 0, 4, now);
        }
        self.maybe_prune();
        self.publish_counts();
    }

    fn maybe_decay_by_time(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.last_decay_s);
        if elapsed >= DECAY_HALF_LIFE_SECS {
            let steps = (elapsed / DECAY_HALF_LIFE_SECS).min(32) as u32;
            self.decay_scores_by(steps);
            self.last_decay_s = if steps >= 32 {
                now
            } else {
                self.last_decay_s
                    .saturating_add((steps as u64) * DECAY_HALF_LIFE_SECS)
                    .min(now)
            };
            self.blocks_since_decay = 0;
        }
    }

    fn decay_scores_by(&mut self, steps: u32) {
        if steps == 0 {
            return;
        }
        let mut raw_count = 0usize;
        self.accounts.retain(|_, entry| {
            entry.rpc_score = shift_decay(entry.rpc_score, steps);
            entry.write_score = shift_decay(entry.write_score, steps);
            let keep = entry.rpc_score > 0 || entry.write_score > 0;
            if keep && entry.raw_addr.is_some() {
                raw_count += 1;
            }
            keep
        });
        self.raw_address_count = raw_count;

        self.slots.retain(|_, entry| {
            entry.rpc_score = shift_decay(entry.rpc_score, steps);
            entry.write_score = shift_decay(entry.write_score, steps);
            entry.rpc_score > 0 || entry.write_score > 0
        });
    }

    #[inline]
    fn account_rank_tuple(e: &AccountEntry) -> (u64, bool, u64) {
        let score = (e.rpc_score as u64) * 8 + (e.write_score as u64);
        (score, e.raw_addr.is_some(), e.last_seen_s)
    }

    #[inline]
    fn slot_rank_tuple(e: &SlotEntry) -> (u64, u64) {
        let score = (e.rpc_score as u64) * 8 + (e.write_score as u64);
        (score, e.last_seen_s)
    }

    fn maybe_prune(&mut self) {
        if self.slots.len() >= PRUNE_SLOTS_AT {
            let mut items: Vec<((H256, H256), SlotEntry)> = self.slots.drain().collect();
            let cmp = |a: &((H256, H256), SlotEntry), b: &((H256, H256), SlotEntry)| {
                Self::slot_rank_tuple(&b.1)
                    .cmp(&Self::slot_rank_tuple(&a.1))
                    .then_with(|| a.0.cmp(&b.0))
            };
            items.select_nth_unstable_by(RETAINED_SLOTS, cmp);
            items.truncate(RETAINED_SLOTS);
            self.slots.extend(items);
        }

        if self.accounts.len() >= PRUNE_ACCOUNTS_AT {
            let mut items: Vec<(H256, AccountEntry)> = self.accounts.drain().collect();
            let cmp = |a: &(H256, AccountEntry), b: &(H256, AccountEntry)| {
                Self::account_rank_tuple(&b.1)
                    .cmp(&Self::account_rank_tuple(&a.1))
                    .then_with(|| a.0.cmp(&b.0))
            };
            items.select_nth_unstable_by(RETAINED_ACCOUNTS, cmp);
            items.truncate(RETAINED_ACCOUNTS);
            self.raw_address_count = items.iter().filter(|(_, e)| e.raw_addr.is_some()).count();
            self.accounts.extend(items);
        }
    }

    fn build_warmup_plan(
        &mut self,
        tail_diffs: &[(u64, Arc<BlockStorageDiff>)],
        max_accounts: usize,
        max_slots: usize,
    ) -> WarmupPlan {
        let now = unix_now_secs();
        self.maybe_decay_by_time(now);

        let mut acct_overlay: HashMap<H256, (u32, u32, Option<Address>, u64)> = self
            .accounts
            .iter()
            .map(|(&k, e)| (k, (e.rpc_score, e.write_score, e.raw_addr, e.last_seen_s)))
            .collect();
        let mut slot_overlay: HashMap<(H256, H256), (u32, u32, u64)> = self
            .slots
            .iter()
            .map(|(&k, e)| (k, (e.rpc_score, e.write_score, e.last_seen_s)))
            .collect();

        for &(block_num, ref diff) in tail_diffs {
            if block_num > 0 && block_num <= self.last_committed_block {
                continue;
            }
            for acc in diff
                .new_accounts
                .iter()
                .take(MAX_DIFF_NEW_ACCOUNTS_PER_BLOCK)
            {
                if !acc.code_hash.is_zero()
                    && acc.code_hash != KECCAK256_EMPTY
                    && !acc.address.is_zero()
                    && (acct_overlay.len() < PRUNE_ACCOUNTS_AT
                        || acct_overlay.contains_key(&acc.address))
                {
                    let e = acct_overlay.entry(acc.address).or_insert((0, 0, None, now));
                    e.1 = e.1.saturating_add(2);
                    e.3 = now;
                }
            }
            let mut budget = MAX_DIFF_SLOTS_PER_BLOCK;
            for sd in diff.storage_diffs.iter().take(MAX_DIFF_OWNERS_PER_BLOCK) {
                if sd.diffs.is_empty() || sd.address.is_zero() {
                    continue;
                }
                if acct_overlay.len() < PRUNE_ACCOUNTS_AT || acct_overlay.contains_key(&sd.address)
                {
                    let ae = acct_overlay.entry(sd.address).or_insert((0, 0, None, now));
                    ae.1 = ae.1.saturating_add(1);
                    ae.3 = now;
                }
                for pair in sd.diffs.iter().take(budget.min(32)) {
                    if slot_overlay.len() < PRUNE_SLOTS_AT
                        || slot_overlay.contains_key(&(sd.address, pair.index))
                    {
                        let se = slot_overlay
                            .entry((sd.address, pair.index))
                            .or_insert((0, 0, now));
                        se.1 = se.1.saturating_add(1);
                        se.2 = now;
                    }
                    budget = budget.saturating_sub(1);
                    if budget == 0 {
                        break;
                    }
                }
            }
        }

        let total_accounts = acct_overlay.len();
        let (account_keys, raw_accounts) = if max_accounts > 0 && !acct_overlay.is_empty() {
            let mut rpc_items = Vec::new();
            let mut write_items = Vec::new();
            for (k, (rpc, wr, raw_addr, ts)) in acct_overlay {
                if rpc > 0 {
                    rpc_items.push((k, (rpc as u64) * 8 + wr as u64, raw_addr, ts));
                } else {
                    write_items.push((k, wr as u64, raw_addr, ts));
                }
            }
            let cmp = |a: &(H256, u64, Option<Address>, u64),
                       b: &(H256, u64, Option<Address>, u64)| {
                b.1.cmp(&a.1)
                    .then_with(|| b.2.is_some().cmp(&a.2.is_some()))
                    .then_with(|| b.3.cmp(&a.3))
                    .then_with(|| a.0.cmp(&b.0))
            };
            rpc_items.sort_unstable_by(cmp);
            write_items.sort_unstable_by(cmp);

            let rpc_quota = if write_items.is_empty() {
                max_accounts
            } else {
                (max_accounts * 3 / 4).max(1)
            };
            let mut keys = Vec::with_capacity(max_accounts.min(total_accounts));
            let mut raws = Vec::new();
            let rpc_taken = rpc_items.len().min(rpc_quota);
            for item in &rpc_items[..rpc_taken] {
                keys.push(item.0);
                if let Some(addr) = item.2 {
                    raws.push(addr);
                }
            }
            let rem = max_accounts.saturating_sub(keys.len());
            let wr_taken = write_items.len().min(rem);
            for item in &write_items[..wr_taken] {
                keys.push(item.0);
                if let Some(addr) = item.2 {
                    raws.push(addr);
                }
            }
            if keys.len() < max_accounts && rpc_taken < rpc_items.len() {
                let extra = (max_accounts - keys.len()).min(rpc_items.len() - rpc_taken);
                for item in &rpc_items[rpc_taken..rpc_taken + extra] {
                    keys.push(item.0);
                    if let Some(addr) = item.2 {
                        raws.push(addr);
                    }
                }
            }
            (keys, raws)
        } else {
            (Vec::new(), Vec::new())
        };

        let slot_keys = if max_slots > 0 && !slot_overlay.is_empty() {
            let mut all_slots: Vec<((H256, H256), bool, u64, u64)> = slot_overlay
                .into_iter()
                .map(|(k, (rpc, wr, ts))| (k, rpc > 0, (rpc as u64) * 8 + wr as u64, ts))
                .collect();
            all_slots.sort_unstable_by(|a, b| {
                b.2.cmp(&a.2)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| b.3.cmp(&a.3))
                    .then_with(|| a.0.cmp(&b.0))
            });

            let rpc_owner_cap = (max_slots / 6).max(64);
            let write_owner_cap = 32usize.min(rpc_owner_cap);
            let mut per_owner: HashMap<H256, usize> = HashMap::new();
            let mut primary = Vec::with_capacity(max_slots.min(all_slots.len()));
            let mut spill = Vec::new();
            for (pair, has_rpc, _, _) in all_slots {
                let cap = if has_rpc {
                    rpc_owner_cap
                } else {
                    write_owner_cap
                };
                let cnt = per_owner.entry(pair.0).or_insert(0);
                if *cnt < cap && primary.len() < max_slots {
                    *cnt += 1;
                    primary.push(pair);
                } else if primary.len() + spill.len() < max_slots * 2 {
                    spill.push(pair);
                }
            }
            if primary.len() < max_slots && !spill.is_empty() {
                let need = (max_slots - primary.len()).min(spill.len());
                primary.extend_from_slice(&spill[..need]);
            }
            primary
        } else {
            Vec::new()
        };

        WarmupPlan {
            account_keys,
            raw_accounts,
            slot_keys,
        }
    }

    fn snapshot_for_disk(&self) -> PersistedProfile {
        let now = unix_now_secs();

        let mut slot_list: Vec<((H256, H256), SlotEntry)> =
            self.slots.iter().map(|(&k, &v)| (k, v)).collect();
        slot_list.sort_unstable_by(|a, b| {
            Self::slot_rank_tuple(&b.1)
                .cmp(&Self::slot_rank_tuple(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        slot_list.truncate(RETAINED_SLOTS);

        let mut acct_list: Vec<(H256, AccountEntry)> =
            self.accounts.iter().map(|(&k, v)| (k, v.clone())).collect();
        acct_list.sort_unstable_by(|a, b| {
            Self::account_rank_tuple(&b.1)
                .cmp(&Self::account_rank_tuple(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        acct_list.truncate(RETAINED_ACCOUNTS);

        let mut owner_index: HashMap<H256, usize> = HashMap::with_capacity(acct_list.len());
        let mut accounts = Vec::with_capacity(acct_list.len());
        for (key, entry) in acct_list {
            let idx = accounts.len();
            owner_index.insert(key, idx);
            accounts.push(PersistedAccount {
                key,
                addr: entry.raw_addr,
                rpc: entry.rpc_score,
                write: entry.write_score,
                ts: entry.last_seen_s,
            });
        }

        let mut slots = Vec::with_capacity(slot_list.len());
        for ((addr_key, slot_key), entry) in slot_list {
            let idx = match owner_index.get(&addr_key).copied() {
                Some(idx) => idx,
                None => {
                    let existing = self.accounts.get(&addr_key);
                    let idx = accounts.len();
                    owner_index.insert(addr_key, idx);
                    accounts.push(PersistedAccount {
                        key: addr_key,
                        addr: existing.and_then(|e| e.raw_addr),
                        rpc: existing.map_or(0, |e| e.rpc_score),
                        write: existing.map_or(1, |e| e.write_score),
                        ts: existing.map_or(entry.last_seen_s, |e| e.last_seen_s),
                    });
                    idx
                }
            };
            slots.push(PersistedSlot(
                idx,
                slot_key,
                entry.rpc_score,
                entry.write_score,
                entry.last_seen_s,
            ));
        }

        PersistedProfile {
            version: PROFILE_VERSION,
            saved_at: now,
            tokens: Vec::new(),
            accounts,
            slots,
        }
    }
}

async fn write_profile_atomic(file_path: PathBuf, profile: PersistedProfile) -> anyhow::Result<()> {
    let acct_count = profile.accounts.len();
    let slot_count = profile.slots.len();

    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let parent = file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let json = serde_json::to_vec(&profile).context("failed to serialize hotspot profile")?;
        let base_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hotspots.json");
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.tmp.{}.{seq}", std::process::id()));

        let write_res = (|| -> anyhow::Result<()> {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .with_context(|| format!("failed to create tmp profile {:?}", tmp_path))?;
            f.write_all(&json)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp_path, &file_path)
                .with_context(|| format!("failed to rename tmp profile to {:?}", file_path))?;
            #[cfg(unix)]
            {
                let dir = std::fs::File::open(parent)
                    .with_context(|| format!("failed to open parent dir {:?}", parent))?;
                dir.sync_all()
                    .with_context(|| format!("failed to fsync parent dir {:?}", parent))?;
            }
            Ok(())
        })();

        if write_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        write_res
    })
    .await
    .context("spawn_blocking failed while saving hotspot profile")??;

    info!(
        target: "hotspot_collector",
        accounts = acct_count,
        slots = slot_count,
        "flushed local hotspot profile"
    );
    Ok(())
}

impl HotspotCollector {
    pub async fn new(file_path: PathBuf) -> anyhow::Result<Self> {
        Self::new_with_legacy_fallback(file_path, None).await
    }

    /// Open `file_path` (`<db-path>/hotspots.json` by default). When `file_path`
    /// does not exist yet and `legacy_fallback` (`<db-path>/tokens.json`) is
    /// present, seed initial accounts/slots read-only from the legacy file while
    /// leaving `legacy_fallback` untouched on disk.
    pub async fn new_with_legacy_fallback(
        file_path: PathBuf,
        legacy_fallback: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let counters = Arc::new(SharedCounters {
            loaded_from_disk: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            account_count: AtomicUsize::new(0),
            raw_address_count: AtomicUsize::new(0),
            slot_count: AtomicUsize::new(0),
            sample_seq: AtomicU64::new(0),
        });

        let mut state = CollectorState::new(file_path.clone(), counters.clone());
        match tokio::fs::metadata(&file_path).await {
            Ok(meta) if meta.len() == 0 => {}
            Ok(meta) if meta.len() > MAX_PROFILE_FILE_BYTES => {
                warn!(
                    target: "hotspot_collector",
                    len = meta.len(),
                    "preserving oversized hotspot profile {:?} without overwriting",
                    file_path
                );
                state.preserve_existing_file = true;
            }
            Ok(_) => match tokio::fs::read_to_string(&file_path).await {
                Ok(content) => state.load_from_str(&file_path, &content, false),
                Err(err) => {
                    warn!(
                        target: "hotspot_collector",
                        "preserving unreadable hotspot profile {:?}: {}",
                        file_path,
                        err
                    );
                    state.preserve_existing_file = true;
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(legacy_path) = legacy_fallback.filter(|p| p != &file_path) {
                    match tokio::fs::metadata(&legacy_path).await {
                        Ok(meta) if meta.len() > 0 && meta.len() <= MAX_PROFILE_FILE_BYTES => {
                            match tokio::fs::read_to_string(&legacy_path).await {
                                Ok(content) => state.load_from_str(&legacy_path, &content, true),
                                Err(err) => {
                                    warn!(
                                        target: "hotspot_collector",
                                        "ignoring unreadable legacy hotspot seed {:?}: {}",
                                        legacy_path,
                                        err
                                    );
                                }
                            }
                        }
                        Ok(meta) if meta.len() > MAX_PROFILE_FILE_BYTES => {
                            warn!(
                                target: "hotspot_collector",
                                len = meta.len(),
                                "ignoring oversized legacy hotspot seed {:?}",
                                legacy_path
                            );
                        }
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            warn!(
                                target: "hotspot_collector",
                                "ignoring legacy hotspot seed {:?} due to metadata error: {}",
                                legacy_path,
                                err
                            );
                        }
                    }
                }
            }
            Err(err) => {
                warn!(
                    target: "hotspot_collector",
                    "preserving hotspot profile {:?} due to metadata error: {}",
                    file_path,
                    err
                );
                state.preserve_existing_file = true;
            }
        }

        let (rpc_tx, rpc_rx) = mpsc::channel(8_192);
        let (diff_tx, diff_rx) = mpsc::channel(512);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let handle = tokio::spawn(Self::actor_loop(state, rpc_rx, diff_rx, ctrl_rx));

        Ok(Self {
            senders: Arc::new(RwLock::new(Some(CollectorSenders {
                rpc_tx,
                diff_tx,
                ctrl_tx,
            }))),
            counters,
            actor_join: Arc::new(tokio::sync::Mutex::new(Some(handle))),
            shutdown_res: Arc::new(tokio::sync::OnceCell::new()),
        })
    }

    #[inline]
    fn is_closed(&self) -> bool {
        self.counters.closed.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> CollectorStats {
        CollectorStats {
            loaded_from_disk: self.counters.loaded_from_disk.load(Ordering::Acquire),
            account_count: self.counters.account_count.load(Ordering::Relaxed),
            raw_address_count: self.counters.raw_address_count.load(Ordering::Relaxed),
            slot_count: self.counters.slot_count.load(Ordering::Relaxed),
        }
    }

    #[inline]
    fn try_send_rpc(&self, ev: RpcEvent) {
        let guard = self.senders.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ref s) = *guard {
            let _ = s.rpc_tx.try_send(ev);
        }
    }

    #[inline]
    fn clone_ctrl_tx(&self) -> Option<mpsc::Sender<ControlEvent>> {
        self.senders
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.ctrl_tx.clone())
    }

    pub fn maybe_collect_call(&self, to: Option<Address>) {
        if self.is_closed() {
            return;
        }
        let Some(to) = to else { return };
        if is_valid_target(&to) {
            self.try_send_rpc(RpcEvent::Call(to));
        }
    }

    pub fn collect_code_read(&self, address: Address) {
        if !self.is_closed() && is_valid_target(&address) {
            self.try_send_rpc(RpcEvent::CodeRead(address));
        }
    }

    pub fn collect_storage_read(
        &self,
        address: Address,
        raw_slot: H256,
        normalize_state_key: bool,
    ) {
        if !self.is_closed() && is_valid_target(&address) {
            self.try_send_rpc(RpcEvent::StorageRead {
                address,
                raw_slot,
                normalize_state_key,
            });
        }
    }

    pub fn collect_storage_batch(
        &self,
        code_addrs: &[Address],
        storage_keys: &[(Address, H256)],
        normalize_state_key: bool,
    ) {
        if self.is_closed() || (code_addrs.is_empty() && storage_keys.is_empty()) {
            return;
        }
        let code_addrs: Vec<Address> = code_addrs
            .iter()
            .copied()
            .filter(is_valid_target)
            .take(64)
            .collect();
        let storage_keys: Vec<(Address, H256)> = storage_keys
            .iter()
            .copied()
            .filter(|(a, _)| is_valid_target(a))
            .take(128)
            .collect();
        if !code_addrs.is_empty() || !storage_keys.is_empty() {
            self.try_send_rpc(RpcEvent::StorageBatch {
                code_addrs,
                storage_keys,
                normalize_state_key,
            });
        }
    }

    /// Decide once per RPC request whether post-execution touched state should
    /// be sampled (1-in-4 while warming, 1-in-8 in steady state).
    #[inline]
    pub fn should_sample_next(&self) -> bool {
        if self.is_closed() {
            return false;
        }
        let mask = if self.counters.slot_count.load(Ordering::Relaxed) < RETAINED_SLOTS {
            3
        } else {
            7
        };
        (self.counters.sample_seq.fetch_add(1, Ordering::Relaxed) & mask) == 0
    }

    pub fn record_sampled_execution(
        &self,
        contracts: Vec<Address>,
        slots: Vec<(Address, U256, bool)>,
        normalize_state_key: bool,
    ) {
        if !self.is_closed() && (!contracts.is_empty() || !slots.is_empty()) {
            self.try_send_rpc(RpcEvent::SampledExecution {
                contracts,
                slots,
                normalize_state_key,
            });
        }
    }

    #[inline]
    pub fn maybe_sample_execution(
        &self,
        sample_fn: impl FnOnce() -> (Vec<Address>, Vec<(Address, U256, bool)>),
        normalize_state_key: bool,
    ) {
        if !self.should_sample_next() {
            return;
        }
        let (contracts, slots) = sample_fn();
        self.record_sampled_execution(contracts, slots, normalize_state_key);
    }

    /// Non-blocking canonical commit callback invoked from `CacheDiskLayer::commit`.
    pub fn collect_block_diff(&self, block_number: u64, diff: Arc<BlockStorageDiff>) {
        if !self.is_closed() {
            if let Some(compact) = CompactBlockDiff::from_diff(block_number, &diff) {
                let guard = self.senders.read().unwrap_or_else(|e| e.into_inner());
                if let Some(ref s) = *guard {
                    let _ = s.diff_tx.try_send(compact);
                }
            }
        }
    }

    /// Acknowledged hashed hot-key ingestion for one-shot startup segment scans.
    pub async fn ingest_hashed_hot_keys(
        &self,
        accounts: &[(H256, u32)],
        slots: &[((H256, H256), u32)],
    ) {
        if self.is_closed() || (accounts.is_empty() && slots.is_empty()) {
            return;
        }
        let Some(ctrl_tx) = self.clone_ctrl_tx() else {
            return;
        };
        let (tx, rx) = oneshot::channel();
        let sent = ctrl_tx
            .send(ControlEvent::HashedHotKeys {
                accounts: accounts.to_vec(),
                slots: slots.to_vec(),
                reply: tx,
            })
            .await
            .is_ok();
        drop(ctrl_tx);
        if sent {
            let _ = rx.await;
        }
    }

    /// Acknowledged persistence of proxy implementation 20-byte preimages resolved
    /// during startup hydration.
    pub async fn ingest_resolved_impl_addresses(&self, addresses: Vec<Address>) {
        if self.is_closed() {
            return;
        }
        let filtered: Vec<Address> = addresses.into_iter().filter(is_valid_target).collect();
        if filtered.is_empty() {
            return;
        }
        let Some(ctrl_tx) = self.clone_ctrl_tx() else {
            return;
        };
        let (tx, rx) = oneshot::channel();
        let sent = ctrl_tx
            .send(ControlEvent::ResolvedImpls {
                addresses: filtered,
                reply: tx,
            })
            .await
            .is_ok();
        drop(ctrl_tx);
        if sent {
            let _ = rx.await;
        }
    }

    pub async fn ranked_warmup_plan(
        &self,
        tail_diffs: Vec<(u64, Arc<BlockStorageDiff>)>,
        max_accounts: usize,
        max_slots: usize,
    ) -> WarmupPlan {
        let Some(ctrl_tx) = self.clone_ctrl_tx() else {
            return WarmupPlan::default();
        };
        let (tx, rx) = oneshot::channel();
        let sent = ctrl_tx
            .send(ControlEvent::BuildPlan {
                tail_diffs,
                max_accounts,
                max_slots,
                reply: tx,
            })
            .await
            .is_ok();
        drop(ctrl_tx);
        if sent {
            rx.await.unwrap_or_default()
        } else {
            WarmupPlan::default()
        }
    }

    /// Quiesce further submissions, drop all shared channel senders so the
    /// actor drains every queued message to `None`, perform a final durable
    /// flush, and await the shared outcome in a cancellation-safe manner.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.counters.closed.store(true, Ordering::Release);
        {
            let mut w = self.senders.write().unwrap_or_else(|e| e.into_inner());
            let _ = w.take();
        }
        let mut join_guard = self.actor_join.lock().await;
        if let Some(handle) = join_guard.as_mut() {
            let res = match handle.await {
                Ok(r) => r,
                Err(err) => Err(format!(
                    "hotspot collector actor terminated unexpectedly: {err}"
                )),
            };
            let _ = self.shutdown_res.set(res);
            *join_guard = None;
        }
        match self.shutdown_res.get() {
            Some(Ok(())) | None => Ok(()),
            Some(Err(msg)) => Err(anyhow::anyhow!("{msg}")),
        }
    }

    fn drain_snapshot_before_barrier(
        state: &mut CollectorState,
        diff_rx: &mut mpsc::Receiver<CompactBlockDiff>,
        rpc_rx: &mut mpsc::Receiver<RpcEvent>,
    ) {
        for _ in 0..diff_rx.len() {
            let Ok(diff) = diff_rx.try_recv() else { break };
            state.apply_compact_diff(diff);
        }
        for _ in 0..rpc_rx.len() {
            let Ok(ev) = rpc_rx.try_recv() else { break };
            state.apply_rpc_event(ev);
        }
    }

    async fn flush_if_dirty(state: &mut CollectorState) -> anyhow::Result<()> {
        if !state.dirty || state.preserve_existing_file {
            return Ok(());
        }
        let profile = state.snapshot_for_disk();
        let path = state.file_path.clone();
        write_profile_atomic(path, profile).await?;
        state.dirty = false;
        state.first_dirty_written = true;
        Ok(())
    }

    async fn actor_loop(
        mut state: CollectorState,
        mut rpc_rx: mpsc::Receiver<RpcEvent>,
        mut diff_rx: mpsc::Receiver<CompactBlockDiff>,
        mut ctrl_rx: mpsc::Receiver<ControlEvent>,
    ) -> Result<(), String> {
        let mut initial_timer = Box::pin(tokio::time::sleep(INITIAL_FLUSH_DELAY));
        let mut periodic = tokio::time::interval(PERIODIC_FLUSH_INTERVAL);
        periodic.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        periodic.tick().await;

        let mut rpc_open = true;
        let mut diff_open = true;
        let mut ctrl_open = true;

        while rpc_open || diff_open || ctrl_open {
            tokio::select! {
                biased;
                maybe_ctrl = ctrl_rx.recv(), if ctrl_open => {
                    let Some(ctrl) = maybe_ctrl else {
                        ctrl_open = false;
                        continue;
                    };
                    match ctrl {
                        ControlEvent::HashedHotKeys { accounts, slots, reply } => {
                            state.apply_hashed_hot_keys(&accounts, &slots);
                            let _ = reply.send(());
                        }
                        ControlEvent::ResolvedImpls { addresses, reply } => {
                            state.apply_resolved_impls(addresses);
                            let _ = reply.send(());
                        }
                        ControlEvent::BuildPlan {
                            tail_diffs,
                            max_accounts,
                            max_slots,
                            reply,
                        } => {
                            Self::drain_snapshot_before_barrier(&mut state, &mut diff_rx, &mut rpc_rx);
                            let _ = reply.send(state.build_warmup_plan(&tail_diffs, max_accounts, max_slots));
                        }
                    }
                }
                _ = &mut initial_timer, if ctrl_open && !state.first_dirty_written => {
                    state.first_dirty_written = true;
                    if let Err(err) = Self::flush_if_dirty(&mut state).await {
                        error!(target: "hotspot_collector", "failed initial hotspot profile flush: {:#}", err);
                    }
                }
                _ = periodic.tick(), if ctrl_open => {
                    if let Err(err) = Self::flush_if_dirty(&mut state).await {
                        error!(target: "hotspot_collector", "failed periodic hotspot profile flush: {:#}", err);
                    }
                }
                maybe_diff = diff_rx.recv(), if diff_open => {
                    let Some(diff) = maybe_diff else {
                        diff_open = false;
                        continue;
                    };
                    state.apply_compact_diff(diff);
                    for _ in 1..MAX_DIFF_BATCH_PER_TURN {
                        let Ok(more) = diff_rx.try_recv() else { break };
                        state.apply_compact_diff(more);
                    }
                }
                maybe_rpc = rpc_rx.recv(), if rpc_open => {
                    let Some(ev) = maybe_rpc else {
                        rpc_open = false;
                        continue;
                    };
                    state.apply_rpc_event(ev);
                    for _ in 1..MAX_RPC_BATCH_PER_TURN {
                        let Ok(more) = rpc_rx.try_recv() else { break };
                        state.apply_rpc_event(more);
                    }
                }
            }
        }

        Self::flush_if_dirty(&mut state).await.map_err(|err| {
            error!(target: "hotspot_collector", "failed final hotspot profile flush: {:#}", err);
            format!("{err:#}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leafage_evm_types::{AccountStorageDiff, IndexValuePair};

    #[tokio::test]
    async fn legacy_tokens_seed_migration_and_v2_hotspots_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "leafage-hotspot-collector-v2-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hotspots_path = dir.join("hotspots.json");
        let legacy_tokens_path = dir.join("tokens.json");

        let legacy_addr = Address::repeat_byte(0x11);
        let legacy_bytes =
            serde_json::to_vec(&serde_json::json!({ "tokens": [legacy_addr] })).unwrap();
        std::fs::write(&legacy_tokens_path, &legacy_bytes).unwrap();

        let collector = HotspotCollector::new_with_legacy_fallback(
            hotspots_path.clone(),
            Some(legacy_tokens_path.clone()),
        )
        .await
        .unwrap();
        assert!(collector.stats().loaded_from_disk);

        let router_addr = Address::repeat_byte(0x22);
        collector.maybe_collect_call(Some(router_addr));
        collector.collect_storage_read(router_addr, H256::repeat_byte(0x05), false);

        let diff_only_key = H256::repeat_byte(0xaa);
        let diff_slot = H256::repeat_byte(0xbb);
        let diff = BlockStorageDiff {
            storage_diffs: vec![AccountStorageDiff {
                address: diff_only_key,
                diffs: vec![IndexValuePair {
                    index: diff_slot,
                    value: U256::from(42u64),
                }],
            }],
            ..Default::default()
        };
        collector.collect_block_diff(100, Arc::new(diff));

        let plan = collector.ranked_warmup_plan(Vec::new(), 16, 16).await;
        assert!(plan
            .account_keys
            .contains(&hash_account_address(&legacy_addr)));
        assert!(plan
            .account_keys
            .contains(&hash_account_address(&router_addr)));
        assert!(plan.account_keys.contains(&diff_only_key));
        assert!(plan.raw_accounts.contains(&legacy_addr));
        assert!(plan.raw_accounts.contains(&router_addr));
        assert!(plan.slot_keys.contains(&(diff_only_key, diff_slot)));
        assert!(plan.slot_keys.contains(&(
            hash_account_address(&router_addr),
            hash_storage_slot_b256(H256::repeat_byte(0x05), false)
        )));

        collector.shutdown().await.unwrap();
        collector.collect_code_read(Address::repeat_byte(0x77));

        // Legacy `tokens.json` stays untouched on disk while `hotspots.json` omits `tokens`.
        assert_eq!(std::fs::read(&legacy_tokens_path).unwrap(), legacy_bytes);
        let raw_saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&hotspots_path).unwrap()).unwrap();
        assert_eq!(raw_saved["version"], 2);
        assert!(raw_saved.get("tokens").is_none());

        let reopened = HotspotCollector::new(hotspots_path).await.unwrap();
        let plan2 = reopened.ranked_warmup_plan(Vec::new(), 16, 16).await;
        assert_eq!(plan2.account_keys.len(), 3);
        assert_eq!(plan2.slot_keys.len(), 2);
        reopened.shutdown().await.unwrap();

        // A corrupt legacy `tokens.json` fallback must never lock a missing `hotspots.json`
        // into read-only preservation mode.
        let corrupt_legacy = dir.join("corrupt_tokens.json");
        let fresh_hotspots = dir.join("fresh_hotspots.json");
        std::fs::write(&corrupt_legacy, b"{not-valid-json").unwrap();
        let c_fresh = HotspotCollector::new_with_legacy_fallback(
            fresh_hotspots.clone(),
            Some(corrupt_legacy),
        )
        .await
        .unwrap();
        c_fresh.collect_code_read(Address::repeat_byte(0x55));
        c_fresh.shutdown().await.unwrap();
        assert!(fresh_hotspots.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn future_v3_profile_preserved_read_only_and_per_owner_slot_cap_enforced() {
        let dir = std::env::temp_dir().join(format!(
            "leafage-hotspot-collector-v3-cap-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let v3_path = dir.join("hotspots_v3.json");
        let v3_raw = serde_json::json!({
            "version": 3,
            "future_field": "must_survive",
            "tokens": [Address::repeat_byte(0x33)],
        });
        std::fs::write(&v3_path, serde_json::to_vec(&v3_raw).unwrap()).unwrap();

        let v3_collector = HotspotCollector::new(v3_path.clone()).await.unwrap();
        v3_collector.collect_code_read(Address::repeat_byte(0x44));
        v3_collector.shutdown().await.unwrap();

        let after_v3: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&v3_path).unwrap()).unwrap();
        assert_eq!(after_v3["version"], 3);
        assert_eq!(after_v3["future_field"], "must_survive");

        let collector = HotspotCollector::new(dir.join("seed.json")).await.unwrap();
        let whale_contract = H256::repeat_byte(0x10);
        let other_contract = H256::repeat_byte(0x20);
        let mut slots = Vec::new();
        for i in 0..200u64 {
            let mut sk = [0u8; 32];
            sk[24..32].copy_from_slice(&i.to_be_bytes());
            slots.push(((whale_contract, H256::from(sk)), 10));
        }
        for i in 0..40u64 {
            let mut sk = [0u8; 32];
            sk[24..32].copy_from_slice(&(1_000 + i).to_be_bytes());
            slots.push(((other_contract, H256::from(sk)), 5));
        }
        collector
            .ingest_hashed_hot_keys(&[(whale_contract, 50), (other_contract, 10)], &slots)
            .await;

        let plan = collector.ranked_warmup_plan(Vec::new(), 10, 100).await;
        assert_eq!(plan.account_keys.len(), 2);
        assert_eq!(plan.slot_keys.len(), 100);
        let other_included = plan
            .slot_keys
            .iter()
            .filter(|(owner, _)| *owner == other_contract)
            .count();
        assert_eq!(other_included, 32);
        collector.shutdown().await.unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
