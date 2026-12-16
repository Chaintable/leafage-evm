//! EVM-aware batched state prefetching for `contractMultiCall`.
//!
//! Combines three zero-semantic-change prefetch stages before (and, on the
//! first ever encounter of an unlearned contract method, mid-batch during)
//! multicall execution:
//!
//! 1. **Accounts & Bytecodes**: deduplicates explicit/implicit `from` and `to`
//!    addresses across the call window and fetches missing `AccountInfo` and
//!    `Bytecode` entries in two batched reads (`basic_many_ref`,
//!    `code_by_hash_many_ref`), preserving raw zero `code_hash` on EOAs.
//! 2. **Zero-False-Positive Proxy Penetration**: inspects target bytecodes
//!    once per `code_hash` (cached in [`CODE_PROFILES`]) for EIP-1167 minimal
//!    clones, EIP-7702 delegation designators, and `PUSH32` constants matching
//!    standard EIP-1967 / ZeppelinOS (USDC) / EIP-1822 (UUPS) implementation
//!    and beacon slots. Reads discovered proxy slots in one `storage_many_ref`
//!    and batch-fetches the resolved implementation accounts and bytecodes.
//! 3. **Cryptographically Verified Mapping & Fixed Hot-Slot Predictor**:
//!    learns `(effective_code_hash, selector)` storage patterns from real
//!    `SLOAD` observations (shared across all contracts/proxies executing the
//!    same bytecode):
//!    - Mapping formulas (`mapping(K => V)` and `mapping(K1 => mapping(K2 => V))`
//!      across Solidity, Vyper, OpenZeppelin `__gap` layouts, ERC-7201
//!      namespaced storage, and contract-embedded `PUSH32` roots) are matched
//!      by inverting `256-bit keccak256` against an executed `SLOAD` (false
//!      positive probability $< 2^{-248}$ on a single sample).
//!    - Fixed co-accessed hot slots (e.g. `getReserves`, `slot0`, `totalSupply`,
//!      rebasing multipliers) require 100% agreement across at least two
//!      observations before activation, avoiding speculative IOPS amplification.

use super::utils::{self, RequestCacheDB};
use leafage_evm_storage::{EvmStorageWrapper, StateDB};
use leafage_evm_types::{Bytecode, CallRequest, H256, U256};
use revm::database::{AccountState, CacheDB, DbAccount};
use revm::primitives::{keccak256, Address, HashMap, KECCAK_EMPTY};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{LazyLock, RwLock};
use tokio_util::sync::CancellationToken;

/// Controls which stages of `contractMultiCall` state prefetching run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MulticallPrefetchMode {
    /// Disable all eager multicall prefetching; every read resolves lazily.
    Off = 0,
    /// Prefetch top-level `from` / `to` accounts and bytecodes only.
    AccountsAndCodeOnly = 1,
    /// Full prefetch: accounts/code + proxy penetration + learned mapping and
    /// verified fixed hot-slot batching (default).
    Full = 2,
}

static PREFETCH_MODE: LazyLock<AtomicU8> = LazyLock::new(|| {
    let initial = match std::env::var("LEAFAGE_MULTICALL_PREFETCH")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("0") | Some("off") | Some("OFF") | Some("false") => MulticallPrefetchMode::Off,
        Some("accounts") | Some("1") => MulticallPrefetchMode::AccountsAndCodeOnly,
        _ => MulticallPrefetchMode::Full,
    };
    AtomicU8::new(initial as u8)
});

#[inline]
pub fn multicall_prefetch_mode() -> MulticallPrefetchMode {
    match PREFETCH_MODE.load(Ordering::Relaxed) {
        0 => MulticallPrefetchMode::Off,
        1 => MulticallPrefetchMode::AccountsAndCodeOnly,
        _ => MulticallPrefetchMode::Full,
    }
}

/// Override the active [`MulticallPrefetchMode`] (primarily for benchmarks and
/// A/B integration tests).
pub fn set_multicall_prefetch_mode(mode: MulticallPrefetchMode) {
    PREFETCH_MODE.store(mode as u8, Ordering::Relaxed);
}

/// Clear all learned bytecode profiles and contract slot patterns (used by
/// benchmarks and deterministic unit tests).
pub fn reset_multicall_prefetch_caches() {
    CODE_PROFILES.clear();
    SLOT_PREDICTOR.clear();
}

const MAX_PREFETCH_CALLS: usize = 256;
const MAX_PREFETCH_CALLS_FAST_FAIL: usize = 8;

/// EIP-1967 logic implementation slot: `keccak256("eip1967.proxy.implementation") - 1`.
const EIP1967_IMPL_SLOT_BYTES: [u8; 32] = [
    0x36, 0x08, 0x94, 0xa1, 0x3b, 0xa1, 0xa3, 0x21, 0x06, 0x67, 0xc8, 0x28, 0x49, 0x2d, 0xb9, 0x8d,
    0xca, 0x3e, 0x20, 0x76, 0xcc, 0x37, 0x35, 0xa9, 0x20, 0xa3, 0xca, 0x50, 0x5d, 0x38, 0x2b, 0xbc,
];

/// EIP-1967 beacon slot: `keccak256("eip1967.proxy.beacon") - 1`.
const EIP1967_BEACON_SLOT_BYTES: [u8; 32] = [
    0xa3, 0xf0, 0xad, 0x74, 0xe5, 0x42, 0x3a, 0xeb, 0xfd, 0x80, 0xd3, 0xef, 0x43, 0x46, 0x57, 0x83,
    0x35, 0xa9, 0xa7, 0x2a, 0xea, 0xee, 0x59, 0xff, 0x6c, 0xb3, 0x58, 0x2b, 0x35, 0x13, 0x3d, 0x50,
];

/// ZeppelinOS unstructured storage implementation slot (`keccak256("org.zeppelinos.proxy.implementation")`),
/// used by Circle FiatTokenProxy (USDC) and OpenZeppelin v2 proxies.
const OZ_LEGACY_IMPL_SLOT_BYTES: [u8; 32] = [
    0x70, 0x50, 0xc9, 0xe0, 0xf4, 0xca, 0x76, 0x9c, 0x69, 0xbd, 0x3a, 0x8e, 0xf7, 0x40, 0xbc, 0x37,
    0x93, 0x4f, 0x8e, 0x2c, 0x03, 0x6e, 0x5a, 0x72, 0x3f, 0xd8, 0xee, 0x04, 0x8e, 0xd3, 0xf8, 0xc3,
];

