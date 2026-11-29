use aes::cipher::{BlockEncrypt, KeyInit, KeyIvInit, StreamCipher};
use aes::Aes256;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use std::collections::HashMap;

pub const SRTP_KEY_BLOB_LEN: usize = 46;
const SRTP_MASTER_KEY_LEN: usize = 32;
const AUTH_TAG_LEN: usize = 10; // HMAC-SHA1-80
const RTP_HEADER_MIN: usize = 12;

type Aes256Ctr = ctr::Ctr128BE<Aes256>;
type HmacSha1 = Hmac<Sha1>;

fn split_blob(blob: &[u8; SRTP_KEY_BLOB_LEN]) -> ([u8; 32], [u8; 14]) {
    let mut key = [0u8; 32];
    let mut salt = [0u8; 14];
    key.copy_from_slice(&blob[..SRTP_MASTER_KEY_LEN]);
    salt.copy_from_slice(&blob[SRTP_MASTER_KEY_LEN..SRTP_KEY_BLOB_LEN]);
    (key, salt)
}

/// RFC 3711 §4.3.1 SRTP KDF (AES-256-CM)
fn srtp_kdf(master_key: &[u8; 32], master_salt: &[u8; 14], label: u8, out_len: usize) -> Vec<u8> {
    let mut iv0 = [0u8; 14];
    for i in 0..14 {
        iv0[i] = master_salt[i];
    }
    iv0[7] ^= label;

    let ecb = Aes256::new_from_slice(master_key).unwrap();
    let mut out = Vec::with_capacity(out_len + 16);
    let mut counter: u16 = 0;
    while out.len() < out_len {
        let mut block = [0u8; 16];
        block[..14].copy_from_slice(&iv0);
        block[14..16].copy_from_slice(&counter.to_be_bytes());
        ecb.encrypt_block((&mut block).into());
        out.extend_from_slice(&block);
        counter = counter.wrapping_add(1);
    }
    out.truncate(out_len);
    out
}

fn build_rtp_iv(salt: &[u8; 14], ssrc: u32, roc: u32, seq: u16) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(salt);
    let ssrc_be = ssrc.to_be_bytes();
    for i in 0..4 {
        iv[4 + i] ^= ssrc_be[i];
    }
    let index: u64 = ((roc as u64) << 16) | (seq as u64);
    let idx_be = index.to_be_bytes(); // 8 bytes, low 6 bytes = 48-bit index
    for i in 0..6 {
        iv[8 + i] ^= idx_be[2 + i];
    }
    iv
}

fn build_rtcp_iv(salt: &[u8; 14], ssrc: u32, index: u32) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(salt);
    let ssrc_be = ssrc.to_be_bytes();
    for i in 0..4 {
        iv[4 + i] ^= ssrc_be[i];
    }
    let idx_be = index.to_be_bytes();
    for i in 0..4 {
        iv[10 + i] ^= idx_be[i];
    }
    iv
}

fn verify_hmac_sha1_80(auth_key: &[u8], parts: &[&[u8]], expected_tag: &[u8]) -> bool {
    let mut mac = <HmacSha1 as Mac>::new_from_slice(auth_key).unwrap();
    for p in parts {
        mac.update(p);
    }
    let result = mac.finalize().into_bytes();
    // 常量时间比较前 10 字节
    let mut diff = 0u8;
    for i in 0..AUTH_TAG_LEN {
        diff |= result[i] ^ expected_tag[i];
    }
    diff == 0
}

