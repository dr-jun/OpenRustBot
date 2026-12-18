//! How a webhook's secret is kept (`server/webhooks.ts:204-224, 422-455`): its SHA-256 in hex
//! (`secretHash`), and the secret itself sealed with AES-256-GCM under a key of the place
//! (`sealedSecret`), so the person and the owning bot get the same address back.
//!
//! - The key is `<dir of webhooks.json>/webhook-key`: 64 lowercase hex digits and a line break,
//!   written `0600` through a temp file. A file that does not hold such a key (after `trim()`) is
//!   replaced by a new random key when one is needed to seal, and reads as no key when unsealing.
//! - `sealedSecret` is standard Base64 (with padding) of the 12-byte nonce, the ciphertext of the
//!   secret's UTF-8 bytes, and the 16-byte tag, with no additional data.
//! - A secret is `whsec_` and 32 random bytes in Base64url without padding; an endpoint id is `wh_`
//!   and 12 random bytes the same way.
//!
//! AES-256 and GCM are written out here (FIPS 197, SP 800-38D): no crate for them is in the
//! workspace, and the format must be the one `node:crypto` writes, byte for byte.

use std::path::Path;

use sha2::{Digest, Sha256};

/// `WEBHOOK_KEY_FILE`.
pub const WEBHOOK_KEY_FILE: &str = "webhook-key";

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

fn xtime(byte: u8) -> u8 {
    (byte << 1) ^ if byte & 0x80 != 0 { 0x1b } else { 0 }
}

/// AES-256, encryption only (all GCM needs).
struct Aes256 {
    round_keys: [[u8; 16]; 15],
}

impl Aes256 {
    fn new(key: &[u8; 32]) -> Self {
        let mut words = [[0u8; 4]; 60];
        for (i, word) in words.iter_mut().take(8).enumerate() {
            word.copy_from_slice(&key[4 * i..4 * i + 4]);
        }
        let mut rcon = 1u8;
        for i in 8..60 {
            let mut temp = words[i - 1];
            if i % 8 == 0 {
                temp = [
                    SBOX[temp[1] as usize] ^ rcon,
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                    SBOX[temp[0] as usize],
                ];
                rcon = xtime(rcon);
            } else if i % 8 == 4 {
                temp = temp.map(|byte| SBOX[byte as usize]);
            }
            for j in 0..4 {
                words[i][j] = words[i - 8][j] ^ temp[j];
            }
        }
        let mut round_keys = [[0u8; 16]; 15];
        for (round, round_key) in round_keys.iter_mut().enumerate() {
            for column in 0..4 {
                round_key[4 * column..4 * column + 4].copy_from_slice(&words[4 * round + column]);
            }
        }
        Self { round_keys }
    }

    fn encrypt(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut state = *block;
        let add = |state: &mut [u8; 16], key: &[u8; 16]| {
            for (byte, k) in state.iter_mut().zip(key) {
                *byte ^= k;
            }
        };
        add(&mut state, &self.round_keys[0]);
        for round in 1..15 {
            for byte in state.iter_mut() {
                *byte = SBOX[*byte as usize];
            }
            // Bytes are column-major: row r of column c is state[r + 4c]; row r turns left by r.
            let before = state;
            for column in 0..4 {
                for row in 0..4 {
                    state[row + 4 * column] = before[row + 4 * ((column + row) % 4)];
                }
            }
            if round < 14 {
                for column in 0..4 {
                    let a = [
                        state[4 * column],
                        state[4 * column + 1],
                        state[4 * column + 2],
                        state[4 * column + 3],
                    ];
                    let all = a[0] ^ a[1] ^ a[2] ^ a[3];
                    for row in 0..4 {
                        state[4 * column + row] = a[row] ^ all ^ xtime(a[row] ^ a[(row + 1) % 4]);
                    }
                }
            }
            add(&mut state, &self.round_keys[round]);
        }
        state
    }
}

/// Multiplication in GF(2^128) with GCM's bit order (SP 800-38D, Algorithm 1).
fn gf_mul(x: u128, y: u128) -> u128 {
    const R: u128 = 0xe1 << 120;
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        if (x >> (127 - i)) & 1 == 1 {
            z ^= v;
        }
        v = if v & 1 == 1 { (v >> 1) ^ R } else { v >> 1 };
    }
    z
}

