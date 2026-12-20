//! TikTok web request signing: X-Dynosaur + X-Gnarly.
//!
//! Ported from sangzun-han/Tiktok-Api `src/signer/tiktok-sign.ts` (webmssdk
//! 5.3.2 / 2.0.0.561), with the version strings bumped to what tiktok.com
//! serves live: webmssdk 5.3.3 / 1.0.0.422.

use md5::{Digest, Md5};
use rand::random;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SDK_VERSION: &str = "5.3.3";
pub const SCM_VERSION: &str = "1.0.0.422";

const MASK32: u32 = 0xffff_ffff;
const ENVELOPE_TAG: u8 = 0x4b;
const ALPHABET: &[u8; 64] = b"u09tbS3UvgDEe6r-ZVMXzLpsAohTn7mdINQlW412GqBjfYiyk8JORCF5/xKHwacP";
const CHACHA_INIT: [u32; 4] = [1196819126, 600974999, 3863347763, 1451689750];

// Values below match tokens emitted by the live webmssdk 5.3.3 / 1.0.0.422
// bundle, decoded from two browser captures and checked field by field.
const ENV_CODE: u32 = 65;
const UB_CODE: u32 = 14;
const VM_STATE_HASH: u32 = 0x811c_9dc4;
const CANVAS_HASH: &str = "1555365874";
const CANVAS_HASH_NUM: u32 = 1_555_365_874;
const PAGE: &str = "www.tiktok.com/foryou";
const SEQUENCE: u32 = 5;
// Extra constant folded into both X-Gnarly checksums; present in both captures.
const GNARLY_CHECKSUM_SALT: u32 = 0xa34b_000d;
// GET with no body reports this placeholder instead of the MD5 of an empty string.
const EMPTY_BODY_MD5: &str = "ffffffffffffffffffffffffffffffff";

// [xor_base, add_base, pre_xor, rotate, post_add]
const ENCODER_A: (u32, u32, Option<u32>, u32, u32) = (103, 1, None, 2, 1);
const ENCODER_B: (u32, u32, Option<u32>, u32, u32) = (102, 0, Some(165), 1, 0);

pub struct Versions {
    pub sdk: String,
    pub scm: String,
}

impl Default for Versions {
    fn default() -> Self {
        Self {
            sdk: std::env::var("TIKTOK_SIGNER_SDK_VERSION").unwrap_or_else(|_| SDK_VERSION.into()),
            scm: std::env::var("TIKTOK_SIGNER_SCM_VERSION").unwrap_or_else(|_| SCM_VERSION.into()),
        }
    }
}

