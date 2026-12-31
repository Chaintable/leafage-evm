//! Optimism precompile provider for `evm2`, caching static [`PrecompileMap`]s per
//! hardfork tier, enforcing OP input-size caps and `MODEXP` header validation order,
//! and capturing top-level `PrecompileErrorWithContext` messages for `RpcHalt` parity.

use super::{OpEvm2Spec, OpEvmTypes};
use alloy::primitives::{Address, U256};
use evm2::{
    define_precompiles,
    evm::{precompile::PrecompileProvider, PrewarmSet},
    interpreter::{GasTracker, Message},
    precompiles::{
        self, bls12_381, bn254, modexp, MovePrecompileError, PrecompileError, PrecompileHalt,
        PrecompileId, PrecompileMap, PrecompileResult, Precompiles,
    },
    utils::u64_to_address,
    Evm, SpecId,
};
use leafage_evm_types::OpSpecId;
use once_cell::race::OnceBox;
use op_revm::precompiles::{
    bls12_381::{
        ISTHMUS_G1_MSM_MAX_INPUT_SIZE, ISTHMUS_G2_MSM_MAX_INPUT_SIZE,
        ISTHMUS_PAIRING_MAX_INPUT_SIZE, JOVIAN_G1_MSM_MAX_INPUT_SIZE, JOVIAN_G2_MSM_MAX_INPUT_SIZE,
        JOVIAN_PAIRING_MAX_INPUT_SIZE,
    },
    bn254_pair::{GRANITE_MAX_INPUT_SIZE, JOVIAN_MAX_INPUT_SIZE, KARST_MAX_INPUT_SIZE},
};
use std::borrow::Cow;

const MODEXP_BERLIN_MIN_GAS: u64 = 200;
const MODEXP_OSAKA_MIN_GAS: u64 = 500;
const EIP7823_INPUT_SIZE_LIMIT: usize = 1024;

#[inline]
fn read_be_u256_padded(input: &[u8], offset: usize) -> U256 {
    let mut buf = [0u8; 32];
    if let Some(slice) = input.get(offset..) {
        let len = slice.len().min(32);
        buf[..len].copy_from_slice(&slice[..len]);
    }
    U256::from_be_bytes(buf)
}

/// Validates `MODEXP` minimum gas and header lengths in `revm`'s exact order
/// before delegating to `evm2`'s accelerated GMP implementation.
///
/// Specifically, `revm` checks `min_gas`, converts `base_len` and `mod_len` to `usize`
/// (returning `ModexpEip7823LimitSize` on overflow), and on Osaka (`Karst`/`Lagoon`)
/// enforces the 1024-byte EIP-7823 limit on all three lengths **before** dynamic gas
/// calculation, whereas stock `evm2` charges dynamic gas first.
fn check_modexp_revm_header(
    input: &[u8],
    gas: &mut GasTracker,
    min_gas: u64,
    osaka: bool,
) -> Result<(), PrecompileError> {
    if gas.remaining() < min_gas {
        return Err(PrecompileHalt::OutOfGas.into());
    }
    let base_len = usize::try_from(read_be_u256_padded(input, 0))
        .map_err(|_| PrecompileError::from(PrecompileHalt::ModexpEip7823LimitSize))?;
    let exp_len = usize::try_from(read_be_u256_padded(input, 32)).unwrap_or(usize::MAX);
    let mod_len = usize::try_from(read_be_u256_padded(input, 64))
        .map_err(|_| PrecompileError::from(PrecompileHalt::ModexpEip7823LimitSize))?;

    if osaka
        && (base_len > EIP7823_INPUT_SIZE_LIMIT
            || mod_len > EIP7823_INPUT_SIZE_LIMIT
            || exp_len > EIP7823_INPUT_SIZE_LIMIT)
    {
        return Err(PrecompileHalt::ModexpEip7823LimitSize.into());
    }
    Ok(())
}

fn run_op_modexp_byzantium(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    check_modexp_revm_header(input, gas, 0, false)?;
    modexp::run_byzantium(input, gas)
}

fn run_op_modexp_berlin(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    check_modexp_revm_header(input, gas, MODEXP_BERLIN_MIN_GAS, false)?;
    modexp::run_berlin(input, gas)
}

fn run_op_modexp_osaka(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    check_modexp_revm_header(input, gas, MODEXP_OSAKA_MIN_GAS, true)?;
    modexp::run_osaka(input, gas)
}

fn run_bn254_pair_granite(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > GRANITE_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Bn254PairLength.into());
    }
    bn254::pair::run_istanbul(input, gas)
}

