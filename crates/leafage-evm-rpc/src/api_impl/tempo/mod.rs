pub(crate) mod api;
mod events;
mod guard;
mod projection;
mod rpc;
mod storage;

use super::{core::Api, ApiImpl};
use leafage_evm_chains::tempo::hardfork::TempoHardfork;

use alloy::primitives::Address;
use leafage_evm_types::CallRequest;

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

pub(super) async fn install<D>(
    module: &mut jsonrpsee::RpcModule<()>,
    core: ApiImpl<D, TempoHardfork, api::TempoEvmCustomConfig>,
    blocks: Option<Vec<Vec<leafage_evm_types::DebankTransaction>>>,
    tokens: Option<(Address, Vec<Address>)>,
    register: impl FnOnce(
        &mut jsonrpsee::RpcModule<()>,
        Api<api::TempoApiImpl<D>>,
    ) -> std::io::Result<()>,
) -> std::io::Result<()>
where
    D: leafage_evm_storage::EvmStorageRead
        + leafage_evm_storage::BlockIndex
        + Clone
        + Send
        + Sync
        + 'static,
{
    let db = storage::TempoStorage::open(core.evm_cfg.cfg.chain_id, core.db.clone());
    let api = Api::new(core.with_tempo_storage(db));
    register(module, api.clone())?;
    if matches!(api.inner.evm_cfg.cfg.chain_id, 4217 | 42431) {
        warmup(&api, blocks, tokens).await;
        guard::register(module, api)
    } else {
        if let Some(blocks) = blocks {
            if let Err(error) = api.replay_blocks(blocks).await {
                tracing::error!(%error, "Error while replaying blocks");
            }
        }
        if let Some((owner, tokens)) = tokens {
            if let Err(error) = api.warmup_erc20_address(&owner, &tokens).await {
                tracing::error!(%error, "Error while warming ERC20 addresses");
            }
        }
        Ok(())
    }
}

async fn warmup<D>(
    api: &super::core::Api<api::TempoApiImpl<D>>,
    blocks: Option<Vec<Vec<leafage_evm_types::DebankTransaction>>>,
    tokens: Option<(Address, Vec<Address>)>,
) where
    D: leafage_evm_storage::EvmStorageRead
        + leafage_evm_storage::BlockIndex
        + Clone
        + Send
        + Sync
        + 'static,
{
    for block in blocks.into_iter().flatten() {
        let valid = block.iter().try_for_each(|tx| {
            let request = CallRequest {
                inner: tx.clone().into(),
                ..Default::default()
            };
            guard::addresses(request_addresses(&request))
        });
        if let Err(error) = valid {
            tracing::warn!(%error, "Skipping invalid Tempo replay block");
            continue;
        }
        if let Err(error) = api.execution().replay_blocks(vec![block]).await {
            tracing::warn!(%error, "Tempo block warmup failed");
        }
    }
    if let Some((owner, tokens)) = tokens {
        use futures::StreamExt;
        // Each warmup batch selects its own block view.
        const BATCH_SIZE: usize = 16;
        const CONCURRENCY: usize = 12;
        futures::stream::iter(tokens.chunks(BATCH_SIZE))
            .for_each_concurrent(CONCURRENCY, |batch| async move {
                if let Err(error) =
                    guard::addresses(std::iter::once(owner).chain(batch.iter().copied()))
                {
                    tracing::warn!(%error, "Skipping invalid Tempo warmup batch");
                    return;
                }
                if let Err(error) = api.execution().warmup_erc20_address(&owner, batch).await {
                    tracing::warn!(%error, "Tempo ERC20 warmup failed");
                }
            })
            .await;
    }
}
