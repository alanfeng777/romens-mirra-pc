use anyhow::Result;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};

use super::rfb::{CLI_AUTO_PASTEBOARD, CLI_CLIPBOARD_REQUEST, SRV_CLIPBOARD_SEND};

#[derive(Debug, Clone)]
pub struct ClipboardItem {
    pub primary_uti: String,
    pub primary_data: Vec<u8>,
    pub aliases: Vec<(String, Vec<u8>)>,
}

/// msg 0x15 (8 B) —— 开启 macOS 剪贴板变化推送（mode=1）
pub fn build_auto_pasteboard_msg(enable: bool) -> [u8; 8] {
    let mode: u16 = if enable { 1 } else { 2 };
    let mut out = [0u8; 8];
    out[0] = CLI_AUTO_PASTEBOARD;
    out[2..4].copy_from_slice(&mode.to_be_bytes());
    out
}

/// msg 0x0b (8 B) —— 请求 Mac 剪贴板内容（promise_only=false 拉取全量）
pub fn build_clipboard_request(promise_only: bool) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0] = CLI_CLIPBOARD_REQUEST;
    out[1] = if promise_only { 1 } else { 0 };
    out
}

/// 使用 Z_SYNC_FLUSH 构造 zlib 压缩流（与 Apple screensharingd 对齐）
fn zlib_sync_compress(input: &[u8]) -> Result<Vec<u8>> {
    let mut comp = Compress::new(Compression::default(), true);
    let mut out = vec![0u8; (input.len() + 256).max(512)];
    let mut in_pos = 0usize;
    let mut out_pos = 0usize;

    // 1. 先压缩完所有输入字节
    while in_pos < input.len() {
        if out_pos == out.len() {
            out.resize(out.len() * 2, 0);
        }
        let bi = comp.total_in();
        let bo = comp.total_out();
        comp.compress(&input[in_pos..], &mut out[out_pos..], FlushCompress::None)?;
        in_pos += (comp.total_in() - bi) as usize;
        out_pos += (comp.total_out() - bo) as usize;
    }

    // 2. 执行一次 Z_SYNC_FLUSH（若输出缓冲刚好填满则扩容继续刷完）
    loop {
        if out_pos == out.len() {
            out.resize(out.len() * 2, 0);
        }
        let bo = comp.total_out();
        comp.compress(&[], &mut out[out_pos..], FlushCompress::Sync)?;
        let co = (comp.total_out() - bo) as usize;
        out_pos += co;
        if out_pos < out.len() {
            break;
        }
    }

    out.truncate(out_pos);
    Ok(out)
}

fn zlib_sync_decompress(input: &[u8], expected_hint: usize) -> Result<Vec<u8>> {
    if expected_hint == 0 {
        return Ok(Vec::new());
    }
    let mut dec = Decompress::new(true);
    let mut out = vec![0u8; expected_hint.max(1024)];
    let mut in_pos = 0usize;
    let mut out_pos = 0usize;

    while in_pos < input.len() {
        if out_pos == out.len() {
            out.resize(out.len() * 2, 0);
        }
        let bi = dec.total_in();
        let bo = dec.total_out();
        let status = dec.decompress(
            &input[in_pos..],
            &mut out[out_pos..],
            FlushDecompress::Sync,
        )?;
        let ci = (dec.total_in() - bi) as usize;
        let co = (dec.total_out() - bo) as usize;
        in_pos += ci;
        out_pos += co;
        if status == flate2::Status::StreamEnd || (ci == 0 && co == 0) {
            break;
        }
    }
    out.truncate(out_pos);
    Ok(out)
}

