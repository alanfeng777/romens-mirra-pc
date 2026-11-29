use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use anyhow::{anyhow, bail, Context, Result};
use cbc::cipher::{block_padding::NoPadding, BlockEncryptMut, KeyIvInit};
use md5::{Digest as _, Md5};
use num_bigint::BigUint;
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use rsa::pkcs8::DecodePublicKey;
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};
use sha2::{Sha256, Sha512};
use std::io::Write;
use std::net::TcpStream;
use tracing::{info, warn};

use super::rfb::recv_exact;

const SRP_MODULUS_LEN: usize = 512; // 4096-bit
const SRP_HASH_LEN: usize = 64;     // SHA-512
const SRP_PBKDF2_DK_LEN: usize = 128;
const RSA_BLOCK_LEN: usize = 256;   // RSA-2048
const ARD_CRED_LEN: usize = 64;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;

/// 发送 0x21 + 空 RSA1 初始化，读取服务端 RSA-2048 公钥（DER）
fn rsa1_init(stream: &mut TcpStream) -> Result<RsaPublicKey> {
    let mut init = Vec::with_capacity(15);
    init.push(0x21);
    init.extend_from_slice(&10u32.to_be_bytes());
    init.extend_from_slice(&[0x01, 0x00]);
    init.extend_from_slice(b"RSA1");
    init.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    stream.write_all(&init)?;

    let pkt_len = u32::from_be_bytes(recv_exact(stream, 4)?.try_into().unwrap()) as usize;
    if pkt_len < 10 || pkt_len > 16384 {
        bail!("RSA1 公钥响应长度异常: {pkt_len}");
    }
    let pkt = recv_exact(stream, pkt_len)?;
    let key_len = u32::from_be_bytes(pkt[2..6].try_into().unwrap()) as usize;
    if 6 + key_len > pkt.len() {
        bail!("RSA1 DER 公钥截断: key_len={key_len}, pkt={}", pkt.len());
    }
    let der = &pkt[6..6 + key_len];
    let pubkey = RsaPublicKey::from_public_key_der(der)
        .or_else(|_| {
            // 兼容 PKCS#1 RSAPublicKey DER
            use rsa::pkcs1::DecodeRsaPublicKey;
            RsaPublicKey::from_pkcs1_der(der)
        })
        .context("解析服务端 RSA 公钥失败")?;
    Ok(pubkey)
}

/// 打包 64 字节 ARD 凭据槽：NUL 终止 + 随机填充
fn pack_ard_credential(value: &str) -> [u8; ARD_CRED_LEN] {
    let mut slot = [0u8; ARD_CRED_LEN];
    rand::thread_rng().fill_bytes(&mut slot);
    let bytes = value.as_bytes();
    let copy_len = bytes.len().min(ARD_CRED_LEN - 1);
    slot[..copy_len].copy_from_slice(&bytes[..copy_len]);
    slot[copy_len] = 0;
    slot
}

/// Type 33 非 SRP 路径（RSA1 + AES-128-ECB），返回 16 字节 enc1103 wrap key
pub fn do_nonsrp_auth(stream: &mut TcpStream, username: &str, password: &str) -> Result<[u8; 16]> {
    let server_pub = rsa1_init(stream)?;
    let mut rng = rand::thread_rng();
    let mut aes_key = [0u8; 16];
    rng.fill_bytes(&mut aes_key);

    let mut creds = [0u8; 128];
    creds[..64].copy_from_slice(&pack_ard_credential(username));
    creds[64..128].copy_from_slice(&pack_ard_credential(password));

    let cipher = Aes128::new_from_slice(&aes_key).unwrap();
    for chunk in creds.chunks_exact_mut(16) {
        cipher.encrypt_block(chunk.into());
    }

    let enc_aes_key = server_pub
        .encrypt(&mut rng, Pkcs1v15Encrypt, &aes_key)
        .context("RSA 加密 AES 密钥失败")?;

    let mut auth_blob = Vec::with_capacity(6 + 2 + 128 + 2 + enc_aes_key.len());
    auth_blob.extend_from_slice(&[0x01, 0x00]);
    auth_blob.extend_from_slice(b"RSA1");
    auth_blob.extend_from_slice(&[0x00, 0x01]);
    auth_blob.extend_from_slice(&creds);
    auth_blob.extend_from_slice(&[0x00, 0x01]);
    auth_blob.extend_from_slice(&enc_aes_key);

    stream.write_all(&(auth_blob.len() as u32).to_be_bytes())?;
    stream.write_all(&auth_blob)?;

    // 4 字节占位 + 4 字节 SecurityResult
    let _pad = recv_exact(stream, 4)?;
    let res = u32::from_be_bytes(recv_exact(stream, 4)?.try_into().unwrap());
    if res != 0 {
        bail!("非 SRP RSA1 认证失败: SecurityResult = {res}");
    }
    info!("认证成功 (Type 33 RSA1+AES)");
    Ok(aes_key)
}

