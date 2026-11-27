//! Crypto: no custom primitives or constructions.
//!
//! * Handshake: Noise `IKpsk2_25519_ChaChaPoly_BLAKE2s` (the same pattern
//!   WireGuard uses) via the `snow` crate. The client (initiator) knows the
//!   server's static key; the server only accepts configured client keys.
//!   Message 1 carries a strictly increasing timestamp (replay protection).
//! * Transport: snow's `StatelessTransportState`, i.e. standard Noise
//!   transport messages (ChaCha20-Poly1305 via `ring`) with the nonce
//!   carried explicitly in the packet header, so packets may arrive out of
//!   order or be duplicated across links (same approach as WireGuard).
//! * mac1 on handshake messages (BLAKE2s keyed MAC, WireGuard construction)
//!   lets the server drop unauthenticated junk before doing any DH.

use crate::replay::Window;
use crate::wire;
use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use blake2::digest::{Mac, consts::U16};
use blake2::{Blake2s256, Blake2sMac, Digest};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

pub const NOISE_PARAMS: &str = "Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";
pub const PROLOGUE: &[u8] = b"cygnus-bond v1";

pub const REKEY_AFTER_SECS: u64 = 120;
pub const REJECT_AFTER_SECS: u64 = 180;
pub const REKEY_AFTER_MSGS: u64 = 1 << 60;
pub const REJECT_AFTER_MSGS: u64 = u64::MAX - (1 << 13);

pub fn b64d(s: &str) -> Result<[u8; 32]> {
    let v = base64::engine::general_purpose::STANDARD
        .decode(s.trim())
        .map_err(|e| anyhow!("bad base64 key: {e}"))?;
    v.try_into().map_err(|_| anyhow!("key must be 32 bytes"))
}
pub fn b64e(k: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(k)
}

pub fn generate_keypair() -> Result<([u8; 32], [u8; 32])> {
    let b = snow::Builder::new(NOISE_PARAMS.parse()?);
    let kp = b.generate_keypair()?;
    Ok((
        kp.private.try_into().unwrap(),
        kp.public.try_into().unwrap(),
    ))
}

pub fn public_from_private(private: &[u8; 32]) -> Result<[u8; 32]> {
    // X25519 public key = clamped scalar * basepoint (RFC 7748). Uses the
    // same curve25519-dalek crate that snow uses for its DH.
    Ok(curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(*private).to_bytes())
}

fn mac1_key(pubkey: &[u8; 32]) -> [u8; 32] {
    let mut h = Blake2s256::new();
    Digest::update(&mut h, b"mac1----");
    Digest::update(&mut h, pubkey);
    h.finalize().into()
}

pub struct Mac1 {
    key: [u8; 32],
}
impl Mac1 {
    pub fn for_pubkey(pubkey: &[u8; 32]) -> Self {
        Mac1 {
            key: mac1_key(pubkey),
        }
    }
    pub fn compute(&self, msg: &[u8]) -> [u8; 16] {
        let mut m = <Blake2sMac<U16> as blake2::digest::KeyInit>::new_from_slice(&self.key)
            .expect("key len");
        Mac::update(&mut m, msg);
        m.finalize().into_bytes().into()
    }
    pub fn verify(&self, msg: &[u8], tag: &[u8]) -> bool {
        let mut m = <Blake2sMac<U16> as blake2::digest::KeyInit>::new_from_slice(&self.key)
            .expect("key len");
        Mac::update(&mut m, msg);
        m.verify_slice(tag).is_ok()
    }
}

pub fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b).expect("rng");
    u32::from_le_bytes(b)
}

/// An established transport session (one per handshake).
pub struct Session {
    pub local_index: u32,
    pub remote_index: u32,
    ts: snow::StatelessTransportState,
    tx_counter: AtomicU64,
    replay: Mutex<Window>,
    pub born: Instant,
    /// responder side: becomes true when the first transport packet is
    /// received under this session (key confirmation)
    pub confirmed: AtomicBool,
}

thread_local! {
    static SCRATCH: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0u8; 65536]);
}

impl Session {
    pub fn new(local_index: u32, remote_index: u32, ts: snow::StatelessTransportState) -> Self {
        Session {
            local_index,
            remote_index,
            ts,
            tx_counter: AtomicU64::new(0),
            replay: Mutex::new(Window::new(16)),
            born: Instant::now(),
            confirmed: AtomicBool::new(false),
        }
    }

    pub fn needs_rekey(&self) -> bool {
        self.born.elapsed().as_secs() >= REKEY_AFTER_SECS
            || self.tx_counter.load(Ordering::Relaxed) >= REKEY_AFTER_MSGS
    }
    pub fn expired(&self) -> bool {
        self.born.elapsed().as_secs() >= REJECT_AFTER_SECS
    }

