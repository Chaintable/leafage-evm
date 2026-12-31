//! Credits to <https://github.com/bnb-chain/revm/blob/d66170e712460ae766fc26a063f106658ce33e9d/crates/precompile/src/double_sign.rs>

use crate::bsc::precompile::error::BscPrecompileError;
use alloy::primitives::{keccak256, B256};
use alloy_rlp::{
    BufMut, Decodable, Encodable, Error as RlpError, Header as RlpHeader, RlpDecodable,
    RlpEncodable, EMPTY_STRING_CODE,
};
use core::cmp::Ordering;
use evm2::{
    evm::precompile::PrecompileOutput,
    interpreter::GasTracker,
    precompiles::{
        crypto, define_precompiles, PrecompileError, PrecompileHalt, PrecompileId, PrecompileResult,
    },
    utils::u64_to_address,
};
use leafage_evm_types::Bytes;

define_precompiles! {
    /// Double sign evidence validation precompile for BSC.
    pub(crate) const DOUBLE_SIGN_EVIDENCE_VALIDATION = (
        u64_to_address(104),
        PrecompileId::custom("BSC_DOUBLE_SIGN_EVIDENCE_VALIDATION")
    ) => double_sign_evidence_validation_run;

    /// Double sign evidence validation precompile for BSC after Jenner hardfork, priced per input
    /// byte so oversized headers cannot impose unbounded SealHash work for a flat fee
    /// (go-bsc `verifyDoubleSignEvidenceJenner`).
    pub(crate) const DOUBLE_SIGN_EVIDENCE_VALIDATION_JENNER = (
        u64_to_address(104),
        PrecompileId::custom("BSC_DOUBLE_SIGN_EVIDENCE_VALIDATION_JENNER")
    ) => double_sign_evidence_validation_run_jenner;
}

const DOUBLE_SIGN_EVIDENCE_VALIDATION_BASE: u64 = 10_000;
const DOUBLE_SIGN_EVIDENCE_VALIDATION_PER_BYTE: u64 = 16;

const EXTRA_SEAL_LENGTH: usize = 65;

/// Widest block number accepted as evidence, matching go-bsc's
/// `len(header.Number.Bytes()) > 32` bound check.
const MAX_BLOCK_NUMBER_BYTES: usize = 32;

/// An RLP integer with go-bsc `*big.Int` semantics: arbitrary precision, canonical minimal
/// big-endian encoding, no leading zeros.
///
/// The value is kept as its raw canonical big-endian bytes rather than being parsed into a
/// fixed-width integer. Every field this type stands in for is only ever compared for equality,
/// measured, or re-encoded into the seal hash — never used arithmetically — so preserving the
/// bytes verbatim reproduces go-bsc's behaviour for the entire unbounded domain, including
/// values that no fixed-width Rust integer could hold.
///
/// An empty byte string is zero, exactly as `big.Int.SetBytes(nil)` yields zero.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RlpBigInt(Bytes);

impl RlpBigInt {
    /// Minimal big-endian representation, matching go-bsc's `big.Int.Bytes()` (empty for zero).
    fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Width of the minimal big-endian representation, in bytes.
    fn byte_len(&self) -> usize {
        self.0.len()
    }
}

impl Decodable for RlpBigInt {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let payload = RlpHeader::decode_bytes(buf, false)?;

        // go-bsc rejects leading zero bytes with `ErrCanonInt`. The other canonical-form rule
        // it enforces — a single byte below 0x80 must use the short form, `ErrCanonSize` — is
        // already applied by `Header::decode` as `NonCanonicalSingleByte`.
        if payload.first() == Some(&0) {
            return Err(RlpError::LeadingZero);
        }

        Ok(Self(Bytes::copy_from_slice(payload)))
    }
}

impl Encodable for RlpBigInt {
    fn encode(&self, out: &mut dyn BufMut) {
        // A canonical minimal big-endian byte string encodes identically to the `*big.Int`
        // go-bsc would have encoded, so the seal hash stays byte-identical.
        let payload: &[u8] = &self.0;
        payload.encode(out);
    }

