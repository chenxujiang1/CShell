//! SSH provider boundary and the initial russh capability declaration.

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
pub mod connection_progress;

mod file_checksum;
mod managed_keys;
mod managed_peer;
mod ordered_auth;
mod working_directory;
pub use ordered_auth::{LoginResponder, OrderedAuthStep, OrderedAuthentication, PasswordResponder};
pub use working_directory::RemoteDirectory;

mod forwarding;
mod legacy_pem;
mod ppk;
mod rsa_signer;
pub use legacy_pem::LegacyPemError;
pub use managed_keys::PrivateKeyImportError;
pub use rsa_signer::RsaKeyError;
mod provider;
pub use cshell_domain::SshAlgorithmPolicy as AlgorithmPolicy;
pub use ppk::{MAX_PPK_BYTES, PpkError, PpkInspection, PpkKdfInfo, inspect_ppk};
pub use provider::{SshConnection, registered_ssh_providers, select_ssh_provider};
mod host_authorities;
mod known_hosts;
pub use host_authorities::{
    CertificateFacts, HostAuthorityRule, inspect_openssh_certificate, normalize_host_authority,
};
mod transport;
pub use transport::{ProxyProtocol, SshStream, SshTransport, open_proxy_stream, open_tcp_stream};

pub use forwarding::{ForwardHandle, ForwardLimits, RemoteForwardTarget};
pub use known_hosts::import_confirmed_host_key;
pub use known_hosts::{HostKeyCheck, KnownHostsError, KnownHostsVerifier};
pub use known_hosts::{HostKeyUpdate, preview_host_key_update, update_confirmed_host_key};

const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const SSH_AUTH_ROUND_TIMEOUT: Duration = Duration::from_secs(30);
const SSH_AGENT_SIGN_TIMEOUT: Duration = Duration::from_secs(120);
pub const MAX_KEYBOARD_INTERACTIVE_ROUNDS: usize = 16;
pub const MAX_KEYBOARD_INTERACTIVE_PROMPTS: usize = 32;
pub const MAX_KEYBOARD_INTERACTIVE_METADATA_BYTES: usize = 16 * 1024;
pub const MAX_AGENT_IDENTITIES: usize = 256;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum AgentBackend {
    #[default]
    Auto,
    OpenSsh,
    Pageant,
}

type ForwardRouteKey = (String, u32);
type ForwardRouteSender = tokio::sync::mpsc::Sender<russh::Channel<russh::client::Msg>>;
type ForwardRoutes =
    Arc<std::sync::RwLock<std::collections::HashMap<ForwardRouteKey, ForwardRouteSender>>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum HostKeyDecision {
    Trusted,
    TrustOnce,
    TrustAndPersist,
    Reject,
    ChangedAndBlocked,
    RevokedAndBlocked,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SshCapabilities {
    pub password: bool,
    pub public_key: bool,
    pub keyboard_interactive: bool,
    pub agent: bool,
    pub certificates: bool,
    pub jump_host: bool,
    pub local_forward: bool,
    pub remote_forward: bool,
    pub dynamic_forward: bool,
    pub sftp: bool,
    pub x11_forwarding: bool,
}

pub trait SshProvider: std::fmt::Debug + Send + Sync {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> SshCapabilities;
    fn algorithm_policy(&self) -> AlgorithmPolicy;
    fn descriptor(&self) -> cshell_application::SshProviderDescriptor;
    fn connect<'a>(
        &'a self,
        stream: SshTransport,
        username: String,
        authentication: SshAuthentication,
        verifier: KnownHostsVerifier,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<SshConnection, SshError>> + Send + 'a>> {
        self.connect_configured(
            stream,
            username,
            authentication,
            verifier,
            Default::default(),
        )
    }
    fn connect_configured<'a>(
        &'a self,
        stream: SshTransport,
        username: String,
        authentication: SshAuthentication,
        verifier: KnownHostsVerifier,
        options: cshell_domain::SshConnectionOptions,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<SshConnection, SshError>> + Send + 'a>>;
    fn scan<'a>(
        &'a self,
        stream: SshTransport,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ScannedHostKey, String>> + Send + 'a>>;
}

#[derive(Debug, Default)]
pub struct RusshProvider {
    algorithm_policy: AlgorithmPolicy,
}

impl RusshProvider {
    #[must_use]
    pub const fn new(algorithm_policy: AlgorithmPolicy) -> Self {
        Self { algorithm_policy }
    }

    #[must_use]
    pub fn client_config(&self) -> russh::client::Config {
        // Interactive terminal traffic consists of many small latency-sensitive
        // packets. Avoid the Nagle/delayed-ACK interaction that otherwise adds
        // roughly one Linux delayed-ACK interval to echo responses.
        russh::client::Config {
            nodelay: true,
            ..Default::default()
        }
    }
}

impl SshProvider for RusshProvider {
    fn name(&self) -> &'static str {
        "russh"
    }

    fn capabilities(&self) -> SshCapabilities {
        SshCapabilities {
            password: true,
            public_key: true,
            keyboard_interactive: true,
            agent: cfg!(any(unix, windows)),
            certificates: true,
            jump_host: true,
            local_forward: true,
            remote_forward: true,
            dynamic_forward: true,
            sftp: true,
            x11_forwarding: false,
        }
    }

    fn algorithm_policy(&self) -> AlgorithmPolicy {
        self.algorithm_policy
    }
    fn descriptor(&self) -> cshell_application::SshProviderDescriptor {
        provider::russh_descriptor()
    }
    fn connect_configured<'a>(
        &'a self,
        stream: SshTransport,
        username: String,
        authentication: SshAuthentication,
        verifier: KnownHostsVerifier,
        options: cshell_domain::SshConnectionOptions,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<SshConnection, SshError>> + Send + 'a>> {
        Box::pin(async move {
            let mut requirements = provider::authentication_requirements(&authentication);
            requirements.algorithm_policy = self.algorithm_policy;
            select_ssh_provider(&requirements)?;
            let identity = match &authentication {
                SshAuthentication::Ordered(ordered) => Some(ordered.identity.clone()),
                _ => None,
            };
            let fallback_username = username.clone();
            let client = RusshClient::connect_known_hosts_stream_configured(
                stream,
                username,
                authentication,
                verifier,
                options,
            )
            .await?;
            let username = identity
                .map(|id| {
                    id.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                })
                .unwrap_or(fallback_username);
            Ok(SshConnection::from_russh(client).with_authenticated_username(username))
        })
    }
    fn scan<'a>(
        &'a self,
        stream: SshTransport,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<ScannedHostKey, String>> + Send + 'a>> {
        Box::pin(async move {
            select_ssh_provider(&cshell_domain::SshProviderRequirements {
                algorithm_policy: self.algorithm_policy,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
            scan_host_key_stream(stream).await
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedHostKey {
    sha256_fingerprint: String,
}

#[derive(Clone)]
pub struct SshPrivateKey {
    key: Arc<russh::keys::PrivateKey>,
    rsa: Option<Arc<rsa_signer::RsaSigningKey>>,
}

#[derive(Clone)]
pub struct SshCertificate {
    certificate: russh::keys::ssh_key::Certificate,
}

impl std::fmt::Debug for SshCertificate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SshCertificate")
            .field("algorithm", &self.certificate.algorithm())
            .field("key_id", &self.certificate.key_id())
            .field("valid_principals", &self.certificate.valid_principals())
            .field("valid_after", &self.certificate.valid_after())
            .field("valid_before", &self.certificate.valid_before())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for SshPrivateKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SshPrivateKey")
            .field("algorithm", &self.key.algorithm())
            .field("sha256_fingerprint", &self.sha256_fingerprint())
            .finish_non_exhaustive()
    }
}

impl SshPrivateKey {
    pub fn decode_openssh(encoded: &str, passphrase: Option<&str>) -> Result<Self, SshError> {
        Self::decode_private_key(encoded, passphrase)
    }

    pub fn decode_private_key(encoded: &str, passphrase: Option<&str>) -> Result<Self, SshError> {
        let encoded = managed_keys::normalize(encoded);
        let encoded = encoded.as_str();
        if encoded
            .trim_start_matches('\u{feff}')
            .trim_start()
            .starts_with("PuTTY-User-Key-File-")
        {
            let key = ppk::decode(encoded, passphrase).map_err(SshError::Ppk)?;
            return Ok(Self {
                key: Arc::new(key.key),
                rsa: key.rsa,
            });
        }
        let key = if encoded.starts_with("-----BEGIN RSA PRIVATE KEY-----") {
            legacy_pem::decode(encoded, passphrase)?
        } else {
            managed_keys::decode_pem_private_key(encoded, passphrase)?
        };
        let rsa = if key.algorithm().is_rsa() {
            Some(rsa_signer::RsaSigningKey::from_key(&key)?)
        } else {
            None
        };
        Ok(Self {
            key: Arc::new(key),
            rsa,
        })
    }

    #[must_use]
    pub fn sha256_fingerprint(&self) -> String {
        self.key
            .public_key()
            .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
            .to_string()
    }
}

impl SshCertificate {
    pub fn decode_openssh(encoded: &str) -> Result<Self, SshError> {
        let certificate = russh::keys::ssh_key::Certificate::from_openssh(encoded)
            .map_err(SshError::Certificate)?;
        if certificate.cert_type() != russh::keys::ssh_key::certificate::CertType::User {
            return Err(SshError::HostCertificateForUserAuthentication);
        }
        Ok(Self { certificate })
    }

    #[must_use]
    pub fn key_id(&self) -> &str {
        self.certificate.key_id()
    }

    #[must_use]
    pub fn valid_principals(&self) -> &[String] {
        self.certificate.valid_principals()
    }

    fn validate_private_key(&self, private_key: &SshPrivateKey) -> Result<(), SshError> {
        if private_key.key.public_key().key_data() == self.certificate.public_key() {
            Ok(())
        } else {
            Err(SshError::CertificateKeyMismatch)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyboardInteractivePrompt {
    pub text: String,
    pub echo: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyboardInteractiveChallenge {
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<KeyboardInteractivePrompt>,
}

impl PinnedHostKey {
    #[must_use]
    pub fn sha256(fingerprint: impl Into<String>) -> Self {
        Self {
            sha256_fingerprint: fingerprint.into(),
        }
    }
}

#[derive(Clone, Debug)]
enum HostKeyPolicy {
    Pinned(PinnedHostKey),
    KnownHosts(KnownHostsVerifier),
}

impl From<PinnedHostKey> for HostKeyPolicy {
    fn from(value: PinnedHostKey) -> Self {
        Self::Pinned(value)
    }
}

impl From<KnownHostsVerifier> for HostKeyPolicy {
    fn from(value: KnownHostsVerifier) -> Self {
        Self::KnownHosts(value)
    }
}

#[derive(Debug)]
struct VerifiedIdentity {
    fingerprint: String,
    key: russh::keys::PublicKeyOrCertificate,
}
#[derive(Debug)]
struct VerifiedReceipt {
    fingerprint: String,
    current: Arc<std::sync::Mutex<Option<VerifiedIdentity>>>,
}
impl VerifiedReceipt {
    fn revalidate(&self, verifier: &KnownHostsVerifier) -> bool {
        self.current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|identity| {
                identity.fingerprint == self.fingerprint
                    && verifier.check(&identity.key) == HostKeyCheck::Trusted
            })
    }
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod reuse_identity_tests {
    use super::*;
    #[test]
    fn revalidation_checks_current_host_certificate_expiry_revocation_and_identity() {
        use russh::keys::{
            PublicKeyOrCertificate,
            ssh_key::{
                Algorithm, PrivateKey,
                certificate::{Builder, CertType},
            },
        };
        let ca = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let host = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let entries = format!(
            "@cert-authority *.example.test {}\n",
            ca.public_key().to_openssh().unwrap()
        );
        let verifier = KnownHostsVerifier::parse(&entries, "host.example.test", 22).unwrap();
        for valid in [true, false] {
            let mut builder = Builder::new_with_random_nonce(
                &mut rand::rng(),
                host.public_key(),
                now - 100,
                if valid { now + 300 } else { now - 10 },
            )
            .unwrap();
            builder.cert_type(CertType::Host).unwrap();
            builder.valid_principal("host.example.test").unwrap();
            let key = PublicKeyOrCertificate::Certificate(builder.sign(&ca).unwrap());
            let fingerprint = key
                .public_key()
                .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                .to_string();
            let receipt = VerifiedReceipt {
                fingerprint: fingerprint.clone(),
                current: Arc::new(std::sync::Mutex::new(Some(VerifiedIdentity {
                    fingerprint,
                    key,
                }))),
            };
            assert_eq!(receipt.revalidate(&verifier), valid);
            let revoked = KnownHostsVerifier::parse(
                &format!(
                    "{entries}@revoked *.example.test {}\n",
                    ca.public_key().to_openssh().unwrap()
                ),
                "host.example.test",
                22,
            )
            .unwrap();
            assert!(!receipt.revalidate(&revoked));
            receipt
                .current
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .fingerprint = "changed-in-rekey".into();
            assert!(!receipt.revalidate(&verifier));
        }
    }
}
#[derive(Debug)]
struct VerifiedClient {
    progress: Option<connection_progress::Observer>,
    verified_fingerprint: Arc<std::sync::Mutex<Option<VerifiedIdentity>>>,
    host_key: HostKeyPolicy,
    forward_routes: ForwardRoutes,
}

/// A host key observed during an unauthenticated SSH handshake. This is
/// untrusted data until the user compares its fingerprint out of band.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScannedHostKey {
    pub public_key_line: String,
    pub fingerprint: String,
    pub algorithm: String,
}

#[derive(Debug)]
struct ScanClient {
    observed: Option<tokio::sync::oneshot::Sender<Result<ScannedHostKey, String>>>,
}

impl russh::client::Handler for ScanClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        if let Some(sender) = self.observed.take() {
            let result = if key.certificate().is_some() {
                Err("host certificates require a trusted CA entry and cannot be imported as a raw key".into())
            } else {
                let raw = key.public_key();
                raw.to_openssh()
                    .map(|line| ScannedHostKey {
                        public_key_line: line,
                        fingerprint: raw
                            .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                            .to_string(),
                        algorithm: raw.algorithm().to_string(),
                    })
                    .map_err(|error| error.to_string())
            };
            let _ = sender.send(result);
        }
        // Deliberately abort key exchange before any user authentication.
        Ok(false)
    }
}

/// Observe a server's offered key without trusting it or sending credentials.
pub async fn scan_host_key(host: &str, port: u16) -> Result<ScannedHostKey, String> {
    let stream = open_tcp_stream(host, port)
        .await
        .map_err(|error| error.to_string())?;
    scan_host_key_stream(stream).await
}

pub async fn scan_host_key_stream<S>(stream: S) -> Result<ScannedHostKey, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (sender, mut receiver) = tokio::sync::oneshot::channel();
    let _result = tokio::time::timeout(
        SSH_CONNECT_TIMEOUT,
        russh::client::connect_stream(
            Arc::new(verified_config()),
            stream,
            ScanClient {
                observed: Some(sender),
            },
        ),
    )
    .await
    .map_err(|_| "SSH host-key scan timed out".to_owned())?;
    match receiver.try_recv() {
        Ok(key) => key,
        Err(_) => Err("SSH host-key scan failed before receiving a key".into()),
    }
}

impl russh::client::Handler for VerifiedClient {
    type Error = SshError;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        if let Some(observer) = self.progress.take() {
            observer.stage(cshell_domain::ConnectionStage::HostKey);
        }
        let check = match &self.host_key {
            HostKeyPolicy::Pinned(pinned) => {
                if server_public_key
                    .public_key()
                    .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                    .to_string()
                    == pinned.sha256_fingerprint
                {
                    HostKeyCheck::Trusted
                } else {
                    HostKeyCheck::Changed
                }
            }
            HostKeyPolicy::KnownHosts(verifier) => verifier.check(server_public_key),
        };
        if check == HostKeyCheck::Trusted {
            *self
                .verified_fingerprint
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(VerifiedIdentity {
                fingerprint: server_public_key
                    .public_key()
                    .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                    .to_string(),
                key: match server_public_key {
                    russh::keys::PublicKeyOrCertificate::PublicKey { key, hash_alg } => {
                        russh::keys::PublicKeyOrCertificate::PublicKey {
                            key: key.clone(),
                            hash_alg: *hash_alg,
                        }
                    }
                    russh::keys::PublicKeyOrCertificate::Certificate(certificate) => {
                        russh::keys::PublicKeyOrCertificate::Certificate(certificate.clone())
                    }
                },
            });
            Ok(true)
        } else {
            Err(SshError::HostKeyRejected(check))
        }
    }

    fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::client::ChannelOpenHandle,
        _session: &mut russh::client::Session,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let sender = self.forward_routes.read().ok().and_then(|routes| {
            routes
                .get(&(connected_address.to_owned(), connected_port))
                .cloned()
        });
        async move {
            if let Some(sender) = sender
                && sender.try_send(channel).is_ok()
            {
                reply.accept().await;
            }
            Ok(())
        }
    }
}