    /// Encrypt in place. `buf[OUTER_HDR..OUTER_HDR+pt_len]` holds the inner
    /// plaintext; `buf` must have TAG spare bytes after it. Returns the full
    /// datagram length.
    pub fn seal(&self, buf: &mut [u8], pt_len: usize) -> Result<usize> {
        let c = self.tx_counter.fetch_add(1, Ordering::Relaxed);
        if c >= REJECT_AFTER_MSGS {
            bail!("counter exhausted");
        }
        wire::write_data_outer(buf, self.remote_index, c);
        SCRATCH.with(|sc| {
            let mut sc = sc.borrow_mut();
            sc[..pt_len].copy_from_slice(&buf[wire::OUTER_HDR..wire::OUTER_HDR + pt_len]);
            let n = self
                .ts
                .write_message(c, &sc[..pt_len], &mut buf[wire::OUTER_HDR..])
                .map_err(|_| anyhow!("seal"))?;
            Ok(wire::OUTER_HDR + n)
        })
    }

    /// Cheap pre-check before spending CPU on decryption (drops duplicate
    /// copies in DUPLICATE mode and replays).
    pub fn replay_check(&self, counter: u64) -> bool {
        self.replay.lock().unwrap().check(counter)
    }

    /// Decrypt in place; on success marks the counter as seen and returns
    /// the plaintext slice. Returns None for forgeries and replays.
    pub fn open<'a>(&self, counter: u64, pkt: &'a mut [u8]) -> Option<&'a mut [u8]> {
        if counter >= REJECT_AFTER_MSGS || !self.replay_check(counter) {
            return None;
        }
        let n = SCRATCH.with(|sc| {
            let mut sc = sc.borrow_mut();
            let n = self
                .ts
                .read_message(counter, &pkt[wire::OUTER_HDR..], &mut sc[..])
                .ok()?;
            pkt[wire::OUTER_HDR..wire::OUTER_HDR + n].copy_from_slice(&sc[..n]);
            Some(n)
        })?;
        if !self.replay.lock().unwrap().update(counter) {
            return None; // lost a race with another copy
        }
        Some(&mut pkt[wire::OUTER_HDR..wire::OUTER_HDR + n])
    }
}

/// Client side of the handshake.
pub struct Initiator {
    hs: snow::HandshakeState,
    pub local_index: u32,
    pub sent_at: Instant,
}

pub struct Keys {
    pub static_private: [u8; 32],
    pub static_public: [u8; 32],
    pub psk: [u8; 32],
}

impl Initiator {
    pub fn start(
        keys: &Keys,
        server_pub: &[u8; 32],
        payload: &wire::InitPayload,
    ) -> Result<(Initiator, Vec<u8>)> {
        let mut hs = snow::Builder::new(NOISE_PARAMS.parse()?)
            .local_private_key(&keys.static_private)?
            .remote_public_key(server_pub)?
            .psk(2, &keys.psk)?
            .prologue(PROLOGUE)?
            .build_initiator()?;
        let idx = random_u32();
        let mut msg = vec![0u8; wire::INIT_LEN];
        msg[0] = wire::T_INIT;
        msg[4..8].copy_from_slice(&idx.to_le_bytes());
        let n = hs.write_message(&payload.to_bytes(), &mut msg[8..8 + wire::NOISE_INIT_LEN])?;
        if n != wire::NOISE_INIT_LEN {
            bail!("unexpected noise init len {n}");
        }
        let split = wire::INIT_LEN - wire::MAC_LEN;
        let mac = Mac1::for_pubkey(server_pub).compute(&msg[..split]);
        msg[split..].copy_from_slice(&mac);
        Ok((
            Initiator {
                hs,
                local_index: idx,
                sent_at: Instant::now(),
            },
            msg,
        ))
    }

    /// Process the server's response. Caller already checked mac1 with
    /// our own public key and matched `receiver == local_index`.
    /// Returns the session and the server's boot id.
    pub fn finish(mut self, sender: u32, noise: &[u8]) -> Result<(Session, u32)> {
        let mut pl = [0u8; 64];
        let n = self.hs.read_message(noise, &mut pl)?;
        if n != wire::RESP_PAYLOAD_LEN {
            bail!("bad resp payload");
        }
        if !self.hs.is_handshake_finished() {
            bail!("handshake not finished");
        }
        let boot = u32::from_le_bytes(pl[4..8].try_into().unwrap());
        Ok((
            Session::new(
                self.local_index,
                sender,
                self.hs.into_stateless_transport_mode()?,
            ),
            boot,
        ))
    }
}