    fn length(&self) -> usize {
        let payload: &[u8] = &self.0;
        payload.length()
    }
}

/// Double sign evidence with two different headers.
#[derive(Debug, RlpDecodable, RlpEncodable, PartialEq)]
pub(crate) struct DoubleSignEvidence {
    pub(crate) chain_id: RlpBigInt,
    pub(crate) header_bytes1: Bytes,
    pub(crate) header_bytes2: Bytes,
}

/// Header of a block, mirroring go-bsc's `types.Header`.
///
/// The trailing fields are go-bsc's `rlp:"optional"` tail: they may be absent, but they are
/// positional, so a field being present implies every field before it is present too.
#[derive(Debug, PartialEq, Clone)]
pub(crate) struct Header {
    pub(crate) parent_hash: [u8; 32],
    pub(crate) uncle_hash: [u8; 32],
    pub(crate) coinbase: [u8; 20],
    pub(crate) root: [u8; 32],
    pub(crate) tx_hash: [u8; 32],
    pub(crate) receipt_hash: [u8; 32],
    pub(crate) bloom: [u8; 256],
    pub(crate) difficulty: RlpBigInt,
    pub(crate) number: RlpBigInt,
    pub(crate) gas_limit: u64,
    pub(crate) gas_used: u64,
    pub(crate) time: u64,
    pub(crate) extra: Bytes,
    pub(crate) mix_digest: [u8; 32],
    pub(crate) nonce: [u8; 8],
    /// EIP-1559.
    pub(crate) base_fee: Option<RlpBigInt>,
    /// EIP-4895.
    pub(crate) withdrawals_hash: Option<[u8; 32]>,
    /// EIP-4844.
    pub(crate) blob_gas_used: Option<u64>,
    /// EIP-4844.
    pub(crate) excess_blob_gas: Option<u64>,
    /// EIP-4788.
    pub(crate) parent_beacon_root: Option<[u8; 32]>,
    /// EIP-7685.
    pub(crate) requests_hash: Option<[u8; 32]>,
    /// EIP-7928.
    pub(crate) block_access_list_hash: Option<[u8; 32]>,
    /// EIP-7843.
    pub(crate) slot_number: Option<u64>,
}

impl Decodable for Header {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let mut payload = RlpHeader::decode_bytes(buf, true)?;
        let body = &mut payload;

        let mut header = Self {
            parent_hash: Decodable::decode(body)?,
            uncle_hash: Decodable::decode(body)?,
            coinbase: Decodable::decode(body)?,
            root: Decodable::decode(body)?,
            tx_hash: Decodable::decode(body)?,
            receipt_hash: Decodable::decode(body)?,
            bloom: Decodable::decode(body)?,
            difficulty: Decodable::decode(body)?,
            number: Decodable::decode(body)?,
            gas_limit: Decodable::decode(body)?,
            gas_used: Decodable::decode(body)?,
            time: Decodable::decode(body)?,
            extra: Decodable::decode(body)?,
            mix_digest: Decodable::decode(body)?,
            nonce: Decodable::decode(body)?,
            base_fee: None,
            withdrawals_hash: None,
            blob_gas_used: None,
            excess_blob_gas: None,
            parent_beacon_root: None,
            requests_hash: None,
            block_access_list_hash: None,
            slot_number: None,
        };