#[derive(Error)]
pub enum SshError {
    #[error("{0}")]
    ManagedPeer(&'static str),
    #[error("{0}")]
    CredentialUnavailable(String),
    #[error("private key decoder worker unavailable")]
    KeyDecodeWorker,
    #[error("private key derivation parameters exceed the supported resource limits")]
    KeyDerivationLimit,
    #[error(transparent)]
    Ppk(ppk::PpkError),
    #[error("terminal type is invalid")]
    InvalidTerminalType,
    #[error("SSH provider requirements are unsupported: {0:?}")]
    ProviderUnsupported(Vec<cshell_application::SshProviderRefusal>),
    #[error("proxy route failed: {0}")]
    ProxyRejected(&'static str),
    #[error("SSH host key rejected: {0:?}")]
    HostKeyRejected(HostKeyCheck),
    #[error("SSH protocol operation failed")]
    Protocol(russh::Error),
    #[error("SSH authentication was rejected")]
    AuthenticationRejected,
    #[error("SSH requires another authentication method")]
    AuthenticationPartial(Vec<String>),
    #[error("SSH authentication was cancelled")]
    AuthenticationCancelled,
    #[error("SSH authentication round timed out")]
    AuthenticationTimeout,
    #[error("SSH keyboard-interactive input timed out")]
    KeyboardInteractiveTimeout,
    #[error("SSH requires an interactive desktop to enter credentials")]
    InteractiveAuthenticationRequired,
    #[error("SSH private key could not be decoded")]
    PrivateKey(russh::keys::Error),
    #[error(transparent)]
    LegacyPem(#[from] LegacyPemError),
    #[error(transparent)]
    RsaKey(#[from] RsaKeyError),
    #[error("OpenSSH certificate could not be decoded")]
    Certificate(russh::keys::ssh_key::Error),
    #[error("a host certificate cannot be used for user authentication")]
    HostCertificateForUserAuthentication,
    #[error("OpenSSH certificate does not match the selected private key")]
    CertificateKeyMismatch,
    #[error("SSH agent operation failed")]
    Agent(russh::keys::Error),
    #[error("SSH agent signing authentication failed")]
    AgentAuthentication(String),
    #[error("SSH agent returned {actual} identities; maximum is {maximum}")]
    AgentIdentityLimit { actual: usize, maximum: usize },
    #[error("selected SSH agent identity is unavailable")]
    AgentIdentityUnavailable,
    #[error("SSH agent backend {backend:?} is not supported on this platform")]
    AgentBackendUnsupported { backend: AgentBackend },
    #[error("no Windows SSH agent backend was available")]
    AgentBackendsUnavailable(String),
    #[error("server only advertised legacy RSA/SHA-1 user authentication")]
    LegacyRsaSignatureRejected,
    #[error("keyboard-interactive challenge exceeded a safety limit")]
    KeyboardInteractiveLimitExceeded,
    #[error("keyboard-interactive response count {actual} does not match prompt count {expected}")]
    KeyboardInteractiveResponseCount { expected: usize, actual: usize },
    #[error("SSH connection attempt timed out")]
    ConnectionTimeout,
    #[error("SSH known_hosts validation failed: {0}")]
    KnownHosts(KnownHostsError),
    #[error("SSH command channel closed without an exit status")]
    MissingExitStatus,
    #[error("SSH server rejected the {0} channel request")]
    ChannelRequestRejected(&'static str),
    #[error("SSH channel closed while waiting for the {0} request acknowledgement")]
    ChannelClosedDuringRequest(&'static str),
    #[error("SFTP subsystem failed")]
    Sftp(cshell_sftp::SftpError),
    #[error("SSH forwarding I/O failed ({:?})", .0.kind())]
    ForwardIo(std::io::Error),
    #[error("SSH forwarding configuration is invalid")]
    InvalidForwardConfig(String),
    #[error("SOCKS5 handshake failed")]
    Socks5(String),
    #[error("SSH forwarding task failed")]
    ForwardTask(String),
}

impl std::fmt::Debug for SshError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SshError")
            .field("category", &self.to_string())
            .finish_non_exhaustive()
    }
}

// Keep typed conversions without attaching raw backend errors as diagnostic sources.
impl From<russh::Error> for SshError {
    fn from(error: russh::Error) -> Self {
        Self::Protocol(error)
    }
}
impl From<KnownHostsError> for SshError {
    fn from(error: KnownHostsError) -> Self {
        Self::KnownHosts(error)
    }
}
impl From<cshell_sftp::SftpError> for SshError {
    fn from(error: cshell_sftp::SftpError) -> Self {
        Self::Sftp(error)
    }
}

impl SshError {
    #[must_use]
    pub fn is_network_failure(&self) -> bool {
        matches!(
            self,
            Self::ConnectionTimeout
                | Self::Protocol(russh::Error::IO(_) | russh::Error::Disconnect)
        )
    }
    #[must_use]
    pub fn is_request_denied(&self) -> bool {
        matches!(self, Self::Protocol(russh::Error::RequestDenied))
    }
    #[must_use]
    pub fn is_transport_failure(&self) -> bool {
        matches!(
            self,
            Self::ConnectionTimeout
                | Self::AuthenticationTimeout
                | Self::Protocol(russh::Error::IO(_) | russh::Error::Disconnect)
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_status: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalDataStream {
    Stdout,
    Extended(u32),
}

#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum TerminalEvent {
    Data {
        stream: TerminalDataStream,
        data: Vec<u8>,
    },
    ExitStatus(u32),
    ExitSignal {
        signal: String,
        core_dumped: bool,
        message: String,
        language: String,
    },
    FlowControl(bool),
    WindowAdjusted(u32),
    Eof,
    Closed,
    RequestSucceeded,
    RequestFailed,
}

impl std::fmt::Debug for TerminalEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Data { stream, data } => formatter
                .debug_struct("Data")
                .field("stream", stream)
                .field("byte_count", &data.len())
                .finish_non_exhaustive(),
            Self::ExitSignal { core_dumped, .. } => formatter
                .debug_struct("ExitSignal")
                .field("core_dumped", core_dumped)
                .finish_non_exhaustive(),
            Self::ExitStatus(code) => formatter.debug_tuple("ExitStatus").field(code).finish(),
            Self::FlowControl(enabled) => {
                formatter.debug_tuple("FlowControl").field(enabled).finish()
            }
            Self::WindowAdjusted(bytes) => formatter
                .debug_tuple("WindowAdjusted")
                .field(bytes)
                .finish(),
            Self::Eof => formatter.write_str("Eof"),
            Self::Closed => formatter.write_str("Closed"),
            Self::RequestSucceeded => formatter.write_str("RequestSucceeded"),
            Self::RequestFailed => formatter.write_str("RequestFailed"),
        }
    }
}

pub struct SshTerminalReader {
    channel: russh::ChannelReadHalf,
    pending: std::collections::VecDeque<TerminalEvent>,
}

impl std::fmt::Debug for SshTerminalReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SshTerminalReader")
            .finish_non_exhaustive()
    }
}

impl SshTerminalReader {
    fn new(channel: russh::ChannelReadHalf) -> Self {
        Self {
            channel,
            pending: Default::default(),
        }
    }
    pub async fn next_event(&mut self) -> Option<TerminalEvent> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        loop {
            let message = self.channel.wait().await?;
            let event = match message {
                russh::ChannelMsg::Data { data } => TerminalEvent::Data {
                    stream: TerminalDataStream::Stdout,
                    data: data.to_vec(),
                },
                russh::ChannelMsg::ExtendedData { data, ext } => TerminalEvent::Data {
                    stream: TerminalDataStream::Extended(ext),
                    data: data.to_vec(),
                },
                russh::ChannelMsg::ExitStatus { exit_status } => {
                    TerminalEvent::ExitStatus(exit_status)
                }
                russh::ChannelMsg::ExitSignal {
                    signal_name,
                    core_dumped,
                    error_message,
                    lang_tag,
                } => TerminalEvent::ExitSignal {
                    signal: format!("{signal_name:?}"),
                    core_dumped,
                    message: error_message,
                    language: lang_tag,
                },
                russh::ChannelMsg::XonXoff { client_can_do } => {
                    TerminalEvent::FlowControl(client_can_do)
                }
                russh::ChannelMsg::WindowAdjusted { new_size } => {
                    TerminalEvent::WindowAdjusted(new_size)
                }
                russh::ChannelMsg::Eof => TerminalEvent::Eof,
                russh::ChannelMsg::Close => TerminalEvent::Closed,
                russh::ChannelMsg::Success => TerminalEvent::RequestSucceeded,
                russh::ChannelMsg::Failure => TerminalEvent::RequestFailed,
                _ => continue,
            };
            return Some(event);
        }
    }
}

