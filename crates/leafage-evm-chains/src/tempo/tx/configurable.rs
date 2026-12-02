//! Convert the configurable-account RPC witness into the exact signature shape
//! priced by Tempo. Real inline grant signatures are verified separately.
use alloy::primitives::{Address, Bytes, Signature, B256, U256};
use serde::{Deserialize, Serialize};
use tempo_primitives::transaction::{
    tt_signature::{P256SignatureWithPreHash, WebAuthnSignature},
    ConfigurableAccountConfig, ConfigurableAccountQuorumError, ConfigurableAccountSignature,
    ConfigurableAccountWeightAccumulator, PrimitiveSignature, MAX_CONFIGURABLE_ACCOUNT_SIGNATURES,
    MAX_WEBAUTHN_SIGNATURE_LENGTH,
};

/// One simulated quorum. The configuration is a canonical RLP byte string.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TempoQuorumWitness {
    pub signer: Option<Address>,
    pub config: Bytes,
    pub approvals: Vec<TempoOwnerApproval>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TempoOwnerApproval {
    pub owner: Address,
    pub key_type: Option<TempoOwnerKeyType>,
    pub key_data: Option<Bytes>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TempoOwnerKeyType {
    Secp256k1,
    P256,
    WebAuthn,
}

pub fn decode_config(bytes: &[u8]) -> Result<ConfigurableAccountConfig, String> {
    alloy_rlp::decode_exact(bytes).map_err(|e| e.to_string())
}

pub fn mock_quorum(
    witness: &TempoQuorumWitness,
    account: Address,
) -> Result<ConfigurableAccountSignature, String> {
    let config = decode_config(&witness.config)?;
    let mut weight =
        ConfigurableAccountWeightAccumulator::new(config.threshold).map_err(|e| e.to_string())?;
    let mut signatures = Vec::with_capacity(
        witness
            .approvals
            .len()
            .min(MAX_CONFIGURABLE_ACCOUNT_SIGNATURES),
    );
    for approval in &witness.approvals {
        let owner_weight = config
            .owner_weight(approval.owner)
            .ok_or_else(|| ConfigurableAccountQuorumError::SignerNotOwner.to_string())?;
        weight
            .record_owner(approval.owner, owner_weight)
            .map_err(|e| e.to_string())?;
        signatures.push(mock_approval(approval));
    }
    weight.finish().map_err(|e| e.to_string())?;
    ConfigurableAccountSignature::try_new(account, config, signatures).map_err(|e| e.to_string())
}

fn mock_approval(approval: &TempoOwnerApproval) -> PrimitiveSignature {
    match approval.key_type {
        Some(TempoOwnerKeyType::Secp256k1) => {
            PrimitiveSignature::Secp256k1(Signature::new(U256::ZERO, U256::ZERO, false))
        }
        Some(TempoOwnerKeyType::P256) => PrimitiveSignature::P256(P256SignatureWithPreHash {
            r: B256::ZERO,
            s: B256::ZERO,
            pub_key_x: B256::ZERO,
            pub_key_y: B256::ZERO,
            pre_hash: false,
        }),
        Some(TempoOwnerKeyType::WebAuthn) | None => {
            const MAX_DATA: usize = MAX_WEBAUTHN_SIGNATURE_LENGTH - 128;
            let size = if approval.key_type.is_none() {
                MAX_DATA
            } else {
                match approval.key_data.as_ref().map(|b| b.as_ref()) {
                    Some([n]) => *n as usize,
                    Some([a, b]) => u16::from_be_bytes([*a, *b]) as usize,
                    Some([a, b, c, d]) => u32::from_be_bytes([*a, *b, *c, *d]) as usize,
                    _ => 800,
                }
                .min(MAX_DATA)
            };
            const CLIENT: &str = r#"{"type":"webauthn.get","challenge":"","origin":""}"#;
            let mut data = vec![0xff; 37];
            data[32] = 1;
            let pad = size.saturating_sub(37 + CLIENT.len());
            data.extend_from_slice(&CLIENT.as_bytes()[..CLIENT.len() - 2]);
            data.resize(data.len() + pad, b'x');
            data.extend_from_slice(b"\"}");
            PrimitiveSignature::WebAuthn(WebAuthnSignature {
                r: B256::ZERO,
                s: B256::ZERO,
                pub_key_x: B256::ZERO,
                pub_key_y: B256::ZERO,
                webauthn_data: data.into(),
            })
        }
    }
}

pub fn decode_grant_signature(bytes: &[u8]) -> Result<ConfigurableAccountSignature, String> {
    alloy_rlp::decode_exact(bytes).map_err(|e| e.to_string())
}

/// An EIP-7702 authorization may not use a configurable signature, even inside
/// a keychain envelope. Existing legacy gas-only shapes are decoded separately.
pub fn forbidden_auth_list_signature(value: &serde_json::Value) -> bool {
    serde_json::from_value::<tempo_primitives::transaction::TempoSignature>(value.clone())
        .is_ok_and(|sig| sig.is_or_wraps_configurable_account())
}
