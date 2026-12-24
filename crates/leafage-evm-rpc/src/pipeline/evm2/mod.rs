//! go-ethereum's output format on evm2, for the chains whose Writer is a
//! go-ethereum. [`convert`] and [`inspector`] are copies of the revm files of
//! the same name, changed only where evm2 needs it.

mod convert;
mod format;
mod inspector;

pub(crate) use format::GethFormat;
#[cfg(test)]
pub(crate) use inspector::PipelineInspector;