// A failed or cancelled PTY/shell request must close only its own channel;
// authenticated transports can be shared by other terminals and SFTP.
struct OpeningTerminalChannel(Option<russh::Channel<russh::client::Msg>>);
impl Drop for OpeningTerminalChannel {
    fn drop(&mut self) {
        if let Some(channel) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), channel.close()).await;
            });
        }
    }
}

pub struct SshTerminalWriter {
    channel: russh::ChannelWriteHalf<russh::client::Msg>,
}

impl std::fmt::Debug for SshTerminalWriter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SshTerminalWriter")
            .finish_non_exhaustive()
    }
}

impl SshTerminalWriter {
    pub async fn send_input(&self, data: impl Into<Vec<u8>>) -> Result<(), SshError> {
        self.channel.data_bytes(data.into()).await?;
        Ok(())
    }

    pub async fn resize(
        &self,
        rows: u32,
        cols: u32,
        pixel_width: u32,
        pixel_height: u32,
    ) -> Result<(), SshError> {
        self.channel
            .window_change(cols, rows, pixel_width, pixel_height)
            .await?;
        Ok(())
    }

    pub async fn close(&self) -> Result<(), SshError> {
        self.channel.eof().await?;
        self.channel.close().await?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct SshTerminal {
    reader: SshTerminalReader,
    writer: SshTerminalWriter,
}

impl SshTerminal {
    #[must_use]
    pub fn split(self) -> (SshTerminalReader, SshTerminalWriter) {
        (self.reader, self.writer)
    }

    pub async fn send_input(&self, data: impl Into<Vec<u8>>) -> Result<(), SshError> {
        self.writer.send_input(data).await
    }

    pub async fn next_event(&mut self) -> Option<TerminalEvent> {
        self.reader.next_event().await
    }

    pub async fn resize(
        &self,
        rows: u32,
        cols: u32,
        pixel_width: u32,
        pixel_height: u32,
    ) -> Result<(), SshError> {
        self.writer
            .resize(rows, cols, pixel_width, pixel_height)
            .await
    }

    pub async fn close(&self) -> Result<(), SshError> {
        self.writer.close().await
    }
}

/// The caller owns the response UI and cancellation; futures own their response
/// state. Challenge metadata and responses must not be logged by adapters.
pub type KeyboardInteractiveResponder = Box<
    dyn FnMut(
            KeyboardInteractiveChallenge,
        )
            -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<String>, SshError>> + Send>>
        + Send,
>;

pub enum SshAuthentication {
    Ordered(Box<OrderedAuthentication>),
    Password(String),
    KeyboardInteractive {
        responder: KeyboardInteractiveResponder,
    },
    PrivateKey(SshPrivateKey),
    Certificate {
        private_key: SshPrivateKey,
        certificate: Box<SshCertificate>,
    },
    Agent {
        backend: AgentBackend,
        identity_fingerprint: Option<String>,
    },
}

impl std::fmt::Debug for SshAuthentication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ordered(_) => formatter.write_str("OrderedAuthentication([REDACTED])"),
            Self::Password(_) => formatter.write_str("Password([REDACTED])"),
            Self::KeyboardInteractive { .. } => {
                formatter.write_str("KeyboardInteractive([REDACTED])")
            }
            Self::PrivateKey(_) => formatter.write_str("PrivateKey([REDACTED])"),
            Self::Certificate { .. } => formatter.write_str("Certificate([REDACTED])"),
            Self::Agent { backend, .. } => formatter
                .debug_struct("Agent")
                .field("backend", backend)
                .finish_non_exhaustive(),
        }
    }
}

pub struct RusshClient {
    verified_fingerprint: VerifiedReceipt,
    pub(crate) session: russh::client::Handle<VerifiedClient>,
    pub(crate) forward_routes: ForwardRoutes,
}

/// Streaming exec keeps acknowledgements and data in wire order; it never
/// consumes early output while waiting for an acknowledgement.
#[derive(Debug)]
pub struct SshExecChannel {
    reader: SshTerminalReader,
    writer: SshTerminalWriter,
    managed: Option<Arc<managed_peer::ManagedPeer>>,
}
impl SshExecChannel {
    /// A dedicated bidirectional exec channel, separate from terminal input.
    pub async fn request_bidirectional(&self, command: &[u8]) -> Result<(), SshError> {
        let translated;
        let command = if let Some(peer) = &self.managed {
            translated = peer.command(
                std::str::from_utf8(command)
                    .map_err(|_| SshError::ManagedPeer("B 命令必须为 UTF-8"))?,
                false,
                false,
            )?;
            translated.as_bytes()
        } else {
            command
        };
        self.writer.channel.exec(true, command).await?;
        Ok(())
    }
    pub async fn send_input(&self, data: Vec<u8>) -> Result<(), SshError> {
        self.writer.send_input(data).await
    }
    pub async fn eof(&self) -> Result<(), SshError> {
        self.writer.channel.eof().await.map_err(Into::into)
    }
    pub async fn request(&self, command: &[u8]) -> Result<(), SshError> {
        self.request_bidirectional(command).await?;
        self.writer.channel.eof().await?;
        Ok(())
    }
    pub async fn next_event(&mut self) -> Option<TerminalEvent> {
        self.reader.next_event().await
    }
    pub async fn close(&self) -> Result<(), SshError> {
        // A signal is best effort, never evidence that the process stopped.
        let _ = self.writer.channel.signal(russh::Sig::TERM).await;
        self.writer.channel.close().await?;
        Ok(())
    }
}

impl std::fmt::Debug for RusshClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RusshClient")
            .finish_non_exhaustive()
    }
}

impl RusshClient {
    /// Open a task-owned non-PTY channel without sending a command. Callers can
    /// create their output sink before dispatch and retain the channel on cancel.
    pub async fn open_exec(&self) -> Result<SshExecChannel, SshError> {
        let channel = self.session.channel_open_session().await?;
        let (reader, writer) = channel.split();
        Ok(SshExecChannel {
            reader: SshTerminalReader::new(reader),
            writer: SshTerminalWriter { channel: writer },
            managed: None,
        })
    }

    async fn open_terminal_command(
        &self,
        rows: u32,
        cols: u32,
        terminal_type: &str,
        command: &str,
        ready: Option<&[u8]>,
    ) -> Result<SshTerminal, SshError> {
        if terminal_type.is_empty()
            || terminal_type.len() > 128
            || terminal_type.chars().any(char::is_control)
        {
            return Err(SshError::InvalidTerminalType);
        }
        let mut owned = OpeningTerminalChannel(Some(self.session.channel_open_session().await?));
        let channel = owned.0.as_mut().ok_or(russh::Error::Disconnect)?;
        channel
            .request_pty(true, terminal_type, cols, rows, 0, 0, &[])
            .await?;
        await_channel_request(channel, "PTY").await?;
        channel.exec(true, command.as_bytes()).await?;
        await_channel_request(channel, "managed B terminal").await?;
        let (reader, writer) = owned.0.take().ok_or(russh::Error::Disconnect)?.split();
        let mut owned = managed_peer::Closing(Some(SshExecChannel {
            reader: SshTerminalReader::new(reader),
            writer: SshTerminalWriter { channel: writer },
            managed: None,
        }));
        if let Some(ready) = ready {
            let channel = owned.0.as_mut().ok_or(russh::Error::Disconnect)?;
            let mut bytes = Vec::new();
            tokio::time::timeout(Duration::from_secs(30), async {
                while let Some(event) = channel.next_event().await {
                    match event {
                        TerminalEvent::Data {
                            stream: TerminalDataStream::Stdout,
                            data,
                        } => {
                            if bytes.len().saturating_add(data.len()) > 65536 {
                                return Err(SshError::ManagedPeer("B 终端启动输出超限"));
                            }
                            bytes.extend_from_slice(&data);
                            if let Some((before, after)) = managed_peer::split_ready(&bytes, ready)
                            {
                                for data in [before, after] {
                                    if !data.is_empty() {
                                        channel.reader.pending.push_back(TerminalEvent::Data {
                                            stream: TerminalDataStream::Stdout,
                                            data: data.to_vec(),
                                        });
                                    }
                                }
                                return Ok(());
                            }
                        }
                        TerminalEvent::Closed
                        | TerminalEvent::ExitStatus(_)
                        | TerminalEvent::ExitSignal { .. }
                        | TerminalEvent::RequestFailed => break,
                        _ => {}
                    }
                }
                Err(SshError::ManagedPeer(
                    "B 终端未确认就绪，未开放输入，请重新连接",
                ))
            })
            .await
            .map_err(|_| SshError::ManagedPeer("等待 B 终端就绪超时"))??;
        }
        let channel = owned.0.take().ok_or(russh::Error::Disconnect)?;
        Ok(SshTerminal {
            reader: channel.reader,
            writer: channel.writer,
        })
    }
    async fn open_command_stream(
        &self,
        command: &str,
    ) -> Result<russh::ChannelStream<russh::client::Msg>, SshError> {
        let mut owned = OpeningTerminalChannel(Some(self.session.channel_open_session().await?));
        let channel = owned.0.as_mut().ok_or(russh::Error::Disconnect)?;
        channel.exec(true, command.as_bytes()).await?;
        await_channel_request(channel, "managed B subsystem").await?;
        Ok(owned
            .0
            .take()
            .ok_or(russh::Error::Disconnect)?
            .into_stream())
    }

