use aes::cipher::{BlockDecrypt, KeyInit};
use aes::Aes128;
use anyhow::{bail, Result};
use sha1::{Digest as _, Sha1};
use std::io::Write;
use std::net::TcpStream;
use std::sync::Mutex;

const MAC_LEN: usize = 20; // 普通 SHA-1(u32_be(seq) || framed_plaintext)
const BLOCK_LEN: usize = 16;
const DECRYPT_COUNTER_WINDOW: u32 = 6;

/// 持久单向 AES-128-CBC 上下文（不跨记录重置 IV）
struct PersistentAesCbc {
    cipher: Aes128,
    iv: [u8; 16],
}

impl PersistentAesCbc {
    fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self {
            cipher: Aes128::new_from_slice(key).unwrap(),
            iv: *iv,
        }
    }

    fn encrypt_in_place(&mut self, buf: &mut [u8]) {
        use aes::cipher::BlockEncrypt;
        debug_assert_eq!(buf.len() % 16, 0);
        for chunk in buf.chunks_exact_mut(16) {
            for i in 0..16 {
                chunk[i] ^= self.iv[i];
            }
            self.cipher.encrypt_block(chunk.into());
            self.iv.copy_from_slice(chunk);
        }
    }

    fn decrypt_in_place(&mut self, buf: &mut [u8]) {
        debug_assert_eq!(buf.len() % 16, 0);
        for chunk in buf.chunks_exact_mut(16) {
            let mut next_iv = [0u8; 16];
            next_iv.copy_from_slice(chunk);
            self.cipher.decrypt_block(chunk.into());
            for i in 0..16 {
                chunk[i] ^= self.iv[i];
            }
            self.iv = next_iv;
        }
    }
}

struct CipherInner {
    enc: PersistentAesCbc,
    dec: PersistentAesCbc,
    enc_ctr: u32,
    dec_ctr: u32,
}

/// Apple enc1103 (0x44f) 双向控制通道加密流
pub struct StreamCipher {
    pub cbc_key: [u8; 16],
    inner: Mutex<CipherInner>,
}

impl StreamCipher {
    /// 从 36 字节 1103 载荷（u32 generation || 16B enc_key || 16B enc_iv）解包构造
    pub fn from_1103_blob(blob_36: &[u8], wrap_key: &[u8; 16]) -> Result<Self> {
        if blob_36.len() != 36 {
            bail!("enc1103 载荷必须为 36 字节，实际 {} 字节", blob_36.len());
        }
        let ecb = Aes128::new_from_slice(wrap_key).unwrap();

        let mut cbc_key = [0u8; 16];
        cbc_key.copy_from_slice(&blob_36[4..20]);
        ecb.decrypt_block((&mut cbc_key).into());

        let mut cbc_iv = [0u8; 16];
        cbc_iv.copy_from_slice(&blob_36[20..36]);
        ecb.decrypt_block((&mut cbc_iv).into());

        Ok(Self {
            cbc_key,
            inner: Mutex::new(CipherInner {
                enc: PersistentAesCbc::new(&cbc_key, &cbc_iv),
                dec: PersistentAesCbc::new(&cbc_key, &cbc_iv),
                enc_ctr: 0,
                dec_ctr: 0,
            }),
        })
    }

    /// 供测试或直接构造
    pub fn from_raw_key_iv(cbc_key: [u8; 16], cbc_iv: [u8; 16]) -> Self {
        Self {
            cbc_key,
            inner: Mutex::new(CipherInner {
                enc: PersistentAesCbc::new(&cbc_key, &cbc_iv),
                dec: PersistentAesCbc::new(&cbc_key, &cbc_iv),
                enc_ctr: 0,
                dec_ctr: 0,
            }),
        }
    }

    fn encrypt_locked(inner: &mut CipherInner, plaintext: &[u8]) -> Result<Vec<u8>> {
        if plaintext.len() > u16::MAX as usize {
            bail!("enc1103 单条消息超过 65535 字节");
        }
        let counter = inner.enc_ctr;
        let raw_len = 2 + plaintext.len() + MAC_LEN;
        let pad_len = (BLOCK_LEN - (raw_len % BLOCK_LEN)) % BLOCK_LEN;
        let total_len = raw_len + pad_len;

        let mut block = Vec::with_capacity(total_len);
        block.extend_from_slice(&(plaintext.len() as u16).to_be_bytes());
        block.extend_from_slice(plaintext);
        block.resize(2 + plaintext.len() + pad_len, 0u8);

        let mut sha = Sha1::new();
        sha.update(counter.to_be_bytes());
        sha.update(&block);
        let mac = sha.finalize();
        block.extend_from_slice(&mac);

        inner.enc.encrypt_in_place(&mut block);
        inner.enc_ctr = counter.wrapping_add(1);

        let mut wire = Vec::with_capacity(2 + block.len());
        wire.extend_from_slice(&(block.len() as u16).to_be_bytes());
        wire.extend_from_slice(&block);
        Ok(wire)
    }

