//! The Session state machine, independent of the transport.
//!
//! Server side ([`ServerSession`]): send a [`ServerChallenge`] signed with the Server Identity
//! Key, verify the Agent's signed `Hello` (known, unrevoked Device Credential, current rolling
//! Session Token, supported protocol version), rotate the token, reply with the
//! Server-authoritative resume state, then apply Volume announcements, Batches and Reconciles to
//! the [`Catalog`]. Agent side ([`agent`]): verify the challenge against the pinned Server key
//! and sign the `Hello`.
//!
//! Signatures cover domain-separated, length-prefixed messages ([`challenge_message`],
//! [`hello_message`]), so a signature from one context can't be replayed in another.

pub mod agent;

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use findex_catalog::{ApplyOutcome, Catalog, CatalogError, DeviceId, EnrollOutcome};
use findex_proto::v1::{
    AgentMessage, BatchAck, Enroll, Error as WireError, Hello, HelloReply, Pong, ReconcileRequest,
    ServerChallenge, ServerMessage, VolumeResume, agent_message, server_message,
};
use sha2::{Digest as _, Sha256};

/// Protocol versions this build speaks.
pub const PROTOCOL_VERSION: u32 = 1;
const NONCE_LEN: usize = 32;

/// Why a Session ended or a message was refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// The OS random source failed.
    #[error("random source: {0}")]
    Random(String),
    /// The Device Credential is unknown or revoked.
    #[error("unknown or revoked device credential")]
    UnknownDevice,
    /// The Hello signature didn't verify.
    #[error("bad hello signature")]
    BadSignature,
    /// The Session Token is stale: a cloned or restored Device.
    #[error("stale session token (cloned or restored device)")]
    StaleToken,
    /// The Enrollment code is unknown, used or expired.
    #[error("enrollment code refused (unknown, used or expired)")]
    EnrollmentRefused,
    /// No protocol version in common.
    #[error("unsupported protocol version {0}")]
    Version(u32),
    /// A message arrived that the current state doesn't allow.
    #[error("unexpected message in state {0}")]
    Unexpected(&'static str),
    /// The Catalog failed.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
}

/// Bytes the Server signs: `"findex/v1/challenge" ‖ len ‖ nonce`.
#[must_use]
pub fn challenge_message(nonce: &[u8]) -> Vec<u8> {
    framed(b"findex/v1/challenge", &[nonce])
}

/// Bytes the Agent signs: `"findex/v1/hello" ‖ len ‖ nonce ‖ len ‖ install_nonce ‖ len ‖ token`.
#[must_use]
pub fn hello_message(
    challenge_nonce: &[u8],
    install_nonce: &[u8],
    session_token: &[u8],
) -> Vec<u8> {
    framed(
        b"findex/v1/hello",
        &[challenge_nonce, install_nonce, session_token],
    )
}

fn framed(domain: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut out = domain.to_vec();
    for p in parts {
        out.extend_from_slice(&u64::try_from(p.len()).unwrap_or(u64::MAX).to_le_bytes());
        out.extend_from_slice(p);
    }
    out
}

fn random<const N: usize>() -> Result<[u8; N], SessionError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| SessionError::Random(e.to_string()))?;
    Ok(b)
}

enum State {
    AwaitHello { nonce: [u8; NONCE_LEN] },
    Active { device: DeviceId },
}

/// One Agent Session on the Server.
pub struct ServerSession {
    state: State,
    server_version: String,
    install_nonce: Vec<u8>,
}

fn reply(body: server_message::Body) -> ServerMessage {
    ServerMessage {
        body: Some(body),
        stream: 0,
    }
}

