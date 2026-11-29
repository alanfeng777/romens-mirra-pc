use std::collections::HashMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::srtp::SsrcStats;

const NTP_EPOCH_DELTA: u64 = 2_208_988_800;

/// PT=101 音频保活载荷（Apple 端预期）
pub const HEARTBEAT_PAYLOAD: [u8; 4] = [0x00, 0x68, 0x34, 0x00];

/// AVPF Full Intra Request (RFC 5104, PT=206, FMT=4)
pub fn build_fir(sender_ssrc: u32, target_ssrc: u32, seq_nr: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(20);
    out.push(0x80 | 4);
    out.push(206);
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&sender_ssrc.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&target_ssrc.to_be_bytes());
    out.extend_from_slice(&[seq_nr, 0, 0, 0]);
    out
}

/// Legacy FIR (RFC 2032, PT=192) —— Apple 原生 Screen Sharing 常用关键帧请求
pub fn build_fir_legacy(target_ssrc: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0] = 0x80;
    out[1] = 192;
    out[2..4].copy_from_slice(&1u16.to_be_bytes());
    out[4..8].copy_from_slice(&target_ssrc.to_be_bytes());
    out
}

/// Picture Loss Indication (RFC 4585, PT=206, FMT=1)
pub fn build_pli(sender_ssrc: u32, media_ssrc: u32) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0] = 0x80 | 1;
    out[1] = 206;
    out[2..4].copy_from_slice(&2u16.to_be_bytes());
    out[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    out[8..12].copy_from_slice(&media_ssrc.to_be_bytes());
    out
}

/// Generic NACK (RFC 4585, PT=205, FMT=1)
pub fn build_nack(sender_ssrc: u32, media_ssrc: u32, lost_seqs: &[u16]) -> Vec<u8> {
    if lost_seqs.is_empty() {
        return Vec::new();
    }
    let mut seqs = lost_seqs.to_vec();
    seqs.sort_unstable();
    seqs.dedup();

    let mut fcis = Vec::new();
    let mut i = 0;
    while i < seqs.len() {
        let pid = seqs[i];
        let mut blp: u16 = 0;
        let mut j = i + 1;
        while j < seqs.len() {
            let diff = seqs[j].wrapping_sub(pid);
            if (1..=16).contains(&diff) {
                blp |= 1 << (diff - 1);
                j += 1;
            } else {
                break;
            }
        }
        fcis.extend_from_slice(&pid.to_be_bytes());
        fcis.extend_from_slice(&blp.to_be_bytes());
        i = j;
    }

    let length_words = (2 + fcis.len() / 4) as u16;
    let mut out = Vec::with_capacity(12 + fcis.len());
    out.push(0x80 | 1);
    out.push(205);
    out.extend_from_slice(&length_words.to_be_bytes());
    out.extend_from_slice(&sender_ssrc.to_be_bytes());
    out.extend_from_slice(&media_ssrc.to_be_bytes());
    out.extend_from_slice(&fcis);
    out
}

/// Apple RTCP APP LTRP 确认（PT=204, subtype/name=5）
pub fn build_rtcp_app_ltrp(sender_ssrc: u32, ltr_id: u32) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0] = 0x80;
    out[1] = 204;
    out[2..4].copy_from_slice(&3u16.to_be_bytes());
    out[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    out[8..12].copy_from_slice(&5u32.to_be_bytes());
    out[12..16].copy_from_slice(&ltr_id.to_be_bytes());
    out
}

/// 空 Sender Report（保持 AVConference 活跃判定）
pub fn build_empty_sr(sender_ssrc: u32) -> [u8; 28] {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ntp_sec = (now.as_secs() + NTP_EPOCH_DELTA) as u32;
    let ntp_frac = (((now.subsec_nanos() as u64) << 32) / 1_000_000_000) as u32;
    let rtp_ts = ((now.as_secs_f64() * 90_000.0) as u64) as u32;

    let mut out = [0u8; 28];
    out[0] = 0x80;
    out[1] = 200;
    out[2..4].copy_from_slice(&6u16.to_be_bytes());
    out[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    out[8..12].copy_from_slice(&ntp_sec.to_be_bytes());
    out[12..16].copy_from_slice(&ntp_frac.to_be_bytes());
    out[16..20].copy_from_slice(&rtp_ts.to_be_bytes());
    out
}

/// Receiver Report (PT=201)
pub fn build_rr(
    sender_ssrc: u32,
    sources: &[u32],
    stats: &HashMap<u32, SsrcStats>,
    sr_arrivals: &HashMap<u32, (u32, Instant)>,
) -> Vec<u8> {
    if sources.is_empty() {
        let mut out = Vec::with_capacity(8);
        out.push(0x80);
        out.push(201);
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&sender_ssrc.to_be_bytes());
        return out;
    }

    let rc = sources.len().min(31);
    let length = (1 + rc * 6) as u16;
    let mut out = Vec::with_capacity(8 + rc * 24);
    out.push(0x80 | (rc as u8));
    out.push(201);
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(&sender_ssrc.to_be_bytes());

    let now = Instant::now();
    for &ssrc in &sources[..rc] {
        let st = stats.get(&ssrc).copied().unwrap_or_default();
        let ext_seq = ((st.roc & 0xFFFF) << 16) | (st.max_seq as u32);
        let (lsr, dlsr) = if let Some(&(mid32, arrival)) = sr_arrivals.get(&ssrc) {
            let elapsed = now.saturating_duration_since(arrival).as_secs_f64();
            (mid32, ((elapsed * 65536.0) as u64) as u32)
        } else {
            (0, 0)
        };
        out.extend_from_slice(&ssrc.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes()); // fraction/cumulative lost
        out.extend_from_slice(&ext_seq.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes()); // jitter
        out.extend_from_slice(&lsr.to_be_bytes());
        out.extend_from_slice(&dlsr.to_be_bytes());
    }
    out
}

/// 打包为复合包（空 RR + 反馈载荷）
pub fn compound_with_rr(sender_ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(0x80);
    out.push(201);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&sender_ssrc.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// 从复合 RTCP 中提取 Sender Report 到达信息 (ssrc, ntp_mid32)
pub fn parse_sr_arrivals(data: &[u8]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let pt = data[pos + 1];
        let words = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        let pkt_len = (words + 1) * 4;
        if pos + pkt_len > data.len() {
            break;
        }
        if pt == 200 && pkt_len >= 28 {
            let ssrc = u32::from_be_bytes(data[pos + 4..pos + 8].try_into().unwrap());
            let ntp_sec = u32::from_be_bytes(data[pos + 8..pos + 12].try_into().unwrap());
            let ntp_frac = u32::from_be_bytes(data[pos + 12..pos + 16].try_into().unwrap());
            let mid32 = ((ntp_sec & 0xFFFF) << 16) | ((ntp_frac >> 16) & 0xFFFF);
            out.push((ssrc, mid32));
        }
        pos += pkt_len;
    }
    out
}
