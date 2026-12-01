//! Two post-T14 Moderato blocks served as ordinary writer data on loopback.
//! Run with `cargo test -p leafage-evm --test tempo_t14_archive`.
use alloy::primitives::{address, b256, keccak256, Address, B256, U256};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use jsonrpsee::{
    core::{client::ClientT, ClientError},
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
};
use leafage_evm_types::{AccountStorageDiff, BlockInfo, BlockStorageDiff, IndexValuePair};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    process::Command,
    time::{sleep, timeout},
};

const OWNER: Address = address!("1111111111111111111111111111111111111111");
const NAMESPACE: B256 = b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");
const CONFIGURABLE: Address = address!("aacc000000000000000000000000000000000000");
const COMMITMENT: B256 = b256!("00000000000000000000000000000000000000000000000000000000000000a5");

fn header(height: u8) -> BlockInfo {
    let mut block = BlockInfo::default();
    block.header.number = u64::from(height);
    block.header.hash = B256::repeat_byte(0x40 + height);
    block.header.state_root = B256::repeat_byte(0x50 + height);
    block.header.parent_hash = if height == 0 {
        B256::ZERO
    } else {
        B256::repeat_byte(0x40)
    };
    block.header.timestamp = 1_795_532_400 + u64::from(height);
    block.header.gas_limit = 30_000_000;
    block
}

#[derive(Clone)]
struct Source {
    blocks: [BlockInfo; 2],
    diffs: [Vec<u8>; 2],
}

impl Source {
    fn new(include_update: bool) -> Self {
        let blocks = [header(0), header(1)];
        let mut genesis = BlockStorageDiff::default();
        genesis.hash = blocks[0].header.state_root;
        let mut update = BlockStorageDiff {
            hash: blocks[1].header.state_root,
            parent_hash: genesis.hash,
            ..Default::default()
        };
        if include_update {
            // R has a storage group without a corresponding new_accounts entry.
            update.storage_diffs.push(AccountStorageDiff {
                address: NAMESPACE,
                diffs: vec![IndexValuePair {
                    index: keccak256(OWNER),
                    value: U256::from_be_bytes(COMMITMENT.0),
                }],
            });
        }
        Self {
            blocks,
            diffs: [alloy_rlp::encode(genesis), alloy_rlp::encode(update)],
        }
    }
}

async fn source_block(
    State(source): State<Arc<Source>>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let number = match (req["method"].as_str(), req["params"][0].as_str()) {
        (Some("eth_getBlockByNumber"), Some("0x0")) => 0,
        (Some("eth_getBlockByNumber"), Some("0x1")) => 1,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    Ok(Json(
        json!({"jsonrpc":"2.0", "id":req["id"], "result":source.blocks[number]}),
    ))
}

async fn source_diff(
    State(source): State<Arc<Source>>,
    AxumPath(hash): AxumPath<B256>,
) -> Result<Vec<u8>, StatusCode> {
    let index = source
        .blocks
        .iter()
        .position(|b| b.header.hash == hash)
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(source.diffs[index].clone())
}

async fn import(path: &Path, include_update: bool) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let routes = Router::new()
        .route("/", post(source_block))
        .route("/archive/42431/t14/:hash/stateDiff", get(source_diff))
        .with_state(Arc::new(Source::new(include_update)));
    let task = tokio::spawn(async move { axum::serve(listener, routes).await });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_leafage-evm"));
    cmd.kill_on_drop(true)
        .args(["archive-init", "--db-path"])
        .arg(path)
        .args([
            "--end-block",
            "1",
            "--db-cache",
            "16",
            "--s3-chain-id",
            "42431",
            "--s3-bucket",
            "archive",
            "--s3-outer-bucket",
            "outer",
            "--s3-version",
            "t14",
            "--statediff-key",
            "block-hash",
            "--rpc-addr",
            &endpoint,
            "--max-tasks",
            "1",
            "--checkpoint-interval",
            "1",
        ])
        .env("AWS_ENDPOINT_URL_S3", &endpoint)
        .env("AWS_REGION", "us-east-1")
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_EC2_METADATA_DISABLED", "true");
    let result = timeout(Duration::from_secs(60), cmd.output()).await;
    task.abort();
    let output = result.context("archive import timed out")??;
    ensure!(
        output.status.success(),
        "archive-init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

async fn standalone(
    path: &Path,
    manifest: Option<&Path>,
) -> Result<(tokio::process::Child, HttpClient)> {
    let reservation = TcpListener::bind("127.0.0.1:0").await?;
    let listen_addr = reservation.local_addr()?;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_leafage-evm"));
    cmd.kill_on_drop(true)
        .args([
            "standalone",
            "--evm-type",
            "tempo",
            "--chain-cfg",
            "42431",
            "--archive",
            "--db-cache",
            "16",
            "--listen-addr",
            &listen_addr.to_string(),
            "--db-path",
        ])
        .arg(path);
    if let Some(manifest) = manifest {
        cmd.arg("--tempo-projection-baseline").arg(manifest);
    }
    drop(reservation);
    let mut child = cmd.spawn()?;
    let client = HttpClientBuilder::default()
        .request_timeout(Duration::from_secs(3))
        .build(format!("http://{listen_addr}"))?;
    timeout(Duration::from_secs(30), async {
        loop {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("standalone exited during startup: {status}");
            }
            if matches!(
                client
                    .request::<String, _>("eth_chainId", rpc_params![])
                    .await
                    .as_deref(),
                Ok("0xa5bf")
            ) {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .context("standalone startup timed out")??;
    Ok((child, client))
}

async fn commitment(client: &HttpClient, height: u8) -> Result<B256, ClientError> {
    let params = json!({"to": CONFIGURABLE, "data": format!("0x5bd93359{:064x}", U256::from_be_slice(OWNER.as_slice()))});
    client
        .request(
            "eth_call",
            rpc_params![
                params,
                json!({"blockHash":header(height).header.hash,"requireCanonical":true})
            ],
        )
        .await
}

#[tokio::test]
async fn archive_projection_is_read_from_the_selected_block_over_http() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let manifest = tmp.path().join("coverage.json");
    let slot = keccak256(OWNER).to_string();
    std::fs::write(
        &manifest,
        serde_json::to_vec(&json!({
            "chain_id":42431, "block_number":0, "block_hash":header(0).header.hash,
            "state_root":header(0).header.state_root, "stream_version":"t14", "projection_version":1,
            "namespace":NAMESPACE, "commitments":{}, "archive":{
                "end_block":1, "end_hash":header(1).header.hash, "changes":{(slot):[[1,COMMITMENT]]}
            }
        }))?,
    )?;

    for (name, include_update) in [("complete", true), ("missing-update", false)] {
        let db = tmp.path().join(name);
        import(&db, include_update).await?;
        let (mut child, client) = standalone(&db, Some(&manifest)).await?;
        assert_eq!(commitment(&client, 0).await?, B256::ZERO);
        let result = commitment(&client, 1).await;
        if include_update {
            assert_eq!(result?, COMMITMENT);
        } else {
            assert!(
                matches!(result, Err(ClientError::Call(ref error)) if error.code() == -39004),
                "{result:?}"
            );
        }
        child.kill().await?;
        if include_update {
            let (mut child, client) = standalone(&db, None).await?;
            let result = commitment(&client, 1).await;
            assert!(
                matches!(result, Err(ClientError::Call(ref error)) if error.code() == -39004),
                "{result:?}"
            );
            child.kill().await?;
        }
    }
    Ok(())
}
