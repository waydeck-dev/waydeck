use anyhow::{anyhow, bail, Context, Result};
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private, Public};
use openssl::rand::rand_bytes;
use openssl::sign::{Signer, Verifier};
use openssl::symm::{Cipher, Crypter, Mode};
use openssl::x509::X509;

pub fn random_bytes(len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    rand_bytes(&mut buf).context("OpenSSL rand_bytes failed")?;
    Ok(buf)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode(s: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.len() % 2 != 0 {
        bail!("hex string has odd length ({})", clean.len());
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex byte: 0x{b:02x}"),
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    openssl::sha::sha256(data)
}

/// AES-128-ECB encryption (no padding, input length must be multiple of 16; pads with 0s if needed).
/// Used exclusively by the GameStream / Sunshine 5-phase pairing handshake.
pub fn aes_ecb_encrypt(key: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>> {
    let padded_len = plaintext.len().div_ceil(16) * 16;
    let mut input = vec![0u8; padded_len.max(16)];
    input[..plaintext.len()].copy_from_slice(plaintext);

    let mut crypter = Crypter::new(Cipher::aes_128_ecb(), Mode::Encrypt, key, None)?;
    crypter.pad(false);
    let mut out = vec![0u8; input.len() + 16];
    let mut count = crypter.update(&input, &mut out)?;
    count += crypter.finalize(&mut out[count..])?;
    out.truncate(count);
    Ok(out)
}

/// AES-128-ECB decryption (no padding, input length must be multiple of 16).
pub fn aes_ecb_decrypt(key: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        bail!("AES-ECB ciphertext length {} is not a multiple of 16", ciphertext.len());
    }
    let mut crypter = Crypter::new(Cipher::aes_128_ecb(), Mode::Decrypt, key, None)?;
    crypter.pad(false);
    let mut out = vec![0u8; ciphertext.len() + 16];
    let mut count = crypter.update(ciphertext, &mut out)?;
    count += crypter.finalize(&mut out[count..])?;
    out.truncate(count);
    Ok(out)
}

/// AES-128-CBC encryption with PKCS#7 padding (used for GameStream encrypted Opus audio RTP).
pub fn aes_cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut crypter = Crypter::new(Cipher::aes_128_cbc(), Mode::Encrypt, key, Some(iv))?;
    crypter.pad(true);
    let mut out = vec![0u8; plaintext.len() + 32];
    let mut count = crypter.update(plaintext, &mut out)?;
    count += crypter.finalize(&mut out[count..])?;
    out.truncate(count);
    Ok(out)
}

/// AES-128-CBC decryption with PKCS#7 padding (for testing/verification).
pub fn aes_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    let mut crypter = Crypter::new(Cipher::aes_128_cbc(), Mode::Decrypt, key, Some(iv))?;
    crypter.pad(true);
    let mut out = vec![0u8; ciphertext.len() + 32];
    let mut count = crypter.update(ciphertext, &mut out)?;
    count += crypter.finalize(&mut out[count..])?;
    out.truncate(count);
    Ok(out)
}

/// AES-128-GCM encryption returning `(tag_16b, ciphertext)`.
/// Supports 12-byte IV (`SS_ENC_CONTROL_V2` / encrypted RTSP) and 16-byte IV (legacy GFE).
pub fn aes_gcm_encrypt(key: &[u8; 16], iv: &[u8], plaintext: &[u8]) -> Result<([u8; 16], Vec<u8>)> {
    let cipher = Cipher::aes_128_gcm();
    let mut crypter = Crypter::new(cipher, Mode::Encrypt, key, Some(iv))
        .context("failed to initialize AES-128-GCM encryptor")?;
    let mut out = vec![0u8; plaintext.len() + 16];
    let mut count = crypter.update(plaintext, &mut out)?;
    count += crypter.finalize(&mut out[count..])?;
    out.truncate(count);
    let mut tag = [0u8; 16];
    crypter.get_tag(&mut tag)?;
    Ok((tag, out))
}

/// AES-128-GCM decryption with explicit 16-byte tag.
pub fn aes_gcm_decrypt(
    key: &[u8; 16],
    iv: &[u8],
    tag: &[u8; 16],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    let cipher = Cipher::aes_128_gcm();
    let mut crypter = Crypter::new(cipher, Mode::Decrypt, key, Some(iv))
        .context("failed to initialize AES-128-GCM decryptor")?;
    crypter.set_tag(tag)?;
    let mut out = vec![0u8; ciphertext.len() + 16];
    let mut count = crypter.update(ciphertext, &mut out)?;
    count += crypter
        .finalize(&mut out[count..])
        .map_err(|_| anyhow!("AES-128-GCM authentication tag mismatch"))?;
    out.truncate(count);
    Ok(out)
}

/// RSA-SHA256 PKCS#1 v1.5 signature.
pub fn rsa_sign_sha256(key: &PKey<Private>, data: &[u8]) -> Result<Vec<u8>> {
    let mut signer = Signer::new(MessageDigest::sha256(), key)?;
    signer.update(data)?;
    Ok(signer.sign_to_vec()?)
}

/// RSA-SHA256 PKCS#1 v1.5 verification.
pub fn rsa_verify_sha256(key: &PKey<Public>, data: &[u8], signature: &[u8]) -> Result<bool> {
    let mut verifier = Verifier::new(MessageDigest::sha256(), key)?;
    verifier.update(data)?;
    Ok(verifier.verify(signature)?)
}

/// Extract the raw X.509 certificate signature bytes (used in GameStream pairing hash).
pub fn x509_signature_bytes(cert: &X509) -> Vec<u8> {
    cert.signature().as_slice().to_vec()
}

/// Compute SHA-256 fingerprint of a certificate's DER encoding (uppercase hex).
pub fn x509_fingerprint_hex(cert: &X509) -> Result<String> {
    let der = cert.to_der()?;
    Ok(hex_encode(&sha256(&der)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_ecb_cbc_gcm_roundtrips() {
        let key = [0x42u8; 16];
        let iv16 = [0x11u8; 16];
        let iv12 = [0x22u8; 12];

        let ecb_ct = aes_ecb_encrypt(&key, b"0123456789ABCDEF").unwrap();
        let ecb_pt = aes_ecb_decrypt(&key, &ecb_ct).unwrap();
        assert_eq!(&ecb_pt, b"0123456789ABCDEF");

        let cbc_ct = aes_cbc_encrypt(&key, &iv16, b"hello opus audio frame").unwrap();
        let cbc_pt = aes_cbc_decrypt(&key, &iv16, &cbc_ct).unwrap();
        assert_eq!(&cbc_pt, b"hello opus audio frame");

        let (tag, gcm_ct) = aes_gcm_encrypt(&key, &iv12, b"control packet payload").unwrap();
        let gcm_pt = aes_gcm_decrypt(&key, &iv12, &tag, &gcm_ct).unwrap();
        assert_eq!(&gcm_pt, b"control packet payload");
    }
}