        // Trailing `rlp:"optional"` fields, decoded in declaration order for as long as payload
        // remains. Stopping at the first exhausted field is what makes them positional.
        if !body.is_empty() {
            header.base_fee = Some(Decodable::decode(body)?);
        }
        if !body.is_empty() {
            header.withdrawals_hash = Some(Decodable::decode(body)?);
        }
        if !body.is_empty() {
            header.blob_gas_used = Some(Decodable::decode(body)?);
        }
        if !body.is_empty() {
            header.excess_blob_gas = Some(Decodable::decode(body)?);
        }
        if !body.is_empty() {
            header.parent_beacon_root = Some(Decodable::decode(body)?);
        }
        if !body.is_empty() {
            header.requests_hash = Some(Decodable::decode(body)?);
        }
        if !body.is_empty() {
            header.block_access_list_hash = Some(Decodable::decode(body)?);
        }
        if !body.is_empty() {
            header.slot_number = Some(Decodable::decode(body)?);
        }

        // More fields than `types.Header` defines: go-bsc reports "too many elements".
        if !body.is_empty() {
            return Err(RlpError::UnexpectedLength);
        }

        Ok(header)
    }
}

impl Encodable for Header {
    fn encode(&self, out: &mut dyn BufMut) {
        let mut payload = Vec::new();

        self.parent_hash.encode(&mut payload);
        self.uncle_hash.encode(&mut payload);
        self.coinbase.encode(&mut payload);
        self.root.encode(&mut payload);
        self.tx_hash.encode(&mut payload);
        self.receipt_hash.encode(&mut payload);
        self.bloom.encode(&mut payload);
        self.difficulty.encode(&mut payload);
        self.number.encode(&mut payload);
        self.gas_limit.encode(&mut payload);
        self.gas_used.encode(&mut payload);
        self.time.encode(&mut payload);
        self.extra.encode(&mut payload);
        self.mix_digest.encode(&mut payload);
        self.nonce.encode(&mut payload);

        // Trailing optional fields are emitted up to the last one present; absent fields before
        // it are written as an empty string, which is how go-bsc encodes a nil pointer.
        let tail = [
            self.base_fee.as_ref().map(encode_to_vec),
            self.withdrawals_hash.as_ref().map(encode_to_vec),
            self.blob_gas_used.as_ref().map(encode_to_vec),
            self.excess_blob_gas.as_ref().map(encode_to_vec),
            self.parent_beacon_root.as_ref().map(encode_to_vec),
            self.requests_hash.as_ref().map(encode_to_vec),
            self.block_access_list_hash.as_ref().map(encode_to_vec),
            self.slot_number.as_ref().map(encode_to_vec),
        ];
        if let Some(last_present) = tail.iter().rposition(Option::is_some) {
            for field in &tail[..=last_present] {
                match field {
                    Some(encoded) => payload.extend_from_slice(encoded),
                    None => payload.push(EMPTY_STRING_CODE),
                }
            }
        }

        RlpHeader {
            list: true,
            payload_length: payload.len(),
        }
        .encode(out);
        out.put_slice(&payload);
    }
}

fn encode_to_vec<T: Encodable>(value: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    value.encode(&mut buf);
    buf
}

/// Run the double sign evidence validation precompile.
///
/// input: rlp encoded DoubleSignEvidence
///
/// return:
///
/// signer address| evidence height|
///
/// 20 bytes      | 32 bytes       |
fn double_sign_evidence_validation_run(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    double_sign_evidence_validation_run_inner(input, gas, DOUBLE_SIGN_EVIDENCE_VALIDATION_BASE)
}

fn double_sign_evidence_validation_run_jenner(
    input: &[u8],
    gas: &mut GasTracker,
) -> PrecompileResult {
    let cost = (input.len() as u64)
        .saturating_mul(DOUBLE_SIGN_EVIDENCE_VALIDATION_PER_BYTE)
        .saturating_add(DOUBLE_SIGN_EVIDENCE_VALIDATION_BASE);
    double_sign_evidence_validation_run_inner(input, gas, cost)
}

