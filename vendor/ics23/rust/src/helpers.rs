// Modified for leafage-evm to use anyhow for error handling.
pub type Result<T> = anyhow::Result<T>;
pub type Hash = std::vec::Vec<u8>;
