use anyhow::Result;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use plist::{Dictionary, Value};
use rand::RngCore;
use std::io::{Cursor, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use super::rfb::CLI_MEDIA_NEGOTIATION;
use super::srtp::SRTP_KEY_BLOB_LEN;

/// 协商视频编码
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferCodec {
    H264,
    Hevc,
}

#[derive(Debug, Clone)]
pub struct NegotiationKeys {
    pub audio_key_v: [u8; SRTP_KEY_BLOB_LEN], // viewer -> server
    pub audio_key_s: [u8; SRTP_KEY_BLOB_LEN], // server -> viewer
    pub video_key_v: [u8; SRTP_KEY_BLOB_LEN], // viewer -> server
    pub video_key_s: [u8; SRTP_KEY_BLOB_LEN], // server -> viewer
}

impl NegotiationKeys {
    pub fn random() -> Self {
        let mut rng = rand::thread_rng();
        let mut keys = Self {
            audio_key_v: [0u8; SRTP_KEY_BLOB_LEN],
            audio_key_s: [0u8; SRTP_KEY_BLOB_LEN],
            video_key_v: [0u8; SRTP_KEY_BLOB_LEN],
            video_key_s: [0u8; SRTP_KEY_BLOB_LEN],
        };
        rng.fill_bytes(&mut keys.audio_key_v);
        rng.fill_bytes(&mut keys.audio_key_s);
        rng.fill_bytes(&mut keys.video_key_v);
        rng.fill_bytes(&mut keys.video_key_s);
        keys
    }
}

#[derive(Debug, Clone)]
pub struct GeneratedOffers {
    pub video_offer: Vec<u8>,
    pub audio_offer: Vec<u8>,
    pub video_ssrc: u32,
    pub audio_ssrc: u32,
}

// ── Protobuf 编解码工具 ────────────────────────────────────────────────────

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    while v > 0x7F {
        out.push(((v & 0x7F) as u8) | 0x80);
        v >>= 7;
    }
    out.push((v & 0x7F) as u8);
}

fn field_varint(field_num: u32, value: u64, out: &mut Vec<u8>) {
    encode_varint(((field_num as u64) << 3) | 0, out);
    encode_varint(value, out);
}