fn double_sign_evidence_validation_run_inner(
    input: &[u8],
    gas: &mut GasTracker,
    cost: u64,
) -> PrecompileResult {
    gas.spend(cost)?;

    let revert = || Err(PrecompileError::Revert(Bytes::new()));
    let invalid_evidence =
        || Err(PrecompileHalt::from(BscPrecompileError::DoubleSignInvalidEvidence).into());

    // `decode_exact` rather than `decode`: go-bsc's `rlp.DecodeBytes` rejects trailing bytes.
    let Ok(evidence) = alloy_rlp::decode_exact::<DoubleSignEvidence>(input) else {
        return revert();
    };

    let Ok(header1) = alloy_rlp::decode_exact::<Header>(evidence.header_bytes1.as_ref()) else {
        return revert();
    };

    let Ok(header2) = alloy_rlp::decode_exact::<Header>(evidence.header_bytes2.as_ref()) else {
        return revert();
    };

    // basic check
    if header1.number.byte_len() > MAX_BLOCK_NUMBER_BYTES
        || header2.number.byte_len() > MAX_BLOCK_NUMBER_BYTES
    {
        return invalid_evidence();
    }
    // Canonical minimal encodings compare equal exactly when the integers do.
    if header1.number != header2.number {
        return invalid_evidence();
    }
    if header1.parent_hash.cmp(&header2.parent_hash) != Ordering::Equal {
        return invalid_evidence();
    }

    if header1.extra.len() < EXTRA_SEAL_LENGTH || header2.extra.len() < EXTRA_SEAL_LENGTH {
        return invalid_evidence();
    }

    let sig1 = &header1.extra[header1.extra.len() - EXTRA_SEAL_LENGTH..];
    let sig2 = &header2.extra[header2.extra.len() - EXTRA_SEAL_LENGTH..];
    if sig1.eq(sig2) {
        return invalid_evidence();
    }

    // check signature
    let msg_hash1 = seal_hash(&header1, &evidence.chain_id);
    let msg_hash2 = seal_hash(&header2, &evidence.chain_id);

    if msg_hash1.eq(&msg_hash2) {
        return invalid_evidence();
    }

    let Some(addr1) = recover_evidence_signer(sig1, &msg_hash1) else {
        return revert();
    };
    let Some(addr2) = recover_evidence_signer(sig2, &msg_hash2) else {
        return revert();
    };

    if !addr1.eq(&addr2) {
        return invalid_evidence();
    }

    let mut res = [0; 52];
    let signer = &addr1[12..];
    res[..20].clone_from_slice(signer);
    // go-bsc right-aligns the minimal big-endian form of the number. The bound check above
    // guarantees this never reaches back into the signer.
    let number = header1.number.as_bytes();
    res[52 - number.len()..].clone_from_slice(number);

    Ok(PrecompileOutput::new(Bytes::copy_from_slice(&res)))
}

/// Recovers a header's signer. go-bsc's `RecoverPubkey` rejects recovery IDs above 3, on which
/// the engine's recovery panics.
fn recover_evidence_signer(signature: &[u8], msg_hash: &B256) -> Option<B256> {
    let (&recovery_id, signature) = signature.split_last()?;
    let signature = <&[u8; 64]>::try_from(signature).ok()?;
    if recovery_id >= 4 {
        return None;
    }
    crypto()
        .secp256k1_ecrecover(signature, recovery_id, msg_hash)
        .ok()
        .map(B256::from)
}

