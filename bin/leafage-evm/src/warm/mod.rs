use anyhow::Result;
use leafage_evm_rpc::{
    classify_proxy_bytecode, hash_account_address, hash_storage_slot_u256, lookup_proxy_profile,
    CodePrefetchProfile, HotspotCollector,
};
use leafage_evm_storage::{
    get_era_balance_key, get_era_code_key, get_era_nonce_key, get_ovm_balance_key, EvmStorageRead,
    MultiStorage, PageCacheRestoreReport, StateDB, StateDBProvider, StateTree, StateTypes,
    ERA_ACCOUNT_CODE_ADDRESS, ERA_BASE_TOKEN_ADDRESS, ERA_NONCE_HOLDER_ADDRESS,
};
use leafage_evm_types::{Address, BlockId, H256, KECCAK256_EMPTY, U256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tracing::{error, info, warn};

const V4_WARM_PAGES_THRESHOLD: u64 = 1_024;
const COLD_ACCOUNT_BUDGET: usize = 3_072;
const COLD_SLOT_BUDGET: usize = 12_288;
const COLD_PROXY_BUDGET: usize = 512;

const FAST_ACCOUNT_BUDGET: usize = 512;
const FAST_SLOT_BUDGET: usize = 2_048;
const FAST_PROXY_BUDGET: usize = 256;

const BASIC_BATCH_SIZE: usize = 128;
const CODE_BATCH_SIZE: usize = 64;
const STORAGE_BATCH_SIZE: usize = 256;
const LOW_SLOT_CONTRACT_CAP: usize = 320;
const LOW_SLOT_COUNT: u64 = 8;

const SEGMENT_SCAN_BLOCKS: u64 = 9_600;
const SEGMENT_SCAN_MAX_IO_BYTES: u64 = 16 << 20;

#[derive(Clone, Debug)]
pub enum WarmupOutcome {
    Completed(HydrationStats),
    Degraded {
        stats: HydrationStats,
        reason: String,
    },
    Cancelled,
}

pub type DeferredWarmupJob =
    Box<dyn FnOnce(Arc<AtomicBool>) -> Pin<Box<dyn Future<Output = WarmupOutcome> + Send>> + Send>;

#[derive(Clone, Debug, Default)]
pub struct HydrationStats {
    pub mode: &'static str,
    pub v4_restored_pages: u64,
    pub segment_scanned_pages: usize,
    pub accounts_queried: usize,
    pub codes_loaded: usize,
    pub proxy_slots_probed: usize,
    pub proxy_impls_loaded: usize,
    pub slots_queried: usize,
    pub elapsed_ms: u64,
}

pub struct WarmupConfig {
    pub normalize_state_key: bool,
    pub zksync: bool,
    pub ovm_address: Option<H256>,
    pub diff_depth_limit: usize,
}

fn is_v4_page_cache_substantially_warm(report: Option<PageCacheRestoreReport>) -> bool {
    let Some(r) = report else {
        return false;
    };
    if r.warmed_pages < V4_WARM_PAGES_THRESHOLD || r.failed_spans > 0 {
        return false;
    }
    r.declared_pages == 0 || r.valid_pages.saturating_mul(10) >= r.declared_pages.saturating_mul(7)
}

pub fn build_deferred_warmup<DB, S>(
    db: MultiStorage,
    tree: Arc<StateTree<DB, S>>,
    hotspot_collector: HotspotCollector,
    cfg: WarmupConfig,
) -> DeferredWarmupJob
where
    S: StateTypes,
    DB: StateDBProvider,
    Arc<StateTree<DB, S>>: EvmStorageRead<S>,
{
    Box::new(move |cancel: Arc<AtomicBool>| {
        Box::pin(async move {
            run_pre_registration_warmup(db, tree, hotspot_collector, cfg, cancel).await
        })
    })
}

async fn run_pre_registration_warmup<DB, S>(
    db: MultiStorage,
    tree: Arc<StateTree<DB, S>>,
    hotspot_collector: HotspotCollector,
    cfg: WarmupConfig,
    cancel: Arc<AtomicBool>,
) -> WarmupOutcome
where
    S: StateTypes,
    DB: StateDBProvider,
    Arc<StateTree<DB, S>>: EvmStorageRead<S>,
{
    if cancel.load(Ordering::Acquire) {
        return WarmupOutcome::Cancelled;
    }
    let started = Instant::now();
    let restore_report = db.page_cache_restore_report();
    let v4_warm = is_v4_page_cache_substantially_warm(restore_report);
    let initial_collector_stats = hotspot_collector.stats();

    // Pure in-memory capability check (`RocksDBState` uses `batched_multi_get_cf_opt`,
    // `RocksDBArchive` v4 reports `Some(PageCacheRestoreReport)`), avoiding any
    // blocking storage call on the async runtime thread.
    let supports_batched =
        restore_report.is_some() || matches!(db, MultiStorage::RocksDBState(_));

    let mode = if v4_warm {
        "rolling_fast"
    } else if !supports_batched {
        "legacy_bounded"
    } else {
        "cold_hydrate"
    };

    let mut stats = HydrationStats {
        mode,
        v4_restored_pages: restore_report.map_or(0, |r| r.warmed_pages),
        ..Default::default()
    };
    let mut degraded_reason: Option<String> = None;

    let needs_segment_discovery = !v4_warm
        && (!initial_collector_stats.loaded_from_disk
            || initial_collector_stats.account_count < FAST_ACCOUNT_BUDGET
            || initial_collector_stats.slot_count < FAST_SLOT_BUDGET);

    if needs_segment_discovery && !cancel.load(Ordering::Acquire) {
        let scan_db = db.clone();
        let scan_cancel = cancel.clone();
        let scan_res = tokio::task::spawn_blocking(move || {
            scan_db.scan_recent_hot_keys(
                SEGMENT_SCAN_BLOCKS,
                SEGMENT_SCAN_MAX_IO_BYTES,
                COLD_ACCOUNT_BUDGET * 2,
                COLD_SLOT_BUDGET * 2,
                &scan_cancel,
            )
        })
        .await;

        if cancel.load(Ordering::Acquire) {
            return WarmupOutcome::Cancelled;
        }
        match scan_res {
            Ok(Some(hot)) => {
                stats.segment_scanned_pages = hot.scanned_pages;
                if hot.had_error {
                    let msg = "archive v4 delta-segment scan encountered an I/O or decode error"
                        .to_string();
                    warn!(target: "warmup", "{msg}");
                    degraded_reason = Some(msg);
                }
                if !hot.accounts.is_empty() || !hot.slots.is_empty() {
                    info!(
                        target: "warmup",
                        segments = hot.scanned_segments,
                        pages = hot.scanned_pages,
                        records = hot.scanned_records,
                        io_kib = hot.io_bytes / 1024,
                        accounts = hot.accounts.len(),
                        slots = hot.slots.len(),
                        "discovered hot keys from local archive v4 delta segments"
                    );
                    hotspot_collector
                        .ingest_hashed_hot_keys(&hot.accounts, &hot.slots)
                        .await;
                }
            }
            Ok(None) => {}
            Err(err) => {
                let msg = format!("segment scan worker join error: {err}");
                error!(target: "warmup", "{msg}");
                degraded_reason = Some(msg);
            }
        }
    }

    if cancel.load(Ordering::Acquire) {
        return WarmupOutcome::Cancelled;
    }

    let (acct_budget, slot_budget, proxy_budget) = if v4_warm || !supports_batched {
        (FAST_ACCOUNT_BUDGET, FAST_SLOT_BUDGET, FAST_PROXY_BUDGET)
    } else {
        (COLD_ACCOUNT_BUDGET, COLD_SLOT_BUDGET, COLD_PROXY_BUDGET)
    };

    let tail_diffs = tree.recent_canonical_diffs(cfg.diff_depth_limit.max(1));
    let plan = hotspot_collector
        .ranked_warmup_plan(tail_diffs, acct_budget, slot_budget)
        .await;

    if cancel.load(Ordering::Acquire) {
        return WarmupOutcome::Cancelled;
    }

    if !plan.account_keys.is_empty() || !plan.slot_keys.is_empty() || !plan.raw_accounts.is_empty()
    {
        let hydrate_tree = tree.clone();
        let hydrate_cancel = cancel.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            hydrate_storage_working_set::<DB, S>(
                &hydrate_tree,
                &plan.account_keys,
                &plan.raw_accounts,
                &plan.slot_keys,
                proxy_budget,
                cfg.normalize_state_key,
                cfg.zksync,
                cfg.ovm_address,
                &hydrate_cancel,
            )
        })
        .await;

        if cancel.load(Ordering::Acquire) {
            return WarmupOutcome::Cancelled;
        }

        match outcome {
            Ok(Ok((hydrated, resolved_impls))) => {
                stats.accounts_queried = hydrated.accounts_queried;
                stats.codes_loaded = hydrated.codes_loaded;
                stats.proxy_slots_probed = hydrated.proxy_slots_probed;
                stats.proxy_impls_loaded = hydrated.proxy_impls_loaded;
                stats.slots_queried = hydrated.slots_queried;
                if !resolved_impls.is_empty() && !cancel.load(Ordering::Acquire) {
                    hotspot_collector
                        .ingest_resolved_impl_addresses(resolved_impls)
                        .await;
                }
            }
            Ok(Err(err)) => {
                let msg = format!("{err:#}");
                warn!(target: "warmup", "storage hydration encountered an error: {msg}");
                degraded_reason = Some(msg);
            }
            Err(err) => {
                let msg = format!("hydration worker join error: {err}");
                error!(target: "warmup", "{msg}");
                degraded_reason = Some(msg);
            }
        }
    }

    if cancel.load(Ordering::Acquire) {
        return WarmupOutcome::Cancelled;
    }

    if !v4_warm && (stats.accounts_queried > 0 || stats.slots_queried > 0) {
        let snap_cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            if !snap_cancel.load(Ordering::Acquire) {
                db.save_page_cache_snapshot("warmup");
            }
        });
    }

    stats.elapsed_ms = started.elapsed().as_millis() as u64;
    info!(
        target: "warmup",
        mode = stats.mode,
        v4_restored_pages = stats.v4_restored_pages,
        seg_pages = stats.segment_scanned_pages,
        accounts = stats.accounts_queried,
        codes = stats.codes_loaded,
        proxy_probes = stats.proxy_slots_probed,
        proxy_impls = stats.proxy_impls_loaded,
        slots = stats.slots_queried,
        elapsed_ms = stats.elapsed_ms,
        "pre-registration warmup finished"
    );

    if let Some(reason) = degraded_reason {
        WarmupOutcome::Degraded { stats, reason }
    } else {
        WarmupOutcome::Completed(stats)
    }
}

