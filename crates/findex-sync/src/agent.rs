//! Agent side of the handshake: verify the Server, build the signed `Hello`.

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use findex_proto::v1::{Hello, ServerChallenge};

use crate::{PROTOCOL_VERSION, challenge_message, hello_message};

/// Checks a challenge against the Server Identity Key pinned at Enrollment.
#[must_use]
pub fn verify_challenge(pinned_server_key: &VerifyingKey, challenge: &ServerChallenge) -> bool {
    let supported = (challenge.protocol_version_min..=challenge.protocol_version_max)
        .contains(&PROTOCOL_VERSION);
    let Ok(sig) = Signature::from_slice(&challenge.server_signature) else {
        return false;
    };
    supported
        && pinned_server_key
            .verify_strict(&challenge_message(&challenge.nonce), &sig)
            .is_ok()
}

/// What an Agent installation knows about itself.
pub struct AgentIdentity<'a> {
    /// Device Credential (Ed25519), generated on the Device.
    pub device_key: &'a SigningKey,
    /// Random per installation.
    pub install_nonce: &'a [u8],
    /// Agent build, e.g. "0.1.0".
    pub agent_version: &'a str,
    /// Platform id, e.g. "linux-x64".
    pub platform: &'a str,
}

/// Builds the signed `Hello` answering `challenge`, presenting the last Session Token received.
#[must_use]
pub fn hello(
    id: &AgentIdentity<'_>,
    challenge: &ServerChallenge,
    session_token: &[u8],
    now_ns: i64,
) -> Hello {
    let signed = hello_message(&challenge.nonce, id.install_nonce, session_token);
    Hello {
        protocol_version: PROTOCOL_VERSION,
        agent_version: id.agent_version.to_owned(),
        platform: id.platform.to_owned(),
        install_nonce: id.install_nonce.to_vec(),
        agent_time_ns: now_ns,
        device_public_key: id.device_key.verifying_key().to_bytes().to_vec(),
        challenge_signature: id.device_key.sign(&signed).to_bytes().to_vec(),
        session_token: session_token.to_vec(),
    }
}

/// The `Enroll` message for a Device that isn't registered yet: the one-time `secret` from the
/// Enrollment code plus a `Hello` signed with the new Device Credential (empty Session Token).
#[must_use]
pub fn enroll(
    id: &AgentIdentity<'_>,
    challenge: &ServerChallenge,
    secret: &str,
    now_ns: i64,
) -> findex_proto::v1::Enroll {
    findex_proto::v1::Enroll {
        secret: secret.to_owned(),
        hello: Some(hello(id, challenge, &[], now_ns)),
    }
}
