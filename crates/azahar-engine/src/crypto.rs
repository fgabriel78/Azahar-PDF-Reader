use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use md5::{Digest as _, Md5};
use sha2::{Sha256, Sha384, Sha512};

use crate::limits::{PdfError, Result};
use crate::object::{Dict, ObjRef};

const PDF_PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptMethod {
    None,
    V2Rc4,
    AesV2,
    AesV3,
}

#[derive(Debug, Clone)]
pub struct SecurityHandler {
    pub file_key: Vec<u8>,
    pub version: i64,
    pub revision: i64,
    pub key_len_bytes: usize,
    pub str_method: CryptMethod,
    pub stm_method: CryptMethod,
    pub encrypt_obj_num: Option<u32>,
}

impl SecurityHandler {
    /// Parse a Standard Security Handler `/Encrypt` dictionary and derive the file encryption key.
    pub fn from_encrypt_dict(
        enc: &Dict,
        file_id_first: &[u8],
        password: &[u8],
        encrypt_obj_num: Option<u32>,
    ) -> Result<Self> {
        let filter = enc.get("Filter").and_then(|o| o.as_name()).unwrap_or("");
        if filter != "Standard" {
            return Err(PdfError::Encrypted(format!(
                "unsupported security handler filter: {filter}"
            )));
        }
        let v = enc.get("V").and_then(|o| o.as_int()).unwrap_or(0);
        let r = enc.get("R").and_then(|o| o.as_int()).unwrap_or(2);
        let length_bits = enc
            .get("Length")
            .and_then(|o| o.as_int())
            .unwrap_or(if v == 1 { 40 } else { 128 });
        let key_len_bytes = (length_bits.clamp(40, 256) / 8) as usize;

        if v > 5 || r > 6 || (v == 5 && r != 5 && r != 6) {
            return Err(PdfError::Encrypted(format!(
                "unsupported encryption version V={v} R={r}"
            )));
        }

        let o_val = enc
            .get("O")
            .and_then(|o| o.as_bytes())
            .ok_or_else(|| PdfError::Encrypted("missing /O entry".to_string()))?;
        let u_val = enc
            .get("U")
            .and_then(|o| o.as_bytes())
            .ok_or_else(|| PdfError::Encrypted("missing /U entry".to_string()))?;
        let p_val = enc.get("P").and_then(|o| o.as_int()).unwrap_or(0) as i32;
        let encrypt_metadata = enc
            .get("EncryptMetadata")
            .and_then(|o| o.as_bool())
            .unwrap_or(true);

        let mut str_method = if v == 5 {
            CryptMethod::AesV3
        } else {
            CryptMethod::V2Rc4
        };
        let mut stm_method = str_method;
        if v == 4 || v == 5 {
            let cf = enc.get("CF").and_then(|o| o.as_dict());
            let resolve_cfm = |name: &str| -> CryptMethod {
                if name == "Identity" {
                    return CryptMethod::None;
                }
                if let Some(cf_dict) = cf {
                    if let Some(sub) = cf_dict.get(name).and_then(|o| o.as_dict()) {
                        match sub.get("CFM").and_then(|o| o.as_name()).unwrap_or("None") {
                            "AESV3" => return CryptMethod::AesV3,
                            "AESV2" => return CryptMethod::AesV2,
                            "V2" => return CryptMethod::V2Rc4,
                            _ => return CryptMethod::None,
                        }
                    }
                }
                if v == 5 {
                    CryptMethod::AesV3
                } else {
                    CryptMethod::V2Rc4
                }
            };
            if let Some(s) = enc.get("StrF").and_then(|o| o.as_name()) {
                str_method = resolve_cfm(s);
            }
            if let Some(s) = enc.get("StmF").and_then(|o| o.as_name()) {
                stm_method = resolve_cfm(s);
            }
        }

        // ISO 32000 §7.6.5: if neither strings nor streams are encrypted (e.g. /AuthEvent /EFOpen
        // with /StrF /Identity /StmF /Identity), opening the document does not require a password.
        if str_method == CryptMethod::None && stm_method == CryptMethod::None {
            return Ok(Self {
                file_key: Vec::new(),
                version: v,
                revision: r,
                key_len_bytes,
                str_method,
                stm_method,
                encrypt_obj_num,
            });
        }

        if v == 5 {
            let ue_val = enc.get("UE").and_then(|o| o.as_bytes()).unwrap_or(&[]);
            let oe_val = enc.get("OE").and_then(|o| o.as_bytes()).unwrap_or(&[]);
            let pw = &password[..password.len().min(127)];
            let file_key = derive_v5_file_key(pw, u_val, ue_val, o_val, oe_val, r)
                .ok_or_else(|| PdfError::Encrypted("invalid password for AES-256 PDF".to_string()))?;
            return Ok(Self {
                file_key,
                version: v,
                revision: r,
                key_len_bytes: 32,
                str_method,
                stm_method,
                encrypt_obj_num,
            });
        }

        let file_key = derive_file_key(
            password,
            o_val,
            p_val,
            file_id_first,
            r,
            key_len_bytes,
            encrypt_metadata,
        );

        // Verify user password matches /U.
        if !verify_user_password(&file_key, u_val, file_id_first, r) {
            // Try owner password fallback in case caller gave owner password or file allows empty user.
            if let Some(recovered) = try_owner_password(password, o_val, r, key_len_bytes) {
                let owner_key = derive_file_key(
                    &recovered,
                    o_val,
                    p_val,
                    file_id_first,
                    r,
                    key_len_bytes,
                    encrypt_metadata,
                );
                if verify_user_password(&owner_key, u_val, file_id_first, r) {
                    return Ok(Self {
                        file_key: owner_key,
                        version: v,
                        revision: r,
                        key_len_bytes,
                        str_method,
                        stm_method,
                        encrypt_obj_num,
                    });
                }
            }
            return Err(PdfError::Encrypted(
                "invalid password for encrypted PDF".to_string(),
            ));
        }

        Ok(Self {
            file_key,
            version: v,
            revision: r,
            key_len_bytes,
            str_method,
            stm_method,
            encrypt_obj_num,
        })
    }