fn run_bn254_pair_jovian(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > JOVIAN_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Bn254PairLength.into());
    }
    bn254::pair::run_istanbul(input, gas)
}

fn run_bn254_pair_karst(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > KARST_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Bn254PairLength.into());
    }
    bn254::pair::run_istanbul(input, gas)
}

fn run_g1_msm_isthmus(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > ISTHMUS_G1_MSM_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Other(
            "G1MSM input length too long for OP Stack input size limitation after the Isthmus Hardfork".into(),
        )
        .into());
    }
    bls12_381::g1_msm::run(input, gas)
}

fn run_g1_msm_jovian(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > JOVIAN_G1_MSM_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Other(
            "G1MSM input length too long for OP Stack input size limitation after the Jovian Hardfork".into(),
        )
        .into());
    }
    bls12_381::g1_msm::run(input, gas)
}

fn run_g2_msm_isthmus(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > ISTHMUS_G2_MSM_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Other(
            "G2MSM input length too long for OP Stack input size limitation".into(),
        )
        .into());
    }
    bls12_381::g2_msm::run(input, gas)
}

fn run_g2_msm_jovian(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > JOVIAN_G2_MSM_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Other(
            "G2MSM input length too long for OP Stack input size limitation after the Jovian Hardfork".into(),
        )
        .into());
    }
    bls12_381::g2_msm::run(input, gas)
}

fn run_bls_pair_isthmus(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > ISTHMUS_PAIRING_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Other(
            "Pairing input length too long for OP Stack input size limitation".into(),
        )
        .into());
    }
    bls12_381::pairing::run(input, gas)
}

fn run_bls_pair_jovian(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    if input.len() > JOVIAN_PAIRING_MAX_INPUT_SIZE {
        return Err(PrecompileHalt::Other(
            "Pairing input length too long for OP Stack input size limitation after the Jovian Hardfork".into(),
        )
        .into());
    }
    bls12_381::pairing::run(input, gas)
}

define_precompiles! {
    const OP_MODEXP_BYZANTIUM = (u64_to_address(0x05), PrecompileId::ModExp) => run_op_modexp_byzantium;
    const OP_MODEXP_BERLIN = (u64_to_address(0x05), PrecompileId::ModExp) => run_op_modexp_berlin;
    const OP_MODEXP_OSAKA = (u64_to_address(0x05), PrecompileId::ModExp) => run_op_modexp_osaka;
    const GRANITE_BN254_PAIR = (u64_to_address(0x08), PrecompileId::Bn254Pairing) => run_bn254_pair_granite;
    const JOVIAN_BN254_PAIR = (u64_to_address(0x08), PrecompileId::Bn254Pairing) => run_bn254_pair_jovian;
    const KARST_BN254_PAIR = (u64_to_address(0x08), PrecompileId::Bn254Pairing) => run_bn254_pair_karst;
    const ISTHMUS_BLS_G1_MSM = (u64_to_address(0x0c), PrecompileId::Bls12G1Msm) => run_g1_msm_isthmus;
    const JOVIAN_BLS_G1_MSM = (u64_to_address(0x0c), PrecompileId::Bls12G1Msm) => run_g1_msm_jovian;
    const ISTHMUS_BLS_G2_MSM = (u64_to_address(0x0e), PrecompileId::Bls12G2Msm) => run_g2_msm_isthmus;
    const JOVIAN_BLS_G2_MSM = (u64_to_address(0x0e), PrecompileId::Bls12G2Msm) => run_g2_msm_jovian;
    const ISTHMUS_BLS_PAIRING = (u64_to_address(0x0f), PrecompileId::Bls12Pairing) => run_bls_pair_isthmus;
    const JOVIAN_BLS_PAIRING = (u64_to_address(0x0f), PrecompileId::Bls12Pairing) => run_bls_pair_jovian;
}

pub fn legacy_istanbul_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = Precompiles::<OpEvmTypes>::base(SpecId::ISTANBUL)
            .as_map()
            .clone();
        map.insert(OP_MODEXP_BYZANTIUM());
        map.shrink_to_fit();
        Box::new(map)
    })
}

pub fn berlin_to_canyon_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = Precompiles::<OpEvmTypes>::base(SpecId::BERLIN)
            .as_map()
            .clone();
        map.insert(OP_MODEXP_BERLIN());
        map.shrink_to_fit();
        Box::new(map)
    })
}

pub fn ecotone_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = Precompiles::<OpEvmTypes>::base(SpecId::CANCUN)
            .as_map()
            .clone();
        map.insert(OP_MODEXP_BERLIN());
        map.shrink_to_fit();
        Box::new(map)
    })
}