    pub fn verified_host_key_fingerprint(&self) -> &str {
        &self.verified_fingerprint.fingerprint
    }
    pub fn revalidate_host_identity(&self, verifier: &KnownHostsVerifier) -> bool {
        self.verified_fingerprint.revalidate(verifier)
    }
    pub async fn connect_known_hosts_stream<S>(
        stream: S,
        username: String,
        authentication: SshAuthentication,
        known_hosts: KnownHostsVerifier,
    ) -> Result<Self, SshError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_known_hosts_stream_configured(
            stream,
            username,
            authentication,
            known_hosts,
            Default::default(),
        )
        .await
    }

    pub async fn connect_known_hosts_stream_configured<S>(
        stream: S,
        username: String,
        authentication: SshAuthentication,
        known_hosts: KnownHostsVerifier,
        options: cshell_domain::SshConnectionOptions,
    ) -> Result<Self, SshError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified_stream_configured(stream, known_hosts, &options).await?;
        connection_progress::stage(cshell_domain::ConnectionStage::Authentication);
        match authentication {
            SshAuthentication::Ordered(mut ordered) => {
                ordered_auth::authenticate(&mut session, username, &mut ordered).await?;
            }
            SshAuthentication::KeyboardInteractive { mut responder } => {
                authenticate_keyboard_interactive(&mut session, username, &mut responder).await?;
            }
            SshAuthentication::Password(password) => {
                let result = tokio::time::timeout(
                    SSH_AUTH_ROUND_TIMEOUT,
                    session.authenticate_password(username, password),
                )
                .await
                .map_err(|_| SshError::AuthenticationTimeout)??;
                ensure_authenticated(result)?;
            }
            SshAuthentication::PrivateKey(key) => {
                authenticate_with_private_key(&mut session, username, key).await?;
            }
            SshAuthentication::Certificate {
                private_key,
                certificate,
            } => {
                certificate.validate_private_key(&private_key)?;
                authenticate_with_certificate(&mut session, username, private_key, *certificate)
                    .await?;
            }
            SshAuthentication::Agent {
                backend,
                identity_fingerprint,
            } => {
                let mut agent =
                    tokio::time::timeout(SSH_AUTH_ROUND_TIMEOUT, connect_agent_backend(backend))
                        .await
                        .map_err(|_| SshError::AuthenticationTimeout)??;
                authenticate_with_agent_selected(
                    &mut session,
                    username,
                    &mut agent,
                    identity_fingerprint.as_deref(),
                )
                .await?;
            }
        }
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn open_terminal(&self, rows: u32, cols: u32) -> Result<SshTerminal, SshError> {
        self.open_terminal_with_type(rows, cols, "xterm-256color")
            .await
    }

    pub async fn open_terminal_with_type(
        &self,
        rows: u32,
        cols: u32,
        terminal_type: &str,
    ) -> Result<SshTerminal, SshError> {
        self.open_terminal_tracked(rows, cols, terminal_type, None)
            .await
    }
    /// A channel-local environment marker enables passive cwd lookup on Linux.
    /// Servers may ignore it; shell requests and authentication remain unchanged.
    pub async fn open_terminal_tracked(
        &self,
        rows: u32,
        cols: u32,
        terminal_type: &str,
        marker: Option<&str>,
    ) -> Result<SshTerminal, SshError> {
        if terminal_type.trim().is_empty()
            || terminal_type.len() > 128
            || terminal_type.chars().any(char::is_control)
        {
            return Err(SshError::InvalidTerminalType);
        }
        connection_progress::stage(cshell_domain::ConnectionStage::TerminalChannel);
        let mut opening = OpeningTerminalChannel(Some(self.session.channel_open_session().await?));
        let channel = opening.0.as_mut().ok_or(russh::Error::Disconnect)?;
        if let Some(marker) = marker.filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        }) {
            channel.set_env(false, "LC_CSHELL_SESSION", marker).await?;
        }
        connection_progress::stage(cshell_domain::ConnectionStage::Pty);
        channel
            .request_pty(true, terminal_type, cols, rows, 0, 0, &[])
            .await?;
        await_channel_request(channel, "PTY").await?;
        connection_progress::stage(cshell_domain::ConnectionStage::Shell);
        channel.request_shell(true).await?;
        await_channel_request(channel, "shell").await?;
        let channel = opening.0.take().ok_or(russh::Error::Disconnect)?;
        let (reader, writer) = channel.split();
        Ok(SshTerminal {
            reader: SshTerminalReader::new(reader),
            writer: SshTerminalWriter { channel: writer },
        })
    }

    pub async fn connect_certificate<A>(
        address: A,
        username: impl Into<String>,
        private_key: SshPrivateKey,
        certificate: SshCertificate,
        host_key: PinnedHostKey,
    ) -> Result<Self, SshError>
    where
        A: tokio::net::ToSocketAddrs,
    {
        certificate.validate_private_key(&private_key)?;
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, host_key).await?;
        authenticate_with_certificate(&mut session, username.into(), private_key, certificate)
            .await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_certificate_via(
        jump: &Self,
        target_host: impl Into<String>,
        target_port: u16,
        username: impl Into<String>,
        private_key: SshPrivateKey,
        certificate: SshCertificate,
        host_key: PinnedHostKey,
    ) -> Result<Self, SshError> {
        certificate.validate_private_key(&private_key)?;
        let stream = jump
            .open_direct_stream(target_host.into(), target_port)
            .await?;
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified_stream(stream, host_key).await?;
        authenticate_with_certificate(&mut session, username.into(), private_key, certificate)
            .await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_password_via(
        jump: &Self,
        target_host: impl Into<String>,
        target_port: u16,
        username: impl Into<String>,
        password: impl Into<String>,
        host_key: PinnedHostKey,
    ) -> Result<Self, SshError> {
        let stream = jump
            .open_direct_stream(target_host.into(), target_port)
            .await?;
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified_stream(stream, host_key).await?;
        let result = tokio::time::timeout(
            SSH_AUTH_ROUND_TIMEOUT,
            session.authenticate_password(username, password),
        )
        .await
        .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
        ensure_authenticated(result)?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_public_key_via(
        jump: &Self,
        target_host: impl Into<String>,
        target_port: u16,
        username: impl Into<String>,
        private_key: SshPrivateKey,
        host_key: PinnedHostKey,
    ) -> Result<Self, SshError> {
        let stream = jump
            .open_direct_stream(target_host.into(), target_port)
            .await?;
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified_stream(stream, host_key).await?;
        authenticate_with_private_key(&mut session, username.into(), private_key).await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn open_direct_stream(
        &self,
        target_host: String,
        target_port: u16,
    ) -> Result<russh::ChannelStream<russh::client::Msg>, SshError> {
        if target_host.is_empty() || target_port == 0 {
            return Err(SshError::InvalidForwardConfig(
                "jump target host and port must be non-empty and non-zero".to_owned(),
            ));
        }
        let channel = tokio::time::timeout(
            SSH_CONNECT_TIMEOUT,
            self.session.channel_open_direct_tcpip(
                target_host,
                u32::from(target_port),
                "127.0.0.1",
                0,
            ),
        )
        .await
        .map_err(|_elapsed| SshError::ConnectionTimeout)??;
        Ok(channel.into_stream())
    }

    /// Connect with an already loaded OpenSSH known_hosts snapshot. Unknown or changed keys fail closed.
    pub async fn connect_password_known_hosts(
        username: impl Into<String>,
        password: impl Into<String>,
        known_hosts: KnownHostsVerifier,
    ) -> Result<Self, SshError> {
        let address = {
            let (host, port) = known_hosts.target();
            (host.to_owned(), port)
        };
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, known_hosts).await?;
        let result = tokio::time::timeout(
            SSH_AUTH_ROUND_TIMEOUT,
            session.authenticate_password(username, password),
        )
        .await
        .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
        ensure_authenticated(result)?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_public_key_known_hosts(
        username: impl Into<String>,
        private_key: SshPrivateKey,
        known_hosts: KnownHostsVerifier,
    ) -> Result<Self, SshError> {
        let address = {
            let (host, port) = known_hosts.target();
            (host.to_owned(), port)
        };
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, known_hosts).await?;
        authenticate_with_private_key(&mut session, username.into(), private_key).await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_certificate_known_hosts(
        username: impl Into<String>,
        private_key: SshPrivateKey,
        certificate: SshCertificate,
        known_hosts: KnownHostsVerifier,
    ) -> Result<Self, SshError> {
        certificate.validate_private_key(&private_key)?;
        let address = {
            let (host, port) = known_hosts.target();
            (host.to_owned(), port)
        };
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, known_hosts).await?;
        authenticate_with_certificate(&mut session, username.into(), private_key, certificate)
            .await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_agent_known_hosts(
        username: impl Into<String>,
        known_hosts: KnownHostsVerifier,
        backend: AgentBackend,
    ) -> Result<Self, SshError> {
        Self::connect_agent_known_hosts_identity(username, known_hosts, backend, None).await
    }

    pub async fn connect_agent_known_hosts_identity(
        username: impl Into<String>,
        known_hosts: KnownHostsVerifier,
        backend: AgentBackend,
        identity_fingerprint: Option<&str>,
    ) -> Result<Self, SshError> {
        let address = {
            let (host, port) = known_hosts.target();
            (host.to_owned(), port)
        };
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, known_hosts).await?;
        let mut agent =
            tokio::time::timeout(SSH_AUTH_ROUND_TIMEOUT, connect_agent_backend(backend))
                .await
                .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
        authenticate_with_agent_selected(
            &mut session,
            username.into(),
            &mut agent,
            identity_fingerprint,
        )
        .await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_password<A>(
        address: A,
        username: impl Into<String>,
        password: impl Into<String>,
        host_key: PinnedHostKey,
    ) -> Result<Self, SshError>
    where
        A: tokio::net::ToSocketAddrs,
    {
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, host_key).await?;
        let result = tokio::time::timeout(
            SSH_AUTH_ROUND_TIMEOUT,
            session.authenticate_password(username, password),
        )
        .await
        .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
        ensure_authenticated(result)?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_public_key<A>(
        address: A,
        username: impl Into<String>,
        private_key: SshPrivateKey,
        host_key: PinnedHostKey,
    ) -> Result<Self, SshError>
    where
        A: tokio::net::ToSocketAddrs,
    {
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, host_key).await?;
        let username = username.into();
        authenticate_with_private_key(&mut session, username, private_key).await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_agent<A>(
        address: A,
        username: impl Into<String>,
        host_key: PinnedHostKey,
    ) -> Result<Self, SshError>
    where
        A: tokio::net::ToSocketAddrs,
    {
        Self::connect_agent_with_backend(address, username, host_key, AgentBackend::Auto).await
    }

    pub async fn connect_agent_with_backend<A>(
        address: A,
        username: impl Into<String>,
        host_key: PinnedHostKey,
        backend: AgentBackend,
    ) -> Result<Self, SshError>
    where
        A: tokio::net::ToSocketAddrs,
    {
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, host_key).await?;
        let mut agent =
            tokio::time::timeout(SSH_AUTH_ROUND_TIMEOUT, connect_agent_backend(backend))
                .await
                .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
        authenticate_with_agent(&mut session, username.into(), &mut agent).await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_agent_via(
        jump: &Self,
        target_host: impl Into<String>,
        target_port: u16,
        username: impl Into<String>,
        host_key: PinnedHostKey,
        backend: AgentBackend,
    ) -> Result<Self, SshError> {
        let stream = jump
            .open_direct_stream(target_host.into(), target_port)
            .await?;
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified_stream(stream, host_key).await?;
        let mut agent =
            tokio::time::timeout(SSH_AUTH_ROUND_TIMEOUT, connect_agent_backend(backend))
                .await
                .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
        authenticate_with_agent(&mut session, username.into(), &mut agent).await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn connect_keyboard_interactive<A, R, F>(
        address: A,
        username: impl Into<String>,
        host_key: PinnedHostKey,
        mut responder: R,
    ) -> Result<Self, SshError>
    where
        A: tokio::net::ToSocketAddrs,
        R: FnMut(KeyboardInteractiveChallenge) -> F + Send,
        F: Future<Output = Result<Vec<String>, SshError>> + Send,
    {
        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, host_key).await?;
        authenticate_keyboard_interactive(&mut session, username.into(), &mut responder).await?;
        Ok(Self {
            session,
            forward_routes,
            verified_fingerprint,
        })
    }

    pub async fn exec_with_pty(
        &self,
        command: impl Into<Vec<u8>>,
        rows: u32,
        cols: u32,
    ) -> Result<ExecResult, SshError> {
        let mut channel = self.session.channel_open_session().await?;
        channel
            .request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
            .await?;
        channel.exec(true, command).await?;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_status = None;
        let mut channel_eof = false;
        while let Some(message) = channel.wait().await {
            match message {
                russh::ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                russh::ChannelMsg::ExtendedData { data, .. } => stderr.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus {
                    exit_status: status,
                } => {
                    exit_status = Some(status);
                    if channel_eof {
                        break;
                    }
                }
                russh::ChannelMsg::Eof => {
                    channel_eof = true;
                    if exit_status.is_some() {
                        break;
                    }
                }
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(ExecResult {
            stdout,
            stderr,
            exit_status: exit_status.ok_or(SshError::MissingExitStatus)?,
        })
    }

    pub async fn open_sftp(&self) -> Result<cshell_sftp::SftpClient, SshError> {
        connection_progress::stage(cshell_domain::ConnectionStage::SftpChannel);
        let channel = self.session.channel_open_session().await?;
        connection_progress::stage(cshell_domain::ConnectionStage::SftpSubsystem);
        channel.request_subsystem(true, "sftp").await?;
        Ok(cshell_sftp::SftpClient::connect(channel.into_stream()).await?)
    }

    pub async fn disconnect(&self) -> Result<(), SshError> {
        self.session
            .disconnect(russh::Disconnect::ByApplication, "", "")
            .await?;
        Ok(())
    }
    pub fn transport_closed(&self) -> bool {
        self.session.is_closed()
    }
    pub async fn disconnect_confirmed(&self) -> bool {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.disconnect()).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !self.transport_closed() {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .is_ok()
    }
}

async fn await_channel_request(
    channel: &mut russh::Channel<russh::client::Msg>,
    request: &'static str,
) -> Result<(), SshError> {
    loop {
        match channel.wait().await {
            Some(russh::ChannelMsg::Success) => return Ok(()),
            Some(russh::ChannelMsg::Failure) => {
                return Err(SshError::ChannelRequestRejected(request));
            }
            Some(russh::ChannelMsg::Close | russh::ChannelMsg::Eof) | None => {
                return Err(SshError::ChannelClosedDuringRequest(request));
            }
            Some(_) => {}
        }
    }
}

async fn connect_verified<A>(
    address: A,
    host_key: impl Into<HostKeyPolicy>,
) -> Result<
    (
        russh::client::Handle<VerifiedClient>,
        ForwardRoutes,
        VerifiedReceipt,
    ),
    SshError,
>
where
    A: tokio::net::ToSocketAddrs,
{
    let config = verified_config();

    let verified_fingerprint = Arc::new(std::sync::Mutex::new(None));
    let forward_routes = Arc::new(std::sync::RwLock::new(std::collections::HashMap::new()));
    let session = tokio::time::timeout(
        SSH_CONNECT_TIMEOUT,
        russh::client::connect(
            Arc::new(config),
            address,
            VerifiedClient {
                progress: connection_progress::current(),
                verified_fingerprint: Arc::clone(&verified_fingerprint),
                host_key: host_key.into(),
                forward_routes: Arc::clone(&forward_routes),
            },
        ),
    )
    .await
    .map_err(|_elapsed| SshError::ConnectionTimeout)??;
    let fingerprint = verified_fingerprint
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|identity| identity.fingerprint.clone())
        .ok_or(SshError::AuthenticationRejected)?;
    Ok((
        session,
        forward_routes,
        VerifiedReceipt {
            fingerprint,
            current: verified_fingerprint,
        },
    ))
}

async fn authenticate_keyboard_interactive<R, F>(
    session: &mut russh::client::Handle<VerifiedClient>,
    username: String,
    responder: &mut R,
) -> Result<(), SshError>
where
    R: FnMut(KeyboardInteractiveChallenge) -> F + Send,
    F: Future<Output = Result<Vec<String>, SshError>> + Send,
{
    // Preserve the legacy keyboard-interactive API's password second factor.
    // Ordered authentication calls the method-only helper below so that its
    // configured methods and password responder remain the authority.
    match authenticate_keyboard_interactive_step(session, username.clone(), responder).await {
        Err(SshError::AuthenticationPartial(methods))
            if methods.iter().any(|m| m == "password") =>
        {
            let mut answers = zeroize::Zeroizing::new(
                responder(KeyboardInteractiveChallenge {
                    name: String::new(),
                    instructions: String::new(),
                    prompts: vec![KeyboardInteractivePrompt {
                        text: "Password: ".into(),
                        echo: false,
                    }],
                })
                .await?,
            );
            if answers.len() != 1 {
                return Err(SshError::KeyboardInteractiveResponseCount {
                    expected: 1,
                    actual: answers.len(),
                });
            }
            let result = tokio::time::timeout(
                SSH_AUTH_ROUND_TIMEOUT,
                session.authenticate_password(username, std::mem::take(&mut answers[0])),
            )
            .await
            .map_err(|_| SshError::AuthenticationTimeout)??;
            ensure_authenticated(result)
        }
        result => result,
    }
}

async fn authenticate_keyboard_interactive_step<R, F>(
    session: &mut russh::client::Handle<VerifiedClient>,
    username: String,
    responder: &mut R,
) -> Result<(), SshError>
where
    R: FnMut(KeyboardInteractiveChallenge) -> F + Send,
    F: Future<Output = Result<Vec<String>, SshError>> + Send,
{
    let mut response = tokio::time::timeout(
        SSH_AUTH_ROUND_TIMEOUT,
        session.authenticate_keyboard_interactive_start(username.clone(), None),
    )
    .await
    .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
    let mut rounds = 0_usize;
    loop {
        match response {
            russh::client::KeyboardInteractiveAuthResponse::Success => {
                return Ok(());
            }
            russh::client::KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                if partial_success {
                    return Err(SshError::AuthenticationPartial(
                        remaining_methods.iter().map(String::from).collect(),
                    ));
                }
                return Err(SshError::AuthenticationRejected);
            }
            russh::client::KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                rounds = rounds.saturating_add(1);
                let metadata_bytes = name
                    .len()
                    .saturating_add(instructions.len())
                    .saturating_add(prompts.iter().map(|prompt| prompt.prompt.len()).sum());
                if rounds > MAX_KEYBOARD_INTERACTIVE_ROUNDS
                    || prompts.len() > MAX_KEYBOARD_INTERACTIVE_PROMPTS
                    || metadata_bytes > MAX_KEYBOARD_INTERACTIVE_METADATA_BYTES
                {
                    return Err(SshError::KeyboardInteractiveLimitExceeded);
                }
                let challenge = KeyboardInteractiveChallenge {
                    name,
                    instructions,
                    prompts: prompts
                        .into_iter()
                        .map(|prompt| KeyboardInteractivePrompt {
                            text: prompt.prompt,
                            echo: prompt.echo,
                        })
                        .collect(),
                };
                let expected = challenge.prompts.len();
                let answers = responder(challenge).await?;
                if answers.len() != expected {
                    return Err(SshError::KeyboardInteractiveResponseCount {
                        expected,
                        actual: answers.len(),
                    });
                }
                response = tokio::time::timeout(
                    SSH_AUTH_ROUND_TIMEOUT,
                    session.authenticate_keyboard_interactive_respond(answers),
                )
                .await
                .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
            }
        }
    }
}

async fn connect_verified_stream<R>(
    stream: R,
    host_key: impl Into<HostKeyPolicy>,
) -> Result<
    (
        russh::client::Handle<VerifiedClient>,
        ForwardRoutes,
        VerifiedReceipt,
    ),
    SshError,
>
where
    R: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    connect_verified_stream_configured(stream, host_key, &Default::default()).await
}

