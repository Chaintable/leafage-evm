//! AWS MSK IAM authentication for the Kafka updater.
//!
//! The consumer authenticates with SASL/OAUTHBEARER over TLS. The token is
//! a SigV4-presigned `kafka-cluster:Connect` URL, built like the official
//! `aws-msk-iam-sasl-signer` libraries build it and signed with credentials
//! from the AWS default chain (the pod's IRSA role in production).
//!
//! rust-rdkafka serves librdkafka's token refresh request only while the
//! consumer is polled. The updater calls `fetch_watermarks` before the
//! first poll and stops polling during a long S3 catch-up, so the token is
//! also set directly: once when the consumer is created, then every
//! [`TOKEN_REFRESH_INTERVAL`]. The connections then never wait for a poll.

use anyhow::{anyhow, bail, Context, Result};
use aws_config::Region;
use aws_credential_types::{
    provider::{ProvideCredentials, SharedCredentialsProvider},
    Credentials,
};
use aws_sigv4::{
    http_request::{
        sign, SignableBody, SignableRequest, SignatureLocation, SigningParams, SigningSettings,
    },
    sign::v4,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rdkafka::{
    bindings::{rd_kafka_oauthbearer_set_token, rd_kafka_resp_err_t},
    client::{Client, ClientContext, OAuthToken},
    consumer::{Consumer, ConsumerContext, StreamConsumer},
};
use std::{
    ffi::{c_char, CStr, CString},
    sync::{Arc, RwLock, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing::{debug, error};

/// The service name MSK expects in the signature.
const SIGNING_NAME: &str = "kafka-cluster";
/// Token lifetime, as in the official signers.
const TOKEN_LIFETIME: Duration = Duration::from_secs(900);
/// Cached credentials that expire within this margin are fetched again
/// before the next token is signed. The margin is longer than a token's
/// lifetime, so tokens never outlive their credentials.
const CREDENTIALS_REFRESH_MARGIN: Duration = Duration::from_secs(20 * 60);
/// How often a new token is set on the client. A third of the token
/// lifetime, so two more attempts fit before the token expires.
const TOKEN_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
/// Wait before retrying a failed refresh.
const TOKEN_RETRY_INTERVAL: Duration = Duration::from_secs(30);
/// MSK takes the identity from the signature. librdkafka only needs a name.
const PRINCIPAL: &str = "leafage-evm";
/// Appended unsigned after signing, as the official signers do. Already
/// URL-encoded: the version is digits and dots.
const USER_AGENT_QUERY: &str = concat!("leafage-evm%2F", env!("CARGO_PKG_VERSION"));

/// Signs MSK IAM tokens for one region with cached AWS credentials.
pub(crate) struct MskIamAuth {
    region: String,
    provider: SharedCredentialsProvider,
    credentials: RwLock<Credentials>,
}

impl MskIamAuth {
    /// Resolves the region and loads the first credentials, so a missing
    /// region or role fails the start instead of the first connection.
    ///
    /// The region is `region` when set, else the AWS default chain's (such as
    /// `AWS_REGION`), else the one in the MSK broker hostnames.
    pub(crate) async fn new(region: &str, brokers: &str) -> Result<Self> {
        let mut loader = aws_config::from_env();
        let region = region.trim();
        if !region.is_empty() {
            loader = loader.region(Region::new(region.to_owned()));
        }
        let config = loader.load().await;
        let region = config
            .region()
            .map(|region| region.to_string())
            .filter(|region| !region.is_empty())
            .or_else(|| infer_msk_region(brokers))
            .ok_or_else(|| {
                anyhow!("MSK IAM needs an AWS region: set kafka_aws_region or AWS_REGION")
            })?;
        let provider = config.credentials_provider().ok_or_else(|| {
            anyhow!("MSK IAM needs AWS credentials, but no provider is configured")
        })?;
        let credentials = provider
            .provide_credentials()
            .await
            .context("failed to load AWS credentials for MSK IAM")?;
        Ok(Self {
            region,
            provider,
            credentials: RwLock::new(credentials),
        })
    }

    pub(crate) fn region(&self) -> &str {
        &self.region
    }

    /// Signs a token with the cached credentials. Synchronous, because
    /// librdkafka asks for one from inside the consumer's poll.
    pub(crate) fn token(&self) -> Result<OAuthToken> {
        let credentials = self.credentials.read().unwrap().clone();
        sign_token(&self.region, &credentials, SystemTime::now())
    }

    /// Fetches new credentials if the cached ones expire within
    /// [`CREDENTIALS_REFRESH_MARGIN`].
    async fn refresh_credentials(&self) -> Result<()> {
        let expiring = {
            let credentials = self.credentials.read().unwrap();
            credentials
                .expiry()
                .is_some_and(|expiry| expiry <= SystemTime::now() + CREDENTIALS_REFRESH_MARGIN)
        };
        if expiring {
            let credentials = self
                .provider
                .provide_credentials()
                .await
                .context("failed to refresh AWS credentials for MSK IAM")?;
            *self.credentials.write().unwrap() = credentials;
        }
        Ok(())
    }

    /// Signs a new token and sets it on `client`.
    pub(crate) fn set_token<C: ClientContext>(&self, client: &Client<C>) -> Result<()> {
        set_token(client, &self.token()?)
    }
}

/// Sets a new token on the consumer every [`TOKEN_REFRESH_INTERVAL`] until
/// the consumer is dropped. Fetches new credentials first when they expire
/// soon.
pub(crate) fn spawn_token_refresher<C>(auth: Arc<MskIamAuth>, consumer: Weak<StreamConsumer<C>>)
where
    C: ConsumerContext + 'static,
{
    tokio::spawn(async move {
        let mut wait = TOKEN_REFRESH_INTERVAL;
        loop {
            tokio::time::sleep(wait).await;
            let refreshed = match auth.refresh_credentials().await {
                Ok(()) => {
                    let Some(consumer) = consumer.upgrade() else {
                        break;
                    };
                    auth.set_token(consumer.client())
                }
                Err(e) => Err(e),
            };
            wait = match refreshed {
                Ok(()) => {
                    debug!(target: "updater", "set a new MSK IAM token");
                    TOKEN_REFRESH_INTERVAL
                }
                Err(e) => {
                    error!(target: "updater", "failed to refresh the MSK IAM token, retrying in {}s: {e:#}", TOKEN_RETRY_INTERVAL.as_secs());
                    TOKEN_RETRY_INTERVAL
                }
            };
        }
    });
}

/// Builds an MSK IAM token: the unpadded base64url of a GET URL for
/// `https://kafka.<region>.amazonaws.com/?Action=kafka-cluster:Connect`,
/// presigned with SigV4 for [`TOKEN_LIFETIME`], with a `User-Agent` query
/// parameter appended after signing.
fn sign_token(region: &str, credentials: &Credentials, now: SystemTime) -> Result<OAuthToken> {
    // X-Amz-Date has whole seconds, and the token's lifetime counts from it.
    let signed_at = UNIX_EPOCH + Duration::from_secs(now.duration_since(UNIX_EPOCH)?.as_secs());
    let mut expiry = signed_at + TOKEN_LIFETIME;
    if let Some(credentials_expiry) = credentials.expiry() {
        expiry = expiry.min(credentials_expiry);
    }
    if expiry <= now {
        bail!("the AWS credentials for MSK IAM have expired");
    }
    let url = presign_connect_url(region, credentials, signed_at)?;
    Ok(OAuthToken {
        token: URL_SAFE_NO_PAD.encode(format!("{url}&User-Agent={USER_AGENT_QUERY}")),
        principal_name: PRINCIPAL.to_owned(),
        lifetime_ms: expiry.duration_since(UNIX_EPOCH)?.as_millis().try_into()?,
    })
}

/// Presigns the `kafka-cluster:Connect` request for `region` at `time`.
fn presign_connect_url(
    region: &str,
    credentials: &Credentials,
    time: SystemTime,
) -> Result<String> {
    let url = format!("https://kafka.{region}.amazonaws.com/?Action=kafka-cluster%3AConnect");
    let mut settings = SigningSettings::default();
    settings.signature_location = SignatureLocation::QueryParams;
    settings.expires_in = Some(TOKEN_LIFETIME);
    let identity = credentials.clone().into();
    let params: SigningParams<'_> = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name(SIGNING_NAME)
        .time(time)
        .settings(settings)
        .build()?
        .into();
    let signable = SignableRequest::new("GET", &url, std::iter::empty(), SignableBody::Bytes(&[]))?;
    let (instructions, _signature) = sign(signable, &params)?.into_parts();
    let mut request = http::Request::get(&url).body(())?;
    instructions.apply_to_request_http1x(&mut request);
    Ok(request.uri().to_string())
}

/// Sets `token` on `client`. librdkafka takes it at any time and from any
/// thread, which the refresh event served by a poll cannot offer here.
pub(crate) fn set_token<C: ClientContext>(client: &Client<C>, token: &OAuthToken) -> Result<()> {
    let value = CString::new(token.token.as_str())?;
    let principal = CString::new(token.principal_name.as_str())?;
    let mut errstr = [0 as c_char; 512];
    // SAFETY: `client` keeps the native handle alive for the call. librdkafka
    // copies both strings, takes no extensions, and writes a NUL-terminated
    // message of at most `errstr.len()` bytes.
    let code = unsafe {
        rd_kafka_oauthbearer_set_token(
            client.native_ptr(),
            value.as_ptr(),
            token.lifetime_ms,
            principal.as_ptr(),
            std::ptr::null_mut(),
            0,
            errstr.as_mut_ptr(),
            errstr.len(),
        )
    };
    if code != rd_kafka_resp_err_t::RD_KAFKA_RESP_ERR_NO_ERROR {
        // SAFETY: librdkafka wrote a NUL-terminated message on failure.
        let reason = unsafe { CStr::from_ptr(errstr.as_ptr()) }.to_string_lossy();
        bail!("librdkafka refused the MSK IAM token ({code:?}): {reason}");
    }
    Ok(())
}

/// The region in MSK broker hostnames such as
/// `b-1.<cluster>.<id>.c4.kafka.<region>.amazonaws.com:9098`, if every
/// broker that has one names the same region.
fn infer_msk_region(brokers: &str) -> Option<String> {
    let mut regions = brokers.split(',').filter_map(msk_broker_region);
    let region = regions.next()?;
    regions.all(|other| other == region).then_some(region)
}

fn msk_broker_region(broker: &str) -> Option<String> {
    let broker = broker.trim();
    let host = broker.rsplit_once(':').map_or(broker, |(host, _port)| host);
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    labels.iter().enumerate().find_map(|(i, label)| {
        if *label != "kafka" && *label != "kafka-serverless" {
            return None;
        }
        let region = labels.get(i + 1).filter(|region| !region.is_empty())?;
        matches!(
            labels.get(i + 2..)?,
            ["amazonaws", "com"] | ["amazonaws", "com", "cn"]
        )
        .then(|| region.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(expiry: Option<SystemTime>) -> Credentials {
        Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            Some("IQoJb3JpZ2luX2VjEXAMPLE/session+token=".into()),
            expiry,
            "test",
        )
    }

    /// 2026-12-13T08:00:00Z
    fn signing_time() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_797_148_800)
    }

    /// The URL aws-sdk-go-v2's `v4.Signer.PresignHTTP` signs for the same
    /// credentials and time, from the request the official
    /// aws-msk-iam-sasl-signer-go builds.
    const GO_SIGNED_URL: &str = "https://kafka.ap-northeast-1.amazonaws.com/?Action=kafka-cluster%3AConnect&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIDEXAMPLE%2F20261213%2Fap-northeast-1%2Fkafka-cluster%2Faws4_request&X-Amz-Date=20261213T080000Z&X-Amz-Expires=900&X-Amz-Security-Token=IQoJb3JpZ2luX2VjEXAMPLE%2Fsession%2Btoken%3D&X-Amz-SignedHeaders=host&X-Amz-Signature=80173ed01229ac69c0c3f550425e6ae26a19e4bd9a548477c2e415bdae3e7eac";

    fn query_params(url: &str) -> Vec<String> {
        let (_, query) = url.split_once('?').unwrap();
        let mut params: Vec<String> = query.split('&').map(str::to_owned).collect();
        params.sort();
        params
    }

    #[test]
    fn token_matches_the_official_signer() {
        let token = sign_token("ap-northeast-1", &credentials(None), signing_time()).unwrap();
        let url = String::from_utf8(URL_SAFE_NO_PAD.decode(&token.token).unwrap()).unwrap();
        let (signed, user_agent) = url.rsplit_once("&User-Agent=").unwrap();
        assert_eq!(
            signed.split_once('?').unwrap().0,
            GO_SIGNED_URL.split_once('?').unwrap().0
        );
        assert_eq!(query_params(signed), query_params(GO_SIGNED_URL));
        assert_eq!(
            user_agent,
            format!("leafage-evm%2F{}", env!("CARGO_PKG_VERSION"))
        );
        assert!(!token.token.contains(['+', '/', '=']));
        assert_eq!(token.principal_name, PRINCIPAL);
        let signed_at_ms = 1_797_148_800_000;
        assert_eq!(token.lifetime_ms, signed_at_ms + 900_000);
    }

    #[test]
    fn token_lifetime_counts_from_the_whole_second_and_ends_with_the_credentials() {
        let now = signing_time() + Duration::from_millis(700);
        let token = sign_token("ap-northeast-1", &credentials(None), now).unwrap();
        assert_eq!(token.lifetime_ms, 1_797_148_800_000 + 900_000);

        let expiry = signing_time() + Duration::from_secs(60);
        let token = sign_token("ap-northeast-1", &credentials(Some(expiry)), now).unwrap();
        assert_eq!(token.lifetime_ms, 1_797_148_860_000);

        let expired = credentials(Some(signing_time()));
        assert!(sign_token("ap-northeast-1", &expired, now).is_err());
    }

    #[test]
    fn region_comes_from_msk_broker_hostnames() {
        let brokers = "b-1.demo.abc123.c4.kafka.ap-northeast-1.amazonaws.com:9098,\
            b-2.demo.abc123.c4.kafka.ap-northeast-1.amazonaws.com:9098";
        assert_eq!(infer_msk_region(brokers).as_deref(), Some("ap-northeast-1"));
        // A cluster named `kafka` does not hide the region label.
        assert_eq!(
            infer_msk_region("b-1.kafka.abc123.c2.kafka.us-east-1.amazonaws.com:9098").as_deref(),
            Some("us-east-1")
        );
        assert_eq!(
            infer_msk_region("boot-x.c1.kafka-serverless.eu-west-1.amazonaws.com:9098").as_deref(),
            Some("eu-west-1")
        );
        assert_eq!(
            infer_msk_region("B-1.Demo.X.C1.Kafka.CN-North-1.AmazonAWS.com.cn.:9098").as_deref(),
            Some("cn-north-1")
        );
        // Brokers without a region are skipped; disagreeing ones give none.
        assert_eq!(
            infer_msk_region("kafka1:9092,b-1.x.y.c1.kafka.us-west-2.amazonaws.com:9098")
                .as_deref(),
            Some("us-west-2")
        );
        assert_eq!(
            infer_msk_region(
                "b-1.x.y.c1.kafka.us-west-2.amazonaws.com:9098,\
                 b-1.x.y.c1.kafka.us-east-1.amazonaws.com:9098"
            ),
            None
        );
        assert_eq!(infer_msk_region("kafka1:9092,kafka2:9092"), None);
        assert_eq!(infer_msk_region("b-1.x.kafka.example.com:9098"), None);
    }
}
