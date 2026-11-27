#![no_main]
use cygnusd::wire;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = wire::parse_outer(data);
    if let Some((_h, rest)) = wire::Inner::parse(data) {
        let _ = wire::Probe::parse(rest);
        let _ = wire::ProbeReply::parse(rest);
    }
    let _ = wire::InitPayload::parse(data);
    let _ = wire::share_payload_len(data);
});
