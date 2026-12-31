//! BSC mainnet replay on an archive node: the [`BscPipeline`] behind
//! `trace_debankBlock` (see [`crate::pipeline::rpc`]) and `pipeline-export`.

mod format;
mod patches;
mod replay;

#[cfg(test)]
mod live_test;

pub(crate) use replay::BscPipeline;
