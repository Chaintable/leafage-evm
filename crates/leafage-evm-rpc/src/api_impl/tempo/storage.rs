use super::{
    api::{TempoApiImpl, TempoEvmCustomConfig},
    projection::Source,
};
use crate::api_impl::core::Api;
use alloy::primitives::{Address, B256};
use leafage_evm_chains::tempo::commitment;
use leafage_evm_storage::{BlockIndex, EvmStorageRead};
use leafage_evm_types::{BlockId, BlockInfo, Header};
use std::sync::{Arc, OnceLock};
use std::{collections::HashMap, sync::Mutex};

/// The selected block supplies the base field. Only committed sequential simulations
/// add to the overlay; a read-only multicall drops its transaction session.
pub(super) struct AccountStorage {
    header: OnceLock<Header>,
    read: Box<dyn Fn(&Header, Address) -> Result<B256, String> + Send + Sync>,
    writes: Mutex<HashMap<Address, B256>>,
}

impl AccountStorage {
    fn new(
        read: impl Fn(&Header, Address) -> Result<B256, String> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            header: OnceLock::new(),
            read: Box::new(read),
            writes: Default::default(),
        })
    }

    pub(super) fn select_block(&self, header: &Header) -> bool {
        self.header.get_or_init(|| header.clone()).hash == header.hash
    }

    pub(super) fn enter(self: &Arc<Self>) -> commitment::Scope {
        let storage = Arc::clone(self);
        commitment::enter(move |address| {
            if let Some(value) = storage.writes.lock().unwrap().get(&address).copied() {
                return Ok(value);
            }
            let header = storage
                .header
                .get()
                .ok_or("TEMPO_PROJECTION_DATA_UNAVAILABLE: missing selected block")?;
            (storage.read)(header, address)
        })
    }

    pub(super) fn commit(&self, session: commitment::Scope) {
        let changes = session.into_changes();
        if !changes.is_empty() {
            self.writes.lock().unwrap().extend(changes);
        }
    }
}

#[derive(Clone)]
pub(crate) struct TempoStorage<D> {
    db: D,
    source: Arc<Source<D>>,
    // Present only on an execution request. state_at supplies the same view returned to the EVM.
    accounts: Option<Arc<OnceLock<Arc<AccountStorage>>>>,
}

impl<D> TempoStorage<D> {
    pub(super) fn accounts(&self) -> Option<&Arc<AccountStorage>> {
        self.accounts.as_ref()?.get()
    }
}

impl<D: EvmStorageRead + BlockIndex + Clone + Send + Sync + 'static> TempoStorage<D> {
    pub(crate) fn open(chain_id: u64, db: D) -> (Self, Option<TempoEvmCustomConfig>) {
        let path = std::env::var_os("LEAFAGE_TEMPO_PROJECTION_MANIFEST").map(Into::into);
        let source = Source::open(path, chain_id, db.clone());
        let cfg = matches!(chain_id, 4217 | 42431).then(TempoEvmCustomConfig::default);
        (
            Self {
                db,
                source,
                accounts: None,
            },
            cfg,
        )
    }
}

impl<D: EvmStorageRead + BlockIndex + Clone + Send + Sync + 'static> Api<TempoApiImpl<D>> {
    pub(super) fn execution(&self) -> Self {
        Api::new(self.execution_core())
    }

    pub(super) fn execution_core(&self) -> TempoApiImpl<D> {
        let api = self.inner.as_ref();
        let mut db = api.db.clone();
        db.accounts = Some(Arc::new(OnceLock::new()));
        TempoApiImpl {
            db,
            evm_cfg: api.evm_cfg.clone(),
            historical_client: api.historical_client.clone(),
            historical_height: api.historical_height,
            rpc_block_zero: api.rpc_block_zero.clone(),
            upstream_client: api.upstream_client.clone(),
            forward_simulate: api.forward_simulate,
            forward_estimategas: api.forward_estimategas,
            token_collector: api.token_collector.clone(),
        }
    }
}

impl<D: EvmStorageRead + BlockIndex + Send + Sync + 'static> EvmStorageRead for TempoStorage<D> {
    type Error = <D as EvmStorageRead>::Error;
    type StateDB = D::StateDB;

    fn state_at(&self, id: BlockId) -> Result<Option<Self::StateDB>, Self::Error> {
        let state = self.db.state_at(id)?;
        if let (Some(view), Some(cell)) = (&state, &self.accounts) {
            cell.get_or_init(|| {
                let read = self.source.read_account(view.clone());
                AccountStorage::new(move |header, address| {
                    read(header, address).map_err(|err| err.to_string())
                })
            });
        }
        Ok(state)
    }
}

impl<D: BlockIndex> BlockIndex for TempoStorage<D> {
    type Error = D::Error;
    fn get_block_by_id_arc(&self, id: BlockId) -> Result<Option<Arc<BlockInfo>>, Self::Error> {
        self.db.get_block_by_id_arc(id)
    }
}

#[cfg(test)]
impl<D: EvmStorageRead + BlockIndex + Clone + Send + Sync + 'static> TempoStorage<D> {
    pub(in crate::api_impl::tempo) fn fixture(db: D, path: Option<std::path::PathBuf>) -> Self {
        Self {
            source: Source::open(path, 4217, db.clone()),
            db,
            accounts: None,
        }
    }
}