    pub fn decrypt_string(&self, obj_ref: ObjRef, data: &[u8]) -> Vec<u8> {
        if self.encrypt_obj_num == Some(obj_ref.num) || self.str_method == CryptMethod::None {
            return data.to_vec();
        }
        self.decrypt_with_method(obj_ref, data, self.str_method)
    }

    pub fn decrypt_stream(&self, obj_ref: ObjRef, data: &[u8]) -> Vec<u8> {
        if self.encrypt_obj_num == Some(obj_ref.num) || self.stm_method == CryptMethod::None {
            return data.to_vec();
        }
        self.decrypt_with_method(obj_ref, data, self.stm_method)
    }

    fn decrypt_with_method(&self, obj_ref: ObjRef, data: &[u8], method: CryptMethod) -> Vec<u8> {
        if method == CryptMethod::AesV3 {
            return aes256_cbc_decrypt(&self.file_key, data, true)
                .unwrap_or_else(|| data.to_vec());
        }
        let mut h = Md5::new();
        h.update(&self.file_key);
        let n = obj_ref.num.to_le_bytes();
        let g = obj_ref.gen.to_le_bytes();
        h.update(&n[..3]);
        h.update(&g[..2]);
        if method == CryptMethod::AesV2 {
            h.update(b"sAlT");
        }
        let digest = h.finalize();
        let key_len = (self.file_key.len() + 5).min(16);
        let obj_key = &digest[..key_len];

        match method {
            CryptMethod::None | CryptMethod::AesV3 => data.to_vec(),
            CryptMethod::V2Rc4 => rc4(obj_key, data),
            CryptMethod::AesV2 => aes128_cbc_decrypt(obj_key, data).unwrap_or_else(|| data.to_vec()),
        }
    }
}

fn pad_password(pw: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let n = pw.len().min(32);
    out[..n].copy_from_slice(&pw[..n]);
    if n < 32 {
        out[n..].copy_from_slice(&PDF_PADDING[..32 - n]);
    }
    out
}