/// EIP-1822 UUPS proxiable logic slot: `keccak256("PROXIABLE")`.
const EIP1822_PROXIABLE_SLOT_BYTES: [u8; 32] = [
    0xc5, 0xf1, 0x6f, 0x0f, 0xcc, 0x63, 0x9f, 0xa4, 0x8a, 0x69, 0x47, 0x83, 0x6d, 0x98, 0x50, 0xf5,
    0x04, 0x79, 0x85, 0x23, 0xbf, 0x8c, 0x9a, 0x3a, 0x87, 0xd5, 0x87, 0x6c, 0xf6, 0x22, 0xbc, 0xf7,
];

/// OpenZeppelin v5 ERC-7201 namespaced `openzeppelin.storage.ERC20` root slot.
const OZ_ERC7201_ERC20_ROOT: [u8; 32] = [
    0x52, 0xc6, 0x32, 0x47, 0xe1, 0xf4, 0x7d, 0xb1, 0x9d, 0x5c, 0xe0, 0x46, 0x00, 0x30, 0xc4, 0x97,
    0xf0, 0x67, 0xca, 0x4c, 0xeb, 0xf7, 0x1b, 0xa9, 0x8e, 0xea, 0xda, 0xbe, 0x20, 0xba, 0xce, 0x00,
];

const EIP1167_PREFIX: [u8; 10] = [0x36, 0x3d, 0x3d, 0x37, 0x3d, 0x3d, 0x3d, 0x36, 0x3d, 0x73];
const EIP1167_SUFFIX: [u8; 15] = [
    0x5a, 0xf4, 0x3d, 0x82, 0x80, 0x3e, 0x90, 0x3d, 0x91, 0x60, 0x2b, 0x57, 0xfd, 0x5b, 0xf3,
];

const MAX_PUSH32_CONSTS: usize = 6;
const MAX_FIXED_SLOTS: usize = 4;

const FLAG_EIP1967_IMPL: u8 = 1 << 0;
const FLAG_OZ_LEGACY_IMPL: u8 = 1 << 1;
const FLAG_EIP1822_PROXIABLE: u8 = 1 << 2;
const FLAG_EIP1967_BEACON: u8 = 1 << 3;

/// Compact 24-byte bytecode proxy summary cached in [`CODE_PROFILES`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodePrefetchProfile {
    /// Static delegate target embedded in EIP-1167 or EIP-7702 bytecode.
    direct_delegate: Option<Address>,
    /// Bitmask of standard `PUSH32` proxy slots referenced in the bytecode.
    flags: u8,
}

impl CodePrefetchProfile {
    #[inline]
    fn proxy_impl_slot(&self) -> Option<U256> {
        if (self.flags & FLAG_EIP1967_IMPL) != 0 {
            Some(U256::from_be_bytes(EIP1967_IMPL_SLOT_BYTES))
        } else if (self.flags & FLAG_OZ_LEGACY_IMPL) != 0 {
            Some(U256::from_be_bytes(OZ_LEGACY_IMPL_SLOT_BYTES))
        } else if (self.flags & FLAG_EIP1822_PROXIABLE) != 0 {
            Some(U256::from_be_bytes(EIP1822_PROXIABLE_SLOT_BYTES))
        } else {
            None
        }
    }

    #[inline]
    fn proxy_beacon_slot(&self) -> Option<U256> {
        let has_impl_slot = (self.flags
            & (FLAG_EIP1967_IMPL | FLAG_OZ_LEGACY_IMPL | FLAG_EIP1822_PROXIABLE))
            != 0;
        if !has_impl_slot && (self.flags & FLAG_EIP1967_BEACON) != 0 {
            Some(U256::from_be_bytes(EIP1967_BEACON_SLOT_BYTES))
        } else {
            None
        }
    }
}

fn analyze_bytecode(raw: &[u8]) -> CodePrefetchProfile {
    let mut profile = CodePrefetchProfile::default();
    if raw.len() == 45 && raw[..10] == EIP1167_PREFIX && raw[30..45] == EIP1167_SUFFIX {
        profile.direct_delegate = Some(Address::from_slice(&raw[10..30]));
        return profile;
    }
    if raw.len() == 23 && raw[..3] == [0xef, 0x01, 0x00] {
        profile.direct_delegate = Some(Address::from_slice(&raw[3..23]));
        return profile;
    }

    let scan_len = raw.len().min(8192);
    let mut pc = 0usize;
    while pc < scan_len {
        let op = raw[pc];
        if (0x60..=0x7f).contains(&op) {
            let push_bytes = (op - 0x5f) as usize;
            if op == 0x7f && pc + 33 <= raw.len() {
                let word: [u8; 32] = raw[pc + 1..pc + 33].try_into().unwrap();
                if word == EIP1967_IMPL_SLOT_BYTES {
                    profile.flags |= FLAG_EIP1967_IMPL;
                } else if word == OZ_LEGACY_IMPL_SLOT_BYTES {
                    profile.flags |= FLAG_OZ_LEGACY_IMPL;
                } else if word == EIP1822_PROXIABLE_SLOT_BYTES {
                    profile.flags |= FLAG_EIP1822_PROXIABLE;
                } else if word == EIP1967_BEACON_SLOT_BYTES {
                    profile.flags |= FLAG_EIP1967_BEACON;
                }
            }
            pc += 1 + push_bytes;
        } else {
            pc += 1;
        }
    }
    profile
}

/// Cold path (first-ever observation of a contract method): extract up to
/// [`MAX_PUSH32_CONSTS`] non-mask `PUSH32` constants for custom ERC-7201 /
/// Diamond namespace root discovery without bloating [`CodePrefetchProfile`].
fn collect_push32_roots(raw: &[u8]) -> ([[u8; 32]; MAX_PUSH32_CONSTS], usize) {
    let mut out = [[0u8; 32]; MAX_PUSH32_CONSTS];
    let mut len = 0usize;
    let scan_len = raw.len().min(8192);
    let mut pc = 0usize;
    while pc < scan_len && len < MAX_PUSH32_CONSTS {
        let op = raw[pc];
        if (0x60..=0x7f).contains(&op) {
            let push_bytes = (op - 0x5f) as usize;
            if op == 0x7f && pc + 33 <= raw.len() {
                let word: [u8; 32] = raw[pc + 1..pc + 33].try_into().unwrap();
                if word != [0xffu8; 32]
                    && word != [0u8; 32]
                    && word != EIP1967_IMPL_SLOT_BYTES
                    && word != EIP1967_BEACON_SLOT_BYTES
                    && word != OZ_LEGACY_IMPL_SLOT_BYTES
                    && word != EIP1822_PROXIABLE_SLOT_BYTES
                    && !out[..len].contains(&word)
                {
                    out[len] = word;
                    len += 1;
                }
            }
            pc += 1 + push_bytes;
        } else {
            pc += 1;
        }
    }
    (out, len)
}