fn compute_hmac_sha1_80(auth_key: &[u8], parts: &[&[u8]]) -> [u8; AUTH_TAG_LEN] {
    let mut mac = <HmacSha1 as Mac>::new_from_slice(auth_key).unwrap();
    for p in parts {
        mac.update(p);
    }
    let result = mac.finalize().into_bytes();
    let mut tag = [0u8; AUTH_TAG_LEN];
    tag.copy_from_slice(&result[..AUTH_TAG_LEN]);
    tag
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SsrcStats {
    pub roc: u32,
    pub max_seq: u16,
    pub initialized: bool,
    pub packet_count: u64,
}

/// 解密后的 RTP 包头信息 + 明文载荷
#[derive(Debug, Clone)]
pub struct DecryptedRtp {
    pub pt: u8,
    pub marker: bool,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub extension: Vec<u8>,
    pub payload: Vec<u8>,
}

/// SRTP 解密器（AES-256-CTR + HMAC-SHA1-80，按 SSRC 独立维护 ROC）
pub struct SrtpDecryptor {
    cipher_key: [u8; 32],
    auth_key: [u8; 20],
    salt: [u8; 14],
    states: HashMap<u32, SsrcStats>,
}

impl SrtpDecryptor {
    pub fn from_blob(blob: &[u8; SRTP_KEY_BLOB_LEN]) -> Self {
        let (mk, ms) = split_blob(blob);
        let mut cipher_key = [0u8; 32];
        let mut auth_key = [0u8; 20];
        let mut salt = [0u8; 14];
        cipher_key.copy_from_slice(&srtp_kdf(&mk, &ms, 0, 32));
        auth_key.copy_from_slice(&srtp_kdf(&mk, &ms, 1, 20));
        salt.copy_from_slice(&srtp_kdf(&mk, &ms, 2, 14));
        Self {
            cipher_key,
            auth_key,
            salt,
            states: HashMap::new(),
        }
    }

    pub fn stats(&self) -> &HashMap<u32, SsrcStats> {
        &self.states
    }

    pub fn decrypt(&mut self, pkt: &[u8]) -> Option<DecryptedRtp> {
        if pkt.len() < RTP_HEADER_MIN + AUTH_TAG_LEN {
            return None;
        }
        let body_len = pkt.len() - AUTH_TAG_LEN;
        let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
        let ssrc = u32::from_be_bytes(pkt[8..12].try_into().ok()?);

        let cur = self.states.get(&ssrc).copied().unwrap_or_default();
        let roc_guess = if !cur.initialized {
            0
        } else {
            let diff = (seq as i32) - (cur.max_seq as i32);
            if diff > 0x7FFF {
                cur.roc.saturating_sub(1)
            } else if diff < -0x7FFF {
                cur.roc.saturating_add(1)
            } else {
                cur.roc
            }
        };

        let candidates = [roc_guess, cur.roc, roc_guess.saturating_add(1), roc_guess.saturating_sub(1)];
        // 去重尝试
        let mut tried = Vec::with_capacity(4);
        for roc in candidates {
            if tried.contains(&roc) {
                continue;
            }
            tried.push(roc);
            if let Some(dec) = self.try_decrypt(pkt, body_len, seq, ssrc, roc) {
                let entry = self.states.entry(ssrc).or_default();
                let new_full = ((roc as u64) << 16) | (seq as u64);
                let cur_full = ((entry.roc as u64) << 16) | (entry.max_seq as u64);
                if !entry.initialized || new_full > cur_full {
                    entry.roc = roc;
                    entry.max_seq = seq;
                    entry.initialized = true;
                }
                entry.packet_count += 1;
                return Some(dec);
            }
        }
        None
    }

    fn try_decrypt(
        &self,
        pkt: &[u8],
        body_len: usize,
        seq: u16,
        ssrc: u32,
        roc: u32,
    ) -> Option<DecryptedRtp> {
        let roc_be = roc.to_be_bytes();
        if !verify_hmac_sha1_80(
            &self.auth_key,
            &[&pkt[..body_len], &roc_be],
            &pkt[body_len..body_len + AUTH_TAG_LEN],
        ) {
            return None;
        }

        let b0 = pkt[0];
        let cc = (b0 & 0x0F) as usize;
        let mut hdr_len = RTP_HEADER_MIN + cc * 4;
        let mut extension = Vec::new();
        if ((b0 >> 4) & 1) != 0 {
            if hdr_len + 4 > body_len {
                return None;
            }
            let ext_words = u16::from_be_bytes([pkt[hdr_len + 2], pkt[hdr_len + 3]]) as usize;
            let ext_bytes = ext_words * 4;
            if hdr_len + 4 + ext_bytes > body_len {
                return None;
            }
            extension.extend_from_slice(&pkt[hdr_len + 4..hdr_len + 4 + ext_bytes]);
            hdr_len += 4 + ext_bytes;
        }
        if hdr_len > body_len {
            return None;
        }

        let marker = (pkt[1] & 0x80) != 0;
        let pt = pkt[1] & 0x7F;
        let timestamp = u32::from_be_bytes(pkt[4..8].try_into().ok()?);

        let mut payload = pkt[hdr_len..body_len].to_vec();
        if !payload.is_empty() {
            let iv = build_rtp_iv(&self.salt, ssrc, roc, seq);
            let mut cipher = Aes256Ctr::new(&self.cipher_key.into(), &iv.into());
            cipher.apply_keystream(&mut payload);
        }

        Some(DecryptedRtp {
            pt,
            marker,
            seq,
            timestamp,
            ssrc,
            extension,
            payload,
        })
    }

    /// 找出最活跃的一组连续 SSRC（每组最多 group_size 个）
    pub fn primary_ssrc_group(&self, group_size: usize) -> Vec<u32> {
        if self.states.is_empty() {
            return Vec::new();
        }
        let mut ssrcs: Vec<u32> = self.states.keys().copied().collect();
        ssrcs.sort_unstable();
        let cap = group_size.max(1);

        let mut groups: Vec<Vec<u32>> = vec![vec![ssrcs[0]]];
        for s in ssrcs.into_iter().skip(1) {
            let last_group = groups.last_mut().unwrap();
            let prev = *last_group.last().unwrap();
            if s.saturating_sub(prev) <= 1 && last_group.len() < cap {
                last_group.push(s);
            } else {
                groups.push(vec![s]);
            }
        }
        groups.sort_by_key(|g| {
            let sum: u64 = g
                .iter()
                .map(|s| self.states.get(s).map(|st| st.packet_count).unwrap_or(0))
                .sum();
            std::cmp::Reverse(sum)
        });
        groups.into_iter().next().unwrap_or_default()
    }
}

/// SRTP 加密器（用于向 Mac 发送 PT=101 音频保活包）
pub struct SrtpEncryptor {
    cipher_key: [u8; 32],
    auth_key: [u8; 20],
    salt: [u8; 14],
    pub ssrc: u32,
    seq: u16,
    roc: u32,
    ts: u32,
}

impl SrtpEncryptor {
    pub fn from_blob(blob: &[u8; SRTP_KEY_BLOB_LEN], ssrc: u32) -> Self {
        let (mk, ms) = split_blob(blob);
        let mut cipher_key = [0u8; 32];
        let mut auth_key = [0u8; 20];
        let mut salt = [0u8; 14];
        cipher_key.copy_from_slice(&srtp_kdf(&mk, &ms, 0, 32));
        auth_key.copy_from_slice(&srtp_kdf(&mk, &ms, 1, 20));
        salt.copy_from_slice(&srtp_kdf(&mk, &ms, 2, 14));
        Self {
            cipher_key,
            auth_key,
            salt,
            ssrc,
            seq: 0,
            roc: 0,
            ts: 0,
        }
    }

    pub fn encrypt(&mut self, payload: &[u8], pt: u8, marker: bool) -> Vec<u8> {
        let seq = self.seq;
        let roc = self.roc;
        let ts = self.ts;
        let (next_seq, wrapped) = self.seq.overflowing_add(1);
        self.seq = next_seq;
        if wrapped {
            self.roc = self.roc.wrapping_add(1);
        }
        self.ts = self.ts.wrapping_add(480);

        let mut out = Vec::with_capacity(12 + payload.len() + AUTH_TAG_LEN);
        out.push(0x80);
        out.push((pt & 0x7F) | if marker { 0x80 } else { 0 });
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&ts.to_be_bytes());
        out.extend_from_slice(&self.ssrc.to_be_bytes());

        let mut ct = payload.to_vec();
        let iv = build_rtp_iv(&self.salt, self.ssrc, roc, seq);
        let mut cipher = Aes256Ctr::new(&self.cipher_key.into(), &iv.into());
        cipher.apply_keystream(&mut ct);
        out.extend_from_slice(&ct);

        let roc_be = roc.to_be_bytes();
        let tag = compute_hmac_sha1_80(&self.auth_key, &[&out, &roc_be]);
        out.extend_from_slice(&tag);
        out
    }
}