async fn connect_verified_stream_configured<R>(
    stream: R,
    host_key: impl Into<HostKeyPolicy>,
    options: &cshell_domain::SshConnectionOptions,
) -> Result<
    (
        russh::client::Handle<VerifiedClient>,
        ForwardRoutes,
        VerifiedReceipt,
    ),
    SshError,
>
where
    R: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    connection_progress::stage(cshell_domain::ConnectionStage::Handshake);
    let config = verified_config_with_options(options);
    let verified_fingerprint = Arc::new(std::sync::Mutex::new(None));
    let forward_routes = Arc::new(std::sync::RwLock::new(std::collections::HashMap::new()));
    let session = tokio::time::timeout(
        SSH_CONNECT_TIMEOUT,
        russh::client::connect_stream(
            Arc::new(config),
            stream,
            VerifiedClient {
                progress: connection_progress::current(),
                verified_fingerprint: Arc::clone(&verified_fingerprint),
                host_key: host_key.into(),
                forward_routes: Arc::clone(&forward_routes),
            },
        ),
    )
    .await
    .map_err(|_elapsed| SshError::ConnectionTimeout)??;
    let fingerprint = verified_fingerprint
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .map(|identity| identity.fingerprint.clone())
        .ok_or(SshError::AuthenticationRejected)?;
    Ok((
        session,
        forward_routes,
        VerifiedReceipt {
            fingerprint,
            current: verified_fingerprint,
        },
    ))
}

fn verified_config() -> russh::client::Config {
    verified_config_with_options(&Default::default())
}

fn verified_config_with_options(
    options: &cshell_domain::SshConnectionOptions,
) -> russh::client::Config {
    let mut config = RusshProvider::default().client_config();
    // Interactive sessions may legitimately remain idle for a long time.
    // Bound connection establishment externally instead of enabling russh's
    // whole-session inactivity garbage collection.
    config.inactivity_timeout = None;
    config.keepalive_interval = options
        .keepalive_enabled
        .then(|| Duration::from_secs(u64::from(options.keepalive_interval_secs.max(1))));
    config.keepalive_max = options.keepalive_max.max(1) as usize;
    config
}

fn ensure_authenticated(result: russh::client::AuthResult) -> Result<(), SshError> {
    match result {
        russh::client::AuthResult::Success => Ok(()),
        russh::client::AuthResult::Failure {
            remaining_methods,
            partial_success: true,
        } => Err(SshError::AuthenticationPartial(
            remaining_methods.iter().map(String::from).collect(),
        )),
        _ => Err(SshError::AuthenticationRejected),
    }
}

async fn authenticate_with_private_key(
    session: &mut russh::client::Handle<VerifiedClient>,
    username: String,
    private_key: SshPrivateKey,
) -> Result<(), SshError> {
    let hash = modern_rsa_hash(session, &private_key.key).await?;
    if let Some(rsa) = private_key.rsa {
        let hash = hash.ok_or(SshError::LegacyRsaSignatureRejected)?;
        let public = private_key.key.public_key().clone();
        let mut signer = rsa_signer::RsaAuthSigner::new(rsa, public.clone().into(), hash);
        let result = tokio::time::timeout(
            SSH_AUTH_ROUND_TIMEOUT,
            session.authenticate_publickey_with(username, public, Some(hash), &mut signer),
        )
        .await
        .map_err(|_| SshError::AuthenticationTimeout)??;
        return ensure_authenticated(result);
    }
    let result = tokio::time::timeout(
        SSH_AUTH_ROUND_TIMEOUT,
        session.authenticate_publickey(
            username,
            russh::keys::PrivateKeyWithHashAlg::new(private_key.key, hash),
        ),
    )
    .await
    .map_err(|_| SshError::AuthenticationTimeout)??;
    ensure_authenticated(result)
}