impl ServerSession {
    /// Starts a Session and returns the challenge to send first.
    ///
    /// # Errors
    /// [`SessionError::Random`] when no randomness is available.
    pub fn start(
        server_key: &SigningKey,
        server_version: &str,
    ) -> Result<(Self, ServerMessage), SessionError> {
        let nonce = random::<NONCE_LEN>()?;
        let challenge = ServerChallenge {
            nonce: nonce.to_vec(),
            server_signature: server_key
                .sign(&challenge_message(&nonce))
                .to_bytes()
                .to_vec(),
            protocol_version_min: PROTOCOL_VERSION,
            protocol_version_max: PROTOCOL_VERSION,
        };
        let session = Self {
            state: State::AwaitHello { nonce },
            server_version: server_version.to_owned(),
            install_nonce: Vec::new(),
        };
        Ok((session, reply(server_message::Body::Challenge(challenge))))
    }

    /// The Install Nonce the authenticated Agent presented.
    #[must_use]
    pub fn install_nonce(&self) -> &[u8] {
        &self.install_nonce
    }

    /// The authenticated Device, once the Hello was accepted.
    #[must_use]
    pub fn device(&self) -> Option<DeviceId> {
        match self.state {
            State::Active { device } => Some(device),
            State::AwaitHello { .. } => None,
        }
    }

    /// Handles one Agent message and returns the replies to send. An `Err` ends the Session; the
    /// caller should send [`fatal_error`] for it and close.
    ///
    /// # Errors
    /// See [`SessionError`].
    pub fn handle(
        &mut self,
        catalog: &mut Catalog,
        msg: AgentMessage,
        now_ns: i64,
    ) -> Result<Vec<ServerMessage>, SessionError> {
        use agent_message::Body;
        let Some(body) = msg.body else {
            return Ok(Vec::new()); // unknown message type from a newer Agent: ignore
        };
        match (&self.state, body) {
            (State::AwaitHello { nonce }, Body::Hello(hello)) => {
                let nonce = *nonce;
                self.accept_hello(catalog, &nonce, &hello, now_ns)
            }
            (State::AwaitHello { nonce }, Body::Enroll(enroll)) => {
                let nonce = *nonce;
                self.enroll(catalog, &nonce, &enroll, now_ns)
            }
            (State::AwaitHello { .. }, _) => Err(SessionError::Unexpected("awaiting hello")),
            (State::Active { .. }, Body::Hello(_)) => Err(SessionError::Unexpected("active")),
            (State::Active { device }, body) => active(catalog, *device, body, now_ns),
        }
    }

    /// Registers a new Device from a one-time Enrollment code, then continues as its first Hello.
    /// The signature is checked *before* the code is redeemed, so a bad request can't burn it.
    fn enroll(
        &mut self,
        catalog: &mut Catalog,
        nonce: &[u8],
        enroll: &Enroll,
        now_ns: i64,
    ) -> Result<Vec<ServerMessage>, SessionError> {
        let hello = enroll
            .hello
            .as_ref()
            .ok_or(SessionError::Unexpected("enroll without hello"))?;
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(SessionError::Version(hello.protocol_version));
        }
        verify_hello(nonce, hello)?;
        let secret_hash = Sha256::digest(enroll.secret.as_bytes()).to_vec();
        match catalog.redeem_enrollment(&secret_hash, &hello.device_public_key, now_ns)? {
            EnrollOutcome::Enrolled(device) => {
                tracing::info!(device = device.0, "device enrolled");
                self.accept_hello(catalog, nonce, hello, now_ns)
            }
            _ => Err(SessionError::EnrollmentRefused),
        }
    }

    fn accept_hello(
        &mut self,
        catalog: &mut Catalog,
        nonce: &[u8],
        hello: &Hello,
        now_ns: i64,
    ) -> Result<Vec<ServerMessage>, SessionError> {
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(SessionError::Version(hello.protocol_version));
        }
        let device = catalog
            .device_by_key(&hello.device_public_key)?
            .filter(|d| !d.revoked)
            .ok_or(SessionError::UnknownDevice)?;
        verify_hello(nonce, hello)?;
        let current = device.session_token.unwrap_or_default();
        // The previous token is accepted too: the Agent may have crashed after the Server rotated
        // the token but before it saved the new one. Accepting rotates again, so the previous
        // token stays the only fallback; anything older is a clone or a restored image.
        let previous = device.prev_session_token.filter(|p| !p.is_empty());
        if hello.session_token != current
            && previous.as_deref() != Some(hello.session_token.as_slice())
        {
            tracing::warn!(
                device = device.id.0,
                "stale session token: cloned or restored device"
            );
            return Err(SessionError::StaleToken);
        }
        let next = random::<32>()?;
        catalog.accept_session(
            device.id,
            &hello.session_token,
            &next,
            &hello.install_nonce,
            now_ns,
        )?;
        catalog.set_agent_info(device.id, &hello.agent_version, &hello.platform)?;
        let volumes = catalog
            .resume(device.id)?
            .into_iter()
            .map(|v| VolumeResume {
                volume_id: v.volume_id,
                cursor: v.cursor,
                last_seq: v.last_seq,
            })
            .collect();
        self.state = State::Active { device: device.id };
        self.install_nonce.clone_from(&hello.install_nonce);
        Ok(vec![reply(server_message::Body::HelloReply(HelloReply {
            protocol_version: PROTOCOL_VERSION,
            volumes,
            policy: None,
            server_version: self.server_version.clone(),
            next_session_token: next.to_vec(),
        }))])
    }
}