fn derive_file_key(
    password: &[u8],
    o_val: &[u8],
    p_val: i32,
    file_id: &[u8],
    revision: i64,
    key_len_bytes: usize,
    encrypt_metadata: bool,
) -> Vec<u8> {
    let padded = pad_password(password);
    let mut h = Md5::new();
    h.update(padded);
    h.update(o_val);
    h.update(p_val.to_le_bytes());
    h.update(file_id);
    if revision >= 4 && !encrypt_metadata {
        h.update([0xFF, 0xFF, 0xFF, 0xFF]);
    }
    let mut digest = h.finalize().to_vec();
    let klen = key_len_bytes.min(16);
    if revision >= 3 {
        for _ in 0..50 {
            let mut h2 = Md5::new();
            h2.update(&digest[..klen]);
            digest = h2.finalize().to_vec();
        }
    }
    digest[..klen].to_vec()
}

fn verify_user_password(file_key: &[u8], u_val: &[u8], file_id: &[u8], revision: i64) -> bool {
    if revision == 2 {
        let computed = rc4(file_key, &PDF_PADDING);
        u_val.len() >= 16 && computed[..16] == u_val[..16]
    } else {
        let mut h = Md5::new();
        h.update(PDF_PADDING);
        h.update(file_id);
        let mut buf = h.finalize().to_vec();
        buf = rc4(file_key, &buf);
        for i in 1u8..=19 {
            let k: Vec<u8> = file_key.iter().map(|&b| b ^ i).collect();
            buf = rc4(&k, &buf);
        }
        u_val.len() >= 16 && buf[..16] == u_val[..16]
    }
}

fn try_owner_password(
    owner_pw: &[u8],
    o_val: &[u8],
    revision: i64,
    key_len_bytes: usize,
) -> Option<Vec<u8>> {
    if o_val.len() < 32 {
        return None;
    }
    let padded = pad_password(owner_pw);
    let mut digest = Md5::digest(padded).to_vec();
    let klen = key_len_bytes.min(16);
    if revision >= 3 {
        for _ in 0..50 {
            digest = Md5::digest(&digest[..klen]).to_vec();
        }
    }
    let key = &digest[..klen];
    let mut buf = o_val[..32].to_vec();
    if revision == 2 {
        buf = rc4(key, &buf);
    } else {
        for i in (0u8..=19).rev() {
            let k: Vec<u8> = key.iter().map(|&b| b ^ i).collect();
            buf = rc4(&k, &buf);
        }
    }
    Some(buf)
}

pub fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    let mut s = [0u8; 256];
    for (i, v) in s.iter_mut().enumerate() {
        *v = i as u8;
    }
    let mut j: u8 = 0;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let mut i: u8 = 0;
    j = 0;
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        let k = s[s[i as usize].wrapping_add(s[j as usize]) as usize];
        out.push(b ^ k);
    }
    out
}

fn aes128_cbc_decrypt(key: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    if key.len() != 16 || data.len() < 32 || (data.len() - 16) % 16 != 0 {
        return None;
    }
    let cipher = Aes128::new_from_slice(key).ok()?;
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&data[..16]);
    let ct = &data[16..];
    let mut out = Vec::with_capacity(ct.len());
    for chunk in ct.chunks_exact(16) {
        let mut block = aes::Block::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }
    // Strip PKCS#7 padding
    if let Some(&pad) = out.last() {
        let p = pad as usize;
        if p >= 1 && p <= 16 && p <= out.len() {
            if out[out.len() - p..].iter().all(|&b| b == pad) {
                out.truncate(out.len() - p);
            }
        }
    }
    Some(out)
}

