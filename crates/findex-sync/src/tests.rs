use ed25519_dalek::SigningKey;
use findex_catalog::Catalog;
use findex_proto::v1::{
    AgentMessage, Batch, ServerChallenge, ServerMessage, VolumeAnnounce, agent_message,
    server_message,
};

use super::*;
use crate::agent::{AgentIdentity, enroll, hello, verify_challenge};

const SERVER_KEY: [u8; 32] = [7; 32];
const DEVICE_KEY: [u8; 32] = [9; 32];

fn msg(body: agent_message::Body) -> AgentMessage {
    AgentMessage {
        body: Some(body),
        stream: 0,
    }
}

fn challenge_of(m: &ServerMessage) -> Option<&ServerChallenge> {
    match &m.body {
        Some(server_message::Body::Challenge(c)) => Some(c),
        _ => None,
    }
}

struct World {
    catalog: Catalog,
    server: SigningKey,
    device: SigningKey,
}

fn world() -> Result<World, SessionError> {
    let catalog = Catalog::open_in_memory()?;
    let device = SigningKey::from_bytes(&DEVICE_KEY);
    let owner = catalog.ensure_user("alex")?;
    catalog.register_device(owner, "laptop", &device.verifying_key().to_bytes(), 1)?;
    Ok(World {
        catalog,
        server: SigningKey::from_bytes(&SERVER_KEY),
        device,
    })
}

/// Runs a handshake presenting `token`; returns the session and the token the Server handed out.
fn connect(w: &mut World, token: &[u8]) -> Result<(ServerSession, Vec<u8>), SessionError> {
    let (mut s, first) = ServerSession::start(&w.server, "0.0.0-test")?;
    let challenge = challenge_of(&first)
        .ok_or(SessionError::Unexpected("no challenge"))?
        .clone();
    assert!(verify_challenge(&w.server.verifying_key(), &challenge));
    let id = AgentIdentity {
        device_key: &w.device,
        install_nonce: b"install-1",
        agent_version: "0.0.0",
        platform: "linux-x64",
    };
    let out = s.handle(
        &mut w.catalog,
        msg(agent_message::Body::Hello(hello(&id, &challenge, token, 5))),
        10,
    )?;
    let next = match out.first().and_then(|m| m.body.as_ref()) {
        Some(server_message::Body::HelloReply(r)) => r.next_session_token.clone(),
        _ => return Err(SessionError::Unexpected("no hello reply")),
    };
    Ok((s, next))
}

#[test]
fn handshake_then_batches_are_acked() -> Result<(), SessionError> {
    let mut w = world()?;
    let (mut s, token) = connect(&mut w, b"")?;
    assert!(s.device().is_some());
    assert_eq!(token.len(), 32);
    s.handle(
        &mut w.catalog,
        msg(agent_message::Body::VolumeAnnounce(VolumeAnnounce {
            volume_id: 1,
            ..VolumeAnnounce::default()
        })),
        11,
    )?;
    let b = Batch {
        volume_id: 1,
        seq: 1,
        ..Batch::default()
    };
    for _ in 0..2 {
        // The second send is a duplicate and must be acked again.
        let out = s.handle(
            &mut w.catalog,
            msg(agent_message::Body::Batch(b.clone())),
            12,
        )?;
        assert!(matches!(
            out[0].body,
            Some(server_message::Body::BatchAck(BatchAck {
                volume_id: 1,
                seq: 1
            }))
        ));
    }
    let gap = Batch {
        volume_id: 1,
        seq: 5,
        ..Batch::default()
    };
    let out = s.handle(&mut w.catalog, msg(agent_message::Body::Batch(gap)), 13)?;
    assert!(matches!(
        out[0].body,
        Some(server_message::Body::ReconcileRequest(_))
    ));
    Ok(())
}

#[test]
fn resume_state_comes_from_the_server() -> Result<(), SessionError> {
    let mut w = world()?;
    let (mut s, token) = connect(&mut w, b"")?;
    s.handle(
        &mut w.catalog,
        msg(agent_message::Body::VolumeAnnounce(VolumeAnnounce {
            volume_id: 1,
            ..VolumeAnnounce::default()
        })),
        11,
    )?;
    let b = Batch {
        volume_id: 1,
        seq: 1,
        cursor: b"usn-42".to_vec(),
        ..Batch::default()
    };
    s.handle(&mut w.catalog, msg(agent_message::Body::Batch(b)), 12)?;
    let (_s2, _) = connect(&mut w, &token)?;
    let resume = w.catalog.resume(findex_catalog::DeviceId(1))?;
    assert_eq!(
        (resume[0].last_seq, resume[0].cursor.as_slice()),
        (1, &b"usn-42"[..])
    );
    Ok(())
}

#[test]
fn stale_token_is_refused_as_a_clone() -> Result<(), SessionError> {
    let mut w = world()?;
    let (_s, t1) = connect(&mut w, b"")?;
    let (_s2, t2) = connect(&mut w, &t1)?;
    let (_s3, _t3) = connect(&mut w, &t2)?;
    // A copy of the Device that still holds a token two rotations old:
    assert!(matches!(
        connect(&mut w, &t1),
        Err(SessionError::StaleToken)
    ));
    Ok(())
}