/// msg 0x1f —— 向 Mac 推送 UTF-8 富剪贴板（写入 NSPasteboard public.utf8-plain-text）
pub fn build_clipboard_send(text: &str) -> Result<Vec<u8>> {
    let text_bytes = text.as_bytes();
    let uti = b"public.utf8-plain-text";

    let mut inner = Vec::with_capacity(20 + uti.len() + text_bytes.len());
    inner.extend_from_slice(&1u32.to_be_bytes()); // item_count = 1
    inner.extend_from_slice(&(uti.len() as u32).to_be_bytes());
    inner.extend_from_slice(uti);
    inner.extend_from_slice(&0u32.to_be_bytes()); // reserved
    inner.extend_from_slice(&0u32.to_be_bytes()); // alias_count = 0
    inner.extend_from_slice(&(text_bytes.len() as u32).to_be_bytes());
    inner.extend_from_slice(text_bytes);

    let compressed = zlib_sync_compress(&inner)?;

    let mut out = Vec::with_capacity(16 + compressed.len());
    out.push(SRV_CLIPBOARD_SEND);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&(inner.len() as u32).to_be_bytes());
    out.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub fn parse_clipboard_items(decompressed: &[u8]) -> Vec<ClipboardItem> {
    if decompressed.len() < 4 {
        return Vec::new();
    }
    let mut p = 0usize;
    let read_u32 = |pos: &mut usize| -> Option<u32> {
        if *pos + 4 > decompressed.len() {
            return None;
        }
        let v = u32::from_be_bytes(decompressed[*pos..*pos + 4].try_into().ok()?);
        *pos += 4;
        Some(v)
    };
    let read_lp = |pos: &mut usize| -> Option<&[u8]> {
        let len = read_u32(pos)? as usize;
        if *pos + len > decompressed.len() {
            return None;
        }
        let slice = &decompressed[*pos..*pos + len];
        *pos += len;
        Some(slice)
    };

    let Some(item_count) = read_u32(&mut p) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for _ in 0..item_count.min(64) {
        let Some(uti_b) = read_lp(&mut p) else { break };
        let primary_uti = String::from_utf8_lossy(uti_b).into_owned();
        if read_u32(&mut p).is_none() {
            break;
        }
        let Some(alias_count) = read_u32(&mut p) else {
            break;
        };
        let mut aliases = Vec::new();
        for _ in 0..alias_count.min(64) {
            let Some(an) = read_lp(&mut p) else { break };
            let Some(av) = read_lp(&mut p) else { break };
            aliases.push((String::from_utf8_lossy(an).into_owned(), av.to_vec()));
        }
        let Some(primary_data) = read_lp(&mut p) else {
            break;
        };
        items.push(ClipboardItem {
            primary_uti,
            primary_data: primary_data.to_vec(),
            aliases,
        });
    }
    items
}

pub fn text_from_items(items: &[ClipboardItem]) -> Option<String> {
    for it in items {
        if it.primary_uti == "public.utf8-plain-text" {
            return Some(String::from_utf8_lossy(&it.primary_data).into_owned());
        }
    }
    for it in items {
        if it.primary_uti.starts_with("public.") && it.primary_uti.contains("text") {
            if it.primary_uti.contains("utf16") {
                let be = it.primary_uti.contains("external");
                let u16s: Vec<u16> = it
                    .primary_data
                    .chunks_exact(2)
                    .map(|c| {
                        if be {
                            u16::from_be_bytes([c[0], c[1]])
                        } else {
                            u16::from_le_bytes([c[0], c[1]])
                        }
                    })
                    .collect();
                return Some(String::from_utf16_lossy(&u16s));
            }
            return Some(String::from_utf8_lossy(&it.primary_data).into_owned());
        }
    }
    for it in items {
        if it.primary_uti == "com.apple.traditional-mac-plain-text" {
            return Some(it.primary_data.iter().map(|&b| b as char).collect());
        }
    }
    None
}

/// 跨多个 enc1103 帧重组 0x1f ClipboardSend 消息
#[derive(Default)]
pub struct ClipboardReassembler {
    buf: Vec<u8>,
    expected_total: usize,
    uncompressed_size: usize,
}

impl ClipboardReassembler {
    pub fn in_progress(&self) -> bool {
        !self.buf.is_empty()
    }

    pub fn feed(&mut self, msg: &[u8]) -> Option<Result<Option<String>>> {
        if self.buf.is_empty() {
            if msg.len() < 16 || msg[0] != SRV_CLIPBOARD_SEND {
                return None;
            }
            let uncompressed = u32::from_be_bytes(msg[8..12].try_into().ok()?) as usize;
            let compressed = u32::from_be_bytes(msg[12..16].try_into().ok()?) as usize;
            self.uncompressed_size = uncompressed;
            self.expected_total = 16 + compressed;
            self.buf.extend_from_slice(msg);
        } else {
            self.buf.extend_from_slice(msg);
        }

        if self.buf.len() >= self.expected_total {
            let full = std::mem::take(&mut self.buf);
            let uncompressed_hint = self.uncompressed_size;
            let expected = self.expected_total;
            self.expected_total = 0;
            self.uncompressed_size = 0;

            let payload = &full[16..expected];
            return Some(
                zlib_sync_decompress(payload, uncompressed_hint).map(|raw| {
                    let items = parse_clipboard_items(&raw);
                    text_from_items(&items)
                }),
            );
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clipboard_0x1f_roundtrip() {
        let msg = build_clipboard_send("你好 Mirra Windows! 🚀").unwrap();
        let mut r = ClipboardReassembler::default();
        // 拆成两帧模拟多帧重组
        let mid = msg.len() / 2;
        assert!(r.feed(&msg[..mid]).is_none());
        assert!(r.in_progress());
        let res = r.feed(&msg[mid..]).unwrap().unwrap();
        assert_eq!(res.as_deref(), Some("你好 Mirra Windows! 🚀"));
    }
}
