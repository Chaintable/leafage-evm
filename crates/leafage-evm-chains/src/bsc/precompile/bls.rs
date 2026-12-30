//! Credits to <https://github.com/bnb-chain/revm/blob/d66170e712460ae766fc26a063f106658ce33e9d/crates/precompile/src/bls.rs>

use blst::{
    min_pk::{PublicKey, Signature},
    BLST_ERROR,
};
use evm2::{
    evm::precompile::PrecompileOutput,
    interpreter::GasTracker,
    precompiles::{define_precompiles, PrecompileError, PrecompileId, PrecompileResult},
    utils::u64_to_address,
};
use leafage_evm_types::Bytes;
use std::vec::Vec;

define_precompiles! {
    pub(crate) const BLS_SIGNATURE_VALIDATION = (
        u64_to_address(102),
        PrecompileId::custom("BSC_BLS_SIGNATURE_VALIDATION")
    ) => bls_signature_validation_run;
}

const BLS_MSG_HASH_LENGTH: u64 = 32;
const BLS_SIGNATURE_LENGTH: u64 = 96;
const BLS_SINGLE_PUBKEY_LENGTH: u64 = 48;
const BLS_DST: &[u8] = b"BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_POP_";

/// Run bls signature validation precompile.
///
/// The input is encoded as follows:
/// | msg_hash |  signature  |  [{bls pubkey}]  |
/// |    32    |      96     |      [{48}]      |
fn bls_signature_validation_run(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    let cost = calc_gas_cost(input);
    gas.spend(cost)?;

    let revert = || Err(PrecompileError::Revert(Bytes::new()));

    let msg_and_sig_length = BLS_MSG_HASH_LENGTH + BLS_SIGNATURE_LENGTH;
    let input_length = input.len() as u64;
    if (input_length <= msg_and_sig_length)
        || !((input_length - msg_and_sig_length).is_multiple_of(BLS_SINGLE_PUBKEY_LENGTH))
    {
        return revert();
    }

    let (msg_hash, signature) =
        input[..msg_and_sig_length as usize].split_at(BLS_MSG_HASH_LENGTH as usize);
    let Ok(signature) = Signature::uncompress(signature) else {
        return revert();
    };
    // Match Prysm's SigValidate(false): check the subgroup but allow infinity
    // through decoding. A signature mismatch is a successful call with empty output.
    if signature.validate(false).is_err() {
        return revert();
    }

    let (pub_keys, _) =
        input[msg_and_sig_length as usize..].as_chunks::<{ BLS_SINGLE_PUBKEY_LENGTH as usize }>();
    let parse_key = |bytes: &[u8]| -> Result<_, BLST_ERROR> {
        let key = PublicKey::uncompress(bytes)?;
        key.validate()?;
        Ok(key)
    };
    let result = if let [bytes] = pub_keys {
        let Ok(key) = parse_key(bytes) else {
            return revert();
        };
        // Both the signature and the public key have already been validated.
        signature.verify(false, msg_hash, BLS_DST, &[], &key, false)
    } else {
        // FastAggregateVerify assumes validated keys. Count every occurrence,
        // including repeated keys, just like go-bsc.
        let mut keys = Vec::with_capacity(pub_keys.len());
        for bytes in pub_keys {
            let Ok(key) = parse_key(bytes) else {
                return revert();
            };
            keys.push(key);
        }
        let refs: Vec<_> = keys.iter().collect();
        signature.fast_aggregate_verify(true, msg_hash, BLS_DST, &refs)
    };
    let verified = result == BLST_ERROR::BLST_SUCCESS;
    let output = if verified {
        Bytes::from_static(&[1])
    } else {
        Bytes::new()
    };

    Ok(PrecompileOutput::new(output))
}

