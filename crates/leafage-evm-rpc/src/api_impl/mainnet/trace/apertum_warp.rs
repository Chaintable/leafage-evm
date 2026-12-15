//! Canonical historical Warp context: predicates come from the transaction's
//! access list, verification outcomes from the accepted header, not a fresh
//! P-chain query. Binary formats follow avalanchego vms/evm/predicate and
//! vms/platformvm/warp/{message,payload} (codec version zero).
use super::apertum_precompiles::Fault;
use alloy::primitives::{keccak256, Address, Bytes, Log, B256, U256};
use alloy::sol_types::SolValue;
use revm::context_interface::{ContextTr, JournalTr};
use revm::interpreter::CallInputs;
use std::collections::BTreeMap;

alloy::sol! { struct WarpMessage { bytes32 sourceChainID; address originSenderAddress; bytes payload; }
struct WarpBlockHash { bytes32 sourceChainID; bytes32 blockHash; } }
#[derive(Clone, Default)]
pub(crate) struct WarpContext {
    pub predicates: Vec<Vec<u8>>,
    pub failures: Vec<u8>,
    pub granite: bool,
}
struct Cursor<'a>(&'a [u8]);
impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Fault> {
        if n > self.0.len() {
            return Err(Fault::Invalid);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u32(&mut self) -> Result<u32, Fault> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn bytes(&mut self) -> Result<&'a [u8], Fault> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn version(&mut self) -> Result<(), Fault> {
        if self.take(2)? != [0, 0] {
            Err(Fault::Invalid)
        } else {
            Ok(())
        }
    }
    fn end(&self) -> Result<(), Fault> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Fault::Invalid)
        }
    }
}
pub(crate) fn header_results(extra: &[u8]) -> Result<BTreeMap<(B256, Address), Vec<u8>>, String> {
    let parse = || -> Result<_, Fault> {
        let mut out = BTreeMap::new();
        if extra.len() <= 80 {
            return Ok(out);
        }
        let mut cur = Cursor(&extra[80..]);
        cur.version()?;
        let count = cur.u32()?;
        if count as usize > cur.0.len() / 36 {
            return Err(Fault::Invalid);
        }
        for _ in 0..count {
            let tx = B256::from_slice(cur.take(32)?);
            let n = cur.u32()?;
            if n as usize > cur.0.len() / 24 {
                return Err(Fault::Invalid);
            }
            for _ in 0..n {
                let addr = Address::from_slice(cur.take(20)?);
                let bits = cur.bytes()?.to_vec();
                if out.insert((tx, addr), bits).is_some() {
                    return Err(Fault::Invalid);
                }
            }
        }
        cur.end()?;
        Ok(out)
    };
    parse().map_err(|_| "invalid Apertum header predicate results".into())
}
fn unpad(chunks: &[u8]) -> Result<&[u8], Fault> {
    let n = chunks.iter().rposition(|b| *b != 0).ok_or(Fault::Invalid)?;
    if chunks.len() % 32 != 0 || n / 32 + 1 != chunks.len() / 32 || chunks[n] != 0xff {
        return Err(Fault::Invalid);
    }
    Ok(&chunks[..n])
}
struct Message<'a> {
    chain: B256,
    payload: &'a [u8],
    signers: &'a [u8],
}
fn message(bytes: &[u8]) -> Result<Message<'_>, Fault> {
    let mut cur = Cursor(bytes);
    cur.version()?;
    cur.u32()?;
    let chain = B256::from_slice(cur.take(32)?);
    let payload = cur.bytes()?;
    let mut body = Cursor(payload);
    body.version()?;
    match body.u32()? {
        0 => {
            body.take(32)?;
        }
        1 => {
            body.bytes()?;
            body.bytes()?;
        }
        _ => return Err(Fault::Invalid),
    };
    body.end()?;
    if cur.u32()? != 0 {
        return Err(Fault::Invalid);
    }
    let signers = cur.bytes()?;
    if signers.first() == Some(&0) {
        return Err(Fault::Invalid);
    }
    cur.take(96)?;
    cur.end()?;
    Ok(Message {
        chain,
        payload,
        signers,
    })
}
fn charge(gas: &mut u64, cost: u64) -> Result<(), Fault> {
    *gas = gas.checked_sub(cost).ok_or(Fault::OutOfGas)?;
    Ok(())
}
fn selected(input: &[u8], signature: &str) -> bool {
    input.get(..4) == Some(&keccak256(signature.as_bytes())[..4])
}
fn chain_id() -> B256 {
    // CB58 YDJ1r9RMkewATmA7B35q1bdV18aywzmdiXwd9zGBq3uQjsCnn.
    B256::new(CHAIN_ID)
}
const CHAIN_ID: [u8; 32] = [
    70, 222, 221, 17, 76, 197, 56, 243, 159, 180, 129, 253, 184, 169, 36, 174, 29, 129, 158, 96,
    171, 231, 150, 0, 221, 188, 126, 164, 133, 79, 241, 131,
];
impl WarpContext {
    pub(crate) fn intrinsic_gas(&self) -> Result<u64, String> {
        let calculate = || -> Result<u64, Fault> {
            let mut gas = 0u64;
            for predicate in &self.predicates {
                let msg = message(unpad(predicate)?)?;
                let (base, chunk, signer) = if self.granite {
                    (125_000, 512, 250)
                } else {
                    (200_000, 3_200, 500)
                };
                let count: u64 = msg.signers.iter().map(|b| b.count_ones() as u64).sum();
                let cost = base + (predicate.len() as u64 / 32) * chunk + count * signer;
                gas = gas.checked_add(cost).ok_or(Fault::OutOfGas)?;
            }
            Ok(gas)
        };
        calculate().map_err(|_| "invalid Apertum Warp predicate or intrinsic gas overflow".into())
    }
    pub(super) fn run<C: ContextTr>(
        &self,
        ctx: &mut C,
        inputs: &CallInputs,
        input: &[u8],
        gas: &mut u64,
    ) -> Result<Bytes, Fault> {
        let data = input.get(4..).ok_or(Fault::Invalid)?;
        if selected(input, "getBlockchainID()") {
            charge(gas, if self.granite { 200 } else { 2 })?;
            return Ok(chain_id().as_slice().to_vec().into());
        }
        if selected(input, "sendWarpMessage(bytes)") {
            charge(gas, 41_500)?;
            charge(
                gas,
                (data.len() as u64).checked_mul(8).ok_or(Fault::OutOfGas)?,
            )?;
            if inputs.is_static {
                return Err(Fault::Static);
            }
            let (payload,) = <(Bytes,)>::abi_decode_params(data).map_err(|_| Fault::Invalid)?;
            let mut addressed = vec![0, 0];
            addressed.extend_from_slice(&1u32.to_be_bytes());
            addressed.extend_from_slice(&20u32.to_be_bytes());
            addressed.extend_from_slice(inputs.caller.as_slice());
            addressed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            addressed.extend_from_slice(&payload);
            let mut msg = vec![0, 0];
            msg.extend_from_slice(&1u32.to_be_bytes());
            msg.extend_from_slice(chain_id().as_slice());
            msg.extend_from_slice(&(addressed.len() as u32).to_be_bytes());
            msg.extend_from_slice(&addressed);
            let id = B256::from(revm::precompile::crypto().sha256(&msg));
            ctx.journal_mut().log(Log::new_unchecked(
                inputs.bytecode_address,
                vec![
                    keccak256("SendWarpMessage(address,bytes32,bytes)"),
                    B256::from(U256::from_be_slice(inputs.caller.as_slice()).to_be_bytes::<32>()),
                    id,
                ],
                (Bytes::from(msg),).abi_encode_params().into(),
            ));
            return Ok(id.as_slice().to_vec().into());
        }
        let block_hash = selected(input, "getVerifiedWarpBlockHash(uint32)");
        if !block_hash && !selected(input, "getVerifiedWarpMessage(uint32)") {
            return Err(Fault::Invalid);
        }
        charge(gas, if self.granite { 750 } else { 2 })?;
        let (index,) = <(u32,)>::abi_decode_params(data).map_err(|_| Fault::Invalid)?;
        if index > i32::MAX as u32 {
            return Err(Fault::Invalid);
        }
        let index = index as usize;
        let failed = self
            .failures
            .iter()
            .rev()
            .nth(index / 8)
            .is_some_and(|b| b & (1 << (index % 8)) != 0);
        let pred = self.predicates.get(index).filter(|_| !failed);
        let Some(pred) = pred else {
            return Ok(if block_hash {
                (
                    WarpBlockHash {
                        sourceChainID: B256::ZERO,
                        blockHash: B256::ZERO,
                    },
                    false,
                )
                    .abi_encode_params()
            } else {
                (
                    WarpMessage {
                        sourceChainID: B256::ZERO,
                        originSenderAddress: Address::ZERO,
                        payload: Bytes::new(),
                    },
                    false,
                )
                    .abi_encode_params()
            }
            .into());
        };
        charge(
            gas,
            (pred.len() as u64 / 32) * if self.granite { 512 } else { 3_200 },
        )?;
        let msg = message(unpad(pred)?)?;
        let mut payload = Cursor(msg.payload);
        payload.version()?;
        if block_hash {
            if payload.u32()? != 0 {
                return Err(Fault::Invalid);
            }
            let hash = B256::from_slice(payload.take(32)?);
            payload.end()?;
            Ok((
                WarpBlockHash {
                    sourceChainID: msg.chain,
                    blockHash: hash,
                },
                true,
            )
                .abi_encode_params()
                .into())
        } else {
            if payload.u32()? != 1 {
                return Err(Fault::Invalid);
            }
            let source = payload.bytes()?;
            let take = source.len().min(20);
            let mut address = [0; 20];
            address[20 - take..].copy_from_slice(&source[source.len() - take..]);
            let data = Bytes::copy_from_slice(payload.bytes()?);
            payload.end()?;
            Ok((
                WarpMessage {
                    sourceChainID: msg.chain,
                    originSenderAddress: address.into(),
                    payload: data,
                },
                true,
            )
                .abi_encode_params()
                .into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn predicate() -> Vec<u8> {
        let mut payload = vec![0, 0];
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&[7; 32]);
        let mut msg = vec![0, 0];
        msg.extend_from_slice(&1u32.to_be_bytes());
        msg.extend_from_slice(&[9; 32]);
        msg.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        msg.extend_from_slice(&payload);
        msg.extend_from_slice(&0u32.to_be_bytes());
        msg.extend_from_slice(&1u32.to_be_bytes());
        msg.push(3);
        msg.extend_from_slice(&[0; 96]);
        msg.push(0xff);
        while msg.len() % 32 != 0 {
            msg.push(0)
        }
        msg
    }
    #[test]
    fn warp_predicate_codec_and_granite_intrinsic_gas_match_subnet_evm() {
        let bytes = predicate();
        let msg = message(unpad(&bytes).unwrap()).unwrap();
        assert_eq!(msg.chain, B256::repeat_byte(9));
        assert_eq!(msg.signers, &[3]);
        for granite in [false, true] {
            let ctx = WarpContext {
                predicates: vec![bytes.clone()],
                granite,
                ..Default::default()
            };
            let (base, chunk, signer) = if granite {
                (125_000, 512, 250)
            } else {
                (200_000, 3_200, 500)
            };
            assert_eq!(
                ctx.intrinsic_gas().unwrap(),
                base + (bytes.len() as u64 / 32) * chunk + 2 * signer
            );
        }
    }
    #[test]
    fn warp_header_results_decode_transaction_and_failure_bitset() {
        let mut extra = vec![0; 80];
        extra.extend_from_slice(&[0, 0]);
        extra.extend_from_slice(&1u32.to_be_bytes());
        extra.extend_from_slice(&[8; 32]);
        extra.extend_from_slice(&1u32.to_be_bytes());
        let mut addr = [0; 20];
        addr[0] = 2;
        addr[19] = 5;
        extra.extend_from_slice(&addr);
        extra.extend_from_slice(&2u32.to_be_bytes());
        extra.extend_from_slice(&[1, 2]);
        let results = header_results(&extra).unwrap();
        assert_eq!(results[&(B256::repeat_byte(8), addr.into())], vec![1, 2]);
        extra.pop();
        assert!(header_results(&extra).is_err());
    }
    #[test]
    fn warp_rejects_excess_padding_and_invalid_signer_encoding() {
        let mut bytes = predicate();
        bytes.extend_from_slice(&[0; 32]);
        assert!(unpad(&bytes).is_err());
        let mut bytes = predicate();
        let n = unpad(&bytes).unwrap().len();
        bytes[n - 97] = 0;
        assert!(message(unpad(&bytes).unwrap()).is_err());
    }
    #[test]
    fn warp_verified_block_hash_reads_canonical_predicate_results() {
        use super::super::apertum_precompiles::ApertumPrecompiles;
        use crate::api_impl::mainnet::{evm::create_main_evm_from_state, APERTUM_CHAIN_ID};
        use leafage_evm_types::MainnetSpecId;
        use revm::{
            context::{BlockEnv, CfgEnv, TxEnv},
            database::InMemoryDB,
            inspector::NoOpInspector,
            state::AccountInfo,
            InspectEvm,
        };
        let sender = Address::repeat_byte(0x11);
        let mut address = [0; 20];
        address[0] = 2;
        address[19] = 5;
        let target = Address::from(address);
        for invalid in [false, true] {
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                sender,
                AccountInfo {
                    balance: U256::from(10_000_000),
                    ..Default::default()
                },
            );
            let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
            cfg.chain_id = APERTUM_CHAIN_ID;
            let evm = create_main_evm_from_state(
                BlockEnv {
                    timestamp: U256::from(1_763_568_001u64),
                    gas_limit: 12_000_000,
                    ..Default::default()
                },
                cfg,
                &db,
                NoOpInspector,
            );
            let warp = WarpContext {
                predicates: vec![predicate()],
                failures: if invalid { vec![1] } else { vec![] },
                granite: true,
            };
            let provider = ApertumPrecompiles::for_context(evm.precompiles.clone(), &evm.ctx, warp);
            let mut evm = evm.with_precompiles(provider);
            let mut data = keccak256("getVerifiedWarpBlockHash(uint32)")[..4].to_vec();
            data.extend_from_slice(&[0; 32]);
            let out = evm
                .inspect_tx(
                    TxEnv::builder()
                        .caller(sender)
                        .to(target)
                        .gas_limit(1_000_000)
                        .gas_price(1)
                        .chain_id(Some(APERTUM_CHAIN_ID))
                        .data(data.into())
                        .build()
                        .unwrap(),
                )
                .unwrap();
            assert!(out.result.is_success(), "{:?}", out.result);
            let (value, valid) =
                <(WarpBlockHash, bool)>::abi_decode_params(out.result.output().unwrap()).unwrap();
            assert_eq!(valid, !invalid);
            assert_eq!(
                value.blockHash,
                if invalid {
                    B256::ZERO
                } else {
                    B256::repeat_byte(7)
                }
            );
            assert_eq!(
                value.sourceChainID,
                if invalid {
                    B256::ZERO
                } else {
                    B256::repeat_byte(9)
                }
            );
        }
    }
}
