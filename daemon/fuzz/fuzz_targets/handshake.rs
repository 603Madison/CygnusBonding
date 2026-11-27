#![no_main]
//! Handshake processing of arbitrary bytes (fixed keys). The fuzz input is
//! framed as a correctly sized INIT (server side) and RESP (client side) so
//! every run reaches the Noise message parsing, not just the length checks.
use cygnusd::{crypto, wire};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let sk = [7u8; 32];
    let keys = crypto::Keys { static_private: sk, static_public: crypto::public_from_private(&sk).unwrap(), psk: [0; 32] };
    // raw datagram path
    if let Some(wire::Outer::Init { sender, noise, macced, mac1 }) = wire::parse_outer(data) {
        let _ = crypto::Mac1::for_pubkey(&keys.static_public).verify(macced, mac1);
        let _ = crypto::respond(&keys, sender, noise, 1);
    }
    // framed INIT: server must reject without panicking
    let mut init = vec![0u8; wire::INIT_LEN];
    init[0] = wire::T_INIT;
    let n = data.len().min(wire::INIT_LEN - 4);
    init[4..4 + n].copy_from_slice(&data[..n]);
    if let Some(wire::Outer::Init { sender, noise, .. }) = wire::parse_outer(&init) {
        let _ = crypto::respond(&keys, sender, noise, 1);
    }
    // framed RESP against a real pending initiator
    let ck = [9u8; 32];
    let ckeys = crypto::Keys { static_private: ck, static_public: crypto::public_from_private(&ck).unwrap(), psk: [0; 32] };
    let pl = wire::InitPayload { timestamp: 1, mode: 0, fec_k: 1, fec_m: 0, version: 1, fec_flush_ms: 0, boot_id: 1 };
    if let Ok((ini, _)) = crypto::Initiator::start(&ckeys, &keys.static_public, &pl) {
        let mut resp = vec![0u8; wire::RESP_LEN];
        resp[0] = wire::T_RESP;
        let n = data.len().min(wire::RESP_LEN - 4);
        resp[4..4 + n].copy_from_slice(&data[..n]);
        if let Some(wire::Outer::Resp { sender, noise, .. }) = wire::parse_outer(&resp) {
            let _ = ini.finish(sender, noise);
        }
    }
});