async fn modern_rsa_hash(
    session: &russh::client::Handle<VerifiedClient>,
    key: &russh::keys::PrivateKey,
) -> Result<Option<russh::keys::ssh_key::HashAlg>, SshError> {
    if !key.algorithm().is_rsa() {
        return Ok(None);
    }
    match session.best_supported_rsa_hash().await? {
        Some(Some(hash)) => Ok(Some(hash)),
        // Older OpenSSH servers may omit RFC 8308 EXT_INFO while still
        // accepting RFC 8332. Prefer SHA-512 and never silently use ssh-rsa.
        None => Ok(Some(russh::keys::ssh_key::HashAlg::Sha512)),
        Some(None) => Err(SshError::LegacyRsaSignatureRejected),
    }
}

type DynamicAgent = russh::keys::agent::client::AgentClient<
    Box<dyn russh::keys::agent::client::AgentStream + Send + Unpin>,
>;

#[cfg(unix)]
async fn connect_agent_backend(backend: AgentBackend) -> Result<DynamicAgent, SshError> {
    match backend {
        AgentBackend::Auto | AgentBackend::OpenSsh => {
            russh::keys::agent::client::AgentClient::connect_env()
                .await
                .map(russh::keys::agent::client::AgentClient::dynamic)
                .map_err(SshError::Agent)
        }
        AgentBackend::Pageant => Err(SshError::AgentBackendUnsupported { backend }),
    }
}

#[cfg(windows)]
async fn connect_agent_backend(backend: AgentBackend) -> Result<DynamicAgent, SshError> {
    match backend {
        AgentBackend::OpenSsh => connect_windows_openssh_agent().await,
        AgentBackend::Pageant => connect_windows_pageant().await,
        AgentBackend::Auto => match connect_windows_openssh_agent().await {
            Ok(agent) => Ok(agent),
            Err(openssh_error) => connect_windows_pageant().await.map_err(|pageant_error| {
                SshError::AgentBackendsUnavailable(format!(
                    "OpenSSH: {openssh_error}; Pageant: {pageant_error}"
                ))
            }),
        },
    }
}

#[cfg(windows)]
async fn connect_windows_openssh_agent() -> Result<DynamicAgent, SshError> {
    russh::keys::agent::client::AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")
        .await
        .map(russh::keys::agent::client::AgentClient::dynamic)
        .map_err(SshError::Agent)
}

#[cfg(windows)]
async fn connect_windows_pageant() -> Result<DynamicAgent, SshError> {
    russh::keys::agent::client::AgentClient::connect_pageant()
        .await
        .map(russh::keys::agent::client::AgentClient::dynamic)
        .map_err(SshError::Agent)
}

#[cfg(not(any(unix, windows)))]
async fn connect_agent_backend(backend: AgentBackend) -> Result<DynamicAgent, SshError> {
    Err(SshError::AgentBackendUnsupported { backend })
}

async fn authenticate_with_certificate(
    session: &mut russh::client::Handle<VerifiedClient>,
    username: String,
    private_key: SshPrivateKey,
    certificate: SshCertificate,
) -> Result<(), SshError> {
    certificate.validate_private_key(&private_key)?;
    if let Some(rsa) = private_key.rsa {
        let hash = modern_rsa_hash(session, &private_key.key)
            .await?
            .ok_or(SshError::LegacyRsaSignatureRejected)?;
        let cert = certificate.certificate;
        let mut signer = rsa_signer::RsaAuthSigner::new(rsa, cert.clone().into(), hash);
        let result = tokio::time::timeout(
            SSH_AUTH_ROUND_TIMEOUT,
            session.authenticate_certificate_with(username, cert, Some(hash), &mut signer),
        )
        .await
        .map_err(|_| SshError::AuthenticationTimeout)??;
        return ensure_authenticated(result);
    }
    let result = tokio::time::timeout(
        SSH_AUTH_ROUND_TIMEOUT,
        session.authenticate_openssh_cert(username, private_key.key, certificate.certificate),
    )
    .await
    .map_err(|_elapsed| SshError::AuthenticationTimeout)??;
    ensure_authenticated(result)
}

async fn authenticate_with_agent<S>(
    session: &mut russh::client::Handle<VerifiedClient>,
    username: String,
    agent: &mut russh::keys::agent::client::AgentClient<S>,
) -> Result<(), SshError>
where
    S: russh::keys::agent::client::AgentStream + Send + Unpin,
{
    authenticate_with_agent_selected(session, username, agent, None).await
}

async fn authenticate_with_agent_selected<S>(
    session: &mut russh::client::Handle<VerifiedClient>,
    username: String,
    agent: &mut russh::keys::agent::client::AgentClient<S>,
    identity_fingerprint: Option<&str>,
) -> Result<(), SshError>
where
    S: russh::keys::agent::client::AgentStream + Send + Unpin,
{
    let identities = tokio::time::timeout(SSH_AUTH_ROUND_TIMEOUT, agent.request_identities())
        .await
        .map_err(|_elapsed| SshError::AuthenticationTimeout)?
        .map_err(SshError::Agent)?;
    if identities.len() > MAX_AGENT_IDENTITIES {
        return Err(SshError::AgentIdentityLimit {
            actual: identities.len(),
            maximum: MAX_AGENT_IDENTITIES,
        });
    }
    let mut selected_identity_found = false;
    for identity in identities {
        if let Some(requested) = identity_fingerprint {
            let fingerprint = identity
                .public_key()
                .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                .to_string();
            if fingerprint != requested {
                continue;
            }
            selected_identity_found = true;
        }
        let hash_alg = if identity.public_key().algorithm().is_rsa() {
            match session.best_supported_rsa_hash().await? {
                Some(Some(hash)) => Some(hash),
                None => Some(russh::keys::ssh_key::HashAlg::Sha512),
                Some(None) => continue,
            }
        } else {
            None
        };
        let result = match identity {
            russh::keys::agent::AgentIdentity::PublicKey { key, .. } => {
                tokio::time::timeout(
                    SSH_AGENT_SIGN_TIMEOUT,
                    session.authenticate_publickey_with(username.clone(), key, hash_alg, agent),
                )
                .await
            }
            russh::keys::agent::AgentIdentity::Certificate { certificate, .. } => {
                tokio::time::timeout(
                    SSH_AGENT_SIGN_TIMEOUT,
                    session.authenticate_certificate_with(
                        username.clone(),
                        certificate,
                        hash_alg,
                        agent,
                    ),
                )
                .await
            }
        }
        .map_err(|_elapsed| SshError::AuthenticationTimeout)?
        .map_err(|error| SshError::AgentAuthentication(error.to_string()))?;
        if let Some(outcome) = agent_identity_outcome(result) {
            return outcome;
        }
    }
    if identity_fingerprint.is_some() && !selected_identity_found {
        Err(SshError::AgentIdentityUnavailable)
    } else {
        Err(SshError::AuthenticationRejected)
    }
}

fn agent_identity_outcome(result: russh::client::AuthResult) -> Option<Result<(), SshError>> {
    match ensure_authenticated(result) {
        // Only rejection permits trying another Agent key. Partial success
        // ends this factor and hands the server's methods to ordered auth.
        Err(SshError::AuthenticationRejected) => None,
        outcome => Some(outcome),
    }
}