/// SRTCP 解密器（labels 3/4/5）
pub struct SrtcpDecryptor {
    cipher_key: [u8; 32],
    auth_key: [u8; 20],
    salt: [u8; 14],
}

impl SrtcpDecryptor {
    pub fn from_blob(blob: &[u8; SRTP_KEY_BLOB_LEN]) -> Self {
        let (mk, ms) = split_blob(blob);
        let mut cipher_key = [0u8; 32];
        let mut auth_key = [0u8; 20];
        let mut salt = [0u8; 14];
        cipher_key.copy_from_slice(&srtp_kdf(&mk, &ms, 3, 32));
        auth_key.copy_from_slice(&srtp_kdf(&mk, &ms, 4, 20));
        salt.copy_from_slice(&srtp_kdf(&mk, &ms, 5, 14));
        Self {
            cipher_key,
            auth_key,
            salt,
        }
    }

    pub fn unprotect(&self, pkt: &[u8]) -> Option<Vec<u8>> {
        if pkt.len() < 8 + 4 + AUTH_TAG_LEN {
            return None;
        }
        let body = &pkt[..pkt.len() - AUTH_TAG_LEN];
        let tag = &pkt[pkt.len() - AUTH_TAG_LEN..];
        if !verify_hmac_sha1_80(&self.auth_key, &[body], tag) {
            return None;
        }
        let e_index = u32::from_be_bytes(body[body.len() - 4..].try_into().ok()?);
        let encrypted = (e_index & 0x8000_0000) != 0;
        let index = e_index & 0x7FFF_FFFF;

        let hdr = &body[..8];
        let mut data = body[8..body.len() - 4].to_vec();
        if encrypted {
            let ssrc = u32::from_be_bytes(hdr[4..8].try_into().ok()?);
            let iv = build_rtcp_iv(&self.salt, ssrc, index);
            let mut cipher = Aes256Ctr::new(&self.cipher_key.into(), &iv.into());
            cipher.apply_keystream(&mut data);
        }

        let mut out = Vec::with_capacity(8 + data.len());
        out.extend_from_slice(hdr);
        out.extend_from_slice(&data);
        Some(out)
    }
}