struct SrpChallenge {
    n: BigUint,
    nb: Vec<u8>,
    g: BigUint,
    salt: Vec<u8>,
    b: BigUint,
    iterations: u64,
    cap: Vec<u8>,
}

fn pad_be(num: &BigUint, len: usize) -> Vec<u8> {
    let raw = num.to_bytes_be();
    if raw.len() >= len {
        return raw[raw.len() - len..].to_vec();
    }
    let mut out = vec![0u8; len];
    out[len - raw.len()..].copy_from_slice(&raw);
    out
}

fn parse_srp_challenge(s2c1: &[u8]) -> Result<SrpChallenge> {
    if s2c1.len() < 1000 {
        bail!(
            "SRP challenge 过短 ({}B)，服务端可能未进入 SRP 路径",
            s2c1.len()
        );
    }
    let mut p = 12usize;
    if s2c1[p] != 0 {
        bail!("SRP challenge 偏移 12 处缺少 0x00 标记 (got {:#x})", s2c1[p]);
    }
    p += 1;
    let nb = s2c1[p..p + SRP_MODULUS_LEN].to_vec();
    p += SRP_MODULUS_LEN;

    let g_len = u16::from_be_bytes([s2c1[p], s2c1[p + 1]]) as usize;
    p += 2;
    let g = BigUint::from_bytes_be(&s2c1[p..p + g_len]);
    p += g_len;

    let salt_len = s2c1[p] as usize;
    p += 1;
    let salt = s2c1[p..p + salt_len].to_vec();
    p += salt_len;

    let b_len = u16::from_be_bytes([s2c1[p], s2c1[p + 1]]) as usize;
    p += 2;
    let bb = s2c1[p..p + b_len].to_vec();
    p += b_len;

    let iterations = u64::from_be_bytes(s2c1[p..p + 8].try_into().unwrap());
    p += 8;
    if iterations == 0 || iterations > 1_000_000 {
        bail!("SRP PBKDF2 迭代次数超出合理范围: {iterations}");
    }

    let cap_len = u16::from_be_bytes([s2c1[p], s2c1[p + 1]]) as usize;
    p += 2;
    if p + cap_len > s2c1.len() {
        bail!("SRP challenge options 截断");
    }
    let cap = s2c1[p..p + cap_len].to_vec();

    Ok(SrpChallenge {
        n: BigUint::from_bytes_be(&nb),
        nb,
        g,
        salt,
        b: BigUint::from_bytes_be(&bb),
        iterations,
        cap,
    })
}

/// Apple SALTED-SHA512-PBKDF2 派生 x
fn derive_srp_x(salt: &[u8], iterations: u64, password: &str) -> BigUint {
    let mut dk = [0u8; SRP_PBKDF2_DK_LEN];
    pbkdf2_hmac::<Sha512>(password.as_bytes(), salt, iterations as u32, &mut dk);

    let mut h_inner = Sha512::new();
    h_inner.update(b":");
    h_inner.update(&dk);
    let inner = h_inner.finalize();

    let mut h_x = Sha512::new();
    h_x.update(salt);
    h_x.update(&inner);
    BigUint::from_bytes_be(&h_x.finalize())
}