#[test]
fn agent_that_lost_new_tokens_keeps_its_fallback_until_it_saves_one() -> Result<(), SessionError> {
    let mut w = world()?;
    let (_s, t1) = connect(&mut w, b"")?;
    let (_s2, _lost) = connect(&mut w, &t1)?; // the reply never arrived
    let (_s3, _lost2) = connect(&mut w, &t1)?; // nor this one: t1 still works
    let (_s4, t4) = connect(&mut w, &t1)?; // this reply arrived and was saved
    connect(&mut w, &t4)?; // presenting the current token retires t1
    assert!(matches!(
        connect(&mut w, &t1),
        Err(SessionError::StaleToken)
    ));
    Ok(())
}

#[test]
fn wrong_key_bad_signature_and_revocation_are_refused() -> Result<(), SessionError> {
    let mut w = world()?;
    // An unenrolled key.
    w.device = SigningKey::from_bytes(&[3; 32]);
    assert!(matches!(
        connect(&mut w, b""),
        Err(SessionError::UnknownDevice)
    ));

    // A tampered signature.
    let mut w = world()?;
    let (mut s, first) = ServerSession::start(&w.server, "t")?;
    let challenge = challenge_of(&first)
        .ok_or(SessionError::Unexpected("no challenge"))?
        .clone();
    let id = AgentIdentity {
        device_key: &w.device,
        install_nonce: b"n",
        agent_version: "0",
        platform: "p",
    };
    let mut h = hello(&id, &challenge, b"", 0);
    h.install_nonce = b"other".to_vec();
    assert!(matches!(
        s.handle(&mut w.catalog, msg(agent_message::Body::Hello(h)), 1),
        Err(SessionError::BadSignature)
    ));

    // A revoked Device.
    let mut w = world()?;
    w.catalog.revoke_device(findex_catalog::DeviceId(1))?;
    assert!(matches!(
        connect(&mut w, b""),
        Err(SessionError::UnknownDevice)
    ));
    Ok(())
}

#[test]
fn agent_rejects_a_server_with_another_key() -> Result<(), SessionError> {
    let w = world()?;
    let (_s, first) = ServerSession::start(&w.server, "t")?;
    let challenge = challenge_of(&first).ok_or(SessionError::Unexpected("no challenge"))?;
    let impostor = SigningKey::from_bytes(&[1; 32]).verifying_key();
    assert!(!verify_challenge(&impostor, challenge));
    Ok(())
}

#[test]
fn nothing_but_hello_before_authentication() -> Result<(), SessionError> {
    let mut w = world()?;
    let (mut s, _) = ServerSession::start(&w.server, "t")?;
    let b = Batch {
        volume_id: 1,
        seq: 1,
        ..Batch::default()
    };
    assert!(matches!(
        s.handle(&mut w.catalog, msg(agent_message::Body::Batch(b)), 1),
        Err(SessionError::Unexpected(_))
    ));
    Ok(())
}

fn enroll_with(
    w: &mut World,
    key: &SigningKey,
    secret: &str,
    tamper: bool,
) -> Result<Vec<ServerMessage>, SessionError> {
    let (mut s, first) = ServerSession::start(&w.server, "t")?;
    let challenge = challenge_of(&first)
        .ok_or(SessionError::Unexpected("no challenge"))?
        .clone();
    let id = AgentIdentity {
        device_key: key,
        install_nonce: b"new",
        agent_version: "0",
        platform: "p",
    };
    let mut e = enroll(&id, &challenge, secret, 1);
    if tamper && let Some(h) = e.hello.as_mut() {
        h.install_nonce = b"tampered".to_vec();
    }
    s.handle(&mut w.catalog, msg(agent_message::Body::Enroll(e)), 2)
}

#[test]
fn enrollment_code_registers_once_and_survives_bad_requests() -> Result<(), SessionError> {
    use sha2::{Digest as _, Sha256};
    let mut w = world()?;
    let owner = w.catalog.ensure_user("alex")?;
    let secret = "a1b2c3";
    w.catalog
        .add_enrollment(owner, "phone", &Sha256::digest(secret.as_bytes()), i64::MAX)?;
    let phone = SigningKey::from_bytes(&[4; 32]);

    // A tampered request is refused before the code is touched…
    assert!(matches!(
        enroll_with(&mut w, &phone, secret, true),
        Err(SessionError::BadSignature)
    ));
    // …so the real Device can still use it, and gets a normal HelloReply.
    let out = enroll_with(&mut w, &phone, secret, false)?;
    assert!(matches!(
        out[0].body,
        Some(server_message::Body::HelloReply(_))
    ));
    assert!(
        w.catalog
            .device_by_key(&phone.verifying_key().to_bytes())?
            .is_some_and(|d| d.owner_id == owner)
    );

    // The code works once.
    let other = SigningKey::from_bytes(&[5; 32]);
    assert!(matches!(
        enroll_with(&mut w, &other, secret, false),
        Err(SessionError::EnrollmentRefused)
    ));
    assert!(matches!(
        enroll_with(&mut w, &other, "wrong", false),
        Err(SessionError::EnrollmentRefused)
    ));
    Ok(())
}