/// Bounded 64-shard concurrent table (lock-free across shards, fixed capacity
/// per shard with FIFO ring eviction so memory is strictly bounded).
struct ShardedBoundedMap<K, V, const CAP: usize> {
    shards: [RwLock<MapShard<K, V, CAP>>; 64],
}

struct MapShard<K, V, const CAP: usize> {
    map: HashMap<K, V>,
    ring: Vec<K>,
    cursor: usize,
}

impl<K: Copy + Eq + std::hash::Hash, V: Copy, const CAP: usize> ShardedBoundedMap<K, V, CAP> {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| {
                RwLock::new(MapShard {
                    map: HashMap::default(),
                    ring: Vec::new(),
                    cursor: 0,
                })
            }),
        }
    }

    #[inline]
    fn get(&self, shard_idx: usize, key: &K) -> Option<V> {
        self.shards[shard_idx & 63]
            .read()
            .unwrap()
            .map
            .get(key)
            .copied()
    }

    fn insert(&self, shard_idx: usize, key: K, val: V) {
        let mut shard = self.shards[shard_idx & 63].write().unwrap();
        if let Some(existing) = shard.map.get_mut(&key) {
            *existing = val;
            return;
        }
        if shard.ring.len() < CAP {
            shard.ring.push(key);
        } else {
            let cur = shard.cursor;
            let evicted = shard.ring[cur];
            shard.map.remove(&evicted);
            shard.ring[cur] = key;
            shard.cursor = (cur + 1) % CAP;
        }
        shard.map.insert(key, val);
    }

    fn update_with(&self, shard_idx: usize, key: K, f: impl FnOnce(Option<V>) -> V) {
        let mut shard = self.shards[shard_idx & 63].write().unwrap();
        let next = f(shard.map.get(&key).copied());
        if let Some(existing) = shard.map.get_mut(&key) {
            *existing = next;
            return;
        }
        if shard.ring.len() < CAP {
            shard.ring.push(key);
        } else {
            let cur = shard.cursor;
            let evicted = shard.ring[cur];
            shard.map.remove(&evicted);
            shard.ring[cur] = key;
            shard.cursor = (cur + 1) % CAP;
        }
        shard.map.insert(key, next);
    }

    fn clear(&self) {
        for shard in &self.shards {
            let mut g = shard.write().unwrap();
            g.map.clear();
            g.ring.clear();
            g.cursor = 0;
        }
    }
}

static CODE_PROFILES: LazyLock<ShardedBoundedMap<H256, CodePrefetchProfile, 512>> =
    LazyLock::new(ShardedBoundedMap::new);

#[inline]
fn code_shard(hash: &H256) -> usize {
    hash.0[0] as usize
}