/// Type 33 Apple SRP-6a (RFC 5054 4096-bit, SHA-512, PBKDF2)，返回 16 字节 enc1103 wrap key
pub fn do_srp_auth(stream: &mut TcpStream, username: &str, password: &str) -> Result<[u8; 16]> {
    let server_pub = rsa1_init(stream)?;
    let mut rng = rand::thread_rng();

    // c2s1: RSA 加密身份信封
    let user_b = username.as_bytes();
    let mut inner = Vec::with_capacity(4 + user_b.len() + 3);
    inner.extend_from_slice(&(user_b.len() as u32).to_be_bytes());
    inner.extend_from_slice(user_b);
    inner.extend_from_slice(&[0, 0, 0]);

    let mut payload = Vec::with_capacity(4 + inner.len());
    payload.extend_from_slice(&(inner.len() as u32).to_be_bytes());
    payload.extend_from_slice(&inner);

    let encrypted = server_pub
        .encrypt(&mut rng, Pkcs1v15Encrypt, &payload)
        .context("RSA 加密 SRP 身份信封失败")?;
    if encrypted.len() != RSA_BLOCK_LEN {
        bail!(
            "期望 256 字节 RSA-2048 密文块，实际为 {} 字节",
            encrypted.len()
        );
    }

    let mut c2s1 = Vec::with_capacity(4 + 650);
    c2s1.extend_from_slice(&650u32.to_be_bytes());
    c2s1.extend_from_slice(&1u16.to_le_bytes()); // 0x01 0x00
    c2s1.extend_from_slice(b"RSA1\x00\x02");
    c2s1.extend_from_slice(&(RSA_BLOCK_LEN as u16).to_be_bytes());
    c2s1.extend_from_slice(&encrypted);
    c2s1.extend_from_slice(&[0u8; 384]);
    stream.write_all(&c2s1)?;

    // s2c1: SRP challenge
    let s2c1_len = u32::from_be_bytes(recv_exact(stream, 4)?.try_into().unwrap()) as usize;
    let s2c1 = recv_exact(stream, s2c1_len)?;
    let ch = parse_srp_challenge(&s2c1)?;

    // SRP-6a 计算
    let g_padded = pad_be(&ch.g, SRP_MODULUS_LEN);

    let mut h_k = Sha512::new();
    h_k.update(&ch.nb);
    h_k.update(&g_padded);
    let k = BigUint::from_bytes_be(&h_k.finalize());

    let mut a_bytes = [0u8; 64];
    rng.fill_bytes(&mut a_bytes);
    let one = BigUint::from(1u32);
    let a = (BigUint::from_bytes_be(&a_bytes) % (&ch.n - &one)) + &one;

    let big_a = ch.g.modpow(&a, &ch.n);
    let ab = pad_be(&big_a, SRP_MODULUS_LEN);
    let bb_padded = pad_be(&ch.b, SRP_MODULUS_LEN);

    let mut h_u = Sha512::new();
    h_u.update(&ab);
    h_u.update(&bb_padded);
    let u = BigUint::from_bytes_be(&h_u.finalize());

    let x = derive_srp_x(&ch.salt, ch.iterations, password) % &ch.n;

    // S = (B - k * g^x mod N)^(a + u * x) mod N
    let kgx = (&k * ch.g.modpow(&x, &ch.n)) % &ch.n;
    let base = if ch.b >= kgx {
        &ch.b - &kgx
    } else {
        (&ch.b + &ch.n) - &kgx
    };
    let exp = &a + (&u * &x);
    let s = base.modpow(&exp, &ch.n);
    let sb = pad_be(&s, SRP_MODULUS_LEN);
    let session_k = Sha512::digest(&sb);

    // M1 = H(H(N) XOR H(g) || H("") || salt || A || B || K)
    let h_n = Sha512::digest(&ch.nb);
    let h_g = Sha512::digest(&g_padded);
    let mut xor_ng = [0u8; SRP_HASH_LEN];
    for i in 0..SRP_HASH_LEN {
        xor_ng[i] = h_n[i] ^ h_g[i];
    }
    let h_empty = Sha512::digest(b"");

    let mut h_m1 = Sha512::new();
    h_m1.update(&xor_ng);
    h_m1.update(&h_empty);
    h_m1.update(&ch.salt);
    h_m1.update(&ab);
    h_m1.update(&bb_padded);
    h_m1.update(&session_k);
    let m1 = h_m1.finalize();

    // c2s2
    let mut civ = [0u8; 16];
    rng.fill_bytes(&mut civ);

    let mut sd = Vec::new();
    sd.extend_from_slice(&(SRP_MODULUS_LEN as u16).to_be_bytes());
    sd.extend_from_slice(&ab);
    sd.push(SRP_HASH_LEN as u8);
    sd.extend_from_slice(&m1);
    sd.extend_from_slice(&(ch.cap.len() as u16).to_be_bytes());
    sd.extend_from_slice(&ch.cap);
    sd.push(16u8);
    sd.extend_from_slice(&civ);

    let mut pay = Vec::with_capacity(1076);
    pay.extend_from_slice(&1u16.to_le_bytes());
    pay.extend_from_slice(b"RSA1\x00\x02");
    pay.extend_from_slice(&((sd.len() + 4) as u16).to_be_bytes());
    pay.extend_from_slice(&(sd.len() as u32).to_be_bytes());
    pay.extend_from_slice(&sd);
    if pay.len() > 1076 {
        bail!("SRP c2s2 长度超出 1076 字节: {}", pay.len());
    }
    pay.resize(1076, 0);

    stream.write_all(&1076u32.to_be_bytes())?;
    stream.write_all(&pay)?;

    // 读取 M2 + SecurityResult
    let m2_len = u32::from_be_bytes(recv_exact(stream, 4)?.try_into().unwrap()) as usize;
    let _m2 = recv_exact(stream, m2_len)?;
    let res = u32::from_be_bytes(recv_exact(stream, 4)?.try_into().unwrap());
    if res != 0 {
        bail!("SRP-6a 认证被拒绝 (用户名或密码错误): SecurityResult = {res}");
    }

    let wrap_hash = Sha256::digest(&session_k);
    let mut wrap_key = [0u8; 16];
    wrap_key.copy_from_slice(&wrap_hash[..16]);
    info!("认证成功 (Type 33 Apple SRP-6a)");
    Ok(wrap_key)
}

