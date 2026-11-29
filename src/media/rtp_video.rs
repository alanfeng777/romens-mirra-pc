use std::collections::HashMap;
use std::time::{Duration, Instant};

// HEVC NAL unit types
pub const HEVC_NAL_VPS: u8 = 32;
pub const HEVC_NAL_SPS: u8 = 33;
pub const HEVC_NAL_PPS: u8 = 34;
pub const HEVC_NAL_AP: u8 = 48;
pub const HEVC_NAL_FU: u8 = 49;

// H.264 NAL unit types
pub const H264_NAL_SLICE_NONIDR: u8 = 1;
pub const H264_NAL_SLICE_IDR: u8 = 5;
pub const H264_NAL_SPS: u8 = 7;
pub const H264_NAL_PPS: u8 = 8;
pub const H264_NAL_STAP_A: u8 = 24;
pub const H264_NAL_FU_A: u8 = 28;
pub const H264_NAL_FU_B: u8 = 29;
pub const APPLE_AVC_CONFIG_MARKER: u8 = 0x92;

pub const ANNEX_B_START: [u8; 4] = [0, 0, 0, 1];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCodec {
    H264,
    Hevc,
}

/// 一帧（或一个水平分片）重组完成的 Annex-B 访问单元
#[derive(Debug, Clone)]
pub struct AssembledAccessUnit {
    pub ssrc: u32,
    pub timestamp: u32,
    pub donl: Option<u16>,
    pub is_keyframe: bool,
    pub annex_b: Vec<u8>,
}

/// 从 Apple 0x92 avc1/avcC 配置包提取 (SPS, PPS) 原始 NAL 字节
pub fn parse_apple_avc_config(payload: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let start_search = payload
        .windows(4)
        .position(|w| w == b"avc1")
        .unwrap_or(0);
    let rel = payload[start_search..]
        .windows(4)
        .position(|w| w == b"avcC")?;
    let mut p = start_search + rel + 4;
    if p + 6 > payload.len() {
        return None;
    }
    let num_sps = (payload[p + 5] & 0x1F) as usize;
    p += 6;
    let mut sps = None;
    for _ in 0..num_sps {
        if p + 2 > payload.len() {
            return None;
        }
        let len = u16::from_be_bytes([payload[p], payload[p + 1]]) as usize;
        p += 2;
        if p + len > payload.len() {
            return None;
        }
        if sps.is_none() {
            sps = Some(payload[p..p + len].to_vec());
        }
        p += len;
    }
    if p >= payload.len() {
        return None;
    }
    let num_pps = payload[p] as usize;
    p += 1;
    let mut pps = None;
    for _ in 0..num_pps {
        if p + 2 > payload.len() {
            return None;
        }
        let len = u16::from_be_bytes([payload[p], payload[p + 1]]) as usize;
        p += 2;
        if p + len > payload.len() {
            return None;
        }
        if pps.is_none() {
            pps = Some(payload[p..p + len].to_vec());
        }
        p += len;
    }
    Some((sps?, pps?))
}