/// SRTCP 加密器（发送 RR / SR / FIR / PLI / NACK / LTRP-ACK）
pub struct SrtcpEncryptor {
    cipher_key: [u8; 32],
    auth_key: [u8; 20],
    salt: [u8; 14],
    index: u32,
}

impl SrtcpEncryptor {
    pub fn from_blob(blob: &[u8; SRTP_KEY_BLOB_LEN]) -> Self {
        let (mk, ms) = split_blob(blob);
        let mut cipher_key = [0u8; 32];
        let mut auth_key = [0u8; 20];
        let mut salt = [0u8; 14];
        cipher_key.copy_from_slice(&srtp_kdf(&mk, &ms, 3, 32));
        auth_key.copy_from_slice(&srtp_kdf(&mk, &ms, 4, 20));
        salt.copy_from_slice(&srtp_kdf(&mk, &ms, 5, 14));
        Self {
            cipher_key,
            auth_key,
            salt,
            index: 0,
        }
    }

    pub fn protect(&mut self, rtcp_pkt: &[u8]) -> Vec<u8> {
        let index = self.index;
        self.index = self.index.wrapping_add(1);

        let hdr = &rtcp_pkt[..8];
        let mut ct = rtcp_pkt[8..].to_vec();
        let ssrc = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
        let iv = build_rtcp_iv(&self.salt, ssrc, index);
        let mut cipher = Aes256Ctr::new(&self.cipher_key.into(), &iv.into());
        cipher.apply_keystream(&mut ct);

        let mut out = Vec::with_capacity(8 + ct.len() + 4 + AUTH_TAG_LEN);
        out.extend_from_slice(hdr);
        out.extend_from_slice(&ct);
        out.extend_from_slice(&(0x8000_0000 | (index & 0x7FFF_FFFF)).to_be_bytes());
        let tag = compute_hmac_sha1_80(&self.auth_key, &[&out]);
        out.extend_from_slice(&tag);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_srtp_roundtrip() {
        let blob = [0xABu8; SRTP_KEY_BLOB_LEN];
        let mut enc = SrtpEncryptor::from_blob(&blob, 0x1234_5678);
        let mut dec = SrtpDecryptor::from_blob(&blob);

        let pkt = enc.encrypt(b"video-nalu-payload", 100, true);
        let out = dec.decrypt(&pkt).expect("SRTP decrypt should succeed");
        assert_eq!(out.pt, 100);
        assert!(out.marker);
        assert_eq!(out.ssrc, 0x1234_5678);
        assert_eq!(out.payload, b"video-nalu-payload");
    }

    #[test]
    fn test_srtcp_roundtrip() {
        let blob = [0x5Au8; SRTP_KEY_BLOB_LEN];
        let mut enc = SrtcpEncryptor::from_blob(&blob);
        let dec = SrtcpDecryptor::from_blob(&blob);

        let rtcp = vec![0x80, 201, 0, 1, 0x11, 0x22, 0x33, 0x44];
        let wire = enc.protect(&rtcp);
        let plain = dec.unprotect(&wire).expect("SRTCP decrypt should succeed");
        assert_eq!(plain, rtcp);
    }
}
