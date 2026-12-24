// cache-verify round 2: validating Plan C (layer-cache via cargo-chef, no cache mounts)
mod archive_init;
mod archive_clear_deleted;
mod archive_scan;
mod archive_udt;
mod archive_v4;
mod bundle;
mod compact;
mod db_migrate;
mod force_compact;
mod initializer;
mod pipeline_export;
mod put_code;
mod register;
mod rewind;
mod runner;
mod standalone;
mod updater;
mod utils;
mod pprof;
mod warm;

use clap::Parser;
use runner::Cli;

/// Held by tests that open an archive: the archive backend keeps its DB and
/// block encoding in process globals.
#[cfg(test)]
static ARCHIVE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
use tikv_jemallocator;
use tracing::info;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> anyhow::Result<()> {
    let mut core_num = std::thread::available_parallelism()?.get();
    if core_num <= 1 {
        core_num = 4;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(core_num)
        .max_blocking_threads(1024)
        .thread_stack_size(leafage_evm_rpc::evm2::THREAD_STACK_SIZE)
        .build()
        .unwrap()
        .block_on(async {
            tracing_subscriber::registry()
                .with(fmt::layer().pretty())
                .with(EnvFilter::from_default_env())
                .init();
            info!("Starting leafage-evm, number cpu {}", core_num);
            let cli = Cli::parse();
            cli.run().await?;
            Ok(())
        })
}