/// Apple HEVC RFC 7798 变体解包（Single/AP/FU 均含 2 字节 DONL）
pub fn reassemble_hevc_nalus(payloads: &[Vec<u8>]) -> (Vec<Vec<u8>>, Option<u16>) {
    let mut out = Vec::new();
    let mut fu_buf: Vec<u8> = Vec::new();
    let mut fu_active = false;
    let mut first_donl: Option<u16> = None;

    for pay in payloads {
        if pay.len() < 2 {
            continue;
        }
        let nt = (pay[0] >> 1) & 0x3F;
        if first_donl.is_none() {
            if nt == HEVC_NAL_FU && pay.len() >= 5 {
                first_donl = Some(u16::from_be_bytes([pay[3], pay[4]]));
            } else if pay.len() >= 4 {
                first_donl = Some(u16::from_be_bytes([pay[2], pay[3]]));
            }
        }

        if nt == HEVC_NAL_AP {
            // header(2) + DONL(2) + [u16 size + NAL]...
            let mut pos = 4usize;
            while pos + 2 <= pay.len() {
                let sz = u16::from_be_bytes([pay[pos], pay[pos + 1]]) as usize;
                pos += 2;
                if sz == 0 || pos + sz > pay.len() {
                    break;
                }
                out.push(pay[pos..pos + sz].to_vec());
                pos += sz;
            }
        } else if nt == HEVC_NAL_FU {
            // header(2) + FU_hdr(1) + DONL(2) + payload
            if pay.len() < 6 {
                continue;
            }
            let fu_hdr = pay[2];
            let start = (fu_hdr & 0x80) != 0;
            let end = (fu_hdr & 0x40) != 0;
            let inner_type = fu_hdr & 0x3F;
            if start {
                fu_buf.clear();
                let hdr0 = (pay[0] & 0x81) | (inner_type << 1);
                fu_buf.push(hdr0);
                fu_buf.push(pay[1]);
                fu_buf.extend_from_slice(&pay[5..]);
                fu_active = true;
                if end {
                    out.push(std::mem::take(&mut fu_buf));
                    fu_active = false;
                }
            } else if fu_active {
                fu_buf.extend_from_slice(&pay[5..]);
                if end {
                    out.push(std::mem::take(&mut fu_buf));
                    fu_active = false;
                }
            }
        } else {
            // Single NAL: header(2) + DONL(2) + payload
            if pay.len() < 4 {
                continue;
            }
            let mut nalu = Vec::with_capacity(pay.len() - 2);
            nalu.extend_from_slice(&pay[..2]);
            nalu.extend_from_slice(&pay[4..]);
            out.push(nalu);
        }
    }

    (out, first_donl)
}

/// Apple H.264 RFC 6184 解包（含 0x92 avcC 配置提取、FU-A、FU-B、STAP-A、Single NAL）
pub fn reassemble_h264_nalus(
    payloads: &[Vec<u8>],
) -> (Vec<Vec<u8>>, Option<(Vec<u8>, Vec<u8>)>) {
    let mut out = Vec::new();
    let mut cfg: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut fu_buf: Vec<u8> = Vec::new();
    let mut fu_active = false;

    for pay in payloads {
        if pay.is_empty() {
            continue;
        }
        let b0 = pay[0];
        if b0 == APPLE_AVC_CONFIG_MARKER {
            if let Some(parsed) = parse_apple_avc_config(pay) {
                cfg = Some(parsed);
            }
            continue;
        }
        let t = b0 & 0x1F;
        if t == H264_NAL_FU_A || t == H264_NAL_FU_B {
            let data_off = if t == H264_NAL_FU_B { 4 } else { 2 };
            if pay.len() <= data_off {
                continue;
            }
            let fu_hdr = pay[1];
            let start = (fu_hdr & 0x80) != 0;
            let end = (fu_hdr & 0x40) != 0;
            let inner_type = fu_hdr & 0x1F;
            if start {
                fu_buf.clear();
                fu_buf.push((b0 & 0xE0) | inner_type);
                fu_buf.extend_from_slice(&pay[data_off..]);
                fu_active = true;
                if end {
                    out.push(std::mem::take(&mut fu_buf));
                    fu_active = false;
                }
            } else if fu_active {
                fu_buf.extend_from_slice(&pay[data_off..]);
                if end {
                    out.push(std::mem::take(&mut fu_buf));
                    fu_active = false;
                }
            }
        } else if t == H264_NAL_STAP_A {
            let mut pos = 3usize; // indicator(1) + DON(2)
            while pos + 2 <= pay.len() {
                let sz = u16::from_be_bytes([pay[pos], pay[pos + 1]]) as usize;
                pos += 2;
                if sz == 0 || pos + sz > pay.len() {
                    break;
                }
                out.push(pay[pos..pos + sz].to_vec());
                pos += sz;
            }
        } else if (1..=23).contains(&t) {
            if pay.len() >= 2 {
                out.push(pay.clone());
            }
        }
    }

    (out, cfg)
}

