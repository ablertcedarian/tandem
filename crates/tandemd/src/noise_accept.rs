//! The Noise_IKpsk2 responder every remote route shares (M5 §3.4, §15): the relay splice
//! (`relay::splice`) and the direct listener (`direct`) both hand it a [`MessagePipe`] (one
//! Noise message per pipe message) and the psk record the client named, and get back a
//! finished session to serve with [`crate::daemon::Daemon::serve`]. The trust rules stay in one
//! place: `Daemon::serve` runs `trust::proof::first_message` before resolving a
//! `PeerInfo::Noise` peer, so a wrong psk never consumes a pairing or an invite use.

use std::time::Duration;

use tandem_wire::PeerInfo;
use tandem_wire::noise::{MessagePipe, NoiseHandshake, NoiseKeys, NoiseMessages, PskRef, prologue};

use crate::relay::DaemonIdentity;

/// Why a handshake did not finish (logged and, over the relay, sent as the CLOSE reason).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No message 1 within the timeout, or the pipe ended.
    NoHandshake,
    /// Message 1 did not decrypt (wrong `dk`, a garbage message), or message 2 could not go out.
    Handshake,
}

impl Refused {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoHandshake => "no handshake",
            Self::Handshake => "handshake",
        }
    }
}

/// Runs the responder over `pipe`. `psk` is the record's psk from
/// [`crate::trust::TrustDirectory::psk_for`]; `None` runs the handshake with a random psk
/// instead, so a client naming a record that does not exist (or is spent) sees exactly what a
/// wrong secret gives: message 2 that does not decrypt. Nothing about the daemon's records
/// leaks before the client has proven the psk. `binding` is the prologue's second part
/// (`DIRECT_BINDING` or the relay's canonical host) and `route` what the peer records for the
/// audit log.
#[allow(clippy::too_many_arguments)]
pub async fn respond<P: MessagePipe>(
    identity: &dyn DaemonIdentity,
    mut pipe: P,
    psk_ref: PskRef,
    psk: Option<[u8; 32]>,
    binding: &str,
    route: &str,
    timeout: Duration,
    dead_after: Duration,
) -> Result<(NoiseMessages<P>, PeerInfo), (P, Refused)> {
    let psk = match psk {
        Some(p) => p,
        None => match tandem_wire::noise::generate_keypair() {
            Ok((decoy, _)) => decoy,
            Err(_) => return Err((pipe, Refused::Handshake)),
        },
    };
    let keys = NoiseKeys {
        local_private: identity.x25519_private(),
        remote_public: None,
        psk,
        prologue: prologue(identity.daemon_id(), binding),
    };
    let first = tokio::time::timeout(timeout, std::future::poll_fn(|cx| pipe.poll_recv(cx))).await;
    let Ok(Ok(Some(m1))) = first else {
        return Err((pipe, Refused::NoHandshake));
    };
    let handshake = (|| {
        let mut hs = NoiseHandshake::responder(&keys)?;
        hs.read_message(&m1)?;
        let m2 = hs.write_message(&[])?;
        Ok::<_, tandem_wire::WireError>((hs, m2))
    })();
    let Ok((hs, m2)) = handshake else {
        return Err((pipe, Refused::Handshake));
    };
    pipe.consumed(m1.len());
    let Some(remote_static) = hs.remote_static() else {
        return Err((pipe, Refused::Handshake));
    };
    let handshake_hash = hs.handshake_hash();
    let ready = tokio::time::timeout(
        timeout,
        std::future::poll_fn(|cx| pipe.poll_ready(cx, m2.len())),
    )
    .await;
    if !matches!(ready, Ok(Ok(()))) || pipe.send(m2).is_err() {
        return Err((pipe, Refused::Handshake));
    }
    let flushed =
        tokio::time::timeout(timeout, std::future::poll_fn(|cx| pipe.poll_flush(cx))).await;
    if !matches!(flushed, Ok(Ok(()))) {
        return Err((pipe, Refused::Handshake));
    }
    let Ok(session) = hs.into_session() else {
        return Err((pipe, Refused::Handshake));
    };
    let peer = PeerInfo::Noise {
        remote_static,
        psk: psk_ref,
        handshake_hash,
        route: route.to_owned(),
    };
    let stream = NoiseMessages::new(pipe, session, peer.clone()).dead_after(dead_after);
    Ok((stream, peer))
}