fn md5_hex(input: &[u8]) -> String {
    let digest = Md5::digest(input);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn escape_component(text: &str) -> String {
    // Matches the site's URLSearchParams output: only RFC 3986 unreserved
    // characters stay literal, everything else (commas, slashes, parens,
    // semicolons, colons) is percent-encoded.
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn encode_query(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", escape_component(k), escape_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn hash_state(text: &str) -> u32 {
    let mut value: u32 = 2166136260;
    for byte in text.as_bytes() {
        let step = (value ^ *byte as u32).wrapping_mul(16777619);
        value = step.wrapping_add(step.wrapping_mul(32));
    }
    value
}

fn encode_field(text: &str, cfg: (u32, u32, Option<u32>, u32, u32)) -> Vec<u8> {
    let (xor_base, add_base, pre_xor, rotate, post_add) = cfg;
    let chars: Vec<u32> = text.chars().map(|c| c as u32).collect();
    let size = (chars.len() + 2).max(6);
    let mut out = vec![0u8; size];
    for (index, ch) in chars.iter().enumerate() {
        let mut value = (ch ^ (xor_base.wrapping_add(index as u32))) & MASK32;
        value = (value.wrapping_add(add_base).wrapping_add(170 & index as u32)) % 256;
        if let Some(pre) = pre_xor {
            value ^= pre;
        }
        value = ((value << rotate) | (value >> (8 - rotate))) & 0xff;
        out[index] = (((value ^ 187) + post_add) % 256) as u8;
    }
    for index in chars.len()..size - 2 {
        out[index] = (221u32.wrapping_add(index as u32) & 0xff) as u8;
    }
    out[size - 2] = 0;
    out[size - 1] = chars.len() as u8;
    out
}

fn be(value: u32, size: usize) -> Vec<u8> {
    (0..size).rev().map(|i| (value >> (8 * i)) as u8).collect()
}

fn pack_payload(fields: &[(u8, Vec<u8>)], lead_count: bool) -> Vec<u8> {
    let mut sorted: Vec<&(u8, Vec<u8>)> = fields.iter().collect();
    sorted.sort_by_key(|(k, _)| *k);
    let mut out = Vec::new();
    if lead_count {
        out.push(sorted.len() as u8);
    }
    for (key, value) in sorted {
        out.push(*key);
        out.push((value.len() >> 8) as u8);
        out.push(value.len() as u8);
        out.extend_from_slice(value);
    }
    out
}

fn mix_state(timestamp: u32, nonce: u32, env_code: u32) -> u32 {
    let folded = ((timestamp >> 16) ^ (nonce >> 16) ^ timestamp ^ nonce) & 0xffff;
    folded | (env_code << 16)
}

fn fold_checksum(values: &[u32]) -> u32 {
    values.iter().fold(MASK32, |acc, &v| acc ^ v)
}

fn fold_string(text: &str) -> u32 {
    let raw = &text.as_bytes()[..text.len().min(4)];
    raw.iter().fold(0u32, |acc, b| (acc << 8) | *b as u32)
}

fn rotl(v: u32, n: u32) -> u32 {
    v.rotate_left(n)
}

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = rotl(s[d] ^ s[a], 16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = rotl(s[b] ^ s[c], 12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = rotl(s[d] ^ s[a], 8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = rotl(s[b] ^ s[c], 7);
}

fn keystream(state: &[u32; 16], rounds: u32) -> [u32; 16] {
    let mut w = *state;
    let mut done = 0;
    while done < rounds {
        quarter(&mut w, 0, 4, 8, 12);
        quarter(&mut w, 1, 5, 9, 13);
        quarter(&mut w, 2, 6, 10, 14);
        quarter(&mut w, 3, 7, 11, 15);
        done += 1;
        if done >= rounds {
            break;
        }
        quarter(&mut w, 0, 5, 10, 15);
        quarter(&mut w, 1, 6, 11, 12);
        quarter(&mut w, 2, 7, 12, 13);
        quarter(&mut w, 3, 4, 13, 14);
        done += 1;
    }
    for i in 0..16 {
        w[i] = w[i].wrapping_add(state[i]);
    }
    w
}

fn crypt(key: &[u32; 12], rounds: u32, payload: &[u8]) -> Vec<u8> {
    let mut state = [0u32; 16];
    state[..4].copy_from_slice(&CHACHA_INIT);
    state[4..].copy_from_slice(key);
    let mut words: Vec<u32> = payload
        .chunks(4)
        .map(|c| {
            let mut buf = [0u8; 4];
            buf[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(buf)
        })
        .collect();
    let mut offset = 0usize;
    while offset + 16 < words.len() {
        let block = keystream(&state, rounds);
        state[12] = state[12].wrapping_add(1);
        for i in 0..16 {
            words[offset + i] ^= block[i];
        }
        offset += 16;
    }
    if offset < words.len() {
        let block = keystream(&state, rounds);
        for i in 0..words.len() - offset {
            words[offset + i] ^= block[i];
        }
    }
    let mut out = Vec::with_capacity(payload.len());
    for word in words {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(payload.len());
    out
}

fn custom_base64(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        for (pos, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            // A 1-byte tail yields 2 symbols, a 2-byte tail yields 3; the rest is '=' padding.
            if pos > chunk.len() {
                break;
            }
            out.push(ALPHABET[((n >> shift) & 63) as usize] as char);
        }
    }
    let pad = (3 - data.len() % 3) % 3;
    out.push_str(&"=".repeat(pad));
    out
}

pub fn seal(payload: &[u8], key: &[u32; 12]) -> String {
    let rounds = (key.iter().map(|w| w & 0xf).sum::<u32>() & 0xf) + 5;
    let cipher = crypt(key, rounds, payload);
    let key_bytes: Vec<u8> = key.iter().flat_map(|w| w.to_le_bytes()).collect();
    let pos = (key_bytes.iter().map(|&b| b as usize).sum::<usize>()
        + cipher.iter().map(|&b| b as usize).sum::<usize>())
        % (cipher.len() + 1);
    let mut spliced = Vec::with_capacity(1 + cipher.len() + 48);
    spliced.push(ENVELOPE_TAG);
    spliced.extend_from_slice(&cipher[..pos]);
    spliced.extend_from_slice(&key_bytes);
    spliced.extend_from_slice(&cipher[pos..]);
    custom_base64(&spliced)
}

fn random_key() -> [u32; 12] {
    let mut key = [0u32; 12];
    for word in &mut key {
        *word = random();
    }
    key
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub struct SignOptions {
    pub ms_token: String,
    pub user_agent: String,
    pub body: Vec<u8>,
    pub page: String,
    pub versions: Versions,
}

impl SignOptions {
    pub fn new(ms_token: impl Into<String>, user_agent: impl Into<String>) -> Self {
        Self {
            ms_token: ms_token.into(),
            user_agent: user_agent.into(),
            body: Vec::new(),
            page: PAGE.to_string(),
            versions: Versions::default(),
        }
    }
}

fn dynosaur_payload(query: &str, ua: &str, timestamp: u32, nonce: u32, opts: &SignOptions) -> Vec<u8> {
    let versions = &opts.versions;
    let mut fields: Vec<(u8, Vec<u8>)> = vec![
        (0x21, encode_field("1", ENCODER_B)),
        (0x22, encode_field("1", ENCODER_B)),
        (0x23, encode_field("0", ENCODER_A)),
        (0x24, encode_field(&mix_state(timestamp, nonce, ENV_CODE).to_string(), ENCODER_A)),
        (0x25, encode_field("1", ENCODER_A)),
        (0x26, encode_field(&ENV_CODE.to_string(), ENCODER_A)),
        (0x27, encode_field(&timestamp.to_string(), ENCODER_A)),
        (0x28, encode_field("0", ENCODER_A)),
        (0x29, encode_field("0", ENCODER_A)),
        (0x2a, encode_field(&versions.sdk, ENCODER_A)),
        (0x2b, be(hash_state(""), 4)),
        (0x2c, encode_field(CANVAS_HASH, ENCODER_A)),
        (0x2d, encode_field("0", ENCODER_A)),
        (0x2e, be(hash_state(query), 4)),
        (0x2f, encode_field(&SEQUENCE.to_string(), ENCODER_A)),
        (0x30, be(hash_state(ua), 4)),
        (0x31, encode_field(&versions.scm, ENCODER_A)),
        (0x32, encode_field("0", ENCODER_A)),
        (0x33, encode_field("0", ENCODER_A)),
        (0x34, encode_field(&nonce.to_string(), ENCODER_A)),
        (0x35, encode_field(&opts.page, ENCODER_A)),
        (0x36, encode_field(&UB_CODE.to_string(), ENCODER_A)),
        (0x37, encode_field("0", ENCODER_A)),
        (0x38, be(VM_STATE_HASH, 4)),
        (0x20, encode_field("0", ENCODER_B)),
    ];
    // Real tokens XOR the second byte of the placeholder 0x20 field in as well.
    let checksum = fields.iter().fold(0u8, |acc, (_, v)| acc ^ v[1]);
    if let Some(entry) = fields.iter_mut().find(|(k, _)| *k == 0x20) {
        entry.1 = encode_field(&checksum.to_string(), ENCODER_B);
    }
    pack_payload(&fields, false)
}

fn gnarly_payload(signed_query: &str, ua: &str, timestamp: u32, nonce: u32, nonce2: u32, opts: &SignOptions) -> Vec<u8> {
    let query_md5 = md5_hex(signed_query.as_bytes());
    let body_md5 = if opts.body.is_empty() {
        EMPTY_BODY_MD5.to_string()
    } else {
        md5_hex(&opts.body)
    };
    let agent_md5 = md5_hex(ua.as_bytes());
    let sdk = &opts.versions.sdk;
    let scm = &opts.versions.scm;
    let mixed = mix_state(timestamp, nonce, ENV_CODE);

    // First checksum covers the metadata list, folding strings as their first 4 bytes big-endian.
    let mut covered = [
        0,
        ENV_CODE,
        UB_CODE,
        fold_string(&query_md5),
        fold_string(&body_md5),
        fold_string(&agent_md5),
        timestamp,
        0,
        nonce,
        fold_string(sdk),
        fold_string(scm),
        1,
        SEQUENCE,
        SEQUENCE + 1,
        mixed,
        nonce2,
    ];
    let first = fold_checksum(&covered) ^ GNARLY_CHECKSUM_SALT;
    // Second checksum zeroes the string entries (fold mode 1) and substitutes the first checksum.
    for i in [3usize, 4, 5, 9, 10] {
        covered[i] = 0;
    }
    covered[0] = first;
    let second = fold_checksum(&covered) ^ GNARLY_CHECKSUM_SALT;

    let fields: Vec<(u8, Vec<u8>)> = vec![
        (0x00, be(second, 4)),
        (0x01, be(ENV_CODE, 2)),
        (0x02, be(UB_CODE, 2)),
        (0x03, query_md5.into_bytes()),
        (0x04, body_md5.into_bytes()),
        (0x05, agent_md5.into_bytes()),
        (0x06, be(timestamp, 4)),
        (0x07, be(CANVAS_HASH_NUM, 4)),
        (0x08, be(nonce, 4)),
        (0x09, sdk.as_bytes().to_vec()),
        (0x0a, scm.as_bytes().to_vec()),
        (0x0b, be(1, 2)),
        (0x0c, be(SEQUENCE, 2)),
        (0x0d, be(SEQUENCE + 1, 2)),
        (0x0e, be(mixed, 4)),
        (0x0f, be(nonce2, 4)),
        (0x10, be(first, 4)),
    ];
    pack_payload(&fields, true)
}

/// Returns `(query, parameters)` where `parameters` can also be sent as headers.
pub fn sign_request(pairs: &[(String, String)], opts: &SignOptions) -> (String, [(&'static str, String); 4]) {
    let timestamp = (now_ms() / 1000) as u32;
    // Real captures carry independent random 32-bit nonces in each token.
    let nonce = random::<u32>();
    let gnarly_nonce = random::<u32>();
    let nonce2 = random::<u32>();

    let query = encode_query(pairs);
    let dynosaur = seal(
        &dynosaur_payload(&query, &opts.user_agent, timestamp, nonce, opts),
        &random_key(),
    );
    let sealed_query = format!("{query}&X-Dynosaur={dynosaur}&msToken={}", opts.ms_token);
    let gnarly = seal(
        &gnarly_payload(&sealed_query, &opts.user_agent, timestamp, gnarly_nonce, nonce2, opts),
        &random_key(),
    );
    let signed = format!("{sealed_query}&X-Bogus=1&X-Gnarly={gnarly}");
    let params = [
        ("X-Dynosaur", dynosaur),
        ("msToken", opts.ms_token.clone()),
        ("X-Bogus", "1".to_string()),
        ("X-Gnarly", gnarly),
    ];
    (signed, params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_empty_is_seed() {
        assert_eq!(hash_state(""), 0x811c_9dc4);
    }

    #[test]
    fn md5_matches_known_vector() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn encode_field_layout() {
        // "1" -> one encoded byte, padding (221+1..221+3), 0, length 1
        assert_eq!(encode_field("1", ENCODER_B), [94, 222, 223, 224, 0, 1]);
    }

    #[test]
    fn seal_roundtrips_payload() {
        let payload = b"hello hello hello hello hello hello hello";
        let key = [1u32, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let sealed = seal(payload, &key);
        let decoded = decode_custom_b64(&sealed);
        let body = &decoded[1..];
        let pos = (0..=body.len() - 48)
            .find(|&p| body[p..p + 48] == key.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>()[..])
            .expect("key present");
        let mut cipher = Vec::new();
        cipher.extend_from_slice(&body[..pos]);
        cipher.extend_from_slice(&body[pos + 48..]);
        let rounds = (key.iter().map(|w| w & 0xf).sum::<u32>() & 0xf) + 5;
        assert_eq!(crypt(&key, rounds, &cipher), payload);
    }

    fn decode_custom_b64(text: &str) -> Vec<u8> {
        let mut bits: Vec<u8> = text
            .bytes()
            .filter(|&b| b != b'=')
            .map(|b| ALPHABET.iter().position(|&c| c == b).unwrap() as u8)
            .collect();
        let mut out = Vec::new();
        while bits.len() >= 2 {
            let chunk: Vec<u8> = bits.drain(..bits.len().min(4)).collect();
            let mut n = 0u32;
            for (i, v) in chunk.iter().enumerate() {
                n |= (*v as u32) << (18 - 6 * i);
            }
            out.push((n >> 16) as u8);
            if chunk.len() > 2 {
                out.push((n >> 8) as u8);
            }
            if chunk.len() > 3 {
                out.push(n as u8);
            }
        }
        out
    }

    #[test]
    fn payload_and_token_lengths_match_live_samples() {
        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36";
        let opts = SignOptions::new("", ua);
        let dyn_payload = dynosaur_payload("aid=1988", ua, 1797735629, 1905820858, &opts);
        assert_eq!(dyn_payload.len(), 261);
        let sealed_dyn = seal(&dyn_payload, &[1u32; 12]);
        assert_eq!(sealed_dyn.len(), 416);
        assert!(sealed_dyn.ends_with("=="));
        let gn_payload = gnarly_payload(
            "aid=1988&X-Dynosaur=abc&msToken=",
            ua,
            1797735629,
            1905820761,
            2389360788,
            &opts,
        );
        assert_eq!(gn_payload.len(), 200);
        assert_eq!(seal(&gn_payload, &[2u32; 12]).len(), 332);
    }

    #[test]
    fn signed_query_has_tail_order() {
        let opts = SignOptions::new("tok", "test-agent");
        let pairs = vec![("aid".into(), "1988".into()), ("count".into(), "10".into())];
        let (query, params) = sign_request(&pairs, &opts);
        assert!(query.starts_with("aid=1988&count=10&X-Dynosaur="));
        assert!(query.ends_with("&X-Bogus=1&X-Gnarly=") || query.contains("&X-Bogus=1&X-Gnarly="));
        assert_eq!(params[1].1, "tok");
        assert!(query.contains("&msToken=tok&X-Bogus=1&X-Gnarly="));
    }
}