/// Seal hash of a header, mirroring go-bsc's `types.SealHash` / `types.EncodeSigHeader`.
///
/// The post-Cancun tail is appended only when `parent_beacon_root` is present, and
/// `requests_hash` only on top of that, matching go-bsc's nested conditionals.
fn seal_hash(header: &Header, chain_id: &RlpBigInt) -> B256 {
    let mut payload = Vec::new();

    chain_id.encode(&mut payload);
    header.parent_hash.encode(&mut payload);
    header.uncle_hash.encode(&mut payload);
    header.coinbase.encode(&mut payload);
    header.root.encode(&mut payload);
    header.tx_hash.encode(&mut payload);
    header.receipt_hash.encode(&mut payload);
    header.bloom.encode(&mut payload);
    header.difficulty.encode(&mut payload);
    header.number.encode(&mut payload);
    header.gas_limit.encode(&mut payload);
    header.gas_used.encode(&mut payload);
    header.time.encode(&mut payload);
    // Caller guarantees `extra` is at least `EXTRA_SEAL_LENGTH` long.
    let sealed_extra: &[u8] = &header.extra[..header.extra.len() - EXTRA_SEAL_LENGTH];
    sealed_extra.encode(&mut payload);
    header.mix_digest.encode(&mut payload);
    header.nonce.encode(&mut payload);

    if let Some(parent_beacon_root) = header.parent_beacon_root {
        encode_optional(header.base_fee.as_ref(), &mut payload);
        encode_optional(header.withdrawals_hash.as_ref(), &mut payload);
        encode_optional(header.blob_gas_used.as_ref(), &mut payload);
        encode_optional(header.excess_blob_gas.as_ref(), &mut payload);
        parent_beacon_root.encode(&mut payload);

        // https://github.com/bnb-chain/BEPs/blob/master/BEPs/BEP-466.md
        if let Some(requests_hash) = header.requests_hash {
            requests_hash.encode(&mut payload);
        }
    }

    let mut encoded = Vec::with_capacity(payload.len() + 9);
    RlpHeader {
        list: true,
        payload_length: payload.len(),
    }
    .encode(&mut encoded);
    encoded.extend_from_slice(&payload);

    keccak256(&encoded)
}

