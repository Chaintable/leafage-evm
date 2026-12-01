//! Ordinary archive-init over loopback, using real RocksDB/MDBX and Tempo RPC processes.
//! Run with `cargo test -p leafage-evm --test tempo_t14_archive`.
use alloy::primitives::{address, b256, keccak256, Address, Bytes, B256, U256};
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
const OTHER: Address = address!("2222222222222222222222222222222222222222");
const LAST_BLOCK: u8 = 5;
const MANIFEST_ENV: &str = "LEAFAGE_TEMPO_PROJECTION_MANIFEST";

fn hash(height: u8, reorg: bool) -> B256 {
    let base = if reorg && height >= 3 { 0x80 } else { 0x40 };
    B256::repeat_byte(base + height)
}

fn header(height: u8, reorg: bool) -> BlockInfo {
    let mut block = BlockInfo::default();
    block.header.number = u64::from(height);
    block.header.hash = hash(height, reorg);
    block.header.state_root = if height == 0 {
        alloy::consensus::constants::EMPTY_ROOT_HASH
    } else {
        B256::repeat_byte(0x50 + height)
    };
    block.header.parent_hash = height.checked_sub(1).map_or(B256::ZERO, |n| hash(n, reorg));
    block.header.timestamp = 1_795_532_399 + u64::from(height);
    block.header.gas_limit = 30_000_000;
    block
}

#[derive(Clone)]
struct Source {
    blocks: Vec<BlockInfo>,
    diffs: Vec<Vec<u8>>,
}

impl Source {
    fn new(missing_rows: bool, reorg: bool) -> Self {
        let blocks: Vec<_> = (0..=LAST_BLOCK).map(|n| header(n, reorg)).collect();
        let mut diffs = Vec::new();
        for (height, block) in blocks.iter().enumerate() {
            let rows: &[(Address, u8)] = match height {
                2 if missing_rows => &[(OWNER, 0xa5)],
                2 => &[(OWNER, 0xa5), (OTHER, 0xb5)],
                3 if !missing_rows => &[(OWNER, 0xa6)],
                4 => &[(OWNER, 0xa7), (OTHER, 0xb7)],
                _ => &[],
            };
            let mut diff = BlockStorageDiff {
                hash: block.header.state_root,
                parent_hash: height
                    .checked_sub(1)
                    .map_or(B256::ZERO, |n| blocks[n].header.state_root),
                ..Default::default()
            };
            if !rows.is_empty() {
                // The writer emits projected slots without a new_accounts entry for R.
                diff.storage_diffs.push(AccountStorageDiff {
                    address: NAMESPACE,
                    diffs: rows
                        .iter()
                        .map(|(owner, value)| IndexValuePair {
                            index: keccak256(owner),
                            value: U256::from(*value),
                        })
                        .collect(),
                });
            }
            diffs.push(alloy_rlp::encode(diff));
        }
        Self { blocks, diffs }
    }
}