/// Type 30 传统 Apple Diffie-Hellman (1024-bit + MD5 + AES-128-CBC zero IV)
pub fn do_dh30_auth(stream: &mut TcpStream, username: &str, password: &str) -> Result<[u8; 16]> {
    stream.write_all(&[0x1E])?;
    let hdr = recv_exact(stream, 4)?;
    let generator = u16::from_be_bytes([hdr[0], hdr[1]]);
    let keylen = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    if keylen == 0 || keylen > 512 {
        bail!("DH-30 keylen 异常: {keylen}");
    }
    let prime_bytes = recv_exact(stream, keylen)?;
    let server_pub_bytes = recv_exact(stream, keylen)?;

    let p = BigUint::from_bytes_be(&prime_bytes);
    let g = BigUint::from(generator);
    let server_pub = BigUint::from_bytes_be(&server_pub_bytes);

    let mut priv_bytes = vec![0u8; keylen];
    rand::thread_rng().fill_bytes(&mut priv_bytes);
    let one = BigUint::from(1u32);
    let a = (BigUint::from_bytes_be(&priv_bytes) % (&p - &one)) + &one;

    let client_pub = g.modpow(&a, &p);
    let shared = server_pub.modpow(&a, &p);
    let shared_bytes = pad_be(&shared, keylen);
    let key_md5 = Md5::digest(&shared_bytes);
    let mut aes_key = [0u8; 16];
    aes_key.copy_from_slice(&key_md5[..16]);

    let mut creds = [0u8; 128];
    creds[..64].copy_from_slice(&pack_ard_credential(username));
    creds[64..128].copy_from_slice(&pack_ard_credential(password));

    let zero_iv = [0u8; 16];
    let enc_creds = Aes128CbcEnc::new_from_slices(&aes_key, &zero_iv)
        .map_err(|e| anyhow!("AES-CBC 初始化失败: {e}"))?
        .encrypt_padded_mut::<NoPadding>(&mut creds, 128)
        .map_err(|e| anyhow!("DH-30 加密凭据失败: {e}"))?;

    let client_pub_padded = pad_be(&client_pub, keylen);
    let mut resp = Vec::with_capacity(128 + keylen);
    resp.extend_from_slice(enc_creds);
    resp.extend_from_slice(&client_pub_padded);
    stream.write_all(&resp)?;

    let res = u32::from_be_bytes(recv_exact(stream, 4)?.try_into().unwrap());
    if res != 0 {
        bail!("Apple DH (Type 30) 认证失败: SecurityResult = {res}");
    }
    warn!("使用传统 DH (Type 30) 认证成功");
    Ok(aes_key)
}
