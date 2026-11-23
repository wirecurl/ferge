//! S3 against the test MinIO over HTTPS. Reported, not judged: PLAN.md sets
//! no budget for it.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use async_trait::async_trait;
use ferge_core::interaction::{
    Account, CertificatePrompt, HostKeyDecision, HostKeyPrompt, Interaction, KeyboardPrompt,
};
use ferge_core::remote::s3::{S3Options, S3Remote};
use ferge_core::tls::{Fingerprint, KnownCertificates, SystemTrust, TlsOptions};
use ferge_core::{Remote, RemotePath, S3Target};
use secrecy::SecretString;

/// The secret key of the test server's access key `ferge`.
const SECRET: &str = "ferge-secret";

/// The region the test server's HTTPS endpoint is in.
const REGION: &str = "eu-central-1";

/// The HTTPS port `testserver/up.sh` uses unless told otherwise.
pub(crate) fn port() -> u16 {
    std::env::var("FERGE_TEST_S3_PORT")
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(2900)
}

/// Accepts the test server's certificate, and nothing else.
#[derive(Debug)]
struct TestCertificate(String);

#[async_trait]
impl Interaction for TestCertificate {
    async fn confirm_host_key(&self, _prompt: HostKeyPrompt) -> HostKeyDecision {
        HostKeyDecision::Reject
    }
    async fn key_passphrase(&self, _key_file: &Path, _retry: bool) -> Option<SecretString> {
        None
    }
    async fn password(&self, _account: &Account, _retry: bool) -> Option<SecretString> {
        None
    }
    async fn keyboard_interactive(
        &self,
        _account: &Account,
        _name: &str,
        _instructions: &str,
        _prompts: &[KeyboardPrompt],
    ) -> Option<Vec<SecretString>> {
        None
    }
    async fn confirm_certificate(&self, prompt: CertificatePrompt) -> HostKeyDecision {
        if prompt.fingerprint == self.0 {
            HostKeyDecision::AcceptOnce
        } else {
            HostKeyDecision::Reject
        }
    }
}

/// The fingerprint of the certificate `up.sh` saved.
fn test_certificate(state: &Path) -> anyhow::Result<String> {
    let file = state.join("s3-cert.pem");
    let pem = std::fs::read_to_string(&file)
        .with_context(|| format!("{} (run ./testserver/up.sh)", file.display()))?;
    let base64: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = <base64ct::Base64 as base64ct::Encoding>::decode_vec(&base64)
        .map_err(|error| anyhow::anyhow!("{}: {error}", file.display()))?;
    Ok(Fingerprint::of(&der).to_string())
}

/// Connects with the access key `ferge`, starting in `bucket`; `None` if
/// the server does not answer.
pub(crate) async fn connect(state: &Path, bucket: &str) -> anyhow::Result<Option<Arc<dyn Remote>>> {
    if tokio::net::TcpStream::connect(("127.0.0.1", port()))
        .await
        .is_err()
    {
        return Ok(None);
    }
    let mut target = S3Target::new("127.0.0.1")?;
    target.port = Some(port());
    target.access_key = Some("ferge".into());
    target.path = Some(RemotePath::parse(&format!("/{bucket}"))?);
    let mut options = S3Options::new(&target);
    options.secret_key = Some(SecretString::from(SECRET));
    options.tls_options = TlsOptions {
        system: SystemTrust::Platform,
        known: Some(KnownCertificates::none()),
    };
    let interaction = Arc::new(TestCertificate(test_certificate(state)?));
    let remote = S3Remote::connect(options, interaction)
        .await
        .with_context(|| format!("connecting to the S3 test server on port {}", port()))?;
    Ok(Some(Arc::new(remote)))
}

/// Downloads `path` (`/bucket/key`) with `curl --aws-sigv4`; `None` if it is
/// not installed or fails.
pub(crate) async fn curl_get(path: &RemotePath, size: u64, scratch: &Path) -> Option<Duration> {
    let target = scratch.join("curl.bin");
    let started = Instant::now();
    let status = tokio::process::Command::new("curl")
        .args(["--silent", "--fail", "--insecure"])
        .arg("--aws-sigv4")
        .arg(format!("aws:amz:{REGION}:s3"))
        .arg("--user")
        .arg(format!("ferge:{SECRET}"))
        .arg("--output")
        .arg(&target)
        .arg(format!("https://127.0.0.1:{}{path}", port()))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .ok()?;
    let elapsed = started.elapsed();
    let length = std::fs::metadata(&target).ok()?.len();
    let _ = std::fs::remove_file(&target);
    (status.success() && length == size).then_some(elapsed)
}