    pub fn encrypt_message(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let mut inner = self.inner.lock().unwrap();
        Self::encrypt_locked(&mut inner, plaintext)
    }

    /// 原子加密并发送，保证多线程下 counter 顺序与 TCP 字节序严格一致
    pub fn encrypt_and_send(&self, stream: &mut TcpStream, plaintext: &[u8]) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let wire = Self::encrypt_locked(&mut inner, plaintext)?;
        stream.write_all(&wire)?;
        Ok(())
    }

    /// 解密单个密文块（不含前置 u16 长度）
    pub fn decrypt_block(&self, ciphertext: &[u8]) -> Option<Vec<u8>> {
        if ciphertext.is_empty() || ciphertext.len() % BLOCK_LEN != 0 {
            return None;
        }
        let mut plain = ciphertext.to_vec();
        let ctr_start = {
            let mut inner = self.inner.lock().unwrap();
            inner.dec.decrypt_in_place(&mut plain);
            let s = inner.dec_ctr;
            inner.dec_ctr = inner.dec_ctr.wrapping_add(1);
            s
        };

        if plain.len() <= MAC_LEN + 2 {
            return None;
        }
        let split = plain.len() - MAC_LEN;
        let (body, mac) = plain.split_at(split);

        let start = ctr_start.saturating_sub(1);
        let end = ctr_start.saturating_add(DECRYPT_COUNTER_WINDOW);
        for c in start..end {
            let mut sha = Sha1::new();
            sha.update(c.to_be_bytes());
            sha.update(body);
            let expected = sha.finalize();
            if expected.as_slice() == mac {
                let mut inner = self.inner.lock().unwrap();
                inner.dec_ctr = c.wrapping_add(1);
                let inner_len = u16::from_be_bytes([body[0], body[1]]) as usize;
                if 2 + inner_len <= body.len() {
                    return Some(body[2..2 + inner_len].to_vec());
                }
                return None;
            }
        }
        None
    }

    /// 流式解密缓冲区内所有完整帧，返回 (已解密消息列表, 消耗字节数)
    pub fn decrypt_stream(&self, data: &[u8]) -> (Vec<Vec<u8>>, usize) {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 2 <= data.len() {
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            if len == 0 || len % BLOCK_LEN != 0 || pos + 2 + len > data.len() {
                break;
            }
            if let Some(msg) = self.decrypt_block(&data[pos + 2..pos + 2 + len]) {
                out.push(msg);
            }
            pos += 2 + len;
        }
        (out, pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_enc1103_roundtrip_multi_records() {
        let key = [0x11u8; 16];
        let iv = [0x22u8; 16];
        let sender = StreamCipher::from_raw_key_iv(key, iv);
        let receiver = StreamCipher::from_raw_key_iv(key, iv);

        let mut wire = Vec::new();
        for i in 0..10u32 {
            let msg = format!("hello-apple-rfb-{i}").into_bytes();
            wire.extend_from_slice(&sender.encrypt_message(&msg).unwrap());
        }

        let (msgs, consumed) = receiver.decrypt_stream(&wire);
        assert_eq!(consumed, wire.len());
        assert_eq!(msgs.len(), 10);
        for (i, m) in msgs.iter().enumerate() {
            assert_eq!(m, format!("hello-apple-rfb-{i}").as_bytes());
        }
    }

    #[test]
    fn test_enc1103_tampered_mac_rejected() {
        let key = [0x33u8; 16];
        let iv = [0x44u8; 16];
        let sender = StreamCipher::from_raw_key_iv(key, iv);
        let receiver = StreamCipher::from_raw_key_iv(key, iv);

        let mut wire = sender.encrypt_message(b"secret").unwrap();
        let last = wire.len() - 1;
        wire[last] ^= 0xFF;
        assert!(receiver.decrypt_block(&wire[2..]).is_none());
    }
}
