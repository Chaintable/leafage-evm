#![allow(unused)]

use crate::bsc::{api::BscEvmTypes, cas20, hardforks::bsc::BscHardfork};
use alloy::primitives::{Address, Bytes};
use evm2::{
    evm::{
        precompile::{PrecompileOutput, PrecompileProvider},
        NonStaticAny, PrewarmSet,
    },
    interpreter::{GasTracker, Message, MessageKind},
    precompiles::{
        self, MovePrecompileError, PrecompileError, PrecompileHalt, PrecompileId, PrecompileMap,
        Precompiles,
    },
    Evm, SpecId,
};
use once_cell::race::OnceBox;
use std::{
    any::TypeId,
    borrow::Cow,
    boxed::Box,
    sync::atomic::{AtomicBool, Ordering},
};

mod bls;
mod cometbft;
mod double_sign;
mod error;
mod iavl;
pub(crate) mod milli_timestamp;
mod tendermint;
#[cfg(test)]
mod test_utils;
mod tm_secp256k1;
// BSC precompile provider
#[derive(Debug)]
pub struct BscPrecompiles {
    /// Inner precompile provider is same as Ethereums.
    inner: Precompiles<BscEvmTypes>,
    spec: BscHardfork,
    /// The next call is one to the coinbase, which may not run code
    /// ([`crate::bsc::api::rejects_coinbase_code`]). The provider answers it, because the engine
    /// asks it right before a call would run code. Precompiles at the coinbase still execute.
    call_to_coinbase: AtomicBool,
}

impl BscPrecompiles {
    /// The provider of `evm`, if it is this one.
    pub(crate) fn of<'e>(evm: &'e Evm<'_, BscEvmTypes>) -> Option<&'e Self> {
        let provider: &dyn NonStaticAny = evm.precompiles();
        (provider.type_id() == TypeId::of::<Self>()).then(|| {
            // SAFETY: the type was just checked, and `Self` has no lifetime parameters. The
            // checked downcast only accepts providers that are `'static`.
            unsafe { provider.downcast_ref_unchecked::<Self>() }
        })
    }

    /// Set for every call, as one that fails on its depth or balance leaves the value behind.
    pub(crate) fn set_call_to_coinbase(&self, value: bool) {
        self.call_to_coinbase.store(value, Ordering::Relaxed);
    }

    /// Create a new precompile provider with the given bsc spec.
    #[inline]
    pub fn new(spec: BscHardfork) -> Self {
        let precompiles = if spec >= BscHardfork::Jenner {
            jenner()
        } else if spec >= BscHardfork::Pasteur {
            pasteur()
        } else if spec >= BscHardfork::Mendel {
            mendel()
        } else if spec >= BscHardfork::Pascal {
            pascal()
        } else if spec >= BscHardfork::Haber {
            haber()
        } else if spec >= BscHardfork::Cancun {
            cancun()
        } else if spec >= BscHardfork::Feynman {
            feynman()
        } else if spec >= BscHardfork::Hertz {
            hertz()
        } else if spec >= BscHardfork::Plato {
            plato()
        } else if spec >= BscHardfork::Luban {
            luban()
        } else if spec >= BscHardfork::Planck {
            planck()
        } else if spec >= BscHardfork::Moran {
            moran()
        } else if spec >= BscHardfork::Nano {
            nano()
        } else {
            istanbul()
        };

        Self {
            inner: Precompiles::new(Cow::Borrowed(precompiles)),
            spec,
            call_to_coinbase: AtomicBool::new(false),
        }
    }

    #[inline]
    pub fn precompiles(&self) -> &PrecompileMap<BscEvmTypes> {
        self.inner.as_map()
    }

    /// CAS20 tokens are a whole address range from Jenner on, resolved by prefix rather than
    /// listed (go-bsc `EVM.precompile`).
    #[inline]
    fn is_cas20_token(&self, address: &Address) -> bool {
        self.spec >= BscHardfork::Jenner && cas20::is_cas20_token(address)
    }
}

impl PrecompileProvider<BscEvmTypes> for BscPrecompiles {
    // Only the listed precompiles start warm; CAS20 tokens stay out of the warm set, as in go-bsc.
    fn addresses(&self) -> Vec<Address> {
        PrecompileProvider::<BscEvmTypes>::addresses(&self.inner)
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.inner.warm_addresses(warm);
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.inner.precompile_ids()
    }

