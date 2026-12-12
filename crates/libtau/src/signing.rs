//! Hybrid Ed25519 + ML-DSA-65 signing keys for signed WAL entries.
//!
//! A [`HybridSigningKey`] holds one Ed25519 seed and one ML-DSA-65 seed
//! (32 bytes each). Every signed record carries both signatures. Both must
//! verify. Ed25519 keeps signatures small and fast today. ML-DSA-65
//! (FIPS 204, NIST category 3) keeps recorded entries unforgeable after a
//! cryptographically relevant quantum computer exists.
//!
//! Seed serialisation is 64 raw bytes: Ed25519 seed first, ML-DSA seed
//! second. Key files store the seed as 128 lowercase hex characters.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

use ed25519_dalek::{
    Signature as EdSignature, Signer as EdSigner, SigningKey as EdSigningKey,
    Verifier as EdVerifier, VerifyingKey as EdVerifyingKey,
};
use ml_dsa::{
    KeyExport as _, KeyInit as _, Keypair as _, MlDsa65, Signature as PqSignature,
    SignatureEncoding as _, SigningKey as PqSigningKey, VerifyingKey as PqVerifyingKey,
};

/// Length of an Ed25519 public key in bytes.
pub(crate) const ED_PUB_LEN: usize = 32;
/// Length of an Ed25519 signature in bytes.
pub(crate) const ED_SIG_LEN: usize = 64;
/// Length of an ML-DSA-65 public key in bytes.
pub(crate) const PQ_PUB_LEN: usize = 1952;
/// Length of an ML-DSA-65 signature in bytes.
pub(crate) const PQ_SIG_LEN: usize = 3309;
/// Total seed length: one 32-byte Ed25519 seed plus one 32-byte ML-DSA seed.
pub(crate) const SEED_LEN: usize = 64;

/// One hybrid signing key pair. Both halves sign every record.
#[derive(Clone)]
pub struct HybridSigningKey {
    ed: EdSigningKey,
    pq: PqSigningKey<MlDsa65>,
}

impl std::fmt::Debug for HybridSigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridSigningKey")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

impl HybridSigningKey {
    /// Build a key from its 64-byte seed (Ed25519 seed, then ML-DSA seed).
    #[must_use]
    pub fn from_seed_bytes(seed: [u8; SEED_LEN]) -> Self {
        let (ed_seed, pq_seed) = seed.split_at(32);
        let ed_arr: [u8; 32] = ed_seed.try_into().unwrap_or([0; 32]);
        let pq_arr: [u8; 32] = pq_seed.try_into().unwrap_or([0; 32]);
        Self {
            ed: EdSigningKey::from_bytes(&ed_arr),
            pq: PqSigningKey::from_seed(&ml_dsa::Seed::from(pq_arr)),
        }
    }

    /// The 64-byte seed. This is private key material; guard it like a password.
    #[must_use]
    pub fn to_seed_bytes(&self) -> [u8; SEED_LEN] {
        let mut out = [0u8; SEED_LEN];
        let ed_bytes = self.ed.to_bytes();
        let pq_seed = self.pq.to_seed();
        let (dst_ed, dst_pq) = out.split_at_mut(32);
        dst_ed.copy_from_slice(&ed_bytes);
        dst_pq.copy_from_slice(pq_seed.as_ref());
        out
    }

    /// Generate a fresh key from OS randomness.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the OS randomness source is unavailable.
    pub fn generate() -> io::Result<Self> {
        let mut seed = [0u8; SEED_LEN];
        getrandom::fill(&mut seed)
            .map_err(|e| io::Error::other(format!("OS randomness unavailable: {e}")))?;
        Ok(Self::from_seed_bytes(seed))
    }

    /// The matching public key.
    #[must_use]
    pub fn verifying_key(&self) -> HybridVerifyingKey {
        HybridVerifyingKey {
            ed: self.ed.verifying_key().to_bytes(),
            pq: self.pq.verifying_key().to_bytes().to_vec(),
        }
    }