pub fn fjord_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = ecotone_precompiles().clone();
        map.insert(precompiles::P256VERIFY());
        map.shrink_to_fit();
        Box::new(map)
    })
}

pub fn granite_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = fjord_precompiles().clone();
        map.insert(GRANITE_BN254_PAIR());
        map.shrink_to_fit();
        Box::new(map)
    })
}

pub fn isthmus_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = granite_precompiles().clone();
        map.extend([
            precompiles::BLS12_381_G1_ADD(),
            ISTHMUS_BLS_G1_MSM(),
            precompiles::BLS12_381_G2_ADD(),
            ISTHMUS_BLS_G2_MSM(),
            ISTHMUS_BLS_PAIRING(),
            precompiles::BLS12_381_MAP_FP_TO_G1(),
            precompiles::BLS12_381_MAP_FP2_TO_G2(),
        ]);
        map.shrink_to_fit();
        Box::new(map)
    })
}

pub fn jovian_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = isthmus_precompiles().clone();
        map.extend([
            JOVIAN_BN254_PAIR(),
            JOVIAN_BLS_G1_MSM(),
            JOVIAN_BLS_G2_MSM(),
            JOVIAN_BLS_PAIRING(),
        ]);
        map.shrink_to_fit();
        Box::new(map)
    })
}

pub fn karst_precompiles() -> &'static PrecompileMap<OpEvmTypes> {
    static INSTANCE: OnceBox<PrecompileMap<OpEvmTypes>> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut map = jovian_precompiles().clone();
        map.extend([
            OP_MODEXP_OSAKA(),
            precompiles::P256VERIFY_OSAKA(),
            KARST_BN254_PAIR(),
        ]);
        map.shrink_to_fit();
        Box::new(map)
    })
}

/// Optimism `evm2` precompile provider borrowing a cached static [`PrecompileMap`]
/// for the active [`OpEvm2Spec`].
#[derive(Clone, Debug)]
pub struct OpEvm2Precompiles {
    inner: Precompiles<OpEvmTypes>,
}

impl OpEvm2Precompiles {
    #[inline]
    pub fn new(spec: OpEvm2Spec) -> Self {
        let map = match spec {
            OpEvm2Spec::LegacyIstanbul => legacy_istanbul_precompiles(),
            OpEvm2Spec::LegacyBerlin
            | OpEvm2Spec::Op(OpSpecId::BEDROCK | OpSpecId::REGOLITH | OpSpecId::CANYON) => {
                berlin_to_canyon_precompiles()
            }
            OpEvm2Spec::Op(OpSpecId::ECOTONE) => ecotone_precompiles(),
            OpEvm2Spec::Op(OpSpecId::FJORD) => fjord_precompiles(),
            OpEvm2Spec::Op(OpSpecId::GRANITE | OpSpecId::HOLOCENE) => granite_precompiles(),
            OpEvm2Spec::Op(OpSpecId::ISTHMUS) => isthmus_precompiles(),
            OpEvm2Spec::Op(OpSpecId::JOVIAN) => jovian_precompiles(),
            OpEvm2Spec::Op(OpSpecId::KARST | OpSpecId::LAGOON) => karst_precompiles(),
        };
        Self {
            inner: Precompiles::new(Cow::Borrowed(map)),
        }
    }

    #[inline]
    pub fn precompiles(&self) -> &PrecompileMap<OpEvmTypes> {
        self.inner.as_map()
    }
}

impl Default for OpEvm2Precompiles {
    fn default() -> Self {
        Self::new(OpEvm2Spec::default())
    }
}

impl PrecompileProvider<OpEvmTypes> for OpEvm2Precompiles {
    #[inline]
    fn addresses(&self) -> Vec<Address> {
        self.inner.addresses()
    }

    #[inline]
    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.inner.warm_addresses(warm);
    }

    #[inline]
    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.inner.precompile_ids()
    }

    #[inline]
    fn contains(&self, address: &Address) -> bool {
        self.inner.contains(address)
    }

    #[inline]
    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.inner.move_precompiles(moves)
    }

    #[inline]
    fn execute(
        &mut self,
        evm: &mut Evm<'_, OpEvmTypes>,
        message: &Message<OpEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<PrecompileResult> {
        let result = self.inner.execute(evm, message, gas);
        if message.depth == evm.initial_call_depth() {
            if let Some(Err(PrecompileError::Halt(ref halt))) = result {
                if !matches!(halt, PrecompileHalt::OutOfGas) {
                    evm.ext_mut().top_level_precompile_halt = Some(halt.to_string());
                }
            }
        }
        result
    }
}