fn active(
    catalog: &mut Catalog,
    device: DeviceId,
    body: agent_message::Body,
    now_ns: i64,
) -> Result<Vec<ServerMessage>, SessionError> {
    use agent_message::Body;
    Ok(match body {
        Body::VolumeAnnounce(v) => {
            catalog.announce_volume(device, &v)?;
            Vec::new()
        }
        Body::Disks(d) => {
            catalog.announce_disks(device, &d.disks)?;
            Vec::new()
        }
        Body::Batch(b) => match catalog.apply_batch(device, &b)? {
            ApplyOutcome::Applied { .. } | ApplyOutcome::Duplicate => {
                vec![reply(server_message::Body::BatchAck(BatchAck {
                    volume_id: b.volume_id,
                    seq: b.seq,
                }))]
            }
            ApplyOutcome::Gap { .. } => vec![reply(server_message::Body::ReconcileRequest(
                ReconcileRequest {
                    volume_id: b.volume_id,
                    scope_local_id: 0,
                },
            ))],
        },
        Body::ReconcileBegin(r) => {
            catalog.reconcile_begin(device, r.volume_id, r.epoch)?;
            Vec::new()
        }
        Body::ReconcileEnd(r) => {
            catalog.reconcile_end(device, r.volume_id, r.epoch, r.complete)?;
            Vec::new()
        }
        Body::PushEndpoint(p) => {
            // Only plain http(s) URLs of sane length: the Server will POST to it.
            let url = p.url.trim();
            let ok =
                (url.starts_with("https://") || url.starts_with("http://")) && url.len() <= 512;
            catalog.set_push_endpoint(device, ok.then_some(url))?;
            Vec::new()
        }
        Body::Ping(_) => vec![reply(server_message::Body::Pong(Pong {
            server_time_ns: now_ns,
        }))],
        // Handled elsewhere or informational for now.
        _ => Vec::new(),
    })
}

/// Checks that `hello` is signed, over this Session's challenge, by the key it presents.
fn verify_hello(nonce: &[u8], hello: &Hello) -> Result<(), SessionError> {
    let key_bytes: [u8; 32] = hello
        .device_public_key
        .as_slice()
        .try_into()
        .map_err(|_| SessionError::UnknownDevice)?;
    let key = VerifyingKey::from_bytes(&key_bytes).map_err(|_| SessionError::UnknownDevice)?;
    let signature = Signature::from_slice(&hello.challenge_signature)
        .map_err(|_| SessionError::BadSignature)?;
    let signed = hello_message(nonce, &hello.install_nonce, &hello.session_token);
    key.verify_strict(&signed, &signature)
        .map_err(|_| SessionError::BadSignature)
}

/// The message to send before closing a Session because of `err`.
#[must_use]
pub fn fatal_error(err: &SessionError) -> ServerMessage {
    reply(server_message::Body::Error(WireError {
        code: 1,
        message: err.to_string(),
        fatal: true,
    }))
}

#[cfg(test)]
mod tests;