fn ghash(h: u128, data: &[u8]) -> u128 {
    let mut x = 0u128;
    for chunk in data.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        x = gf_mul(x ^ u128::from_be_bytes(block), h);
    }
    let bits = (data.len() as u128) * 8;
    gf_mul(x ^ bits, h)
}

fn counter_block(nonce: &[u8; 12], counter: u32) -> [u8; 16] {
    let mut block = [0u8; 16];
    block[..12].copy_from_slice(nonce);
    block[12..].copy_from_slice(&counter.to_be_bytes());
    block
}

fn ctr(aes: &Aes256, nonce: &[u8; 12], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for (index, chunk) in data.chunks(16).enumerate() {
        let stream = aes.encrypt(&counter_block(nonce, 2u32.wrapping_add(index as u32)));
        out.extend(chunk.iter().zip(stream).map(|(byte, key)| byte ^ key));
    }
    out
}

fn tag(aes: &Aes256, nonce: &[u8; 12], ciphertext: &[u8]) -> [u8; 16] {
    let h = u128::from_be_bytes(aes.encrypt(&[0u8; 16]));
    let s = ghash(h, ciphertext);
    let mask = u128::from_be_bytes(aes.encrypt(&counter_block(nonce, 1)));
    (s ^ mask).to_be_bytes()
}

/// AES-256-GCM with a 96-bit nonce and no additional data: `nonce || ciphertext || tag`.
pub fn seal_with(key: &[u8; 32], nonce: &[u8; 12], plaintext: &[u8]) -> Vec<u8> {
    let aes = Aes256::new(key);
    let ciphertext = ctr(&aes, nonce, plaintext);
    let tag = tag(&aes, nonce, &ciphertext);
    let mut out = Vec::with_capacity(12 + ciphertext.len() + 16);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ciphertext);
    out.extend_from_slice(&tag);
    out
}

/// The opening of [`seal_with`]'s output, or `None` when it is too short or its tag does not match.
///
/// Node's `createDecipheriv("aes-256-gcm", key, data.subarray(0, 12))` with
/// `setAuthTag(data.subarray(data.length - 16))`: data shorter than 28 bytes gives a nonce or a tag
/// Node refuses, which the original's `catch` turns into "not kept".
pub fn open_with(key: &[u8; 32], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 28 {
        return None;
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&data[..12]);
    let ciphertext = &data[12..data.len() - 16];
    let given = &data[data.len() - 16..];
    let aes = Aes256::new(key);
    let expected = tag(&aes, &nonce, ciphertext);
    let differs = expected
        .iter()
        .zip(given)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    if differs != 0 {
        return None;
    }
    Some(ctr(&aes, &nonce, ciphertext))
}

/// `randomBytes(n)`.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes)
}