    /// Hex fingerprint of the public key. This identifies the signer.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        self.verifying_key().fingerprint()
    }

    /// Sign `msg` with both halves.
    #[must_use]
    pub(crate) fn sign(&self, msg: &[u8]) -> HybridSignature {
        HybridSignature {
            ed: self.ed.sign(msg).to_bytes(),
            pq: self.pq.sign(msg).to_bytes().to_vec(),
        }
    }

    /// Write the seed as hex to `path` with owner-only permissions. Fails
    /// when the file already exists; use [`HybridSigningKey::load_from_file`]
    /// to read an existing key file.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of creating or writing the file.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(path)?;
        file.write_all(hex_encode(&self.to_seed_bytes()).as_bytes())?;
        file.write_all(b"\n")?;
        Ok(())
    }

    /// Generate a fresh key and save it to `path` (see
    /// [`HybridSigningKey::save_to_file`]). Fails when the file exists.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of the randomness source or the key file.
    pub fn generate_key_file(path: impl AsRef<Path>) -> io::Result<Self> {
        let key = Self::generate()?;
        key.save_to_file(path)?;
        Ok(key)
    }

    /// Load a key saved by [`HybridSigningKey::save_to_file`].
    ///
    /// # Errors
    ///
    /// Returns the I/O error of reading the file, or an invalid-data error
    /// when the content is not a 64-byte hex seed.
    pub fn load_from_file(path: impl AsRef<Path>) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let bytes = hex_decode(text.trim())
            .filter(|b| b.len() == SEED_LEN)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad signing key file"))?;
        let mut seed = [0u8; SEED_LEN];
        if let Some(dst) = seed.get_mut(..) {
            dst.copy_from_slice(&bytes);
        }
        Ok(Self::from_seed_bytes(seed))
    }
}

/// One pair of signatures over the same message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HybridSignature {
    pub ed: [u8; ED_SIG_LEN],
    pub pq: Vec<u8>,
}

/// Public half of a [`HybridSigningKey`]. Embedded in the signed WAL genesis
/// line, so verifying replicas need no separate trust store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridVerifyingKey {
    ed: [u8; ED_PUB_LEN],
    pq: Vec<u8>,
}

impl HybridVerifyingKey {
    /// Build from raw parts. Returns `None` on wrong lengths or an invalid
    /// Ed25519 public key.
    #[must_use]
    pub fn from_parts(ed: [u8; ED_PUB_LEN], pq: &[u8]) -> Option<Self> {
        if pq.len() != PQ_PUB_LEN {
            return None;
        }
        EdVerifyingKey::from_bytes(&ed).ok()?;
        Some(Self {
            ed,
            pq: pq.to_vec(),
        })
    }

    /// Ed25519 public key bytes.
    #[must_use]
    pub const fn ed_bytes(&self) -> [u8; ED_PUB_LEN] {
        self.ed
    }

    /// ML-DSA-65 public key bytes.
    #[must_use]
    pub fn pq_bytes(&self) -> &[u8] {
        &self.pq
    }

    /// Hex fingerprint: SHA-256 of the domain tag and both public keys.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let cap = 16usize
            .saturating_add(ED_PUB_LEN)
            .saturating_add(self.pq.len());
        let mut data = Vec::with_capacity(cap);
        data.extend_from_slice(b"tau-signer-v1\0");
        data.extend_from_slice(&self.ed);
        data.extend_from_slice(&self.pq);
        hex_encode(&sha256(&data))
    }

    /// Verify both signatures over `msg`. Both must pass.
    #[must_use]
    pub(crate) fn verify(&self, msg: &[u8], sig: &HybridSignature) -> bool {
        let Ok(ed_vk) = EdVerifyingKey::from_bytes(&self.ed) else {
            return false;
        };
        let ed_sig = EdSignature::from_bytes(&sig.ed);
        if ed_vk.verify(msg, &ed_sig).is_err() {
            return false;
        }
        let Ok(pq_vk) = PqVerifyingKey::<MlDsa65>::new_from_slice(&self.pq) else {
            return false;
        };
        let Ok(pq_sig) = PqSignature::try_from(sig.pq.as_slice()) else {
            return false;
        };
        pq_vk.verify(msg, &pq_sig).is_ok()
    }
}