fn field_bytes(field_num: u32, data: &[u8], out: &mut Vec<u8>) {
    encode_varint(((field_num as u64) << 3) | 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < data.len() {
        let b = data[*pos];
        *pos += 1;
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

// ── Apple AVConference Offer 构造 ─────────────────────────────────────────

const AUDIO_F9_TIERS: &[(u64, u64, Option<u64>)] = &[
    (0, 40_000_000, Some(12288)),
    (0, 6_000_000, Some(131072)),
    (4074, 0, Some(16384)),
    (16, 4100, None),
    (0, 75_000_000, Some(524288)),
    (0, 20_000_000, Some(98304)),
    (4, 6500, None),
    (0, 60_000_000, Some(262144)),
    (1, 299, None),
    (0, 100_000_000, Some(1048576)),
];

fn build_audio_f9() -> Vec<u8> {
    let mut out = Vec::new();
    for &(f1, f2, f3) in AUDIO_F9_TIERS {
        let mut body = Vec::new();
        field_varint(1, f1, &mut body);
        field_varint(2, f2, &mut body);
        if let Some(v3) = f3 {
            field_varint(3, v3, &mut body);
        }
        field_bytes(9, &body, &mut out);
    }
    out
}

const HEVC_PARAMS_LTR: &[u8] =
    b"FLS;MS:-1;LF:-1;LTR;CABAC;POS:0;EOD:1;HTS:2;RR:3;AR:16/9,5/8;XR:16/9,5/8;";
const HEVC_PARAMS_NO_LTR: &[u8] =
    b"FLS;MS:-1;LF:-1;CABAC;POS:0;EOD:1;HTS:2;RR:3;AR:16/9,5/8;XR:16/9,5/8;";
const AVC_PARAMS: &[u8] = b"FLS;LF:-1;POS:5;EOD:1;HTS:2;RR:3;POSE:4;AR:16/9,5/8;XR:16/9,5/8;";

const AUDIO_F4_ON: u64 = 24191;
const AUDIO_F4_OFF: u64 = 1000;

fn build_remote_endpoint_info() -> Vec<u8> {
    let hw_model = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let avc_ver = "1.0.0";
    let os_build = "mirra-pc-0.1";

    let mut out = vec![0x08, 0x00, 0x10, 0x01];
    field_bytes(3, hw_model.as_bytes(), &mut out);
    field_bytes(4, avc_ver.as_bytes(), &mut out);
    field_bytes(5, os_build.as_bytes(), &mut out);
    out
}

fn build_mediablob(
    mode: u32,
    session_id: u32,
    timestamp: u64,
    codec: OfferCodec,
    tiles_per_frame: u32,
    audio_enabled: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    field_varint(1, 1, &mut out);
    field_varint(2, 1, &mut out);

    if mode == 7 {
        let ltrp_on = codec == OfferCodec::Hevc;
        let hevc_params = if ltrp_on {
            HEVC_PARAMS_LTR
        } else {
            HEVC_PARAMS_NO_LTR
        };

        let mut res_entry = Vec::new();
        field_varint(1, 1, &mut res_entry);
        field_varint(2, 1, &mut res_entry);
        field_varint(3, 50115, &mut res_entry);
        field_varint(4, 0, &mut res_entry);

        let mut res_entry_alt = Vec::new();
        field_varint(1, 1, &mut res_entry_alt);
        field_varint(2, 2, &mut res_entry_alt);
        field_varint(3, 50115, &mut res_entry_alt);
        field_varint(4, 0, &mut res_entry_alt);

        // 注意：Apple 服务端对 bank 123 / 100 的响应是反转的：
        //   field1=123 (hevc_bank) -> 服务端实际输出 H.264 4:2:0
        //   field1=100 (avc_bank)  -> 服务端实际输出 HEVC 4:4:4
        let mut bank_yields_h264 = Vec::new();
        field_varint(1, 123, &mut bank_yields_h264);
        field_bytes(2, &res_entry, &mut bank_yields_h264);
        field_bytes(2, &res_entry_alt, &mut bank_yields_h264);
        field_bytes(2, &res_entry, &mut bank_yields_h264);
        field_bytes(2, &res_entry_alt, &mut bank_yields_h264);
        field_bytes(3, hevc_params, &mut bank_yields_h264);
        field_varint(4, 1, &mut bank_yields_h264);

        let mut bank_yields_hevc = Vec::new();
        field_varint(1, 100, &mut bank_yields_hevc);
        field_bytes(2, &res_entry, &mut bank_yields_hevc);
        field_bytes(2, &res_entry_alt, &mut bank_yields_hevc);
        field_bytes(3, AVC_PARAMS, &mut bank_yields_hevc);
        field_varint(4, 14, &mut bank_yields_hevc);

        let tiles = if codec == OfferCodec::H264 {
            1
        } else {
            tiles_per_frame.max(1)
        };

        let mut desc = Vec::new();
        field_varint(1, session_id as u64, &mut desc);
        field_varint(2, if ltrp_on { 1 } else { 0 }, &mut desc);
        match codec {
            OfferCodec::H264 => field_bytes(3, &bank_yields_h264, &mut desc),
            OfferCodec::Hevc => field_bytes(3, &bank_yields_hevc, &mut desc),
        }
        field_varint(6, tiles as u64, &mut desc);
        field_varint(7, if ltrp_on { 1 } else { 0 }, &mut desc);
        field_varint(8, 63, &mut desc);
        field_varint(9, 1, &mut desc);
        field_varint(12, 1, &mut desc);
        field_bytes(5, &desc, &mut out);
    } else {
        let bitrate = if audio_enabled {
            AUDIO_F4_ON
        } else {
            AUDIO_F4_OFF
        };
        let mut desc = Vec::new();
        field_varint(1, session_id as u64, &mut desc);
        field_varint(2, 0, &mut desc);
        field_varint(3, 0, &mut desc);
        field_varint(4, bitrate, &mut desc);
        field_varint(5, 0, &mut desc);
        field_varint(6, 0, &mut desc);
        field_bytes(3, &desc, &mut out);
    }

    field_bytes(6, b"MirraPC 0.1.0", &mut out);
    field_varint(8, 0, &mut out);
    out.extend_from_slice(&build_audio_f9());
    field_varint(13, timestamp, &mut out);
    field_varint(14, 2, &mut out);
    field_varint(16, 0, &mut out);
    field_varint(18, 1, &mut out);
    out
}

fn build_offer_plist(
    mode: u32,
    session_id: u32,
    codec: OfferCodec,
    tiles_per_frame: u32,
    audio_enabled: bool,
) -> Result<Vec<u8>> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let blob = build_mediablob(mode, session_id, ts, codec, tiles_per_frame, audio_enabled);
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&blob)?;
    let compressed_blob = enc.finish()?;

    let mut dict = Dictionary::new();
    dict.insert(
        "avcMediaStreamOptionRemoteEndpointInfo".to_string(),
        Value::Data(build_remote_endpoint_info()),
    );
    dict.insert(
        "avcMediaStreamNegotiatorMode".to_string(),
        Value::Integer((mode as i64).into()),
    );
    dict.insert(
        "avcMediaStreamNegotiatorMediaBlob".to_string(),
        Value::Data(compressed_blob),
    );
    dict.insert(
        "avcMediaStreamOptionCallID".to_string(),
        Value::String(Uuid::new_v4().to_string().to_uppercase()),
    );

    let mut out = Vec::new();
    Value::Dictionary(dict).to_writer_binary(&mut out)?;
    Ok(out)
}

/// 生成一组新的 Video + Audio 二进制 plist Offer
pub fn create_offers(
    codec: OfferCodec,
    tiles_per_frame: u32,
    audio_enabled: bool,
) -> Result<GeneratedOffers> {
    let mut rng = rand::thread_rng();
    let video_ssrc = rng.next_u32() | 1;
    let audio_ssrc = rng.next_u32() | 1;

    let video_offer = build_offer_plist(7, video_ssrc, codec, tiles_per_frame, audio_enabled)?;
    let audio_offer = build_offer_plist(8, audio_ssrc, codec, tiles_per_frame, audio_enabled)?;

    Ok(GeneratedOffers {
        video_offer,
        audio_offer,
        video_ssrc,
        audio_ssrc,
    })
}

/// 构造 0x1c MediaStreamOptions 消息
pub fn build_0x1c(
    audio_offer: &[u8],
    video_offer: &[u8],
    keys: &NegotiationKeys,
    hide_remote_cursor: bool,
) -> Vec<u8> {
    let as_len = audio_offer.len();
    let vs_len = video_offer.len();
    let ms = as_len + vs_len + 0xD8;

    let mut buf = vec![0u8; ms + 4];
    buf[0] = CLI_MEDIA_NEGOTIATION;
    buf[2..4].copy_from_slice(&(ms as u16).to_be_bytes());
    buf[4..6].copy_from_slice(&3u16.to_be_bytes()); // version = 3

    // bit0 = 60fps stream 1, bit1 = 60fps stream 2, bit2 = 不将光标烘焙进视频帧
    let mut flags: u32 = 3;
    if hide_remote_cursor {
        flags |= 4;
    }
    // 实证为 BE u32（经 daemon -> agent MIG 边界后生效）
    buf[6..10].copy_from_slice(&flags.to_be_bytes());
    buf[10..12].copy_from_slice(&(as_len as u16).to_be_bytes());
    buf[12..14].copy_from_slice(&(vs_len as u16).to_be_bytes());

    let call_uuid = Uuid::new_v4();
    buf[0x14..0x24].copy_from_slice(call_uuid.as_bytes());
    buf[0x24..0x52].copy_from_slice(&keys.audio_key_v);
    buf[0x52..0x80].copy_from_slice(&keys.audio_key_s);
    buf[0x80..0x80 + as_len].copy_from_slice(audio_offer);

    let vo = 0x80 + as_len;
    buf[vo..vo + 0x2E].copy_from_slice(&keys.video_key_v);
    buf[vo + 0x2E..vo + 0x5C].copy_from_slice(&keys.video_key_s);
    buf[vo + 0x5C..vo + 0x5C + vs_len].copy_from_slice(video_offer);
    buf
}

/// 从服务端 0x1c 应答消息中提取 (canvas_width, canvas_height, tile_count)
pub fn extract_canvas_dims(answer_msg: &[u8]) -> Option<(u32, u32, u32)> {
    if answer_msg.is_empty() || answer_msg[0] != 0x00 {
        return None;
    }
    let needle = b"bplist";
    let mut search_from = 0usize;
    while let Some(rel) = answer_msg[search_from..]
        .windows(needle.len())
        .position(|w| w == needle)
    {
        let idx = search_from + rel;
        search_from = idx + 6;

        // 尝试解析内嵌的 binary plist（从当前偏移到末尾或前缀长度）
        let slice = &answer_msg[idx..];
        let val = parse_embedded_bplist(slice);
        let Some(Value::Dictionary(dict)) = val else {
            continue;
        };
        let Some(Value::Data(blob)) = dict.get("avcMediaStreamNegotiatorMediaBlob") else {
            continue;
        };
        let mut dec = ZlibDecoder::new(Cursor::new(blob));
        let mut raw = Vec::new();
        if dec.read_to_end(&mut raw).is_err() {
            continue;
        }
        if let Some(dims) = parse_video_answer_blob(&raw) {
            return Some(dims);
        }
    }
    None
}

fn parse_embedded_bplist(slice: &[u8]) -> Option<Value> {
    // 直接尝试整段；如果尾部有附加字节，按 bplist trailer 精确截断
    if let Ok(v) = Value::from_reader(Cursor::new(slice)) {
        return Some(v);
    }
    // bplist00 常见最小长度 40 字节；逐步寻找有效的 bplist 边界
    if slice.len() < 40 {
        return None;
    }
    // 搜索可能紧跟的下一个 bplist 或尾部
    for end in (40..=slice.len()).step_by(2) {
        if let Ok(v) = Value::from_reader(Cursor::new(&slice[..end])) {
            return Some(v);
        }
    }
    None
}

fn parse_video_answer_blob(dec: &[u8]) -> Option<(u32, u32, u32)> {
    let mut pos = 0usize;
    let mut cw = 0u32;
    let mut ch = 0u32;
    let mut ct = 0u32;
    while pos < dec.len() {
        let tag = read_varint(dec, &mut pos)?;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        match wt {
            0 => {
                read_varint(dec, &mut pos)?;
            }
            2 => {
                let ln = read_varint(dec, &mut pos)? as usize;
                if pos + ln > dec.len() {
                    break;
                }
                if fn_num == 5 {
                    let sub = &dec[pos..pos + ln];
                    let mut sp = 0usize;
                    while sp < sub.len() {
                        let st = match read_varint(sub, &mut sp) {
                            Some(v) => v,
                            None => break,
                        };
                        let sf = (st >> 3) as u32;
                        let sw = (st & 7) as u8;
                        match sw {
                            0 => {
                                let v = match read_varint(sub, &mut sp) {
                                    Some(v) => v as u32,
                                    None => break,
                                };
                                match sf {
                                    4 => cw = v,
                                    5 => ch = v,
                                    6 => ct = v,
                                    _ => {}
                                }
                            }
                            2 => {
                                let sl = match read_varint(sub, &mut sp) {
                                    Some(v) => v as usize,
                                    None => break,
                                };
                                sp = sp.saturating_add(sl);
                            }
                            1 => sp = sp.saturating_add(8),
                            5 => sp = sp.saturating_add(4),
                            _ => break,
                        }
                    }
                }
                pos += ln;
            }
            1 => pos = pos.saturating_add(8),
            5 => pos = pos.saturating_add(4),
            _ => break,
        }
    }
    if cw > 0 && ch > 0 {
        Some((cw, ch, ct.max(1)))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_offers_and_0x1c_layout() {
        let offers = create_offers(OfferCodec::H264, 1, true).unwrap();
        assert!(offers.video_offer.starts_with(b"bplist00"));
        assert!(offers.audio_offer.starts_with(b"bplist00"));

        let keys = NegotiationKeys::random();
        let msg = build_0x1c(&offers.audio_offer, &offers.video_offer, &keys, true);
        assert_eq!(msg[0], CLI_MEDIA_NEGOTIATION);
        let expected_ms = offers.audio_offer.len() + offers.video_offer.len() + 0xD8;
        assert_eq!(u16::from_be_bytes([msg[2], msg[3]]) as usize, expected_ms);
        assert_eq!(msg.len(), expected_ms + 4);
        assert_eq!(u32::from_be_bytes(msg[6..10].try_into().unwrap()), 7);
    }
}