/// ISO 32000-2 §7.6.4.3.3 (R=5) and §7.6.4.3.4 Algorithm 2.B (R=6) file key derivation.
fn derive_v5_file_key(
    pw: &[u8],
    u_val: &[u8],
    ue_val: &[u8],
    o_val: &[u8],
    oe_val: &[u8],
    revision: i64,
) -> Option<Vec<u8>> {
    // 1. Try user password against /U
    if u_val.len() >= 48 && ue_val.len() >= 32 {
        let check = hash_r5_r6(pw, &u_val[32..40], &[], revision);
        if check == u_val[..32] {
            let key = hash_r5_r6(pw, &u_val[40..48], &[], revision);
            return aes256_cbc_decrypt_raw(&key, &[0u8; 16], &ue_val[..32], false);
        }
    }
    // 2. Try owner password against /O
    if o_val.len() >= 48 && oe_val.len() >= 32 && u_val.len() >= 48 {
        let check = hash_r5_r6(pw, &o_val[32..40], &u_val[..48], revision);
        if check == o_val[..32] {
            let key = hash_r5_r6(pw, &o_val[40..48], &u_val[..48], revision);
            return aes256_cbc_decrypt_raw(&key, &[0u8; 16], &oe_val[..32], false);
        }
    }
    None
}

fn hash_r5_r6(pw: &[u8], salt: &[u8], u_data: &[u8], revision: i64) -> [u8; 32] {
    let mut k = {
        let mut h = Sha256::new();
        h.update(pw);
        h.update(salt);
        h.update(u_data);
        h.finalize().to_vec()
    };
    if revision == 5 {
        let mut out = [0u8; 32];
        out.copy_from_slice(&k[..32]);
        return out;
    }

    // Algorithm 2.B (R=6)
    let mut round = 0usize;
    loop {
        let k1_len = pw.len() + k.len() + u_data.len();
        let mut k1 = Vec::with_capacity(k1_len * 64);
        for _ in 0..64 {
            k1.extend_from_slice(pw);
            k1.extend_from_slice(&k);
            k1.extend_from_slice(u_data);
        }
        let e = aes128_cbc_encrypt_raw(&k[..16], &k[16..32], &k1);
        let sum_mod3 = e[..16].iter().fold(0u32, |acc, &b| acc + b as u32) % 3;
        k = match sum_mod3 {
            0 => Sha256::digest(&e).to_vec(),
            1 => Sha384::digest(&e).to_vec(),
            _ => Sha512::digest(&e).to_vec(),
        };
        round += 1;
        if round >= 64 {
            if let Some(&last) = e.last() {
                if (last as usize) <= round.saturating_sub(32) {
                    break;
                }
            } else {
                break;
            }
        }
        if round >= 1024 {
            break;
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&k[..32]);
    out
}

fn aes128_cbc_encrypt_raw(key: &[u8], iv: &[u8], data: &[u8]) -> Vec<u8> {
    let Ok(cipher) = Aes128::new_from_slice(key) else {
        return Vec::new();
    };
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&iv[..16]);
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(16) {
        let mut block = [0u8; 16];
        for i in 0..16 {
            block[i] = chunk[i] ^ prev[i];
        }
        let mut blk = aes::Block::from(block);
        cipher.encrypt_block(&mut blk);
        prev.copy_from_slice(&blk);
        out.extend_from_slice(&blk);
    }
    out
}

fn aes256_cbc_decrypt(key: &[u8], data: &[u8], strip_pad: bool) -> Option<Vec<u8>> {
    if key.len() != 32 || data.len() < 16 {
        return None;
    }
    if data.len() == 16 {
        return Some(Vec::new());
    }
    let iv = &data[..16];
    let ct = &data[16..];
    aes256_cbc_decrypt_raw(key, iv, ct, strip_pad)
}

fn aes256_cbc_decrypt_raw(key: &[u8], iv: &[u8], ct: &[u8], strip_pad: bool) -> Option<Vec<u8>> {
    if key.len() != 32 || iv.len() != 16 || ct.is_empty() || ct.len() % 16 != 0 {
        return None;
    }
    let cipher = Aes256::new_from_slice(key).ok()?;
    let mut prev = [0u8; 16];
    prev.copy_from_slice(iv);
    let mut out = Vec::with_capacity(ct.len());
    for chunk in ct.chunks_exact(16) {
        let mut block = aes::Block::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }
    if strip_pad {
        if let Some(&pad) = out.last() {
            let p = pad as usize;
            if p >= 1 && p <= 16 && p <= out.len() {
                if out[out.len() - p..].iter().all(|&b| b == pad) {
                    out.truncate(out.len() - p);
                }
            }
        }
    }
    Some(out)
}
