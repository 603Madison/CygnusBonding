#![no_main]
//! Decrypted-plaintext handling: drive FEC decoder + reorder buffer with an
//! arbitrary sequence of inner packets (what an authenticated but malicious
//! or buggy peer could send).
use cygnusd::{fec, reorder, wire};
use libfuzzer_sys::fuzz_target;
use std::time::{Duration, Instant};

fuzz_target!(|data: &[u8]| {
    let t0 = Instant::now();
    let mut d = fec::Decoder::new();
    let mut ro = reorder::Reorder::new(true, 3, 100, t0);
    let mut sink = |_p: &[u8]| {};
    for (i, chunk) in data.chunks(64).enumerate() {
        let now = t0 + Duration::from_millis(i as u64);
        if let Some((h, body)) = wire::Inner::parse(chunk) {
            match h.kind {
                wire::K_DATA => {
                    ro.observe(h.link as usize, h.seq, h.send_ts, now);
                    if h.fec_k > 0 {
                        d.add_data(h.seq, h.fec_idx, h.fec_k, h.fec_m, body, now);
                    }
                    ro.push(h.seq, body.to_vec(), now, &mut sink);
                }
                wire::K_PARITY => {
                    for (s, p) in d.add_parity(h.seq, h.fec_idx, h.fec_k, h.fec_m, body, now) {
                        ro.push(s, p, now, &mut sink);
                    }
                }
                _ => {}
            }
        }
        ro.tick(now, &mut sink);
    }
});