/// Encodes an optional field the way go-bsc encodes the pointer behind it: the value if set,
/// otherwise an empty string for nil.
///
/// Absent fields are unreachable here in practice, because the optional tail is positional and
/// this is only called once `parent_beacon_root` — a later field — is known to be present.
fn encode_optional<T: Encodable>(value: Option<&T>, out: &mut Vec<u8>) {
    match value {
        Some(value) => value.encode(out),
        None => out.push(EMPTY_STRING_CODE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsc::precompile::test_utils::{run_with_gas, TestOutput};
    use leafage_evm_types::hex;

    #[test]
    fn test_double_sign_evidence_validation_run() {
        let input = hex::decode("f906278202cab9030ff9030ca01062d3d5015b9242bc193a9b0769f3d3780ecb55f97f40a752ae26d0b68cd0d8a0fae1a05fcb14bfd9b8a9f2b65007a9b6c2000de0627a73be644dd993d32342c494976ea74026e726554db657fa54763abd0c3a0aa9a0f385cc58ed297ff0d66eb5580b02853d3478ba418b1819ac659ee05df49b9794a0bf88464af369ed6b8cf02db00f0b9556ffa8d49cd491b00952a7f83431446638a00a6d0870e586a76278fbfdcedf76ef6679af18fc1f9137cfad495f434974ea81b901000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001820cdf830f4240830f4240846555fa64b90111d983010301846765746888676f312e32302e378664617277696e00007abd731ef8ae07b86091cb8836d58f5444b883422a18825d899035d3e6ea39ad1a50069bf0b86da8b5573dde1cb4a0a34f19ce94e0ef78ff7518c80265b8a3ca56e3c60167523590d4e8dcc324900559465fc0fa403774096614e135de280949b58a45cc96f2ba9e17f848820d41a08429d0d8b33ee72a84f750fefea846cbca54e487129c7961c680bb72309ca888820d42a08c9db14d938b19f9e2261bbeca2679945462be2b58103dfff73665d0d150fb8a804ae755e0fe64b59753f4db6308a1f679747bce186aa2c62b95fa6eeff3fbd08f3b0667e45428a54ade15bad19f49641c499b431b36f65803ea71b379e6b61de501a0232c9ba2d41b40d36ed794c306747bcbc49bf61a0f37409c18bfe2b5bef26a2d880000000000000000b9030ff9030ca01062d3d5015b9242bc193a9b0769f3d3780ecb55f97f40a752ae26d0b68cd0d8a0b2789a5357827ed838335283e15c4dcc42b9bebcbf2919a18613246787e2f96094976ea74026e726554db657fa54763abd0c3a0aa9a071ce4c09ee275206013f0063761bc19c93c13990582f918cc57333634c94ce89a00e095703e5c9b149f253fe89697230029e32484a410b4b1f2c61442d73c3095aa0d317ae19ede7c8a2d3ac9ef98735b049bcb7278d12f48c42b924538b60a25e12b901000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001820cdf830f4240830f4240846555fa64b90111d983010301846765746888676f312e32302e378664617277696e00007abd731ef8ae07b86091cb8836d58f5444b883422a18825d899035d3e6ea39ad1a50069bf0b86da8b5573dde1cb4a0a34f19ce94e0ef78ff7518c80265b8a3ca56e3c60167523590d4e8dcc324900559465fc0fa403774096614e135de280949b58a45cc96f2ba9e17f848820d41a08429d0d8b33ee72a84f750fefea846cbca54e487129c7961c680bb72309ca888820d42a08c9db14d938b19f9e2261bbeca2679945462be2b58103dfff73665d0d150fb8a80c0b17bfe88534296ff064cb7156548f6deba2d6310d5044ed6485f087dc6ef232e051c28e1909c2b50a3b4f29345d66681c319bef653e52e5d746480d5a3983b00a0b56228685be711834d0f154292d07826dea42a0fad3e4f56c31470b7fbfbea26880000000000000000").unwrap();

        let res = run_with_gas(
            double_sign_evidence_validation_run,
            &Bytes::from(input),
            10_000,
        )
        .unwrap();

        let gas = res.gas_used;
        assert_eq!(gas, 10_000u64);

        let res = hex::encode(res.bytes);
        assert_eq!(res, "15d34aaf54267db7d7c367839aaf71a00a2c6a650000000000000000000000000000000000000000000000000000000000000cdf")
    }

    #[test]
    fn test_double_sign_evidence_validation_invalid_header_number_length() {
        // Create a header with number that has more than 32 bytes
        let mut header1 = Header {
            parent_hash: [0u8; 32],
            uncle_hash: [0u8; 32],
            coinbase: [0u8; 20],
            root: [0u8; 32],
            tx_hash: [0u8; 32],
            receipt_hash: [0u8; 32],
            bloom: [0u8; 256],
            difficulty: RlpBigInt(Bytes::from_static(&[1])),
            number: RlpBigInt(Bytes::from_static(&[0xff; 8])), // This will create a very large number
            gas_limit: 1000000,
            gas_used: 0,
            time: 0,
            extra: Bytes::from(vec![0u8; 97]), // 97 = EXTRA_VANITY(32) + EXTRA_SEAL(65)
            mix_digest: [0u8; 32],
            nonce: [0u8; 8],
            base_fee: None,
            withdrawals_hash: None,
            blob_gas_used: None,
            excess_blob_gas: None,
            parent_beacon_root: None,
            requests_hash: None,
            block_access_list_hash: None,
            slot_number: None,
        };

        let header2 = header1.clone();

        // Encode headers
        let header_bytes1 = alloy_rlp::encode(header1);
        let header_bytes2 = alloy_rlp::encode(header2);

        // Create evidence
        let evidence = DoubleSignEvidence {
            chain_id: RlpBigInt(Bytes::from_static(&[1])),
            header_bytes1: Bytes::from(header_bytes1),
            header_bytes2: Bytes::from(header_bytes2),
        };

        // Encode evidence
        let input = alloy_rlp::encode(evidence);

        // Run validation
        let result = run_with_gas(double_sign_evidence_validation_run, &input, 10_000);

        // Should return DoubleSignInvalidEvidence error
        assert!(matches!(
            result,
            Err(PrecompileHalt::Other(s)) if s == "double sign invalid evidence"
        ));
    }

    #[test]
    fn test_double_sign_evidence_validation_run_invalid_evidence() {
        let input = hex::decode("f9066b38b90332f9032fa01062d3d5015b9242bc193a9b0769f3d3780ecb55f97f40a752ae26d0b68cd0d8a0fae1a05fcb14bfd9b8a9f2b65007a9b6c2000de0627a73be644dd993d32342c494df87f0e2b8519ea2dd4abd8b639cdd628497ed25a0f385cc58ed297ff0d66eb5580b02853d3478ba418b1819ac659ee05df49b9794a0bf88464af369ed6b8cf02db00f0b9556ffa8d49cd491b00952a7f83431446638a00a6d0870e586a76278fbfdcedf76ef6679af18fc1f9137cfad495f434974ea81b901000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001a1010000000000000000000000000000000000000000000000000000000000000000830f4240830f42408465bc6996b90115d983010306846765746889676f312e32302e3131856c696e7578000053474aa9f8b25fb860b0844a5082bfaa2299d2a23f076e2f6b17b15f839cc3e7d5a875656f6733fd4b87ba3401f906d15f3dea263cd9a6076107c7db620a4630dd3832c4a4b57eb8f497e28a3d69e5c03b30205c4b45675747d513e1accd66329770f3c35b18c9d023f84c84023a5ad6a086a28d985d9a6c8e7f9a4feadd5ace0adba9818e1e1727edca755fcc0bd8344684023a5ad7a0bc3492196b2e68b8e6ceea87cfa7588b4d590089eb885c4f2c1e9d9fb450f7b980988e1b9d0beb91dab063e04879a24c43d33baae3759dee41fd62ffa83c77fd202bea27a829b49e8025bdd198393526dd12b223ab16052fd26a43f3aabf63e76901a0232c9ba2d41b40d36ed794c306747bcbc49bf61a0f37409c18bfe2b5bef26a2d880000000000000000b90332f9032fa01062d3d5015b9242bc193a9b0769f3d3780ecb55f97f40a752ae26d0b68cd0d8a0b2789a5357827ed838335283e15c4dcc42b9bebcbf2919a18613246787e2f96094df87f0e2b8519ea2dd4abd8b639cdd628497ed25a071ce4c09ee275206013f0063761bc19c93c13990582f918cc57333634c94ce89a00e095703e5c9b149f253fe89697230029e32484a410b4b1f2c61442d73c3095aa0d317ae19ede7c8a2d3ac9ef98735b049bcb7278d12f48c42b924538b60a25e12b901000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001a1010000000000000000000000000000000000000000000000000000000000000000830f4240830f42408465bc6996b90115d983010306846765746889676f312e32302e3131856c696e7578000053474aa9f8b25fb860b0844a5082bfaa2299d2a23f076e2f6b17b15f839cc3e7d5a875656f6733fd4b87ba3401f906d15f3dea263cd9a6076107c7db620a4630dd3832c4a4b57eb8f497e28a3d69e5c03b30205c4b45675747d513e1accd66329770f3c35b18c9d023f84c84023a5ad6a086a28d985d9a6c8e7f9a4feadd5ace0adba9818e1e1727edca755fcc0bd8344684023a5ad7a0bc3492196b2e68b8e6ceea87cfa7588b4d590089eb885c4f2c1e9d9fb450f7b9804c71ed015dd0c5c2d7393b68c2927f83f0a5da4c66f761f09e2f950cc610832c7876144599368404096ddef0eadacfde57717e2c7d23982b927285b797d41bfa00a0b56228685be711834d0f154292d07826dea42a0fad3e4f56c31470b7fbfbea26880000000000000000").unwrap();

        let res = run_with_gas(
            double_sign_evidence_validation_run,
            &Bytes::from(input),
            10_000,
        );
        // The block number has 33 bytes, which go-bsc rejects as `errInvalidEvidence`.
        assert_eq!(
            res,
            Err(BscPrecompileError::DoubleSignInvalidEvidence.into())
        );
    }
}
