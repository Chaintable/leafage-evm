pub(crate) mod api;
mod events;
mod projection;

use self::api::TempoEvmCustomConfig;
use alloy::primitives::Address;
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::tempo::commitment;
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead, StateDB};
use leafage_evm_types::{BlockInfo, CallRequest, H256};
use std::{fmt, path::PathBuf, sync::Arc};

#[derive(Clone)]
pub(super) struct CommitmentReader(Arc<dyn Fn(Address) -> anyhow::Result<H256> + Send + Sync>);

impl CommitmentReader {
    pub(super) fn scope(&self) -> commitment::Scope {
        let read = self.0.clone();
        commitment::enter(move |account| read(account).map_err(|e| e.to_string()))
    }
}

impl super::core::RequestScope for Option<CommitmentReader> {
    fn enter(&self) -> impl Sized + 'static {
        self.as_ref().map(CommitmentReader::scope)
    }
}

type Pin<S> = Arc<dyn Fn(&S, &Arc<BlockInfo>) -> CommitmentReader + Send + Sync>;

impl<S> fmt::Debug for TempoEvmCustomConfig<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TempoEvmCustomConfig")
            .field("chain_id", &self.chain_id)
            .finish_non_exhaustive()
    }
}

impl<S> TempoEvmCustomConfig<S>
where
    S: BlockContext<Error = <S as StateDB>::Error> + StateDB + Send + Sync + Clone + 'static,
{
    pub(super) fn from_env<DB>(chain_id: u64, db: DB) -> Option<Self>
    where
        DB: EvmStorageRead<StateDB = S> + BlockIndex + Send + Sync + 'static,
    {
        let path = std::env::var_os("LEAFAGE_TEMPO_PROJECTION_MANIFEST").map(PathBuf::from);
        Self::new(chain_id, db, path)
    }

    fn new<DB>(chain_id: u64, db: DB, path: Option<PathBuf>) -> Option<Self>
    where
        DB: EvmStorageRead<StateDB = S> + BlockIndex + Send + Sync + 'static,
    {
        if !matches!(chain_id, 4217 | 42431) {
            return None;
        }
        let source = projection::Source::open(path, chain_id, db);
        Some(Self {
            chain_id,
            pin: Arc::new(move |state, block| {
                CommitmentReader(Arc::new(source.pin(state.clone(), block.clone())))
            }),
        })
    }
}

impl<S> TempoEvmCustomConfig<S> {
    pub(super) fn pin(&self, state: &S, block: &Arc<BlockInfo>) -> CommitmentReader {
        (self.pin)(state, block)
    }

    pub(super) fn check_addresses(
        &self,
        addresses: impl IntoIterator<Item = Address>,
    ) -> RpcResult<()> {
        for address in addresses {
            projection::check_public_address(address)
                .map_err(|e| crate::error::database_rpc_err(e.to_string()))?;
        }
        Ok(())
    }

    pub(super) fn check_multicall_requests(&self, requests: &[CallRequest]) -> RpcResult<()> {
        self.check_addresses(requests.iter().flat_map(multicall_addresses))
    }
}

fn request_addresses(req: &CallRequest) -> impl Iterator<Item = Address> + '_ {
    let access_list = req
        .access_list
        .iter()
        .flat_map(|list| list.iter().map(|item| item.address));
    req.from
        .into_iter()
        .chain(req.to.and_then(|kind| kind.to().copied()))
        .chain(access_list)
}

fn multicall_addresses(req: &CallRequest) -> impl Iterator<Item = Address> + '_ {
    // The native-token shortcut also reads the ABI argument before executing the EVM.
    let native_balance = req
        .to
        .and_then(|kind| kind.to().copied())
        .filter(|to| *to == *super::utils::NATIVE_TOKEN_SENTINEL)
        .and_then(|_| req.input.input())
        .filter(|data| data.starts_with(&[0x70, 0xa0, 0x82, 0x31]))
        .and_then(|data| data.get(16..36))
        .map(Address::from_slice);
    request_addresses(req).chain(native_balance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multicall_guard_includes_native_balance_argument_only_when_decoded() {
        let sentinel = *super::super::utils::NATIVE_TOKEN_SENTINEL;
        let sender = Address::repeat_byte(0x11);
        let owner = Address::repeat_byte(0x77);
        let token = Address::repeat_byte(0x22);
        let mut data = vec![0x70, 0xa0, 0x82, 0x31];
        data.extend_from_slice(owner.into_word().as_slice());
        let mut other_selector = data.clone();
        other_selector[0] = 0x80;
        let mut trailing = data.clone();
        trailing.push(0xff);
        for (to, calldata, checked) in [
            (sentinel, data.as_slice(), true),
            (sentinel, trailing.as_slice(), true),
            (sentinel, &data[..35], false),
            (sentinel, &data[..3], false),
            (sentinel, other_selector.as_slice(), false),
            (token, data.as_slice(), false),
        ] {
            let req = serde_json::from_value(serde_json::json!({
                "from":sender, "to":to, "data":alloy::hex::encode_prefixed(calldata),
            }))
            .unwrap();
            let mut expected = vec![sender, to];
            if checked {
                expected.push(owner);
            }
            assert_eq!(multicall_addresses(&req).collect::<Vec<_>>(), expected);
        }
    }
}
