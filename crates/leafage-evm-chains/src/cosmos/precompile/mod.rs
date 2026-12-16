use crate::cosmos::CosmosHardfork;
use revm::handler::EthPrecompiles;
use revm::precompile::{PrecompileSpecId, Precompiles};
use std::sync::OnceLock;

mod bech32;
pub(crate) mod p256;

pub struct CosmosPrecompiles {
    inner: EthPrecompiles,
}

impl CosmosPrecompiles {
    pub fn new(spec: CosmosHardfork) -> Self {
        let precompiles = Self::init_precompiles(spec.clone());
        Self {
            inner: EthPrecompiles {
                precompiles,
                spec: spec.into(),
            },
        }
    }

    fn init_precompiles(spec: CosmosHardfork) -> &'static Precompiles {
        static INSTANCES: [OnceLock<Precompiles>; PrecompileSpecId::NEXT as usize + 1] =
            [const { OnceLock::new() }; PrecompileSpecId::NEXT as usize + 1];
        let precompile_spec = PrecompileSpecId::from_spec_id(spec.into());
        INSTANCES[precompile_spec as usize].get_or_init(|| {
            let mut precompiles = Precompiles::new(precompile_spec).clone();
            precompiles.extend([p256::P256_VERIFY, bech32::BECH32]);
            precompiles
        })
    }

    #[inline]
    pub fn precompiles(&self) -> &'static Precompiles {
        self.inner.precompiles
    }
}

impl From<CosmosPrecompiles> for EthPrecompiles {
    #[inline]
    fn from(precompiles: CosmosPrecompiles) -> Self {
        precompiles.inner
    }
}

pub(crate) mod unsupported {
    use revm::primitives::{address, Address};
    use std::collections::HashSet;
    use std::sync::LazyLock;

    const STAKING: Address = address!("0x0000000000000000000000000000000000000800");
    const DISTRIBUTION: Address = address!("0x0000000000000000000000000000000000000801");
    const ICS20: Address = address!("0x0000000000000000000000000000000000000802");
    const BANK: Address = address!("0x0000000000000000000000000000000000000804");
    const GOVERNANCE: Address = address!("0x0000000000000000000000000000000000000805");
    const SLASHING: Address = address!("0x0000000000000000000000000000000000000806");
    pub static UNSUPPORTED_LIST: LazyLock<HashSet<Address>> = LazyLock::new(|| {
        let unsupported_addresses = vec![STAKING, DISTRIBUTION, ICS20, BANK, GOVERNANCE, SLASHING];
        unsupported_addresses.into_iter().collect()
    });

    pub fn is_unsupported(addr: &Address) -> bool {
        UNSUPPORTED_LIST.contains(addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leafage_evm_types::MainnetSpecId;
    use revm::precompile::u64_to_address;

    #[test]
    fn cosmos_precompiles_cache_independently_per_hardfork() {
        let berlin = CosmosPrecompiles::new(CosmosHardfork::from(MainnetSpecId::BERLIN));
        let prague = CosmosPrecompiles::new(CosmosHardfork::from(MainnetSpecId::PRAGUE));

        // KZG point evaluation (0x0a) and BLS12-381 G1ADD (0x0b) activate in
        // Cancun/Prague and must not be frozen out by an earlier Berlin call.
        let kzg_addr = u64_to_address(0x0a);
        let bls_g1_add = u64_to_address(0x0b);
        assert!(!berlin.precompiles().contains(&kzg_addr));
        assert!(!berlin.precompiles().contains(&bls_g1_add));
        assert!(prague.precompiles().contains(&kzg_addr));
        assert!(prague.precompiles().contains(&bls_g1_add));
        // Both include Cosmos custom P256 (0x100) and Bech32 (0x400).
        assert!(berlin.precompiles().contains(&u64_to_address(0x100)));
        assert!(berlin.precompiles().contains(&u64_to_address(0x400)));
        assert!(prague.precompiles().contains(&u64_to_address(0x100)));
        assert!(prague.precompiles().contains(&u64_to_address(0x400)));
    }
}