struct PendingGroup {
    created_at: Instant,
    packets: Vec<(u16, bool, Vec<u8>)>,
}

/// 按 (SSRC, timestamp) 收集 RTP 包并在 marker 到达时输出完整 Annex-B 访问单元
pub struct RtpVideoReassembler {
    codec: StreamCodec,
    pending: HashMap<(u32, u32), PendingGroup>,
    // 缓存最新参数集，确保关键帧前总是携带完整参数集
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl RtpVideoReassembler {
    pub fn new(codec: StreamCodec) -> Self {
        Self {
            codec,
            pending: HashMap::new(),
            vps: None,
            sps: None,
            pps: None,
        }
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.vps = None;
        self.sps = None;
        self.pps = None;
    }

    pub fn has_params(&self) -> bool {
        match self.codec {
            StreamCodec::H264 => self.sps.is_some() && self.pps.is_some(),
            StreamCodec::Hevc => self.vps.is_some() && self.sps.is_some() && self.pps.is_some(),
        }
    }

    /// 喂入一个已解密的 RTP 视频包，若凑齐一个完整访问单元则返回 Some(AssembledAccessUnit)
    pub fn push(
        &mut self,
        ssrc: u32,
        seq: u16,
        timestamp: u32,
        marker: bool,
        payload: Vec<u8>,
    ) -> Option<AssembledAccessUnit> {
        let now = Instant::now();
        // 定期清理超过 250ms 未完成的残缺分组
        if self.pending.len() > 32 {
            self.pending
                .retain(|_, g| now.duration_since(g.created_at) < Duration::from_millis(250));
        }

        let key = (ssrc, timestamp);
        let entry = self.pending.entry(key).or_insert_with(|| PendingGroup {
            created_at: now,
            packets: Vec::with_capacity(8),
        });
        entry.packets.push((seq, marker, payload));

        if !marker {
            return None;
        }

        let mut grp = self.pending.remove(&key)?;
        // 环绕感知按 RTP seq 排序
        if !grp.packets.is_empty() {
            let anchor = grp.packets[0].0;
            grp.packets.sort_by_key(|(s, _, _)| {
                let d = s.wrapping_sub(anchor) as i16;
                d
            });
        }
        let payloads: Vec<Vec<u8>> = grp.packets.into_iter().map(|(_, _, p)| p).collect();

        match self.codec {
            StreamCodec::H264 => self.finish_h264(ssrc, timestamp, &payloads),
            StreamCodec::Hevc => self.finish_hevc(ssrc, timestamp, &payloads),
        }
    }

    fn finish_h264(
        &mut self,
        ssrc: u32,
        timestamp: u32,
        payloads: &[Vec<u8>],
    ) -> Option<AssembledAccessUnit> {
        let (nalus, cfg) = reassemble_h264_nalus(payloads);
        let mut got_new_cfg = false;
        if let Some((sps, pps)) = cfg {
            self.sps = Some(sps);
            self.pps = Some(pps);
            got_new_cfg = true;
        }

        let mut has_sps_in_band = false;
        let mut is_key = got_new_cfg;
        for n in &nalus {
            if n.is_empty() {
                continue;
            }
            let t = n[0] & 0x1F;
            if t == H264_NAL_SPS {
                self.sps = Some(n.clone());
                has_sps_in_band = true;
                is_key = true;
            } else if t == H264_NAL_PPS {
                self.pps = Some(n.clone());
            } else if t == H264_NAL_SLICE_IDR {
                is_key = true;
            }
        }

        if nalus.is_empty() {
            return None;
        }

        let mut annex_b = Vec::new();
        if is_key && !has_sps_in_band {
            if let Some(ref sps) = self.sps {
                annex_b.extend_from_slice(&ANNEX_B_START);
                annex_b.extend_from_slice(sps);
            }
            if let Some(ref pps) = self.pps {
                annex_b.extend_from_slice(&ANNEX_B_START);
                annex_b.extend_from_slice(pps);
            }
        }
        for n in &nalus {
            annex_b.extend_from_slice(&ANNEX_B_START);
            annex_b.extend_from_slice(n);
        }

        Some(AssembledAccessUnit {
            ssrc,
            timestamp,
            donl: None,
            is_keyframe: is_key,
            annex_b,
        })
    }

    fn finish_hevc(
        &mut self,
        ssrc: u32,
        timestamp: u32,
        payloads: &[Vec<u8>],
    ) -> Option<AssembledAccessUnit> {
        let (nalus, donl) = reassemble_hevc_nalus(payloads);
        let mut has_vps_in_band = false;
        let mut is_key = false;

        for n in &nalus {
            if n.len() < 2 {
                continue;
            }
            let nt = (n[0] >> 1) & 0x3F;
            match nt {
                HEVC_NAL_VPS => {
                    self.vps = Some(n.clone());
                    has_vps_in_band = true;
                }
                HEVC_NAL_SPS => {
                    self.sps = Some(n.clone());
                }
                HEVC_NAL_PPS => {
                    self.pps = Some(n.clone());
                }
                16..=21 => {
                    is_key = true;
                }
                _ => {}
            }
        }

        if nalus.is_empty() {
            return None;
        }

        let mut annex_b = Vec::new();
        if is_key && !has_vps_in_band {
            if let Some(ref vps) = self.vps {
                annex_b.extend_from_slice(&ANNEX_B_START);
                annex_b.extend_from_slice(vps);
            }
            if let Some(ref sps) = self.sps {
                annex_b.extend_from_slice(&ANNEX_B_START);
                annex_b.extend_from_slice(sps);
            }
            if let Some(ref pps) = self.pps {
                annex_b.extend_from_slice(&ANNEX_B_START);
                annex_b.extend_from_slice(pps);
            }
        }
        for n in &nalus {
            annex_b.extend_from_slice(&ANNEX_B_START);
            annex_b.extend_from_slice(n);
        }

        Some(AssembledAccessUnit {
            ssrc,
            timestamp,
            donl,
            is_keyframe: is_key,
            annex_b,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hevc_fu_reassembly_with_donl() {
        // FU start + end for IDR_W_RADL (type 19)
        // header: type=49 -> (49<<1)=98=0x62, layer=0x01
        // fu_hdr start: 0x80 | 19 = 0x93, DONL = 0x0007
        let p1 = vec![0x62, 0x01, 0x93, 0x00, 0x07, 0xAA, 0xBB];
        // fu_hdr end: 0x40 | 19 = 0x53, DONL = 0x0007
        let p2 = vec![0x62, 0x01, 0x53, 0x00, 0x07, 0xCC, 0xDD];

        let (nalus, donl) = reassemble_hevc_nalus(&[p1, p2]);
        assert_eq!(donl, Some(7));
        assert_eq!(nalus.len(), 1);
        assert_eq!(nalus[0], vec![(19 << 1), 0x01, 0xAA, 0xBB, 0xCC, 0xDD]);
    }

    #[test]
    fn test_h264_avcc_config_parse() {
        let mut pkt = vec![APPLE_AVC_CONFIG_MARKER, 0, 0, 0];
        pkt.extend_from_slice(b"avc1");
        pkt.extend_from_slice(&[0u8; 8]);
        pkt.extend_from_slice(b"avcC");
        pkt.extend_from_slice(&[1, 0x64, 0x00, 0x28, 0xFF, 0xE1]); // 1 SPS
        pkt.extend_from_slice(&3u16.to_be_bytes());
        pkt.extend_from_slice(&[0x67, 0x64, 0x00]);
        pkt.push(1); // 1 PPS
        pkt.extend_from_slice(&2u16.to_be_bytes());
        pkt.extend_from_slice(&[0x68, 0xEE]);

        let (sps, pps) = parse_apple_avc_config(&pkt).unwrap();
        assert_eq!(sps, vec![0x67, 0x64, 0x00]);
        assert_eq!(pps, vec![0x68, 0xEE]);
    }
}
