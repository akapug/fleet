use std::sync::LazyLock;

/// The packed transcript the tests read, for this crate and those that take it with `test-support`: a synthetic session of
/// 704 rows, two owner orders around 700 numbered steps and a compact boundary, packed here as one zstd frame. Made in
/// code, so no packed file is kept in the tree, where no scan of its text could read it.
pub fn packed_test_session() -> &'static [u8] {
    static PACKED: LazyLock<Vec<u8>> = LazyLock::new(|| {
        const SID: &str = "11111111-2222-4333-8444-555555555555";
        let owner = |at: &str, words: &str| format!(
            r#"{{"type":"user","turnOrigin":"human","isSidechain":false,"sessionId":"{SID}","timestamp":"2026-01-02T03:{at}Z","message":{{"role":"user","content":"{words}"}}}}"#);
        let step = |second: usize, input: usize, words: &str| format!(
            r#"{{"type":"assistant","isSidechain":false,"sessionId":"{SID}","timestamp":"2026-01-02T03:05:{second:02}Z","message":{{"role":"assistant","model":"claude-test-1","stop_reason":"end_turn","content":[{{"type":"text","text":"{words}"}}],"usage":{{"input_tokens":{input},"output_tokens":3}}}}}}"#);
        let mut rows = vec![owner("04:00", "first order: keep the blue door shut")];
        // The row numbers are primes' multiples, so the steps do not pack down to one repeated line.
        rows.extend((0..700).map(|i| step((i + 1) % 60, 1000 + i, &format!("step {i} of the synthetic run reads row {} and writes row {}", i * 7919 % 10007, i * 104_729 % 99_991))));
        rows.push(r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-01-02T03:06:00Z","compactMetadata":{"postTokens":900}}"#.to_owned());
        rows.push(owner("04:42", "second order: paint the fence green"));
        rows.push(step(43, 1234, "the fence is green"));
        let plain = rows.join("\n") + "\n";
        ruzstd::encoding::compress_to_vec(plain.as_bytes(), ruzstd::encoding::CompressionLevel::Fastest)
    });
    &PACKED
}

/// One zstd frame that holds `bytes` as they are (a raw block, so under 128 KiB): a transcript a test wrote, packed as a
/// cold-file cleaner leaves it.
pub fn stored_frame(bytes: &[u8]) -> Vec<u8> {
    assert!(bytes.len() < 128 * 1024, "{} bytes are more than one raw block holds", bytes.len());
    let head = (u32::try_from(bytes.len()).unwrap() << 3 | 1).to_le_bytes();
    [&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38], &head[..3], bytes].concat()
}