/// `nbytes` of OS randomness as lowercase hex.
pub(crate) fn random_hex(nbytes: usize) -> io::Result<String> {
    let mut buf = vec![0u8; nbytes];
    getrandom::fill(&mut buf)
        .map_err(|e| io::Error::other(format!("OS randomness unavailable: {e}")))?;
    Ok(hex_encode(&buf))
}

/// SHA-256 round constants (FIPS 180-4 section 4.2.2).
const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256_compress(state: &mut [u32; 8], block: &[u8]) {
    let mut schedule = [0u32; 64];
    for idx in 0usize..16 {
        let bytes = block.get(idx.saturating_mul(4)..idx.saturating_mul(4).saturating_add(4));
        let word = bytes.map_or(0, |chunk| {
            u32::from(*chunk.first().unwrap_or(&0)).wrapping_shl(24)
                | u32::from(*chunk.get(1).unwrap_or(&0)).wrapping_shl(16)
                | u32::from(*chunk.get(2).unwrap_or(&0)).wrapping_shl(8)
                | u32::from(*chunk.get(3).unwrap_or(&0))
        });
        if let Some(slot) = schedule.get_mut(idx) {
            *slot = word;
        }
    }
    for idx in 16usize..64 {
        let lag_fifteen = schedule.get(idx.wrapping_sub(15)).copied().unwrap_or(0);
        let lag_two = schedule.get(idx.wrapping_sub(2)).copied().unwrap_or(0);
        let mix_low =
            lag_fifteen.rotate_right(7) ^ lag_fifteen.rotate_right(18) ^ (lag_fifteen >> 3);
        let mix_high = lag_two.rotate_right(17) ^ lag_two.rotate_right(19) ^ (lag_two >> 10);
        let back16 = schedule.get(idx.wrapping_sub(16)).copied().unwrap_or(0);
        let back7 = schedule.get(idx.wrapping_sub(7)).copied().unwrap_or(0);
        if let Some(slot) = schedule.get_mut(idx) {
            *slot = back16
                .wrapping_add(mix_low)
                .wrapping_add(back7)
                .wrapping_add(mix_high);
        }
    }
    let state_at = |pos: usize| state.get(pos).copied().unwrap_or(0);
    let (mut va, mut vb, mut vc, mut vd, mut ve, mut vf, mut vg, mut vh) = (
        state_at(0),
        state_at(1),
        state_at(2),
        state_at(3),
        state_at(4),
        state_at(5),
        state_at(6),
        state_at(7),
    );
    for idx in 0usize..64 {
        let sigma1 = ve.rotate_right(6) ^ ve.rotate_right(11) ^ ve.rotate_right(25);
        let choose = (ve & vf) ^ ((!ve) & vg);
        let kval = SHA256_K.get(idx).copied().unwrap_or(0);
        let wval = schedule.get(idx).copied().unwrap_or(0);
        let temp1 = vh
            .wrapping_add(sigma1)
            .wrapping_add(choose)
            .wrapping_add(kval)
            .wrapping_add(wval);
        let sigma0 = va.rotate_right(2) ^ va.rotate_right(13) ^ va.rotate_right(22);
        let majority = (va & vb) ^ (va & vc) ^ (vb & vc);
        let temp2 = sigma0.wrapping_add(majority);
        vh = vg;
        vg = vf;
        vf = ve;
        ve = vd.wrapping_add(temp1);
        vd = vc;
        vc = vb;
        vb = va;
        va = temp1.wrapping_add(temp2);
    }
    let add_into = |slot: Option<&mut u32>, val: u32| {
        if let Some(target) = slot {
            *target = target.wrapping_add(val);
        }
    };
    add_into(state.get_mut(0), va);
    add_into(state.get_mut(1), vb);
    add_into(state.get_mut(2), vc);
    add_into(state.get_mut(3), vd);
    add_into(state.get_mut(4), ve);
    add_into(state.get_mut(5), vf);
    add_into(state.get_mut(6), vg);
    add_into(state.get_mut(7), vh);
}

