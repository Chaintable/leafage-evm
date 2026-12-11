//! Ethereum mainnet replay for `trace_debankBlock` and `pipeline-export`.

mod apertum_precompiles;
mod apertum_replay;
mod apertum_warp;
mod archive;

mod chain;
mod replay;
mod transaction;

use std::time::Instant;

/// Record low-cardinality timing and outcome metrics for Apertum's S3-backed
/// trace methods. The generic RPC middleware already records full request
/// latency and status; these metrics isolate the external artifact stages.
pub(crate) fn record_trace_stage(
    method: &'static str,
    stage: &'static str,
    started_at: Instant,
    succeeded: bool,
) {
    metrics::histogram!(
        "leafage_apertum_trace_stage_seconds",
        "method" => method,
        "stage" => stage,
    )
    .record(started_at.elapsed().as_secs_f64());
    metrics::counter!(
        "leafage_apertum_trace_stage_status",
        "method" => method,
        "stage" => stage,
        "outcome" => if succeeded { "success" } else { "error" },
    )
    .increment(1);
}

#[cfg(test)]
mod observability_tests {
    use super::*;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use metrics_util::MetricKind;

    #[test]
    fn aperture_trace_stage_metrics_use_bounded_labels_and_record_outcomes() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            record_trace_stage("trace_transaction", "s3_block_file", Instant::now(), true);
            record_trace_stage("trace_transaction", "s3_block_file", Instant::now(), false);
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(key, _, _, value)| {
            key.kind() == MetricKind::Histogram
                && key.key().name() == "leafage_apertum_trace_stage_seconds"
                && key
                    .key()
                    .labels()
                    .any(|label| label.key() == "method" && label.value() == "trace_transaction")
                && key
                    .key()
                    .labels()
                    .any(|label| label.key() == "stage" && label.value() == "s3_block_file")
                && matches!(value, DebugValue::Histogram(values) if values.len() == 2)
        }));
        for outcome in ["success", "error"] {
            assert!(snapshot.iter().any(|(key, _, _, value)| {
                key.kind() == MetricKind::Counter
                    && key.key().name() == "leafage_apertum_trace_stage_status"
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "outcome" && label.value() == outcome)
                    && value == &DebugValue::Counter(1)
            }));
        }
    }
}

pub(crate) use archive::ApertumPipeline;
pub(crate) use chain::EthPipeline;
pub(crate) use transaction::{ApertumTraceTransaction, S3Config as ApertumTraceS3Config};