/// Server side: verify and answer message 1. Returns the new session, the
/// client's static key, the decrypted init payload and the response bytes.
pub fn respond(
    keys: &Keys,
    sender: u32,
    noise: &[u8],
    boot_id: u32,
) -> Result<(Session, [u8; 32], wire::InitPayload, Vec<u8>)> {
    let mut hs = snow::Builder::new(NOISE_PARAMS.parse()?)
        .local_private_key(&keys.static_private)?
        .psk(2, &keys.psk)?
        .prologue(PROLOGUE)?
        .build_responder()?;
    let mut pl = [0u8; 64];
    let n = hs.read_message(noise, &mut pl)?;
    let payload = wire::InitPayload::parse(&pl[..n]).ok_or_else(|| anyhow!("bad init payload"))?;
    let rs: [u8; 32] = hs
        .get_remote_static()
        .ok_or_else(|| anyhow!("no remote static"))?
        .try_into()
        .map_err(|_| anyhow!("bad remote static"))?;
    let idx = random_u32();
    let mut msg = vec![0u8; wire::RESP_LEN];
    msg[0] = wire::T_RESP;
    msg[4..8].copy_from_slice(&idx.to_le_bytes());
    msg[8..12].copy_from_slice(&sender.to_le_bytes());
    let mut rpl = [wire::PROTO_VERSION, 0, 0, 0, 0, 0, 0, 0];
    rpl[4..8].copy_from_slice(&boot_id.to_le_bytes());
    let n = hs.write_message(&rpl, &mut msg[12..12 + wire::NOISE_RESP_LEN])?;
    if n != wire::NOISE_RESP_LEN {
        bail!("unexpected noise resp len {n}");
    }
    let split = wire::RESP_LEN - wire::MAC_LEN;
    let mac = Mac1::for_pubkey(&rs).compute(&msg[..split]);
    msg[split..].copy_from_slice(&mac);
    Ok((
        Session::new(idx, sender, hs.into_stateless_transport_mode()?),
        rs,
        payload,
        msg,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Keys {
        let (p, q) = generate_keypair().unwrap();
        Keys {
            static_private: p,
            static_public: q,
            psk: [7u8; 32],
        }
    }

    #[test]
    fn pubkey_derivation() {
        let (p, q) = generate_keypair().unwrap();
        assert_eq!(public_from_private(&p).unwrap(), q);
    }

    #[test]
    fn handshake_and_transport() {
        let c = keys();
        let s = keys();
        let pl = wire::InitPayload {
            timestamp: 1,
            mode: 1,
            fec_k: 2,
            fec_m: 1,
            version: 1,
            fec_flush_ms: 2,
            boot_id: 1,
        };
        let (ini, m1) = Initiator::start(&c, &s.static_public, &pl).unwrap();
        let wire::Outer::Init {
            sender,
            noise,
            macced,
            mac1,
        } = wire::parse_outer(&m1).unwrap()
        else {
            panic!()
        };
        assert!(Mac1::for_pubkey(&s.static_public).verify(macced, mac1));
        assert!(!Mac1::for_pubkey(&c.static_public).verify(macced, mac1));
        let (ss, rs, got, m2) = respond(&s, sender, noise, 9).unwrap();
        assert_eq!(rs, c.static_public);
        assert_eq!(got, pl);
        let wire::Outer::Resp {
            sender: s2,
            receiver,
            noise,
            macced,
            mac1,
        } = wire::parse_outer(&m2).unwrap()
        else {
            panic!()
        };
        assert_eq!(receiver, ini.local_index);
        assert!(Mac1::for_pubkey(&c.static_public).verify(macced, mac1));
        let (cs, boot) = ini.finish(s2, noise).unwrap();
        assert_eq!(boot, 9);

        // client -> server
        let mut buf = vec![0u8; 100];
        buf[wire::OUTER_HDR..wire::OUTER_HDR + 30].fill(0xAB);
        let n = cs.seal(&mut buf, 30).unwrap();
        let mut copy = buf[..n].to_vec();
        let wire::Outer::Data { receiver, counter } = wire::parse_outer(&buf[..n]).unwrap() else {
            panic!()
        };
        assert_eq!(receiver, ss.local_index);
        let pt = ss.open(counter, &mut buf[..n]).unwrap();
        assert_eq!(pt, &[0xAB; 30][..]);
        // duplicate copy is rejected (dedup) without decryption
        assert!(!ss.replay_check(counter));
        assert!(ss.open(counter, &mut copy).is_none());
        // tampering fails
        let mut buf2 = vec![0u8; 100];
        let n = cs.seal(&mut buf2, 30).unwrap();
        buf2[20] ^= 1;
        let c2 = u64::from_le_bytes(buf2[8..16].try_into().unwrap());
        assert!(ss.open(c2, &mut buf2[..n]).is_none());
        // server -> client
        let mut buf3 = vec![0u8; 100];
        let n = ss.seal(&mut buf3, 30).unwrap();
        assert!(cs.open(0, &mut buf3[..n]).is_some());
    }

    #[test]
    fn wrong_psk_fails() {
        let c = keys();
        let mut s = keys();
        let pl = wire::InitPayload {
            timestamp: 1,
            mode: 0,
            fec_k: 1,
            fec_m: 0,
            version: 1,
            fec_flush_ms: 0,
            boot_id: 1,
        };
        let (ini, m1) = Initiator::start(&c, &s.static_public, &pl).unwrap();
        s.psk = [8u8; 32];
        let wire::Outer::Init { sender, noise, .. } = wire::parse_outer(&m1).unwrap() else {
            panic!()
        };
        // psk2: the PSK is mixed in at the end of message 2, so a mismatch
        // is detected by the initiator when it reads the response.
        let (_, _, _, m2) = respond(&s, sender, noise, 9).unwrap();
        let wire::Outer::Resp { sender, noise, .. } = wire::parse_outer(&m2).unwrap() else {
            panic!()
        };
        assert!(ini.finish(sender, noise).is_err());
    }
}