fn calc_gas_cost(input: &[u8]) -> u64 {
    const BLS_SIGNATURE_VALIDATION_BASE: u64 = 1_000;
    const BLS_SIGNATURE_VALIDATION_PER_KER: u64 = 3_500;

    let msg_length = BLS_MSG_HASH_LENGTH + BLS_SIGNATURE_LENGTH;
    let single_pubkey_length = BLS_SINGLE_PUBKEY_LENGTH;
    let input_length = input.len() as u64;

    if (input_length <= msg_length)
        || !((input_length - msg_length).is_multiple_of(single_pubkey_length))
    {
        return BLS_SIGNATURE_VALIDATION_BASE;
    }

    let pub_key_number = (input_length - msg_length) / single_pubkey_length;

    BLS_SIGNATURE_VALIDATION_BASE + BLS_SIGNATURE_VALIDATION_PER_KER * pub_key_number
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsc::precompile::test_utils::{run_with_gas, TestOutput};
    use leafage_evm_types::hex;

    #[test]
    fn test_bls_signature_validation_with_single_key() {
        let msg_hash = hex!("6377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("8325fccd4ff01e6e0e73de4955d3cb2c6678c6a6abfc465c2991e375c5cf68841ac7847ac51c32a26bd99828bc99f2f6082c41986097e0f6e6711e57c5bd5b18fa6f8f44bf416617cf192a2ff6d4edf0890315d87e3c04f04f0d1611b64bbe0a");
        let pub_key = hex!("a842801f14464ce36470737dc159cb13191e3ad8a49f4f3a38e6a94ea5594ff65753f74661fb7ec944b98fc673bb8230");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key);

        let excepted_output = Bytes::from(vec![1]);
        let result = match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(o) => o.bytes,
            Err(e) => panic!("BLS signature validation failed, {e:?}"),
        };
        assert_eq!(result, excepted_output);

        // wrong msg hash
        let msg_hash = hex!("1377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("8325fccd4ff01e6e0e73de4955d3cb2c6678c6a6abfc465c2991e375c5cf68841ac7847ac51c32a26bd99828bc99f2f6082c41986097e0f6e6711e57c5bd5b18fa6f8f44bf416617cf192a2ff6d4edf0890315d87e3c04f04f0d1611b64bbe0a");
        let pub_key = hex!("a842801f14464ce36470737dc159cb13191e3ad8a49f4f3a38e6a94ea5594ff65753f74661fb7ec944b98fc673bb8230");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key);

        let excepted_output = Bytes::from(vec![]);
        let result = match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(o) => o.bytes,
            Err(e) => panic!("BLS signature validation failed, {e:?}"),
        };
        assert_eq!(result, excepted_output);

        // wrong signature
        let msg_hash = hex!("6377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("1325fccd4ff01e6e0e73de4955d3cb2c6678c6a6abfc465c2991e375c5cf68841ac7847ac51c32a26bd99828bc99f2f6082c41986097e0f6e6711e57c5bd5b18fa6f8f44bf416617cf192a2ff6d4edf0890315d87e3c04f04f0d1611b64bbe0a");
        let pub_key = hex!("a842801f14464ce36470737dc159cb13191e3ad8a49f4f3a38e6a94ea5594ff65753f74661fb7ec944b98fc673bb8230");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key);

        match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(res) => assert_eq!(res, TestOutput::revert(4500)),
            Err(e) => panic!("BLS signature validation failed, expect error"),
        }

        // wrong pubkey
        let msg_hash = hex!("6377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("1325fccd4ff01e6e0e73de4955d3cb2c6678c6a6abfc465c2991e375c5cf68841ac7847ac51c32a26bd99828bc99f2f6082c41986097e0f6e6711e57c5bd5b18fa6f8f44bf416617cf192a2ff6d4edf0890315d87e3c04f04f0d1611b64bbe0a");
        let pub_key = hex!("1842801f14464ce36470737dc159cb13191e3ad8a49f4f3a38e6a94ea5594ff65753f74661fb7ec944b98fc673bb8230");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key);

        match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(res) => assert_eq!(res, TestOutput::revert(4500)),
            Err(e) => panic!("BLS signature validation failed, expect error"),
        }
    }

    #[test]
    fn test_bls_signature_validation_with_multiple_keys() {
        let msg_hash = hex!("6377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("876ac46847e82a2f2887bbeb855916e05bd259086fda5553e4e5e5ee0dcda6869c10e2aa539e265b492015d1bd1b553815a42ea9daf6713b6a0002c6f1aacfa51e55b931745638c0552d7fab4a499bbd6ba71f9be36d35ffa527f77b2a6cebda");
        let pub_key1 = hex!("80223255a26d81a8e1cd94df746f45e87a91d28f408a037804062910b7db68a724cfd204b7f9337bcecac25de86d5515");
        let pub_key2 = hex!("8bec004e938668c67aa0fab6f555282efdf213817e455d9eaa6a0897211eae5f79db5cdc626d1cd5759a0c1c10cf7aa0");
        let pub_key3 = hex!("af952757f442d7240a4cec62de638973a24fde8eb0ad5217be61eea53211c19859c03a299125ea8520f015f6f8865076");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key1);
        input.extend_from_slice(&pub_key2);
        input.extend_from_slice(&pub_key3);

        let excepted_output = Bytes::from(vec![1]);
        let result = match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(o) => o.bytes,
            Err(e) => panic!("BLS signature validation failed, {e:?}"),
        };
        assert_eq!(result, excepted_output);

        // wrong msg hash
        let msg_hash = hex!("1377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("876ac46847e82a2f2887bbeb855916e05bd259086fda5553e4e5e5ee0dcda6869c10e2aa539e265b492015d1bd1b553815a42ea9daf6713b6a0002c6f1aacfa51e55b931745638c0552d7fab4a499bbd6ba71f9be36d35ffa527f77b2a6cebda");
        let pub_key1 = hex!("80223255a26d81a8e1cd94df746f45e87a91d28f408a037804062910b7db68a724cfd204b7f9337bcecac25de86d5515");
        let pub_key2 = hex!("8bec004e938668c67aa0fab6f555282efdf213817e455d9eaa6a0897211eae5f79db5cdc626d1cd5759a0c1c10cf7aa0");
        let pub_key3 = hex!("af952757f442d7240a4cec62de638973a24fde8eb0ad5217be61eea53211c19859c03a299125ea8520f015f6f8865076");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key1);
        input.extend_from_slice(&pub_key2);
        input.extend_from_slice(&pub_key3);
        let excepted_output = Bytes::from(vec![]);
        let result = match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(o) => o.bytes,
            Err(e) => panic!("BLS signature validation failed, {e:?}"),
        };
        assert_eq!(result, excepted_output);

        // wrong signature
        let msg_hash = hex!("1377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("276ac46847e82a2f2887bbeb855916e05bd259086fda5553e4e5e5ee0dcda6869c10e2aa539e265b492015d1bd1b553815a42ea9daf6713b6a0002c6f1aacfa51e55b931745638c0552d7fab4a499bbd6ba71f9be36d35ffa527f77b2a6cebda");
        let pub_key1 = hex!("80223255a26d81a8e1cd94df746f45e87a91d28f408a037804062910b7db68a724cfd204b7f9337bcecac25de86d5515");
        let pub_key2 = hex!("8bec004e938668c67aa0fab6f555282efdf213817e455d9eaa6a0897211eae5f79db5cdc626d1cd5759a0c1c10cf7aa0");
        let pub_key3 = hex!("af952757f442d7240a4cec62de638973a24fde8eb0ad5217be61eea53211c19859c03a299125ea8520f015f6f8865076");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key1);
        input.extend_from_slice(&pub_key2);
        input.extend_from_slice(&pub_key3);

        match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(res) => assert_eq!(res, TestOutput::revert(11500)),
            Err(e) => panic!("BLS signature validation failed, expect error"),
        }

        // invalid pubkey
        let msg_hash = hex!("1377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("276ac46847e82a2f2887bbeb855916e05bd259086fda5553e4e5e5ee0dcda6869c10e2aa539e265b492015d1bd1b553815a42ea9daf6713b6a0002c6f1aacfa51e55b931745638c0552d7fab4a499bbd6ba71f9be36d35ffa527f77b2a6cebda");
        let pub_key1 = hex!("10223255a26d81a8e1cd94df746f45e87a91d28f408a037804062910b7db68a724cfd204b7f9337bcecac25de86d5515");
        let pub_key2 = hex!("8bec004e938668c67aa0fab6f555282efdf213817e455d9eaa6a0897211eae5f79db5cdc626d1cd5759a0c1c10cf7aa0");
        let pub_key3 = hex!("af952757f442d7240a4cec62de638973a24fde8eb0ad5217be61eea53211c19859c03a299125ea8520f015f6f8865076");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key1);
        input.extend_from_slice(&pub_key2);
        input.extend_from_slice(&pub_key3);

        match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(res) => assert_eq!(res, TestOutput::revert(11500)),
            Err(e) => panic!("BLS signature validation failed, expect error"),
        }

        // duplicate pubkey
        let msg_hash = hex!("6377c7e66081cb65e473c1b95db5195a27d04a7108b468890224bedbe1a8a6eb");
        let signature = hex!("876ac46847e82a2f2887bbeb855916e05bd259086fda5553e4e5e5ee0dcda6869c10e2aa539e265b492015d1bd1b553815a42ea9daf6713b6a0002c6f1aacfa51e55b931745638c0552d7fab4a499bbd6ba71f9be36d35ffa527f77b2a6cebda");
        let pub_key1 = hex!("8bec004e938668c67aa0fab6f555282efdf213817e455d9eaa6a0897211eae5f79db5cdc626d1cd5759a0c1c10cf7aa0");
        let pub_key2 = hex!("8bec004e938668c67aa0fab6f555282efdf213817e455d9eaa6a0897211eae5f79db5cdc626d1cd5759a0c1c10cf7aa0");
        let pub_key3 = hex!("af952757f442d7240a4cec62de638973a24fde8eb0ad5217be61eea53211c19859c03a299125ea8520f015f6f8865076");
        let mut input = Vec::<u8>::new();
        input.extend_from_slice(&msg_hash);
        input.extend_from_slice(&signature);
        input.extend_from_slice(&pub_key1);
        input.extend_from_slice(&pub_key2);
        input.extend_from_slice(&pub_key3);
        let excepted_output = Bytes::from(vec![]);
        let result = match run_with_gas(
            bls_signature_validation_run,
            &Bytes::from(input.clone()),
            100_000_000,
        ) {
            Ok(o) => o.bytes,
            Err(e) => panic!("BLS signature validation failed, {e:?}"),
        };
        assert_eq!(result, excepted_output);
    }
}