/// SHA-256 (FIPS 180-4) over `data`. Hand-rolled beside `crc32.rs`; the
/// signing feature stays dependency-light apart from the signature crates.
#[must_use]
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let mut msg: Vec<u8> = Vec::with_capacity(data.len().saturating_add(72));
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks(64) {
        sha256_compress(&mut state, block);
    }
    let mut out = [0u8; 32];
    for (idx, word) in state.iter().enumerate() {
        if let Some(dst) =
            out.get_mut(idx.saturating_mul(4)..idx.saturating_mul(4).saturating_add(4))
        {
            dst.copy_from_slice(&word.to_be_bytes());
        }
    }
    out
}

/// Lowercase hex encoding.
#[must_use]
pub(crate) fn hex_encode(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(data.len().saturating_mul(2));
    for &byte in data {
        if let Some(&hi) = HEX.get(usize::from(byte >> 4)) {
            out.push(char::from(hi));
        }
        if let Some(&lo) = HEX.get(usize::from(byte & 0x0f)) {
            out.push(char::from(lo));
        }
    }
    out
}

/// Hex decoding. Returns `None` on odd length or non-hex input.
#[must_use]
pub(crate) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let hi = char::from(*bytes.get(i)?).to_digit(16)?;
        let lo = char::from(*bytes.get(i.checked_add(1)?)?).to_digit(16)?;
        out.push(u8::try_from(hi.checked_mul(16)?.checked_add(lo)?).ok()?);
        i = i.checked_add(2)?;
    }
    Some(out)
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding. Used for ML-DSA keys and signatures, which
/// are too large for hex in a WAL line.
#[must_use]
pub(crate) fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().saturating_add(2).div_ceil(3).saturating_mul(4));
    let mut chunks = data.chunks(3);
    for chunk in &mut chunks {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        let push = |out: &mut String, idx: u32| {
            if let Ok(i) = usize::try_from(idx)
                && let Some(&c) = B64_ALPHABET.get(i)
            {
                out.push(char::from(c));
            }
        };
        push(&mut out, (n >> 18) & 63);
        push(&mut out, (n >> 12) & 63);
        if chunk.len() > 1 {
            push(&mut out, (n >> 6) & 63);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            push(&mut out, n & 63);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(byte: u8) -> Option<u32> {
    match char::from(byte) {
        'A'..='Z' => Some(u32::from(byte).wrapping_sub(u32::from(b'A'))),
        'a'..='z' => Some(
            u32::from(byte)
                .wrapping_sub(u32::from(b'a'))
                .wrapping_add(26),
        ),
        '0'..='9' => Some(
            u32::from(byte)
                .wrapping_sub(u32::from(b'0'))
                .wrapping_add(52),
        ),
        '+' => Some(62),
        '/' => Some(63),
        _ => None,
    }
}

/// Base64 decoding. Returns `None` on bad length, bad characters, or
/// misplaced padding.
#[must_use]
pub(crate) fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4).saturating_mul(3));
    let mut chunks = bytes.chunks(4);
    for chunk in &mut chunks {
        let mut pad = 0usize;
        for &b in chunk {
            if b == b'=' {
                pad = pad.saturating_add(1);
            }
        }
        if pad > 2 {
            return None;
        }
        let vals: Vec<u32> = chunk
            .iter()
            .map(|&b| {
                if b == b'=' {
                    0
                } else {
                    b64_val(b).unwrap_or(u32::MAX)
                }
            })
            .collect();
        if vals.contains(&u32::MAX) {
            return None;
        }
        let n = (vals.first().copied().unwrap_or(0) << 18)
            | (vals.get(1).copied().unwrap_or(0) << 12)
            | (vals.get(2).copied().unwrap_or(0) << 6)
            | vals.get(3).copied().unwrap_or(0);
        out.push(u8::try_from((n >> 16) & 0xff).ok()?);
        if pad < 2 {
            out.push(u8::try_from((n >> 8) & 0xff).ok()?);
        }
        if pad < 1 {
            out.push(u8::try_from(n & 0xff).ok()?);
        }
    }
    // Reject padding outside the final four bytes and non-canonical tails.
    if let Some(eq) = s.find('=') {
        let tail = s.get(eq..).unwrap_or("");
        if !tail.chars().all(|c| c == '=') || tail.len() > 2 {
            return None;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::cast_lossless,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::float_cmp
    )]
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            hex_encode(&sha256(&vec![b'a'; 1_000_000])),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn b64_rfc4648_vectors() {
        for (raw, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64_encode(raw.as_bytes()), enc);
            assert_eq!(b64_decode(enc), Some(raw.as_bytes().to_vec()));
        }
        assert_eq!(b64_decode("Zg"), None);
        assert_eq!(b64_decode("Z==="), None);
        assert_eq!(b64_decode("Zm9vYg==Zg=="), None);
        assert_eq!(b64_decode("Zm9!"), None);
    }

    #[hegel::test]
    fn pbt_b64_and_hex_roundtrip_arbitrary_bytes(tc: TestCase) {
        let data: Vec<u8> = tc.draw(gs::binary().max_size(256));
        assert_eq!(b64_decode(&b64_encode(&data)), Some(data.clone()));
        assert_eq!(hex_decode(&hex_encode(&data)), Some(data));
    }

    #[hegel::test]
    fn pbt_sha256_output_is_32_bytes(tc: TestCase) {
        let data: Vec<u8> = tc.draw(gs::binary().max_size(512));
        assert_eq!(sha256(&data).len(), 32);
        assert_eq!(
            hex_decode(&hex_encode(&sha256(&data))).map(|v| v.len()),
            Some(32)
        );
    }

    #[test]
    fn hybrid_sign_verify_and_reject_tamper() {
        let key = HybridSigningKey::from_seed_bytes([7u8; SEED_LEN]);
        let vk = key.verifying_key();
        let sig = key.sign(b"tau-wal-sign-v1\nentry");
        assert!(vk.verify(b"tau-wal-sign-v1\nentry", &sig));
        assert!(!vk.verify(b"tau-wal-sign-v1\nforged", &sig));
        let mut bad_ed = sig.clone();
        bad_ed.ed[0] ^= 1;
        assert!(!vk.verify(b"tau-wal-sign-v1\nentry", &bad_ed));
        let mut bad_pq = sig.clone();
        if let Some(first) = bad_pq.pq.first_mut() {
            *first ^= 1;
        }
        assert!(!vk.verify(b"tau-wal-sign-v1\nentry", &bad_pq));
        let other = HybridSigningKey::from_seed_bytes([9u8; SEED_LEN]);
        assert!(
            !other
                .verifying_key()
                .verify(b"tau-wal-sign-v1\nentry", &sig)
        );
        assert_ne!(key.fingerprint(), other.fingerprint());
        assert_eq!(key.to_seed_bytes(), [7u8; SEED_LEN]);
        assert_eq!(
            HybridSigningKey::from_seed_bytes(key.to_seed_bytes()).verifying_key(),
            vk
        );
        assert_eq!(vk.ed_bytes().len(), ED_PUB_LEN);
        assert_eq!(vk.pq_bytes().len(), PQ_PUB_LEN);
        assert_eq!(sig.ed.len(), ED_SIG_LEN);
        assert_eq!(sig.pq.len(), PQ_SIG_LEN);
        assert!(HybridVerifyingKey::from_parts(vk.ed_bytes(), vk.pq_bytes()).is_some());
        assert!(HybridVerifyingKey::from_parts(vk.ed_bytes(), b"short").is_none());
    }

    #[test]
    fn key_file_roundtrip_and_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signer.key");
        let key = HybridSigningKey::generate_key_file(&path).unwrap();
        let loaded = HybridSigningKey::load_from_file(&path).unwrap();
        assert_eq!(loaded.verifying_key(), key.verifying_key());
        assert!(HybridSigningKey::generate_key_file(&path).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "key file must be owner-only: {mode:o}");
        }
        std::fs::write(&path, "not-hex").unwrap();
        assert!(HybridSigningKey::load_from_file(&path).is_err());
    }

    #[test]
    fn generate_produces_distinct_keys() {
        let a = HybridSigningKey::generate().unwrap();
        let b = HybridSigningKey::generate().unwrap();
        assert_ne!(a.fingerprint(), b.fingerprint());
    }
}