#[cfg(test)]
mod diagnostics_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        AgentBackend, AlgorithmPolicy, HostKeyCheck, KeyboardInteractiveChallenge,
        KnownHostsVerifier, PinnedHostKey, RusshClient, RusshProvider, SshCertificate, SshError,
        SshPrivateKey, SshProvider, authenticate_with_agent_selected, connect_verified,
    };
    use futures::stream;
    use rand::rng;
    use russh::keys::ssh_key::{Algorithm, HashAlg, LineEnding, PrivateKey, PublicKey};
    use russh::server::{Auth, Msg, Response, Session};
    use russh::{Channel, ChannelId};
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn modern_policy_is_the_default() {
        let provider = RusshProvider::default();
        assert_eq!(provider.algorithm_policy(), AlgorithmPolicy::Modern);
        assert!(!provider.capabilities().x11_forwarding);
    }

    #[test]
    fn saved_keepalive_options_configure_protocol_probes_and_can_disable_them() {
        let mut options = cshell_domain::SshConnectionOptions::new_profile();
        options.keepalive_interval_secs = 37;
        options.keepalive_max = 4;
        let config = super::verified_config_with_options(&options);
        assert_eq!(
            config.keepalive_interval,
            Some(std::time::Duration::from_secs(37))
        );
        assert_eq!(config.keepalive_max, 4);
        assert!(config.inactivity_timeout.is_none());
        options.keepalive_enabled = false;
        assert!(
            super::verified_config_with_options(&options)
                .keepalive_interval
                .is_none()
        );
    }

    #[test]
    fn backend_type_is_hidden_behind_provider() {
        let provider = RusshProvider::default();
        let config = provider.client_config();
        assert!(config.nodelay);
        assert_eq!(provider.name(), "russh");
    }

    #[derive(Debug, Default)]
    struct ProtocolTestServer {
        accepted_public_key: Option<PublicKey>,
        accepted_certificate_key_id: Option<String>,
        channels: HashMap<ChannelId, Channel<Msg>>,
        remote_forwards: HashMap<(String, u32), tokio::sync::oneshot::Sender<()>>,
    }

    #[derive(Debug, Default)]
    struct InitOnlySftpServer;

    impl russh_sftp::server::Handler for InitOnlySftpServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }
    }

    impl russh::server::Handler for ProtocolTestServer {
        type Error = russh::Error;

        async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
            Ok(if user == "cshell" && password == "phase0" {
                Auth::Accept
            } else {
                Auth::reject()
            })
        }

        async fn auth_publickey(
            &mut self,
            user: &str,
            public_key: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            Ok(
                if user == "cshell"
                    && self.accepted_public_key.as_ref() == Some(public_key.public_key)
                {
                    Auth::Accept
                } else {
                    Auth::reject()
                },
            )
        }

        async fn auth_openssh_certificate(
            &mut self,
            user: &str,
            certificate: &russh::keys::ssh_key::Certificate,
        ) -> Result<Auth, Self::Error> {
            Ok(
                if user == "cshell"
                    && self.accepted_certificate_key_id.as_deref() == Some(certificate.key_id())
                {
                    Auth::Accept
                } else {
                    Auth::reject()
                },
            )
        }

        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            user: &str,
            _submethods: &str,
            response: Option<Response<'a>>,
        ) -> Result<Auth, Self::Error> {
            if user != "cshell" {
                return Ok(Auth::reject());
            }
            let Some(response) = response else {
                return Ok(Auth::Partial {
                    name: Cow::Borrowed("CShell integration"),
                    instructions: Cow::Borrowed("Complete both prompts"),
                    prompts: Cow::Owned(vec![
                        (Cow::Borrowed("Verification code: "), false),
                        (Cow::Borrowed("Visible label: "), true),
                    ]),
                });
            };
            let responses: Vec<_> = response.collect();
            Ok(
                if responses.len() == 2
                    && responses[0].as_ref() == b"654321"
                    && responses[1].as_ref() == b"operator"
                {
                    Auth::Accept
                } else {
                    Auth::reject()
                },
            )
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.channels.insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        fn channel_open_direct_tcpip(
            &mut self,
            channel: Channel<Msg>,
            host_to_connect: &str,
            port_to_connect: u32,
            _originator_address: &str,
            _originator_port: u32,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send {
            let host = host_to_connect.to_owned();
            async move {
                let Ok(port) = u16::try_from(port_to_connect) else {
                    reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
                    return Ok(());
                };
                match tokio::net::TcpStream::connect((host.as_str(), port)).await {
                    Ok(mut socket) => {
                        reply.accept().await;
                        tokio::spawn(async move {
                            let mut stream = channel.into_stream();
                            let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
                        });
                    }
                    Err(_) => {
                        reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
                    }
                }
                Ok(())
            }
        }

        fn tcpip_forward(
            &mut self,
            address: &str,
            port: &mut u32,
            session: &mut Session,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            let address = address.to_owned();
            let requested_port = *port;
            let handle = session.handle();
            async move {
                let Ok(requested_port) = u16::try_from(requested_port) else {
                    return Ok(false);
                };
                let Ok(listener) =
                    tokio::net::TcpListener::bind((address.as_str(), requested_port)).await
                else {
                    return Ok(false);
                };
                let actual_port = listener.local_addr()?.port();
                *port = u32::from(actual_port);
                let key = (address.clone(), u32::from(actual_port));
                let (stop, mut stopped) = tokio::sync::oneshot::channel();
                if self.remote_forwards.insert(key, stop).is_some() {
                    return Ok(false);
                }
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = &mut stopped => break,
                            accepted = listener.accept() => {
                                let Ok((mut socket, peer)) = accepted else { break };
                                let Ok(channel) = handle.channel_open_forwarded_tcpip(
                                    address.clone(),
                                    u32::from(actual_port),
                                    peer.ip().to_string(),
                                    u32::from(peer.port()),
                                ).await else { break };
                                tokio::spawn(async move {
                                    let mut stream = channel.into_stream();
                                    let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
                                });
                            }
                        }
                    }
                });
                Ok(true)
            }
        }

        fn cancel_tcpip_forward(
            &mut self,
            address: &str,
            port: u32,
            _session: &mut Session,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            let stopped = self.remote_forwards.remove(&(address.to_owned(), port));
            async move {
                if let Some(stop) = stopped {
                    let _ = stop.send(());
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }

        async fn subsystem_request(
            &mut self,
            channel: ChannelId,
            name: &str,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if name != "sftp" {
                session.channel_failure(channel)?;
                return Ok(());
            }
            let Some(channel_stream) = self.channels.remove(&channel) else {
                session.channel_failure(channel)?;
                return Ok(());
            };
            session.channel_success(channel)?;
            russh_sftp::server::run(channel_stream.into_stream(), InitOnlySftpServer).await;
            Ok(())
        }

        async fn pty_request(
            &mut self,
            channel: ChannelId,
            term: &str,
            col_width: u32,
            row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if term == "xterm-256color" && col_width == 80 && row_height == 24 {
                session.channel_success(channel)?;
            } else {
                session.channel_failure(channel)?;
            }
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            command: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if command == b"phase0-probe" {
                session.channel_success(channel)?;
                session.data(channel, b"CSHELL_SSH_OK\r\n".to_vec())?;
                session.exit_status_request(channel, 0)?;
            } else {
                session.channel_failure(channel)?;
                session.exit_status_request(channel, 127)?;
            }
            session.eof(channel)?;
            session.close(channel)?;
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            let Some(channel_stream) = self.channels.remove(&channel) else {
                session.channel_failure(channel)?;
                return Ok(());
            };
            session.channel_success(channel)?;
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(channel_stream.into_stream());
                let mut reader = BufReader::new(reader);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    let Ok(read) = reader.read_until(b'\n', &mut line).await else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    if writer.write_all(b"ACK:").await.is_err()
                        || writer.write_all(&line).await.is_err()
                        || writer.flush().await.is_err()
                    {
                        break;
                    }
                }
            });
            Ok(())
        }
    }

    async fn spawn_protocol_server(
        accepted_public_key: Option<PublicKey>,
    ) -> (std::net::SocketAddr, String, tokio::task::JoinHandle<()>) {
        spawn_protocol_server_with_auth(accepted_public_key, None).await
    }

    async fn spawn_protocol_server_with_auth(
        accepted_public_key: Option<PublicKey>,
        accepted_certificate_key_id: Option<String>,
    ) -> (std::net::SocketAddr, String, tokio::task::JoinHandle<()>) {
        let host_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        spawn_protocol_server_with_host_key(
            accepted_public_key,
            accepted_certificate_key_id,
            host_key,
        )
        .await
    }

    async fn spawn_protocol_server_with_host_key(
        accepted_public_key: Option<PublicKey>,
        accepted_certificate_key_id: Option<String>,
        host_key: PrivateKey,
    ) -> (std::net::SocketAddr, String, tokio::task::JoinHandle<()>) {
        let fingerprint = host_key.fingerprint(HashAlg::Sha256).to_string();
        let mut server_config = russh::server::Config::default();
        server_config.keys.push(host_key);
        server_config.auth_rejection_time = std::time::Duration::from_millis(1);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let running = russh::server::run_stream(
                Arc::new(server_config),
                stream,
                ProtocolTestServer {
                    accepted_public_key,
                    accepted_certificate_key_id,
                    ..ProtocolTestServer::default()
                },
            )
            .await
            .unwrap();
            if let Err(error) = running.await {
                assert!(
                    matches!(
                        error,
                        russh::Error::IO(ref error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::ConnectionAborted
                                    | std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::UnexpectedEof
                            )
                    ),
                    "unexpected SSH test server failure: {error}"
                );
            }
        });
        (address, fingerprint, server)
    }

    fn create_user_certificate(
        user_key: &PrivateKey,
        cert_type: russh::keys::ssh_key::certificate::CertType,
    ) -> russh::keys::ssh_key::Certificate {
        let ca_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut builder = russh::keys::ssh_key::certificate::Builder::new_with_random_nonce(
            &mut rng(),
            user_key.public_key(),
            now.saturating_sub(60),
            now.saturating_add(3600),
        )
        .unwrap();
        builder.serial(7).unwrap();
        builder.key_id("cshell-test-certificate").unwrap();
        builder.cert_type(cert_type).unwrap();
        builder.valid_principal("cshell").unwrap();
        builder.sign(&ca_key).unwrap()
    }

    async fn await_protocol_server(server: tokio::task::JoinHandle<()>) {
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    async fn spawn_echo_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut payload = [0_u8; 5];
            tokio::io::AsyncReadExt::read_exact(&mut socket, &mut payload)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut socket, &payload)
                .await
                .unwrap();
        });
        (address, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_russh_password_known_hosts_pty_and_exec_round_trip() {
        let host_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let public_key = host_key.public_key().to_openssh().unwrap();
        let (address, _fingerprint, server) =
            spawn_protocol_server_with_host_key(None, None, host_key).await;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("known_hosts");
        std::fs::write(
            &path,
            format!("[127.0.0.1]:{} {public_key}\n", address.port()),
        )
        .unwrap();
        let verifier = KnownHostsVerifier::load(&path, "127.0.0.1", address.port()).unwrap();
        let client = RusshClient::connect_password_known_hosts("cshell", "phase0", verifier)
            .await
            .unwrap();
        let result = client.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn strict_host_key_rejections_preserve_their_reason() {
        for expected in [
            HostKeyCheck::Unknown,
            HostKeyCheck::Changed,
            HostKeyCheck::Revoked,
        ] {
            let host_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
            let public = host_key.public_key().to_openssh().unwrap();
            let (address, _, server) =
                spawn_protocol_server_with_host_key(None, None, host_key).await;
            let contents = match expected {
                HostKeyCheck::Unknown => String::new(),
                HostKeyCheck::Changed => format!(
                    "[127.0.0.1]:{} {}\n",
                    address.port(),
                    PrivateKey::random(&mut rng(), Algorithm::Ed25519)
                        .unwrap()
                        .public_key()
                        .to_openssh()
                        .unwrap()
                ),
                HostKeyCheck::Revoked => {
                    format!("@revoked [127.0.0.1]:{} {public}\n", address.port())
                }
                HostKeyCheck::Trusted => unreachable!(),
            };
            let verifier =
                KnownHostsVerifier::parse(&contents, "127.0.0.1", address.port()).unwrap();
            let result =
                RusshClient::connect_password_known_hosts("cshell", "phase0", verifier).await;
            assert!(
                matches!(result, Err(SshError::HostKeyRejected(reason)) if reason == expected),
                "{result:?}"
            );
            server.abort();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_russh_password_host_key_pty_and_exec_round_trip() {
        let (address, fingerprint, server) = spawn_protocol_server(None).await;

        let client = RusshClient::connect_password(
            address,
            "cshell",
            "phase0",
            PinnedHostKey::sha256(fingerprint),
        )
        .await
        .unwrap();
        let result = client.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.exit_status, 0);
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        assert!(result.stderr.is_empty());
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interactive_terminal_streams_input_output_and_resizes() {
        let (address, fingerprint, server) = spawn_protocol_server(None).await;
        let client = RusshClient::connect_password(
            address,
            "cshell",
            "phase0",
            PinnedHostKey::sha256(fingerprint),
        )
        .await
        .unwrap();
        let mut terminal = client.open_terminal(24, 80).await.unwrap();
        terminal.resize(24, 80, 800, 480).await.unwrap();
        terminal.send_input(b"round-trip\n".to_vec()).await.unwrap();

        let output = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut output = Vec::new();
            loop {
                if let Some(super::TerminalEvent::Data {
                    stream: super::TerminalDataStream::Stdout,
                    data,
                }) = terminal.next_event().await
                {
                    output.extend_from_slice(&data);
                    if output
                        .windows(b"ACK:round-trip\n".len())
                        .any(|window| window == b"ACK:round-trip\n")
                    {
                        break output;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(output.ends_with(b"ACK:round-trip\n"));
        terminal.close().await.unwrap();
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_russh_authenticated_sftp_subsystem_round_trip() {
        let (address, fingerprint, server) = spawn_protocol_server(None).await;
        let client = RusshClient::connect_password(
            address,
            "cshell",
            "phase0",
            PinnedHostKey::sha256(fingerprint),
        )
        .await
        .unwrap();
        let sftp = client.open_sftp().await.unwrap();
        sftp.close().await.unwrap();
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_russh_openssh_private_key_host_key_pty_and_exec_round_trip() {
        let client_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let encoded = client_key.to_openssh(LineEnding::LF).unwrap();
        let private_key = SshPrivateKey::decode_openssh(&encoded, None).unwrap();
        assert_eq!(
            private_key.sha256_fingerprint(),
            client_key.fingerprint(HashAlg::Sha256).to_string()
        );
        assert!(!format!("{private_key:?}").contains(encoded.as_str()));
        let (address, fingerprint, server) =
            spawn_protocol_server(Some(client_key.public_key().clone())).await;

        let client = RusshClient::connect_public_key(
            address,
            "cshell",
            private_key,
            PinnedHostKey::sha256(fingerprint),
        )
        .await
        .unwrap();
        let result = client.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.exit_status, 0);
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        assert!(result.stderr.is_empty());
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[test]
    fn certificate_rejects_host_type_and_mismatched_private_key() {
        let user_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let host_certificate =
            create_user_certificate(&user_key, russh::keys::ssh_key::certificate::CertType::Host);
        let host_encoded = host_certificate.to_openssh().unwrap();
        assert!(matches!(
            SshCertificate::decode_openssh(&host_encoded),
            Err(SshError::HostCertificateForUserAuthentication)
        ));

        let user_certificate =
            create_user_certificate(&user_key, russh::keys::ssh_key::certificate::CertType::User);
        let certificate =
            SshCertificate::decode_openssh(&user_certificate.to_openssh().unwrap()).unwrap();
        let other_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let other_private =
            SshPrivateKey::decode_openssh(&other_key.to_openssh(LineEnding::LF).unwrap(), None)
                .unwrap();
        assert!(matches!(
            certificate.validate_private_key(&other_private),
            Err(SshError::CertificateKeyMismatch)
        ));
    }

    #[test]
    fn encrypted_private_key_requires_matching_passphrase() {
        let key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let encrypted = key.encrypt(&mut rng(), "test-passphrase").unwrap();
        let encoded = encrypted.to_openssh(LineEnding::LF).unwrap();
        assert!(SshPrivateKey::decode_openssh(&encoded, None).is_err());
        assert!(SshPrivateKey::decode_openssh(&encoded, Some("wrong")).is_err());
        let decoded = SshPrivateKey::decode_openssh(&encoded, Some("test-passphrase")).unwrap();
        assert_eq!(
            decoded.sha256_fingerprint(),
            key.fingerprint(HashAlg::Sha256).to_string()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_russh_openssh_user_certificate_auth_round_trip() {
        let user_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let private_key =
            SshPrivateKey::decode_openssh(&user_key.to_openssh(LineEnding::LF).unwrap(), None)
                .unwrap();
        let raw_certificate =
            create_user_certificate(&user_key, russh::keys::ssh_key::certificate::CertType::User);
        let encoded_certificate = raw_certificate.to_openssh().unwrap();
        let certificate = SshCertificate::decode_openssh(&encoded_certificate).unwrap();
        assert_eq!(certificate.key_id(), "cshell-test-certificate");
        assert_eq!(certificate.valid_principals(), &["cshell".to_owned()]);
        assert!(!format!("{certificate:?}").contains(&encoded_certificate));

        let (address, fingerprint, server) =
            spawn_protocol_server_with_auth(None, Some("cshell-test-certificate".to_owned())).await;
        let client = RusshClient::connect_certificate(
            address,
            "cshell",
            private_key,
            certificate,
            PinnedHostKey::sha256(fingerprint),
        )
        .await
        .unwrap();
        let result = client.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.exit_status, 0);
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[test]
    fn agent_backend_defaults_to_auto() {
        assert_eq!(AgentBackend::default(), AgentBackend::Auto);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pageant_is_explicitly_rejected_off_windows() {
        assert!(matches!(
            super::connect_agent_backend(AgentBackend::Pageant).await,
            Err(SshError::AgentBackendUnsupported {
                backend: AgentBackend::Pageant
            })
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_russh_keyboard_interactive_challenge_pty_and_exec_round_trip() {
        let (address, fingerprint, server) = spawn_protocol_server(None).await;
        let mut challenge_count = 0_usize;
        let client = RusshClient::connect_keyboard_interactive(
            address,
            "cshell",
            PinnedHostKey::sha256(fingerprint),
            |challenge: KeyboardInteractiveChallenge| {
                challenge_count += 1;
                async move {
                    assert_eq!(challenge.name, "CShell integration");
                    assert_eq!(challenge.instructions, "Complete both prompts");
                    assert_eq!(challenge.prompts.len(), 2);
                    assert_eq!(challenge.prompts[0].text, "Verification code: ");
                    assert!(!challenge.prompts[0].echo);
                    assert_eq!(challenge.prompts[1].text, "Visible label: ");
                    assert!(challenge.prompts[1].echo);
                    Ok(vec!["654321".to_owned(), "operator".to_owned()])
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(challenge_count, 1);
        let result = client.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.exit_status, 0);
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        assert!(result.stderr.is_empty());
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_russh_agent_signature_host_key_pty_and_exec_round_trip() {
        agent_signature_round_trip(true).await;
        agent_signature_round_trip(false).await;
    }

    async fn agent_signature_round_trip(select_identity: bool) {
        let rejected_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let accepted_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let identity_fingerprint = accepted_key.fingerprint(HashAlg::Sha256).to_string();
        let (address, fingerprint, server) =
            spawn_protocol_server(Some(accepted_key.public_key().clone())).await;

        let (agent_client_stream, agent_server_stream) = tokio::io::duplex(64 * 1024);
        russh::keys::agent::server::serve(
            stream::iter([Ok::<_, std::io::Error>(agent_server_stream)]),
            (),
        )
        .await
        .unwrap();
        let mut agent = russh::keys::agent::client::AgentClient::connect(agent_client_stream);
        agent.add_identity(&rejected_key, &[]).await.unwrap();
        agent.add_identity(&accepted_key, &[]).await.unwrap();

        let (mut session, forward_routes, verified_fingerprint) =
            connect_verified(address, PinnedHostKey::sha256(fingerprint))
                .await
                .unwrap();
        authenticate_with_agent_selected(
            &mut session,
            "cshell".to_owned(),
            &mut agent,
            select_identity.then_some(identity_fingerprint.as_str()),
        )
        .await
        .unwrap();
        let client = RusshClient {
            session,
            forward_routes,
            verified_fingerprint,
        };
        let result = client.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.exit_status, 0);
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        assert!(result.stderr.is_empty());
        client.disconnect().await.unwrap();
        await_protocol_server(server).await;
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_pageant_backend_signature_host_key_pty_and_exec_round_trip() {
        if std::env::var_os("CSHELL_PAGEANT_INTEROP").is_none() {
            eprintln!("skipping real Pageant interoperability test");
            return;
        }

        let accepted_key = PrivateKey::random(&mut rng(), Algorithm::Ed25519).unwrap();
        let (address, fingerprint, server) =
            spawn_protocol_server(Some(accepted_key.public_key().clone())).await;

        let mut pageant = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match russh::keys::agent::client::AgentClient::connect_pageant().await {
                    Ok(agent) => break agent,
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        })
        .await
        .unwrap();
        pageant.add_identity(&accepted_key, &[]).await.unwrap();

        let client = RusshClient::connect_agent_with_backend(
            address,
            "cshell",
            PinnedHostKey::sha256(fingerprint),
            AgentBackend::Pageant,
        )
        .await
        .unwrap();
        let result = client.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.exit_status, 0);
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        assert!(result.stderr.is_empty());
        client.disconnect().await.unwrap();

        pageant
            .remove_identity(accepted_key.public_key())
            .await
            .unwrap();
        await_protocol_server(server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn local_forward_bridges_tcp_through_authenticated_ssh() {
        let (target, echo_server) = spawn_echo_server().await;
        let (ssh_address, fingerprint, ssh_server) = spawn_protocol_server(None).await;
        let client = Arc::new(
            RusshClient::connect_password(
                ssh_address,
                "cshell",
                "phase0",
                PinnedHostKey::sha256(fingerprint),
            )
            .await
            .unwrap(),
        );
        let forward = client
            .start_local_forward(
                "127.0.0.1:0".parse().unwrap(),
                target.ip().to_string(),
                target.port(),
                super::ForwardLimits::default(),
            )
            .await
            .unwrap();
        let mut socket =
            tokio::net::TcpStream::connect((forward.bound_address(), forward.bound_port()))
                .await
                .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut socket, b"hello")
            .await
            .unwrap();
        let mut echoed = [0_u8; 5];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut echoed)
            .await
            .unwrap();
        assert_eq!(&echoed, b"hello");
        forward.shutdown().await.unwrap();
        echo_server.await.unwrap();
        Arc::try_unwrap(client).unwrap().disconnect().await.unwrap();
        await_protocol_server(ssh_server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dynamic_forward_negotiates_socks5_and_bridges_tcp() {
        let (target, echo_server) = spawn_echo_server().await;
        let (ssh_address, fingerprint, ssh_server) = spawn_protocol_server(None).await;
        let client = Arc::new(
            RusshClient::connect_password(
                ssh_address,
                "cshell",
                "phase0",
                PinnedHostKey::sha256(fingerprint),
            )
            .await
            .unwrap(),
        );
        let forward = client
            .start_dynamic_forward(
                "127.0.0.1:0".parse().unwrap(),
                super::ForwardLimits::default(),
            )
            .await
            .unwrap();
        let mut socket =
            tokio::net::TcpStream::connect((forward.bound_address(), forward.bound_port()))
                .await
                .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut socket, &[5, 1, 0])
            .await
            .unwrap();
        let mut method = [0_u8; 2];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut method)
            .await
            .unwrap();
        assert_eq!(method, [5, 0]);
        let octets = match target.ip() {
            std::net::IpAddr::V4(address) => address.octets(),
            std::net::IpAddr::V6(_) => unreachable!(),
        };
        let mut request = vec![5, 1, 0, 1];
        request.extend_from_slice(&octets);
        request.extend_from_slice(&target.port().to_be_bytes());
        tokio::io::AsyncWriteExt::write_all(&mut socket, &request)
            .await
            .unwrap();
        let mut reply = [0_u8; 10];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut reply)
            .await
            .unwrap();
        assert_eq!(reply[1], 0);
        tokio::io::AsyncWriteExt::write_all(&mut socket, b"hello")
            .await
            .unwrap();
        let mut echoed = [0_u8; 5];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut echoed)
            .await
            .unwrap();
        assert_eq!(&echoed, b"hello");
        forward.shutdown().await.unwrap();
        echo_server.await.unwrap();
        Arc::try_unwrap(client).unwrap().disconnect().await.unwrap();
        await_protocol_server(ssh_server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn remote_forward_accepts_server_side_tcp_and_cancels_cleanly() {
        let (target, echo_server) = spawn_echo_server().await;
        let (ssh_address, fingerprint, ssh_server) = spawn_protocol_server(None).await;
        let client = Arc::new(
            RusshClient::connect_password(
                ssh_address,
                "cshell",
                "phase0",
                PinnedHostKey::sha256(fingerprint),
            )
            .await
            .unwrap(),
        );
        let forward = client
            .start_remote_forward(
                "127.0.0.1",
                0,
                super::RemoteForwardTarget {
                    host: target.ip().to_string(),
                    port: target.port(),
                },
                super::ForwardLimits::default(),
            )
            .await
            .unwrap();
        assert_ne!(forward.bound_port(), 0);
        let mut socket =
            tokio::net::TcpStream::connect((forward.bound_address(), forward.bound_port()))
                .await
                .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut socket, b"hello")
            .await
            .unwrap();
        let mut echoed = [0_u8; 5];
        tokio::io::AsyncReadExt::read_exact(&mut socket, &mut echoed)
            .await
            .unwrap();
        assert_eq!(&echoed, b"hello");
        drop(socket);
        forward.shutdown().await.unwrap();
        echo_server.await.unwrap();
        Arc::try_unwrap(client).unwrap().disconnect().await.unwrap();
        await_protocol_server(ssh_server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_hop_stream_performs_verified_ssh_handshake_at_each_hop() {
        let (target_address, target_fingerprint, target_server) = spawn_protocol_server(None).await;
        let (second_address, second_fingerprint, second_server) = spawn_protocol_server(None).await;
        let (first_address, first_fingerprint, first_server) = spawn_protocol_server(None).await;
        let first = RusshClient::connect_password(
            first_address,
            "cshell",
            "phase0",
            PinnedHostKey::sha256(first_fingerprint),
        )
        .await
        .unwrap();
        let second = RusshClient::connect_password_via(
            &first,
            second_address.ip().to_string(),
            second_address.port(),
            "cshell",
            "phase0",
            PinnedHostKey::sha256(second_fingerprint),
        )
        .await
        .unwrap();
        let target = RusshClient::connect_password_via(
            &second,
            target_address.ip().to_string(),
            target_address.port(),
            "cshell",
            "phase0",
            PinnedHostKey::sha256(target_fingerprint),
        )
        .await
        .unwrap();
        let result = target.exec_with_pty(b"phase0-probe", 24, 80).await.unwrap();
        assert_eq!(result.stdout, b"CSHELL_SSH_OK\r\n");
        target.disconnect().await.unwrap();
        second.disconnect().await.unwrap();
        first.disconnect().await.unwrap();
        await_protocol_server(target_server).await;
        await_protocol_server(second_server).await;
        await_protocol_server(first_server).await;
    }
}

#[cfg(test)]
mod keyboard_auth_tests;
#[cfg(test)]
mod openssh_mfa_tests;