    fn contains(&self, address: &Address) -> bool {
        self.call_to_coinbase.load(Ordering::Relaxed)
            || PrecompileProvider::<BscEvmTypes>::contains(&self.inner, address)
            || self.is_cas20_token(address)
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.inner.move_precompiles(moves)
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, BscEvmTypes>,
        message: &Message<BscEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let call_to_coinbase = std::mem::take(self.call_to_coinbase.get_mut());
        if self.is_cas20_token(&message.call_target) {
            return Some(cas20::token_precompile(evm, message, gas));
        }
        let result = self.inner.execute(evm, message, gas);
        if result.is_some() || !call_to_coinbase {
            return result;
        }
        // The first call of a transaction with authorizations may turn out to have no code.
        if message.code.is_empty() && message.kind != MessageKind::StaticCall {
            return Some(Ok(PrecompileOutput::new(Bytes::new())));
        }
        let error = "coinbase address cannot be used as contract address";
        Some(Err(PrecompileHalt::Other(error.into()).into()))
    }
}

/// Returns precompiles for Istanbul spec.
pub fn istanbul() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = Precompiles::base(SpecId::ISTANBUL).as_map().clone();
        precompiles.extend([
            tendermint::TENDERMINT_HEADER_VALIDATION(),
            iavl::IAVL_PROOF_VALIDATION(),
        ]);
        Box::new(precompiles)
    })
}

/// Returns precompiles for Nano spec.
pub fn nano() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = istanbul().clone();
        precompiles.extend([
            tendermint::TENDERMINT_HEADER_VALIDATION_NANO(),
            iavl::IAVL_PROOF_VALIDATION_NANO(),
        ]);
        Box::new(precompiles)
    })
}

/// Returns precompiles for Moran sepc.
pub fn moran() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = istanbul().clone();
        precompiles.extend([
            tendermint::TENDERMINT_HEADER_VALIDATION(),
            iavl::IAVL_PROOF_VALIDATION_MORAN(),
        ]);

        Box::new(precompiles)
    })
}

/// Returns precompiles for Planck sepc.
pub fn planck() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = istanbul().clone();
        precompiles.extend([
            tendermint::TENDERMINT_HEADER_VALIDATION(),
            iavl::IAVL_PROOF_VALIDATION_PLANCK(),
        ]);

        Box::new(precompiles)
    })
}

/// Returns precompiles for Luban sepc.
pub fn luban() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = planck().clone();
        precompiles.extend([
            bls::BLS_SIGNATURE_VALIDATION(),
            cometbft::COMETBFT_LIGHT_BLOCK_VALIDATION_BEFORE_HERTZ(),
        ]);

        Box::new(precompiles)
    })
}

/// Returns precompiles for Plato sepc.
pub fn plato() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = luban().clone();
        precompiles.extend([iavl::IAVL_PROOF_VALIDATION_PLATO()]);

        Box::new(precompiles)
    })
}

/// Returns precompiles for Hertz sepc.
pub fn hertz() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = plato().clone();
        precompiles.extend([
            cometbft::COMETBFT_LIGHT_BLOCK_VALIDATION(),
            precompiles::MODEXP_BERLIN(),
        ]);

        Box::new(precompiles)
    })
}

/// Returns precompiles for Feynman sepc.
pub fn feynman() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = hertz().clone();
        precompiles.extend([
            double_sign::DOUBLE_SIGN_EVIDENCE_VALIDATION(),
            tm_secp256k1::TM_SECP256K1_SIGNATURE_RECOVER(),
        ]);
        Box::new(precompiles)
    })
}

/// Returns precompiles for Cancun spec.
pub fn cancun() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = feynman().clone();
        precompiles.extend([precompiles::KZG_POINT_EVALUATION()]);
        Box::new(precompiles)
    })
}

/// Returns precompiles for Haber spec.
pub fn haber() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = cancun().clone();
        precompiles.extend([precompiles::P256VERIFY()]);
        Box::new(precompiles)
    })
}

/// Returns precompiles for Pascal spec.
pub fn pascal() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = haber().clone();
        let precompiles = {
            let mut precompiles = precompiles;
            precompiles.extend([
                precompiles::BLS12_381_G1_ADD(),
                precompiles::BLS12_381_G1_MSM(),
                precompiles::BLS12_381_G2_ADD(),
                precompiles::BLS12_381_G2_MSM(),
                precompiles::BLS12_381_PAIRING(),
                precompiles::BLS12_381_MAP_FP_TO_G1(),
                precompiles::BLS12_381_MAP_FP2_TO_G2(),
            ]);
            precompiles
        };
        Box::new(precompiles)
    })
}