/// `Buffer.toString("base64url")`: no padding.
pub fn base64url(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// `Buffer.toString("base64")`: with padding.
pub fn base64_standard(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// `Buffer.toString("hex")`.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `hashSecret`: SHA-256 of the secret's UTF-8 bytes, in hex.
pub fn hash_secret(secret: &str) -> String {
    hex(&Sha256::digest(secret.as_bytes()))
}

/// `secretMatches`: a secret that is not empty and whose hash is the one kept. The original compares
/// with `timingSafeEqual` when the two decode to the same length; a kept hash that is not 64 hex
/// digits never reaches here (the file's schema refuses it).
pub fn secret_matches(secret: &str, expected_hex: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let actual = hash_secret(secret);
    actual.len() == expected_hex.len()
        && actual
            .bytes()
            .zip(expected_hex.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

/// `newEndpointId`.
pub fn new_endpoint_id() -> Result<String, String> {
    Ok(format!("wh_{}", base64url(&random_bytes::<12>()?)))
}

/// `newSecret`.
pub fn new_secret() -> Result<String, String> {
    Ok(format!("whsec_{}", base64url(&random_bytes::<32>()?)))
}

fn parse_key(text: &str) -> Option<[u8; 32]> {
    let key = crate::js::trim(text);
    if key.len() != 64
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// `sealKey(create)`: the key in `webhook-key` beside `webhooks.json`, or, with `create`, a new one
/// written there. `Ok(None)` only without `create`.
pub fn seal_key(dir: &Path, create: bool) -> Result<Option<[u8; 32]>, String> {
    let path = dir.join(WEBHOOK_KEY_FILE);
    // `readFileSync(path, "utf8")`: bytes that are not UTF-8 read as U+FFFD, which no key matches.
    if let Ok(bytes) = std::fs::read(&path)
        && let Some(key) = parse_key(&String::from_utf8_lossy(&bytes))
    {
        return Ok(Some(key));
    }
    if !create {
        return Ok(None);
    }
    let key = random_bytes::<32>()?;
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    crate::store::write_atomic(&path, &format!("{}\n", hex(&key)))?;
    Ok(Some(key))
}

/// `seal(secret)`: `sealedSecret`, under the place's key (made when there is none).
pub fn seal(dir: &Path, secret: &str) -> Result<String, String> {
    let nonce = random_bytes::<12>()?;
    let key = seal_key(dir, true)?.ok_or("no webhook key")?;
    Ok(base64_standard(&seal_with(&key, &nonce, secret.as_bytes())))
}

/// `unseal(trigger)`: the kept secret when there is one, the key is there, it opens, and it is the
/// secret the address carries now.
pub fn unseal(dir: &Path, sealed: Option<&str>, secret_hash: &str) -> Option<String> {
    let sealed = sealed.filter(|sealed| !sealed.is_empty())?;
    let key = seal_key(dir, false).ok().flatten()?;
    let data = crate::message_file::decode_base64_lenient(sealed);
    let opened = open_with(&key, &data)?;
    // `Buffer.toString("utf8")`: bytes that are not UTF-8 read as U+FFFD.
    let secret = String::from_utf8_lossy(&opened).into_owned();
    secret_matches(&secret, secret_hash).then_some(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn aes_256_matches_fips_197() {
        let key: [u8; 32] =
            bytes("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
                .try_into()
                .unwrap();
        let plain: [u8; 16] = bytes("00112233445566778899aabbccddeeff")
            .try_into()
            .unwrap();
        assert_eq!(
            hex(&Aes256::new(&key).encrypt(&plain)),
            "8ea2b7ca516745bfeafc49904b496089"
        );
    }

    #[test]
    fn gcm_matches_the_published_vectors() {
        // SP 800-38D test cases 13, 14 and 15 (AES-256).
        let zero = [0u8; 32];
        let nonce = [0u8; 12];
        assert_eq!(
            hex(&seal_with(&zero, &nonce, &[])[12..]),
            "530f8afbc74536b9a963b4f1c4cb738b"
        );
        assert_eq!(
            hex(&seal_with(&zero, &nonce, &[0u8; 16])[12..]),
            "cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919"
        );
        let key: [u8; 32] =
            bytes("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308")
                .try_into()
                .unwrap();
        let nonce: [u8; 12] = bytes("cafebabefacedbaddecaf888").try_into().unwrap();
        let plain = bytes(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255",
        );
        let sealed = seal_with(&key, &nonce, &plain);
        assert_eq!(
            hex(&sealed[12..]),
            "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015adb094dac5d93471bdec1a502270e3cc6c"
        );
        assert_eq!(open_with(&key, &sealed), Some(plain));
        let mut tampered = sealed.clone();
        tampered[20] ^= 1;
        assert_eq!(open_with(&key, &tampered), None);
        assert_eq!(open_with(&key, &sealed[..27]), None);
    }

    #[test]
    fn keys_are_lowercase_hex_after_trim() {
        assert!(parse_key(&format!(" {}\n", "ab".repeat(32))).is_some());
        assert!(parse_key(&"AB".repeat(32)).is_none());
        assert!(parse_key(&"ab".repeat(31)).is_none());
        assert!(parse_key(&format!("{}0", "ab".repeat(32))).is_none());
    }
}