#[derive(Default)]
struct StorageWaveCounts {
    accounts_queried: usize,
    codes_loaded: usize,
    proxy_slots_probed: usize,
    proxy_impls_loaded: usize,
    slots_queried: usize,
}

#[allow(clippy::too_many_arguments)]
fn hydrate_storage_working_set<DB, S>(
    tree: &Arc<StateTree<DB, S>>,
    account_keys: &[H256],
    raw_accounts: &[Address],
    slot_keys: &[(H256, H256)],
    proxy_budget: usize,
    normalize_state_key: bool,
    zksync: bool,
    ovm_address: Option<H256>,
    cancel: &AtomicBool,
) -> Result<(StorageWaveCounts, Vec<Address>)>
where
    S: StateTypes,
    DB: StateDBProvider,
    Arc<StateTree<DB, S>>: EvmStorageRead<S>,
{
    let mut counts = StorageWaveCounts::default();
    let mut resolved_impl_addrs: Vec<Address> = Vec::new();
    if cancel.load(Ordering::Relaxed) {
        return Ok((counts, resolved_impl_addrs));
    }

    let latest_state = || {
        EvmStorageRead::<S>::state_at(tree, BlockId::latest())
            .map_err(|e| anyhow::anyhow!("failed to open latest state for warmup: {e}"))
    };
    if latest_state()?.is_none() {
        return Ok((counts, resolved_impl_addrs));
    }

    let mut visited_accounts: HashSet<H256> =
        HashSet::with_capacity(account_keys.len() + raw_accounts.len() + proxy_budget);
    let mut owner_code_hashes: Vec<(H256, H256)> = Vec::new();
    let mut visited_codes: HashSet<H256> = HashSet::new();
    let mut unique_codes: Vec<H256> = Vec::new();

    // Wave 1a: Chain-aware batched system-storage resolution for known 20-byte
    // addresses on zkSync Era and OVM.
    if (zksync || ovm_address.is_some()) && !raw_accounts.is_empty() {
        let era_code_owner = hash_account_address(&ERA_ACCOUNT_CODE_ADDRESS);
        let era_bal_owner = hash_account_address(&ERA_BASE_TOKEN_ADDRESS);
        let era_nonce_owner = hash_account_address(&ERA_NONCE_HOLDER_ADDRESS);

        for chunk in raw_accounts.chunks(BASIC_BATCH_SIZE) {
            if cancel.load(Ordering::Relaxed) {
                return Ok((counts, resolved_impl_addrs));
            }
            let Some(state) = latest_state()? else {
                return Ok((counts, resolved_impl_addrs));
            };
            if let Some(ovm_key) = ovm_address {
                let pairs: Vec<(H256, H256)> = chunk
                    .iter()
                    .map(|&addr| {
                        let sk: H256 = alloy::primitives::keccak256(get_ovm_balance_key(addr));
                        (ovm_key, sk)
                    })
                    .collect();
                let _ = StateDB::<S>::storage_many(&state, &pairs)
                    .map_err(|e| anyhow::anyhow!("warmup ovm balance storage_many failed: {e}"))?;
                counts.slots_queried += pairs.len();
            }
            if zksync {
                let mut sys_pairs: Vec<(H256, H256)> = Vec::with_capacity(chunk.len() * 3);
                for &addr in chunk {
                    sys_pairs.push((
                        era_code_owner,
                        alloy::primitives::keccak256(get_era_code_key(addr).as_slice()),
                    ));
                    sys_pairs.push((
                        era_bal_owner,
                        alloy::primitives::keccak256(get_era_balance_key(addr).as_slice()),
                    ));
                    sys_pairs.push((
                        era_nonce_owner,
                        alloy::primitives::keccak256(get_era_nonce_key(addr).as_slice()),
                    ));
                }
                let vals = StateDB::<S>::storage_many(&state, &sys_pairs).map_err(|e| {
                    anyhow::anyhow!("warmup zksync system storage_many failed: {e}")
                })?;
                counts.slots_queried += sys_pairs.len();
                for (i, &addr) in chunk.iter().enumerate() {
                    let ch = H256::from(vals[i * 3].to_be_bytes());
                    if !ch.is_zero() && ch != KECCAK256_EMPTY {
                        let addr_key = hash_account_address(&addr);
                        owner_code_hashes.push((addr_key, ch));
                        if visited_codes.insert(ch) {
                            unique_codes.push(ch);
                        }
                    }
                }
            }
        }
    }

    // Wave 1b: Batched hashed account lookups (`basic_many`).
    let mut unique_accounts: Vec<H256> = Vec::with_capacity(account_keys.len());
    for &k in account_keys {
        if !k.is_zero() && visited_accounts.insert(k) {
            unique_accounts.push(k);
        }
    }

    for chunk in unique_accounts.chunks(BASIC_BATCH_SIZE) {
        if cancel.load(Ordering::Relaxed) {
            return Ok((counts, resolved_impl_addrs));
        }
        let Some(state) = latest_state()? else {
            return Ok((counts, resolved_impl_addrs));
        };
        let accounts = StateDB::<S>::basic_many(&state, chunk)
            .map_err(|e| anyhow::anyhow!("warmup basic_many failed: {e}"))?;
        counts.accounts_queried += chunk.len();
        for (&addr_key, maybe_acc) in chunk.iter().zip(accounts.iter()) {
            let Some(acc) = maybe_acc else { continue };
            let code_hash = S::account_code_hash(acc);
            if !code_hash.is_zero() && code_hash != KECCAK256_EMPTY {
                owner_code_hashes.push((addr_key, code_hash));
                if visited_codes.insert(code_hash) {
                    unique_codes.push(code_hash);
                }
            }
        }
    }

    // Wave 2: Batched bytecode loads + JUMPDEST analysis cache + proxy classification.
    let mut local_profiles: HashMap<H256, CodePrefetchProfile> =
        HashMap::with_capacity(unique_codes.len());
    for chunk in unique_codes.chunks(CODE_BATCH_SIZE) {
        if cancel.load(Ordering::Relaxed) {
            return Ok((counts, resolved_impl_addrs));
        }
        let Some(state) = latest_state()? else {
            return Ok((counts, resolved_impl_addrs));
        };
        let codes = StateDB::<S>::code_by_hash_many(&state, chunk)
            .map_err(|e| anyhow::anyhow!("warmup code_by_hash_many failed: {e}"))?;
        for (&code_hash, code) in chunk.iter().zip(codes.iter()) {
            let raw = S::raw_code(code);
            if !raw.is_empty() {
                counts.codes_loaded += 1;
                local_profiles.insert(code_hash, classify_proxy_bytecode(code_hash, raw.as_ref()));
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Ok((counts, resolved_impl_addrs));
    }

    // Wave 3: 1-hop proxy penetration (EIP-1167 / EIP-7702 / EIP-1967 / ZeppelinOS / EIP-1822).
    let mut visited_slots: HashSet<(H256, H256)> = HashSet::with_capacity(slot_keys.len() + 256);
    if proxy_budget > 0 {
        let mut proxy_slot_queries: Vec<(H256, H256)> = Vec::new();
        let mut impl_account_keys: Vec<H256> = Vec::new();
        let mut impl_raw_addrs: Vec<Address> = Vec::new();

        for &(owner_key, code_hash) in &owner_code_hashes {
            let Some(profile) = local_profiles
                .get(&code_hash)
                .copied()
                .or_else(|| lookup_proxy_profile(code_hash))
            else {
                continue;
            };
            if let Some(delegate) = profile.direct_delegate() {
                if !delegate.is_zero() {
                    resolved_impl_addrs.push(delegate);
                    let impl_key = hash_account_address(&delegate);
                    if impl_account_keys.len() < proxy_budget && visited_accounts.insert(impl_key) {
                        impl_account_keys.push(impl_key);
                        impl_raw_addrs.push(delegate);
                    }
                }
            } else if let Some(raw_slot) = profile
                .proxy_impl_slot()
                .or_else(|| profile.proxy_beacon_slot())
            {
                let slot_key = hash_storage_slot_u256(raw_slot, normalize_state_key);
                if proxy_slot_queries.len() < proxy_budget * 2
                    && visited_slots.insert((owner_key, slot_key))
                {
                    proxy_slot_queries.push((owner_key, slot_key));
                }
            }
        }

        for chunk in proxy_slot_queries.chunks(BASIC_BATCH_SIZE) {
            if cancel.load(Ordering::Relaxed) {
                return Ok((counts, resolved_impl_addrs));
            }
            let Some(state) = latest_state()? else {
                return Ok((counts, resolved_impl_addrs));
            };
            let values = StateDB::<S>::storage_many(&state, chunk)
                .map_err(|e| anyhow::anyhow!("warmup proxy storage_many failed: {e}"))?;
            counts.proxy_slots_probed += chunk.len();
            for val in values {
                if val.is_zero() {
                    continue;
                }
                let be: [u8; 32] = val.to_be_bytes();
                let addr = Address::from_slice(&be[12..32]);
                if !addr.is_zero() && be[..12] == [0u8; 12] {
                    resolved_impl_addrs.push(addr);
                    let impl_key = hash_account_address(&addr);
                    if impl_account_keys.len() < proxy_budget && visited_accounts.insert(impl_key) {
                        impl_account_keys.push(impl_key);
                        impl_raw_addrs.push(addr);
                    }
                }
            }
        }

        if !impl_account_keys.is_empty() {
            let mut impl_codes: Vec<H256> = Vec::new();
            if zksync && !impl_raw_addrs.is_empty() {
                let era_code_owner = hash_account_address(&ERA_ACCOUNT_CODE_ADDRESS);
                for chunk in impl_raw_addrs.chunks(BASIC_BATCH_SIZE) {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok((counts, resolved_impl_addrs));
                    }
                    let Some(state) = latest_state()? else {
                        return Ok((counts, resolved_impl_addrs));
                    };
                    let pairs: Vec<(H256, H256)> = chunk
                        .iter()
                        .map(|&addr| {
                            (
                                era_code_owner,
                                alloy::primitives::keccak256(get_era_code_key(addr).as_slice()),
                            )
                        })
                        .collect();
                    let vals = StateDB::<S>::storage_many(&state, &pairs).map_err(|e| {
                        anyhow::anyhow!("warmup zksync impl storage_many failed: {e}")
                    })?;
                    counts.slots_queried += pairs.len();
                    for val in vals {
                        let ch = H256::from(val.to_be_bytes());
                        if !ch.is_zero() && ch != KECCAK256_EMPTY && visited_codes.insert(ch) {
                            impl_codes.push(ch);
                        }
                    }
                }
            }
            for chunk in impl_account_keys.chunks(BASIC_BATCH_SIZE) {
                if cancel.load(Ordering::Relaxed) {
                    return Ok((counts, resolved_impl_addrs));
                }
                let Some(state) = latest_state()? else {
                    return Ok((counts, resolved_impl_addrs));
                };
                let accounts = StateDB::<S>::basic_many(&state, chunk)
                    .map_err(|e| anyhow::anyhow!("warmup impl basic_many failed: {e}"))?;
                counts.proxy_impls_loaded += chunk.len();
                for acc in accounts.into_iter().flatten() {
                    let ch = S::account_code_hash(&acc);
                    if !ch.is_zero() && ch != KECCAK256_EMPTY && visited_codes.insert(ch) {
                        impl_codes.push(ch);
                    }
                }
            }
            for chunk in impl_codes.chunks(CODE_BATCH_SIZE) {
                if cancel.load(Ordering::Relaxed) {
                    return Ok((counts, resolved_impl_addrs));
                }
                let Some(state) = latest_state()? else {
                    return Ok((counts, resolved_impl_addrs));
                };
                let codes = StateDB::<S>::code_by_hash_many(&state, chunk)
                    .map_err(|e| anyhow::anyhow!("warmup impl code_by_hash_many failed: {e}"))?;
                for (&ch, code) in chunk.iter().zip(codes.iter()) {
                    let raw = S::raw_code(code);
                    if !raw.is_empty() {
                        counts.codes_loaded += 1;
                        let _ = classify_proxy_bytecode(ch, raw.as_ref());
                    }
                }
            }
        }
    }

    // Wave 4: Batched hot storage slot hydration + low protocol config/metadata slots (`0..8`).
    let mut remaining_slots: Vec<(H256, H256)> =
        Vec::with_capacity(slot_keys.len() + LOW_SLOT_CONTRACT_CAP * (LOW_SLOT_COUNT as usize));
    for &pair in slot_keys {
        if !pair.0.is_zero() && visited_slots.insert(pair) {
            remaining_slots.push(pair);
        }
    }
    let low_slot_hashes: [H256; LOW_SLOT_COUNT as usize] = std::array::from_fn(|i| {
        hash_storage_slot_u256(U256::from(i as u64), normalize_state_key)
    });
    for &(owner_key, _) in owner_code_hashes.iter().take(LOW_SLOT_CONTRACT_CAP) {
        for &sk in &low_slot_hashes {
            if visited_slots.insert((owner_key, sk)) {
                remaining_slots.push((owner_key, sk));
            }
        }
    }
    for chunk in remaining_slots.chunks(STORAGE_BATCH_SIZE) {
        if cancel.load(Ordering::Relaxed) {
            return Ok((counts, resolved_impl_addrs));
        }
        let Some(state) = latest_state()? else {
            return Ok((counts, resolved_impl_addrs));
        };
        let _ = StateDB::<S>::storage_many(&state, chunk)
            .map_err(|e| anyhow::anyhow!("warmup storage_many failed: {e}"))?;
        counts.slots_queried += chunk.len();
    }

    Ok((counts, resolved_impl_addrs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use leafage_evm_storage::{
        init_archive_schema, ArchiveSchema, EvmStorageWrite, RevmState, StateTreeConfig,
    };
    use leafage_evm_types::{
        AccountStorageDiff, Block, BlockInfo, BlockStorageDiff, Bytes, IndexValuePair, NewAccount,
        NewCode,
    };
    use std::time::Duration;

    #[tokio::test]
    async fn day_one_cold_archive_v4_discovers_segments_penetrates_eip1967_proxy_and_saves_snapshot()
    {
        let _guard = crate::ARCHIVE_TEST_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "leafage-warm-day1-e2e-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        init_archive_schema(&dir, ArchiveSchema::V4).unwrap();

        let proxy_addr = Address::repeat_byte(0xAA);
        let impl_addr = Address::repeat_byte(0xBB);
        let proxy_key = hash_account_address(&proxy_addr);
        let impl_key = hash_account_address(&impl_addr);

        let eip1967_slot_bytes: [u8; 32] = [
            0x36, 0x08, 0x94, 0xa1, 0x3b, 0xa1, 0xa3, 0x21, 0x06, 0x67, 0xc8, 0x28, 0x49, 0x2d,
            0xb9, 0x8d, 0xca, 0x3e, 0x20, 0x76, 0xcc, 0x37, 0x35, 0xa9, 0x20, 0xa3, 0xca, 0x50,
            0x5d, 0x38, 0x2b, 0xbc,
        ];
        let mut proxy_code_vec = vec![0x7f];
        proxy_code_vec.extend_from_slice(&eip1967_slot_bytes);
        proxy_code_vec.extend_from_slice(&[0x54, 0x5a, 0xf4, 0x00]);
        let proxy_bytes = Bytes::from(proxy_code_vec);
        let proxy_code_hash: H256 = alloy::primitives::keccak256(proxy_bytes.as_ref());

        let impl_bytes =
            Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
        let impl_code_hash: H256 = alloy::primitives::keccak256(impl_bytes.as_ref());

        let eip1967_slot_key =
            hash_storage_slot_u256(U256::from_be_bytes(eip1967_slot_bytes), false);
        let mut impl_word = [0u8; 32];
        impl_word[12..32].copy_from_slice(impl_addr.as_slice());
        let hot_slot_key = hash_storage_slot_u256(U256::from(77u64), false);

        {
            let db = MultiStorage::open(&dir, 64, true, true, false).unwrap();
            let mut b1 = BlockInfo {
                inner: Block::empty(Default::default()),
                other: Default::default(),
            };
            b1.inner.header.hash = H256::repeat_byte(0x01);
            b1.inner.header.inner.number = 1;
            let d1 = BlockStorageDiff {
                hash: H256::repeat_byte(0x01),
                new_accounts: vec![
                    NewAccount {
                        address: proxy_key,
                        nonce: 1,
                        balance: U256::ZERO,
                        code_hash: proxy_code_hash,
                    },
                    NewAccount {
                        address: impl_key,
                        nonce: 1,
                        balance: U256::ZERO,
                        code_hash: impl_code_hash,
                    },
                ],
                new_codes: vec![
                    NewCode {
                        code_hash: proxy_code_hash,
                        code: proxy_bytes,
                    },
                    NewCode {
                        code_hash: impl_code_hash,
                        code: impl_bytes,
                    },
                ],
                storage_diffs: vec![AccountStorageDiff {
                    address: proxy_key,
                    diffs: vec![
                        IndexValuePair {
                            index: eip1967_slot_key,
                            value: U256::from_be_bytes(impl_word),
                        },
                        IndexValuePair {
                            index: hot_slot_key,
                            value: U256::from(123u64),
                        },
                    ],
                }],
                ..Default::default()
            };
            let writer = StateDBProvider::state_at(&db, BlockId::latest())
                .unwrap()
                .unwrap();
            EvmStorageWrite::update_block(&writer, b1, d1).unwrap();
            if let MultiStorage::RocksDBArchive(ref arch) = db {
                arch.compact().unwrap();
            }

            let mut b2 = BlockInfo {
                inner: Block::empty(Default::default()),
                other: Default::default(),
            };
            b2.inner.header.hash = H256::repeat_byte(0x02);
            b2.inner.header.inner.number = 2;
            b2.inner.header.inner.parent_hash = H256::repeat_byte(0x01);
            let d2 = BlockStorageDiff {
                hash: H256::repeat_byte(0x02),
                parent_hash: H256::repeat_byte(0x01),
                storage_diffs: vec![AccountStorageDiff {
                    address: proxy_key,
                    diffs: vec![IndexValuePair {
                        index: hot_slot_key,
                        value: U256::from(999u64),
                    }],
                }],
                ..Default::default()
            };
            EvmStorageWrite::update_block(&writer, b2, d2).unwrap();
            drop(writer);
            if let MultiStorage::RocksDBArchive(ref arch) = db {
                arch.flush().unwrap();
            }
        }

        let hot_pages_path = dir.join("LEAFAGE_V4_HOT_PAGES");
        let _ = std::fs::remove_file(&hot_pages_path);

        let db = MultiStorage::open(&dir, 64, true, true, false).unwrap();
        let warm_db = db.clone();
        let tree: Arc<StateTree<MultiStorage, RevmState>> =
            Arc::new(StateTree::new(db, StateTreeConfig::default()).unwrap());
        assert_eq!(
            warm_db.page_cache_restore_report().unwrap().warmed_pages,
            0,
            "cold new-node simulation must start with 0 restored v4 pages"
        );
        assert!(tree.recent_canonical_diffs(16).is_empty());

        let hotspots_path = dir.join("hotspots.json");
        let collector = HotspotCollector::new(hotspots_path.clone()).await.unwrap();
        let job = build_deferred_warmup(
            warm_db,
            tree.clone(),
            collector.clone(),
            WarmupConfig {
                normalize_state_key: false,
                zksync: false,
                ovm_address: None,
                diff_depth_limit: 64,
            },
        );

        let outcome = job(Arc::new(AtomicBool::new(false))).await;
        let WarmupOutcome::Completed(stats) = outcome else {
            panic!("expected WarmupOutcome::Completed, got {outcome:?}");
        };
        assert_eq!(stats.mode, "cold_hydrate");
        assert!(stats.segment_scanned_pages > 0);
        assert_eq!(stats.proxy_impls_loaded, 1);

        let plan_after = collector.ranked_warmup_plan(Vec::new(), 16, 16).await;
        assert_eq!(plan_after.raw_accounts, vec![impl_addr]);
        assert!(plan_after.account_keys.contains(&impl_key));

        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while !hot_pages_path.exists() && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(hot_pages_path.exists());

        collector.shutdown().await.unwrap();
        assert!(hotspots_path.exists());
        drop(tree);

        let db_reopen = MultiStorage::open(&dir, 64, true, true, false).unwrap();
        assert!(db_reopen.page_cache_restore_report().unwrap().warmed_pages > 0);
        drop(db_reopen);

        leafage_evm_storage::set_inverted_block_encoding(false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