/// Returns precompiles for Mendel spec.
/// Includes EIP-7823/7883 (MODEXP bounds + gas) and EIP-7951/BEP-659 (P256VERIFY gas increase).
pub fn mendel() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = pascal().clone();
        precompiles.extend([precompiles::MODEXP_OSAKA(), precompiles::P256VERIFY_OSAKA()]);
        Box::new(precompiles)
    })
}

/// Returns precompiles for Pasteur spec.
/// Deprecates the v1 Tendermint precompiles (0x64, 0x65) and reprices the v2 light block
/// precompile (0x67) per input byte, rejecting duplicate validators.
pub fn pasteur() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = mendel().clone();
        precompiles.extend([
            tendermint::TENDERMINT_HEADER_VALIDATION_PASTEUR(),
            iavl::IAVL_PROOF_VALIDATION_PASTEUR(),
            cometbft::COMETBFT_LIGHT_BLOCK_VALIDATION_PASTEUR(),
        ]);
        Box::new(precompiles)
    })
}

/// Returns precompiles for Jenner spec.
/// Reprices the double-sign evidence precompile (0x68) per input byte and adds the BEP-706
/// millisecond timestamp precompile (0x70). The CAS20 family is dispatched by address prefix,
/// outside this static set (see [`BscPrecompiles`]).
pub fn jenner() -> &'static PrecompileMap<BscEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<BscEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = pasteur().clone();
        precompiles.extend([
            double_sign::DOUBLE_SIGN_EVIDENCE_VALIDATION_JENNER(),
            milli_timestamp::MILLI_TIMESTAMP(),
        ]);
        Box::new(precompiles)
    })
}

impl Default for BscPrecompiles {
    fn default() -> Self {
        Self::new(BscHardfork::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsc::bsc_tx_registry;
    use evm2::{env::BlockEnv, evm::InMemoryDB, interpreter::MessageExt, utils::u64_to_address};

    #[test]
    fn pasteur_deprecates_the_v1_tendermint_precompiles() {
        for address in [100, 101] {
            let precompile = pasteur().get(&u64_to_address(address)).unwrap();
            assert!(
                precompile.id().name().ends_with("_PASTEUR"),
                "0x{address:x}"
            );
            let spec = BscHardfork::Pasteur;
            let mut evm = Evm::<BscEvmTypes>::new(
                spec,
                BlockEnv::<BscEvmTypes>::default(),
                bsc_tx_registry(spec.into()),
                InMemoryDB::default(),
                BscPrecompiles::new(spec),
            );
            let result = (precompile.run())(
                &mut evm,
                &MessageExt::default(),
                &mut GasTracker::new(3_000),
            );
            assert!(
                matches!(result, Err(PrecompileError::Halt(_))),
                "0x{address:x} must fail after Pasteur"
            );
        }
        let comet = pasteur().get(&u64_to_address(103)).unwrap();
        assert_eq!(
            comet.id().name(),
            "BSC_COMETBFT_LIGHT_BLOCK_VALIDATION_PASTEUR"
        );
        assert_eq!(
            pasteur().len(),
            mendel().len(),
            "Pasteur replaces, it adds nothing"
        );
    }

    #[test]
    fn jenner_reprices_double_sign_and_adds_milli_timestamp() {
        let double_sign = jenner().get(&u64_to_address(104)).unwrap();
        assert_eq!(
            double_sign.id().name(),
            "BSC_DOUBLE_SIGN_EVIDENCE_VALIDATION_JENNER"
        );
        assert!(pasteur().get(&u64_to_address(0x70)).is_none());
        assert!(jenner().get(&u64_to_address(0x70)).is_some());
        assert_eq!(jenner().len(), pasteur().len() + 1);
        assert!(std::ptr::eq(
            BscPrecompiles::new(BscHardfork::Jenner).precompiles(),
            jenner()
        ));
    }

    #[test]
    fn pasteur_selected_from_the_pasteur_spec() {
        assert!(std::ptr::eq(
            BscPrecompiles::new(BscHardfork::Pasteur).precompiles(),
            pasteur()
        ));
        assert!(std::ptr::eq(
            BscPrecompiles::new(BscHardfork::Mendel).precompiles(),
            mendel()
        ));
    }
}