fn get_or_analyze_code(code_hash: H256, bytecode: &Bytecode) -> CodePrefetchProfile {
    let shard = code_shard(&code_hash);
    if let Some(profile) = CODE_PROFILES.get(shard, &code_hash) {
        return profile;
    }
    let profile = analyze_bytecode(bytecode.original_byte_slice());
    CODE_PROFILES.insert(shard, code_hash, profile);
    profile
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PatternKey {
    effective_code_hash: H256,
    selector: [u8; 4],
}

impl PatternKey {
    #[inline]
    fn shard(&self) -> usize {
        (self.effective_code_hash.0[0] ^ self.selector[0]) as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MappingFormula {
    /// Solidity `mapping(K => V)`: `keccak256(arg0 || base_slot)`.
    Solidity1 {
        base_slot: [u8; 32],
        mask_addr: bool,
    },
    /// Vyper `HashMap[K, V]`: `keccak256(base_slot || arg0)`.
    Vyper1 {
        base_slot: [u8; 32],
        mask_addr: bool,
    },
    /// Solidity `mapping(K1 => mapping(K2 => V))`: `keccak256(arg1 || keccak256(arg0 || base_slot))`.
    Solidity2 {
        base_slot: [u8; 32],
        mask_addr: bool,
    },
    /// Vyper nested `HashMap[K1, HashMap[K2, V]]`: `keccak256(keccak256(base_slot || arg0) || arg1)`.
    Vyper2 {
        base_slot: [u8; 32],
        mask_addr: bool,
    },
}

impl MappingFormula {
    #[inline]
    fn derive(&self, calldata: &[u8]) -> Option<U256> {
        match *self {
            Self::Solidity1 {
                base_slot,
                mask_addr,
            } => {
                if calldata.len() < 36 {
                    return None;
                }
                let mut buf = [0u8; 64];
                if mask_addr {
                    buf[12..32].copy_from_slice(&calldata[16..36]);
                } else {
                    buf[..32].copy_from_slice(&calldata[4..36]);
                }
                buf[32..64].copy_from_slice(&base_slot);
                Some(U256::from_be_bytes(keccak256(buf).0))
            }
            Self::Vyper1 {
                base_slot,
                mask_addr,
            } => {
                if calldata.len() < 36 {
                    return None;
                }
                let mut buf = [0u8; 64];
                buf[..32].copy_from_slice(&base_slot);
                if mask_addr {
                    buf[44..64].copy_from_slice(&calldata[16..36]);
                } else {
                    buf[32..64].copy_from_slice(&calldata[4..36]);
                }
                Some(U256::from_be_bytes(keccak256(buf).0))
            }
            Self::Solidity2 {
                base_slot,
                mask_addr,
            } => {
                if calldata.len() < 68 {
                    return None;
                }
                let mut inner = [0u8; 64];
                if mask_addr {
                    inner[12..32].copy_from_slice(&calldata[16..36]);
                } else {
                    inner[..32].copy_from_slice(&calldata[4..36]);
                }
                inner[32..64].copy_from_slice(&base_slot);
                let h1 = keccak256(inner);
                let mut outer = [0u8; 64];
                if mask_addr {
                    outer[12..32].copy_from_slice(&calldata[48..68]);
                } else {
                    outer[..32].copy_from_slice(&calldata[36..68]);
                }
                outer[32..64].copy_from_slice(&h1.0);
                Some(U256::from_be_bytes(keccak256(outer).0))
            }
            Self::Vyper2 {
                base_slot,
                mask_addr,
            } => {
                if calldata.len() < 68 {
                    return None;
                }
                let mut inner = [0u8; 64];
                inner[..32].copy_from_slice(&base_slot);
                if mask_addr {
                    inner[44..64].copy_from_slice(&calldata[16..36]);
                } else {
                    inner[32..64].copy_from_slice(&calldata[4..36]);
                }
                let h1 = keccak256(inner);
                let mut outer = [0u8; 64];
                outer[..32].copy_from_slice(&h1.0);
                if mask_addr {
                    outer[44..64].copy_from_slice(&calldata[48..68]);
                } else {
                    outer[32..64].copy_from_slice(&calldata[36..68]);
                }
                Some(U256::from_be_bytes(keccak256(outer).0))
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct LearnedPattern {
    mapping: Option<MappingFormula>,
    fixed_slots: [U256; MAX_FIXED_SLOTS],
    fixed_len: u8,
    observations: u8,
}

impl Default for LearnedPattern {
    fn default() -> Self {
        Self {
            mapping: None,
            fixed_slots: [U256::ZERO; MAX_FIXED_SLOTS],
            fixed_len: 0,
            observations: 0,
        }
    }
}

impl LearnedPattern {
    #[inline]
    fn needs_observation(&self) -> bool {
        self.observations < 2
    }
}

static SLOT_PREDICTOR: LazyLock<ShardedBoundedMap<PatternKey, LearnedPattern, 1024>> =
    LazyLock::new(ShardedBoundedMap::new);

/// Known standard selectors whose ABI arguments are 160-bit `address` values.
#[inline]
fn is_address_arg_selector(selector: [u8; 4]) -> bool {
    matches!(
        selector,
        [0x70, 0xa0, 0x82, 0x31] // balanceOf(address)
        | [0xdd, 0x62, 0xed, 0x3e] // allowance(address,address)
        | [0x7e, 0xce, 0xbe, 0x00] // nonces(address)
        | [0x58, 0x7c, 0xde, 0x1e] // delegates(address)
    )
}

#[inline]
fn is_proxy_magic_slot(slot: U256) -> bool {
    let b = slot.to_be_bytes::<32>();
    b == EIP1967_IMPL_SLOT_BYTES
        || b == EIP1967_BEACON_SLOT_BYTES
        || b == OZ_LEGACY_IMPL_SLOT_BYTES
        || b == EIP1822_PROXIABLE_SLOT_BYTES
}

fn add_u64_to_be32(base: [u8; 32], offset: u64) -> [u8; 32] {
    (U256::from_be_bytes(base).wrapping_add(U256::from(offset))).to_be_bytes::<32>()
}

/// Attempt cryptographic 256-bit `keccak256` inversion of `observed_slots`
/// against candidate base slots (standard `0..=64`, OpenZeppelin `__gap`
/// offsets `100..=305`, OZ v5 ERC-7201 `ERC20Storage`, and contract `PUSH32`
/// namespace constants).
fn discover_mapping_formula(
    selector: [u8; 4],
    calldata: &[u8],
    observed: &[U256],
    push32_consts: &[[u8; 32]],
) -> Option<(MappingFormula, U256)> {
    if calldata.len() < 36 || observed.is_empty() {
        return None;
    }
    let mask_addr = is_address_arg_selector(selector) || calldata[4..16] == [0u8; 12];

    let mut candidates: Vec<[u8; 32]> = Vec::with_capacity(112);
    for p in 0u64..=64 {
        candidates.push(U256::from(p).to_be_bytes::<32>());
    }
    for gap_base in [100u64, 150, 200, 250, 300] {
        for off in 0u64..=5 {
            candidates.push(U256::from(gap_base + off).to_be_bytes::<32>());
        }
    }
    for off in 0u64..=2 {
        candidates.push(add_u64_to_be32(OZ_ERC7201_ERC20_ROOT, off));
    }
    for &c in push32_consts {
        for off in 0u64..=3 {
            candidates.push(add_u64_to_be32(c, off));
        }
    }

    // 2-argument nested mapping check first if calldata carries >= 2 words (68 bytes).
    if calldata.len() >= 68 {
        let mask2 = is_address_arg_selector(selector)
            || (calldata[4..16] == [0u8; 12] && calldata[36..48] == [0u8; 12]);
        for &base_slot in &candidates {
            let f_sol = MappingFormula::Solidity2 {
                base_slot,
                mask_addr: mask2,
            };
            if let Some(derived) = f_sol.derive(calldata) {
                if observed.contains(&derived) {
                    return Some((f_sol, derived));
                }
            }
        }
        for &base_slot in &candidates[..33.min(candidates.len())] {
            let f_vyp = MappingFormula::Vyper2 {
                base_slot,
                mask_addr: mask2,
            };
            if let Some(derived) = f_vyp.derive(calldata) {
                if observed.contains(&derived) {
                    return Some((f_vyp, derived));
                }
            }
        }
    }

    // 1-argument mapping check (`balanceOf`, `nonces`, `ownerOf`, etc.).
    for &base_slot in &candidates {
        let f_sol = MappingFormula::Solidity1 {
            base_slot,
            mask_addr,
        };
        if let Some(derived) = f_sol.derive(calldata) {
            if observed.contains(&derived) {
                return Some((f_sol, derived));
            }
        }
    }
    for &base_slot in &candidates[..33.min(candidates.len())] {
        let f_vyp = MappingFormula::Vyper1 {
            base_slot,
            mask_addr,
        };
        if let Some(derived) = f_vyp.derive(calldata) {
            if observed.contains(&derived) {
                return Some((f_vyp, derived));
            }
        }
    }
    None
}

#[inline]
fn extract_selector_and_data(req: &CallRequest) -> Option<([u8; 4], &[u8])> {
    let data = req.input.input().map(|b| b.as_ref()).unwrap_or(&[]);
    if data.len() >= 4 {
        Some((data[..4].try_into().unwrap(), data))
    } else if data.is_empty() {
        Some(([0u8; 4], data))
    } else {
        None
    }
}

#[inline]
fn account_can_prefetch_storage<S: StateDB>(
    cache_db: &CacheDB<EvmStorageWrapper<S>>,
    addr: Address,
) -> bool {
    cache_db.cache.accounts.get(&addr).is_some_and(|acc| {
        !matches!(
            acc.account_state,
            AccountState::StorageCleared | AccountState::NotExisting
        )
    })
}

#[inline]
fn push_unique_addr(list: &mut Vec<Address>, addr: Address) -> bool {
    if list.contains(&addr) {
        false
    } else {
        list.push(addr);
        true
    }
}

#[inline]
fn push_unique_h256(list: &mut Vec<H256>, hash: H256) -> bool {
    if list.contains(&hash) {
        false
    } else {
        list.push(hash);
        true
    }
}

#[inline]
fn push_unique_slot(list: &mut Vec<(Address, U256)>, key: (Address, U256)) {
    if !list.contains(&key) {
        list.push(key);
    }
}

/// Resolve `effective_code_hash` for `to` given the already-populated
/// `CacheDB` (following 1 hop of EIP-1167 / EIP-7702 / EIP-1967 / ZeppelinOS /
/// UUPS proxy delegation if present in `CacheDB`).
pub(crate) fn resolve_effective_code_hash<S: StateDB>(
    cache_db: &CacheDB<EvmStorageWrapper<S>>,
    to: Address,
) -> Option<H256> {
    let acc = cache_db.cache.accounts.get(&to)?;
    let code_hash = acc.info.code_hash;
    if code_hash.is_zero() || code_hash == KECCAK_EMPTY {
        return None;
    }
    let profile = if let Some(ref code) = acc.info.code {
        get_or_analyze_code(code_hash, code)
    } else if let Some(code) = cache_db.cache.contracts.get(&code_hash) {
        get_or_analyze_code(code_hash, code)
    } else {
        return Some(code_hash);
    };

    let impl_addr = if let Some(direct) = profile.direct_delegate {
        Some(direct)
    } else if let Some(slot) = profile.proxy_impl_slot() {
        acc.storage.get(&slot).and_then(|val| {
            if val.is_zero() {
                None
            } else {
                Some(Address::from_slice(&val.to_be_bytes::<32>()[12..32]))
            }
        })
    } else {
        None
    };

    if let Some(impl_addr) = impl_addr {
        if let Some(impl_acc) = cache_db.cache.accounts.get(&impl_addr) {
            let impl_hash = impl_acc.info.code_hash;
            if !impl_hash.is_zero() && impl_hash != KECCAK_EMPTY {
                return Some(impl_hash);
            }
        }
    }
    Some(code_hash)
}

/// Check whether a call should record its `SLOAD`s to train/verify the slot
/// predictor. Invoked only when the pre-computed `observe_mask` bit is set.
pub(crate) fn should_observe_call<S: StateDB>(
    db: &RequestCacheDB<EvmStorageWrapper<S>>,
    req: &CallRequest,
) -> Option<(Address, H256, [u8; 4])> {
    if multicall_prefetch_mode() != MulticallPrefetchMode::Full {
        return None;
    }
    let to = req.to.and_then(|k| k.to().copied())?;
    if to == *utils::NATIVE_TOKEN_SENTINEL {
        return None;
    }
    let (selector, _) = extract_selector_and_data(req)?;
    let effective_code_hash =
        db.with_cache_db_mut(|cache_db| resolve_effective_code_hash(cache_db, to))?;
    let key = PatternKey {
        effective_code_hash,
        selector,
    };
    let needs = SLOT_PREDICTOR
        .get(key.shard(), &key)
        .is_none_or(|p| p.needs_observation());
    needs.then_some((to, effective_code_hash, selector))
}

/// Record observed storage slots from a successful call, and if a mapping
/// formula or verified fixed-slot pattern just became active, batch-prefetch
/// predicted slots for the remaining calls in `tail_requests` into `db`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn observe_and_prefetch_tail<S: StateDB>(
    db: &RequestCacheDB<EvmStorageWrapper<S>>,
    target: Address,
    effective_code_hash: H256,
    selector: [u8; 4],
    calldata: &[u8],
    observed_slots: &[U256],
    tail_requests: &[CallRequest],
    fast_fail: bool,
) {
    let key = PatternKey {
        effective_code_hash,
        selector,
    };
    let discovered = if calldata.len() >= 36 && !observed_slots.is_empty() {
        let (roots, roots_len) = db.with_cache_db_mut(|cache_db| {
            cache_db
                .cache
                .contracts
                .get(&effective_code_hash)
                .map(|bc| collect_push32_roots(bc.original_byte_slice()))
                .unwrap_or(([[0u8; 32]; MAX_PUSH32_CONSTS], 0))
        });
        discover_mapping_formula(selector, calldata, observed_slots, &roots[..roots_len])
    } else {
        None
    };

    let mut newly_active_pattern: Option<LearnedPattern> = None;
    SLOT_PREDICTOR.update_with(key.shard(), key, |prev| {
        let mut pat = prev.unwrap_or_default();
        let had_mapping = pat.mapping.is_some();
        let was_verified_fixed = pat.observations >= 2 && pat.fixed_len > 0;

        let mut matched_mapping_slot = None;
        if let Some((formula, slot)) = discovered {
            pat.mapping = Some(formula);
            matched_mapping_slot = Some(slot);
        } else if let Some(formula) = pat.mapping {
            matched_mapping_slot = formula.derive(calldata);
        }

        if pat.observations == 0 {
            let mut flen = 0usize;
            for &s in observed_slots {
                if Some(s) == matched_mapping_slot || is_proxy_magic_slot(s) {
                    continue;
                }
                if flen < MAX_FIXED_SLOTS {
                    pat.fixed_slots[flen] = s;
                    flen += 1;
                }
            }
            pat.fixed_len = flen as u8;
            pat.observations = 1;
        } else if pat.observations == 1 {
            // Keep only fixed slots accessed in 100% of observed executions.
            let mut kept = [U256::ZERO; MAX_FIXED_SLOTS];
            let mut klen = 0usize;
            for i in 0..pat.fixed_len as usize {
                let candidate = pat.fixed_slots[i];
                if Some(candidate) != matched_mapping_slot && observed_slots.contains(&candidate) {
                    kept[klen] = candidate;
                    klen += 1;
                }
            }
            pat.fixed_slots = kept;
            pat.fixed_len = klen as u8;
            pat.observations = 2;
        }

        let now_has_mapping = !had_mapping && pat.mapping.is_some();
        let now_has_fixed = !was_verified_fixed && pat.observations >= 2 && pat.fixed_len > 0;
        if now_has_mapping || now_has_fixed {
            newly_active_pattern = Some(pat);
        }
        pat
    });

    let Some(pat) = newly_active_pattern else {
        return;
    };
    if tail_requests.is_empty() {
        return;
    }

    let window_cap = if fast_fail {
        MAX_PREFETCH_CALLS_FAST_FAIL
    } else {
        MAX_PREFETCH_CALLS
    };
    let tail = &tail_requests[..tail_requests.len().min(window_cap)];
    db.with_cache_db_mut(|cache_db| {
        if !cache_db.db.supports_batched_reads() || !account_can_prefetch_storage(cache_db, target)
        {
            return;
        }
        let mut queries: Vec<(Address, U256)> = Vec::new();
        for req in tail {
            let Some(req_to) = req.to.and_then(|k| k.to().copied()) else {
                continue;
            };
            let Some((req_sel, req_data)) = extract_selector_and_data(req) else {
                continue;
            };
            if req_sel != selector {
                continue;
            }
            if req_to != target
                && resolve_effective_code_hash(cache_db, req_to) != Some(effective_code_hash)
            {
                continue;
            }
            collect_predicted_slots_for_call(cache_db, req_to, &pat, req_data, &mut queries);
        }
        if queries.len() >= 2 {
            batch_load_storage_into_cache_db(cache_db, &queries);
        }
    });
}

fn collect_predicted_slots_for_call<S: StateDB>(
    cache_db: &CacheDB<EvmStorageWrapper<S>>,
    target: Address,
    pat: &LearnedPattern,
    calldata: &[u8],
    queries: &mut Vec<(Address, U256)>,
) {
    let Some(acc) = cache_db.cache.accounts.get(&target) else {
        return;
    };
    if matches!(
        acc.account_state,
        AccountState::StorageCleared | AccountState::NotExisting
    ) {
        return;
    }
    if let Some(formula) = pat.mapping {
        if let Some(slot) = formula.derive(calldata) {
            if !acc.storage.contains_key(&slot) {
                push_unique_slot(queries, (target, slot));
            }
        }
    }
    if pat.observations >= 2 {
        for i in 0..pat.fixed_len as usize {
            let slot = pat.fixed_slots[i];
            if !acc.storage.contains_key(&slot) {
                push_unique_slot(queries, (target, slot));
            }
        }
    }
}

fn batch_load_accounts_and_codes<S: StateDB>(
    cache_db: &mut CacheDB<EvmStorageWrapper<S>>,
    addresses: &[Address],
    extra_targets_for_code: &[Address],
    cancel_token: &CancellationToken,
) -> bool {
    let infos = if addresses.is_empty() {
        Vec::new()
    } else {
        let Ok(infos) = cache_db.db.basic_many_ref(addresses) else {
            return false;
        };
        if cancel_token.is_cancelled() {
            return false;
        }
        infos
    };

    let mut code_hashes: Vec<H256> = Vec::new();
    for info in infos.iter().flatten() {
        let h = info.code_hash;
        if !h.is_zero() && h != KECCAK_EMPTY && !cache_db.cache.contracts.contains_key(&h) {
            push_unique_h256(&mut code_hashes, h);
        }
    }
    for &addr in extra_targets_for_code {
        if let Some(acc) = cache_db.cache.accounts.get(&addr) {
            let h = acc.info.code_hash;
            if !h.is_zero()
                && h != KECCAK_EMPTY
                && acc.info.code.is_none()
                && !cache_db.cache.contracts.contains_key(&h)
            {
                push_unique_h256(&mut code_hashes, h);
            }
        }
    }

    if !code_hashes.is_empty() {
        if let Ok(codes) = cache_db.db.code_by_hash_many_ref(&code_hashes) {
            for (code_hash, code) in code_hashes.into_iter().zip(codes) {
                cache_db.cache.contracts.insert(code_hash, code);
            }
        }
    }

    for (&address, info) in addresses.iter().zip(infos) {
        // Mirrors `CacheDB::load_account` byte-for-byte so raw zero `code_hash`
        // on EOAs survives unnormalized (`EXTCODEHASH` parity).
        let entry = match info {
            Some(info) => DbAccount {
                info,
                ..Default::default()
            },
            None => DbAccount::new_not_existing(),
        };
        cache_db.cache.accounts.insert(address, entry);
    }
    !cancel_token.is_cancelled()
}

fn batch_load_storage_into_cache_db<S: StateDB>(
    cache_db: &mut CacheDB<EvmStorageWrapper<S>>,
    queries: &[(Address, U256)],
) -> bool {
    if queries.is_empty() {
        return true;
    }
    let Ok(values) = cache_db.db.storage_many_ref(queries) else {
        return false;
    };
    for (&(addr, slot), val) in queries.iter().zip(values) {
        if let Some(acc) = cache_db.cache.accounts.get_mut(&addr) {
            if !matches!(
                acc.account_state,
                AccountState::StorageCleared | AccountState::NotExisting
            ) {
                acc.storage.entry(slot).or_insert(val);
            }
        }
    }
    true
}

/// Execute the configured multi-stage batched prefetch into `cache_db` ahead of
/// `contractMultiCall` execution.
///
/// Returns a 64-bit `observe_mask` indicating which call indices `0..64` need
/// first-touch `SLOAD` observation (zero on steady-state batches once bytecode
/// patterns have been observed twice, avoiding any per-call predictor checks in
/// the hot EVM execution loop).
pub(crate) fn prefetch_multi_call<S: StateDB>(
    requests: &[CallRequest],
    cache_db: &mut CacheDB<EvmStorageWrapper<S>>,
    fast_fail: bool,
    cancel_token: &CancellationToken,
) -> u64 {
    let mode = multicall_prefetch_mode();
    if mode == MulticallPrefetchMode::Off || requests.is_empty() {
        return 0;
    }
    let window_cap = if fast_fail {
        MAX_PREFETCH_CALLS_FAST_FAIL
    } else {
        MAX_PREFETCH_CALLS
    };
    let window = &requests[..requests.len().min(window_cap)];

    // Stage 1: Collect unique uncached caller + target addresses across the window
    // (including native ETH pseudo-ERC20 `0xeeee...` `balanceOf(address)` targets).
    let mut addresses: Vec<Address> = Vec::with_capacity(window.len() + 2);
    let mut raw_only_addresses: Vec<Address> = Vec::new();
    let mut targets: Vec<Address> = Vec::with_capacity(window.len());
    for req in window {
        let caller = req.from.unwrap_or_default();
        if caller != *utils::NATIVE_TOKEN_SENTINEL && !cache_db.cache.accounts.contains_key(&caller)
        {
            push_unique_addr(&mut addresses, caller);
        }
        if let Some(to) = req.to.and_then(|k| k.to().copied()) {
            if to != *utils::NATIVE_TOKEN_SENTINEL {
                push_unique_addr(&mut targets, to);
                if !cache_db.cache.accounts.contains_key(&to) {
                    push_unique_addr(&mut addresses, to);
                }
            } else if let Some(data) = req.input.input() {
                if data.len() >= 36 && data[..4] == [0x70, 0xa0, 0x82, 0x31] {
                    let user_addr = Address::from_slice(&data[16..36]);
                    if user_addr != *utils::NATIVE_TOKEN_SENTINEL {
                        if !cache_db.cache.accounts.contains_key(&user_addr) {
                            push_unique_addr(&mut addresses, user_addr);
                        } else {
                            push_unique_addr(&mut raw_only_addresses, user_addr);
                        }
                    }
                }
            }
        }
    }

    if !raw_only_addresses.is_empty() {
        let _ = cache_db.db.basic_many_ref(&raw_only_addresses);
    }
    if !batch_load_accounts_and_codes(cache_db, &addresses, &targets, cancel_token) {
        return 0;
    }
    if mode == MulticallPrefetchMode::AccountsAndCodeOnly {
        return 0;
    }

    // Stage 2: Zero-false-positive Proxy penetration (EIP-1167, EIP-7702,
    // EIP-1967, ZeppelinOS USDC, EIP-1822 UUPS), memoizing `(to, effective_code_hash)`
    // across `targets` so Stage 3 needs zero `CacheDB` / `CODE_PROFILES` re-probes.
    let mut proxy_slot_queries: Vec<(Address, U256)> = Vec::new();
    let mut impl_targets: Vec<Address> = Vec::new();
    let mut target_resolved: Vec<(Address, H256, CodePrefetchProfile)> =
        Vec::with_capacity(targets.len());

    for &to in &targets {
        let Some(acc) = cache_db.cache.accounts.get(&to) else {
            continue;
        };
        let code_hash = acc.info.code_hash;
        if code_hash.is_zero() || code_hash == KECCAK_EMPTY {
            continue;
        }
        let profile = if let Some(ref code) = acc.info.code {
            get_or_analyze_code(code_hash, code)
        } else if let Some(code) = cache_db.cache.contracts.get(&code_hash) {
            get_or_analyze_code(code_hash, code)
        } else {
            continue;
        };
        target_resolved.push((to, code_hash, profile));

        if let Some(direct_impl) = profile.direct_delegate {
            push_unique_addr(&mut impl_targets, direct_impl);
        }
        if let Some(impl_slot) = profile.proxy_impl_slot() {
            if !matches!(
                acc.account_state,
                AccountState::StorageCleared | AccountState::NotExisting
            ) && !acc.storage.contains_key(&impl_slot)
            {
                push_unique_slot(&mut proxy_slot_queries, (to, impl_slot));
            }
        }
        if let Some(beacon_slot) = profile.proxy_beacon_slot() {
            if !matches!(
                acc.account_state,
                AccountState::StorageCleared | AccountState::NotExisting
            ) && !acc.storage.contains_key(&beacon_slot)
            {
                push_unique_slot(&mut proxy_slot_queries, (to, beacon_slot));
            }
        }
    }

    if !proxy_slot_queries.is_empty()
        && (!batch_load_storage_into_cache_db(cache_db, &proxy_slot_queries)
            || cancel_token.is_cancelled())
    {
        return 0;
    }

    for &(to, _, profile) in &target_resolved {
        if let Some(impl_slot) = profile.proxy_impl_slot() {
            if let Some(val) = cache_db
                .cache
                .accounts
                .get(&to)
                .and_then(|acc| acc.storage.get(&impl_slot))
            {
                if !val.is_zero() {
                    let impl_addr = Address::from_slice(&val.to_be_bytes::<32>()[12..32]);
                    push_unique_addr(&mut impl_targets, impl_addr);
                }
            }
        }
        if let Some(beacon_slot) = profile.proxy_beacon_slot() {
            if let Some(val) = cache_db
                .cache
                .accounts
                .get(&to)
                .and_then(|acc| acc.storage.get(&beacon_slot))
            {
                if !val.is_zero() {
                    let beacon_addr = Address::from_slice(&val.to_be_bytes::<32>()[12..32]);
                    push_unique_addr(&mut impl_targets, beacon_addr);
                }
            }
        }
    }

    if !impl_targets.is_empty() {
        let mut missing_impl_addrs: Vec<Address> = Vec::with_capacity(impl_targets.len());
        for &addr in &impl_targets {
            if addr != *utils::NATIVE_TOKEN_SENTINEL && !cache_db.cache.accounts.contains_key(&addr)
            {
                missing_impl_addrs.push(addr);
            }
        }
        if !batch_load_accounts_and_codes(
            cache_db,
            &missing_impl_addrs,
            &impl_targets,
            cancel_token,
        ) {
            return 0;
        }
        // Upgrade each proxy's `effective_code_hash` in `target_resolved` to its
        // resolved implementation `code_hash`.
        for entry in &mut target_resolved {
            let (to, ref mut eff_hash, profile) = *entry;
            let impl_addr = if let Some(direct) = profile.direct_delegate {
                Some(direct)
            } else if let Some(impl_slot) = profile.proxy_impl_slot() {
                cache_db
                    .cache
                    .accounts
                    .get(&to)
                    .and_then(|acc| acc.storage.get(&impl_slot))
                    .and_then(|val| {
                        if val.is_zero() {
                            None
                        } else {
                            Some(Address::from_slice(&val.to_be_bytes::<32>()[12..32]))
                        }
                    })
            } else {
                None
            };
            if let Some(impl_addr) = impl_addr {
                if let Some(impl_acc) = cache_db.cache.accounts.get(&impl_addr) {
                    let h = impl_acc.info.code_hash;
                    if !h.is_zero() && h != KECCAK_EMPTY {
                        *eff_hash = h;
                    }
                }
            }
        }
    }

    // Stage 3: Predict mapping slots (e.g. `balanceOf(user)`, `allowance(a, b)`)
    // and verified fixed hot slots across all calls in the window and fetch
    // them in one `storage_many_ref`, while computing `observe_mask`.
    let mut observe_mask = if requests.len() > window.len() && window.len() < 64 {
        u64::MAX << window.len()
    } else {
        0u64
    };
    if target_resolved.is_empty() {
        return observe_mask;
    }

    let mut slot_queries: Vec<(Address, U256)> = Vec::new();
    // 4-slot L1 stack cache over `(PatternKey, Option<LearnedPattern>, remaining_obs)`
    // so 20 calls to the same `(code_hash, selector)` touch `SLOT_PREDICTOR` once.
    let mut pat_ring: [Option<(PatternKey, Option<LearnedPattern>, u8)>; 4] = [None; 4];
    let mut pat_cursor = 0usize;

    for (idx, req) in window.iter().enumerate() {
        let Some(to) = req.to.and_then(|k| k.to().copied()) else {
            continue;
        };
        let Some(&(_, effective_code_hash, _)) =
            target_resolved.iter().find(|&&(addr, _, _)| addr == to)
        else {
            continue;
        };
        let Some((selector, calldata)) = extract_selector_and_data(req) else {
            continue;
        };
        let key = PatternKey {
            effective_code_hash,
            selector,
        };
        let ring_pos = if let Some(pos) = pat_ring
            .iter()
            .position(|slot| matches!(slot, Some((k, _, _)) if *k == key))
        {
            pos
        } else {
            let pat = SLOT_PREDICTOR.get(key.shard(), &key);
            let rem_obs = 2u8.saturating_sub(pat.map_or(0, |p| p.observations));
            let pos = pat_cursor;
            pat_ring[pos] = Some((key, pat, rem_obs));
            pat_cursor = (pos + 1) & 3;
            pos
        };
        let (_, pat_opt, ref mut rem_obs) = pat_ring[ring_pos].as_mut().unwrap();
        if let Some(pat) = *pat_opt {
            collect_predicted_slots_for_call(cache_db, to, &pat, calldata, &mut slot_queries);
        }
        if *rem_obs > 0 && idx < 64 {
            observe_mask |= 1u64 << idx;
            *rem_obs -= 1;
        }
    }

    if !slot_queries.is_empty() {
        let _ = batch_load_storage_into_cache_db(cache_db, &slot_queries);
    }
    observe_mask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_eip1167_eip7702_and_standard_proxy_slots_without_push_data_false_positives() {
        let target = Address::repeat_byte(0x42);
        let mut eip1167 = Vec::with_capacity(45);
        eip1167.extend_from_slice(&EIP1167_PREFIX);
        eip1167.extend_from_slice(target.as_slice());
        eip1167.extend_from_slice(&EIP1167_SUFFIX);
        let p = analyze_bytecode(&eip1167);
        assert_eq!(p.direct_delegate, Some(target));
        assert!(p.proxy_impl_slot().is_none());

        let mut eip7702 = vec![0xef, 0x01, 0x00];
        eip7702.extend_from_slice(target.as_slice());
        let p7702 = analyze_bytecode(&eip7702);
        assert_eq!(p7702.direct_delegate, Some(target));

        // Real PUSH32 EIP-1967 implementation slot followed by SLOAD (0x54).
        let mut eip1967_code = vec![0x7f];
        eip1967_code.extend_from_slice(&EIP1967_IMPL_SLOT_BYTES);
        eip1967_code.push(0x54);
        let p1967 = analyze_bytecode(&eip1967_code);
        assert_eq!(
            p1967.proxy_impl_slot(),
            Some(U256::from_be_bytes(EIP1967_IMPL_SLOT_BYTES))
        );

        // `0x7f` appearing inside a PUSH2 immediate operand must NOT be misparsed as PUSH32.
        let mut embedded = vec![0x61, 0x00, 0x7f];
        embedded.extend_from_slice(&EIP1967_IMPL_SLOT_BYTES);
        let p_embedded = analyze_bytecode(&embedded);
        assert!(p_embedded.proxy_impl_slot().is_none());

        // Bytecode embedding both EIP-1967 implementation and beacon constants
        // (e.g. OpenZeppelin `ERC1967Utils`) must only probe `impl_slot` first
        // and skip redundant `beacon_slot` absent-page lookups.
        let mut both_slots = vec![0x7f];
        both_slots.extend_from_slice(&EIP1967_IMPL_SLOT_BYTES);
        both_slots.push(0x7f);
        both_slots.extend_from_slice(&EIP1967_BEACON_SLOT_BYTES);
        let p_both = analyze_bytecode(&both_slots);
        assert!(p_both.proxy_impl_slot().is_some());
        assert!(p_both.proxy_beacon_slot().is_none());

        let mut beacon_only = vec![0x7f];
        beacon_only.extend_from_slice(&EIP1967_BEACON_SLOT_BYTES);
        let p_beacon = analyze_bytecode(&beacon_only);
        assert!(p_beacon.proxy_impl_slot().is_none());
        assert_eq!(
            p_beacon.proxy_beacon_slot(),
            Some(U256::from_be_bytes(EIP1967_BEACON_SLOT_BYTES))
        );
    }

    #[test]
    fn discovers_solidity_vyper_oz_gap_and_erc7201_mapping_formulas() {
        let user = Address::repeat_byte(0xab);
        let spender = Address::repeat_byte(0xcd);
        let sel_bal = [0x70, 0xa0, 0x82, 0x31];
        let mut calldata_bal = vec![0x70, 0xa0, 0x82, 0x31];
        calldata_bal.extend_from_slice(&[0u8; 12]);
        calldata_bal.extend_from_slice(user.as_slice());

        // OpenZeppelin Upgradeable `__gap[50]` -> slot 51.
        let mut preimage = [0u8; 64];
        preimage[12..32].copy_from_slice(user.as_slice());
        preimage[32..64].copy_from_slice(&U256::from(51).to_be_bytes::<32>());
        let oz_v4_slot = U256::from_be_bytes(keccak256(preimage).0);

        let (formula, matched) =
            discover_mapping_formula(sel_bal, &calldata_bal, &[U256::from(7), oz_v4_slot], &[])
                .expect("should discover slot 51");
        assert_eq!(matched, oz_v4_slot);

        // Derives exact slot for a brand-new user.
        let user2 = Address::repeat_byte(0xef);
        let mut calldata_bal2 = vec![0x70, 0xa0, 0x82, 0x31];
        calldata_bal2.extend_from_slice(&[0u8; 12]);
        calldata_bal2.extend_from_slice(user2.as_slice());
        let mut expected_pre = [0u8; 64];
        expected_pre[12..32].copy_from_slice(user2.as_slice());
        expected_pre[32..64].copy_from_slice(&U256::from(51).to_be_bytes::<32>());
        assert_eq!(
            formula.derive(&calldata_bal2),
            Some(U256::from_be_bytes(keccak256(expected_pre).0))
        );

        // 2-level allowance(owner, spender) on OpenZeppelin v5 ERC-7201 root + 1.
        let sel_allow = [0xdd, 0x62, 0xed, 0x3e];
        let mut calldata_allow = vec![0xdd, 0x62, 0xed, 0x3e];
        calldata_allow.extend_from_slice(&[0u8; 12]);
        calldata_allow.extend_from_slice(user.as_slice());
        calldata_allow.extend_from_slice(&[0u8; 12]);
        calldata_allow.extend_from_slice(spender.as_slice());

        let allow_root = add_u64_to_be32(OZ_ERC7201_ERC20_ROOT, 1);
        let mut inner = [0u8; 64];
        inner[12..32].copy_from_slice(user.as_slice());
        inner[32..64].copy_from_slice(&allow_root);
        let h1 = keccak256(inner);
        let mut outer = [0u8; 64];
        outer[12..32].copy_from_slice(spender.as_slice());
        outer[32..64].copy_from_slice(&h1.0);
        let allow_slot = U256::from_be_bytes(keccak256(outer).0);

        let (allow_formula, allow_matched) =
            discover_mapping_formula(sel_allow, &calldata_allow, &[allow_slot], &[])
                .expect("should discover ERC-7201 allowance");
        assert_eq!(allow_matched, allow_slot);
        assert_eq!(allow_formula.derive(&calldata_allow), Some(allow_slot));
    }
}