async fn source_block(
    State(source): State<Arc<Source>>,
    Json(req): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    if req["method"] != "eth_getBlockByNumber" {
        return Err(StatusCode::BAD_REQUEST);
    }
    let number = req["params"][0]
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .and_then(|s| usize::from_str_radix(s, 16).ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    Ok(Json(
        json!({"jsonrpc":"2.0", "id":req["id"], "result":source.blocks.get(number)}),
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

async fn import(path: &Path, db_type: &str, missing_rows: bool, reorg: bool) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let routes = Router::new()
        .route("/", post(source_block))
        .route("/archive/42431/t14/:hash/stateDiff", get(source_diff))
        .with_state(Arc::new(Source::new(missing_rows, reorg)));
    let task = tokio::spawn(async move { axum::serve(listener, routes).await });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_leafage-evm"));
    cmd.kill_on_drop(true)
        .args(["archive-init", "--db-path"])
        .arg(path)
        .args([
            "--end-block",
            &LAST_BLOCK.to_string(),
            "--db-type",
            db_type,
            "--mdbx-initial-size-gb",
            "1",
            "--mdbx-max-size-gb",
            "2",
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
    db_type: &str,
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
            "--db-type",
            db_type,
            "--db-cache",
            "16",
            "--listen-addr",
            &listen_addr.to_string(),
            "--db-path",
        ])
        .arg(path);
    if let Some(manifest) = manifest {
        cmd.env(MANIFEST_ENV, manifest);
    } else {
        cmd.env_remove(MANIFEST_ENV);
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

async fn commitment(
    client: &HttpClient,
    block: B256,
    account: Address,
) -> Result<Bytes, ClientError> {
    let params = json!({"to": CONFIGURABLE, "data": format!("0x5bd93359{:064x}", U256::from_be_slice(account.as_slice()))});
    client
        .request(
            "eth_call",
            rpc_params![params, json!({"blockHash":block,"requireCanonical":true})],
        )
        .await
}

fn word(n: u8) -> B256 {
    B256::with_last_byte(n)
}

fn assert_unavailable(result: Result<Bytes, ClientError>) {
    assert!(
        matches!(result, Err(ClientError::Call(ref error)) if error.code() == -39004 && error.message().contains("TEMPO_PROJECTION_DATA_UNAVAILABLE")),
        "{result:?}"
    );
}

fn manifest(end: u8, reorg: bool) -> Value {
    let anchor = header(1, false);
    json!({
        "chain_id":42431, "block_number":1, "block_hash":anchor.header.hash,
        "state_root":anchor.header.state_root, "stream_version":"t14", "projection_version":1,
        "namespace":NAMESPACE, "commitments":{}, "archive":{
            "end_block":end, "end_hash":hash(end, reorg), "changes":{
                (keccak256(OWNER).to_string()):[[2,word(0xa5)],[3,word(0xa6)],[4,word(0xa7)]],
                (keccak256(OTHER).to_string()):[[2,word(0xb5)],[4,word(0xb7)]]
            }
        }
    })
}

fn publish(path: &Path, contents: &Value) -> Result<()> {
    let next = path.with_extension("next");
    std::fs::write(&next, serde_json::to_vec(contents)?)?;
    std::fs::rename(next, path)?;
    Ok(())
}

#[tokio::test]
async fn ordinary_archive_import_preserves_pinned_commitments_and_rejects_missing_rows(
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let config = tmp.path().join("coverage.json");
    publish(&config, &manifest(4, false))?;
    for (name, missing_rows) in [("complete", false), ("old-writer", true)] {
        let db = tmp.path().join(name);
        import(&db, "rocksdb", missing_rows, false).await?;
        let (mut child, client) = standalone(&db, "rocksdb", Some(&config)).await?;
        let block = |n| hash(n, false);
        assert_eq!(commitment(&client, block(0), OWNER).await?, Bytes::new());
        assert_eq!(
            commitment(&client, block(1), OWNER).await?.as_ref(),
            B256::ZERO.as_slice()
        );
        assert_eq!(
            commitment(&client, block(4), OWNER).await?.as_ref(),
            word(0xa7).as_slice()
        );
        assert_eq!(
            commitment(&client, block(4), OTHER).await?.as_ref(),
            word(0xb7).as_slice()
        );
        // Go backwards after reading the tip. Missing intermediate values can be zero or stale nonzero.
        let second = commitment(&client, block(2), OTHER).await;
        let third = commitment(&client, block(3), OWNER).await;
        if missing_rows {
            assert_unavailable(second);
            assert_unavailable(third);
        } else {
            assert_eq!(second?.as_ref(), word(0xb5).as_slice());
            assert_eq!(third?.as_ref(), word(0xa6).as_slice());
        }
        assert_eq!(
            commitment(&client, block(2), OWNER).await?.as_ref(),
            word(0xa5).as_slice()
        );
        assert_eq!(
            commitment(&client, block(3), Address::ZERO).await?.as_ref(),
            B256::ZERO.as_slice()
        );
        assert_unavailable(commitment(&client, block(5), OWNER).await);
        child.kill().await?;
        if !missing_rows {
            let (mut child, client) = standalone(&db, "rocksdb", None).await?;
            assert_unavailable(commitment(&client, block(4), OWNER).await);
            child.kill().await?;
            let (mut child, client) = standalone(&db, "rocksdb", Some(&config)).await?;
            assert_eq!(
                commitment(&client, block(2), OWNER).await?.as_ref(),
                word(0xa5).as_slice()
            );
            child.kill().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn atomic_coverage_updates_follow_the_canonical_branch_and_reject_bad_history() -> Result<()>
{
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("replacement-branch");
    let config = tmp.path().join("coverage.json");
    import(&db, "mdbx", false, true).await?;
    publish(&config, &manifest(4, false))?;
    let (mut child, client) = standalone(&db, "mdbx", Some(&config)).await?;
    let block = |n| hash(n, true);
    // Both branches have identical commitments. The height and slot alone cannot identify the fork.
    assert_unavailable(commitment(&client, block(4), OWNER).await);
    publish(&config, &manifest(4, true))?;
    assert_eq!(
        commitment(&client, block(4), OWNER).await?.as_ref(),
        word(0xa7).as_slice()
    );
    assert_unavailable(commitment(&client, block(5), OWNER).await);
    publish(&config, &manifest(5, true))?;
    assert_eq!(
        commitment(&client, block(5), OWNER).await?.as_ref(),
        word(0xa7).as_slice()
    );

    let mut malformed = manifest(5, true);
    let history = &mut malformed["archive"]["changes"][keccak256(OWNER).to_string()];
    history.as_array_mut().unwrap().swap(0, 1);
    publish(&config, &malformed)?;
    assert_unavailable(commitment(&client, block(5), OWNER).await);
    publish(&config, &manifest(5, true))?;
    assert_eq!(
        commitment(&client, block(3), OWNER).await?.as_ref(),
        word(0xa6).as_slice()
    );
    // Use the pre-fork exclusion proof for the same archive after replacing the post-fork snapshot.
    let genesis = header(0, true);
    let mut proof = manifest(5, true);
    proof.as_object_mut().unwrap().remove("commitments");
    proof["block_number"] = json!(0);
    proof["block_hash"] = json!(genesis.header.hash);
    proof["state_root"] = json!(genesis.header.state_root);
    proof["proof"] = json!([]);
    publish(&config, &proof)?;
    assert_eq!(
        commitment(&client, block(2), OWNER).await?.as_ref(),
        word(0xa5).as_slice()
    );
    proof["proof"] = json!(["0xc0"]);
    publish(&config, &proof)?;
    assert_unavailable(commitment(&client, block(2), OWNER).await);
    child.kill().await?;
    Ok(())
}
