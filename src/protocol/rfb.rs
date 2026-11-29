use anyhow::{bail, Result};
use flate2::{Decompress, FlushDecompress};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

pub const PROTOCOL_VERSION: &[u8; 12] = b"RFB 003.889\n";

// Server -> Client 消息类型
pub const SRV_FRAMEBUFFER_UPDATE: u8 = 0x00;
pub const SRV_SET_COLOR_MAP_ENTRIES: u8 = 0x01;
pub const SRV_BELL: u8 = 0x02;
pub const SRV_SERVER_CUT_TEXT: u8 = 0x03;
pub const SRV_MISC_STATUS: u8 = 0x14;
pub const SRV_CLIPBOARD_SEND: u8 = 0x1F;

// Client -> Server 消息类型
pub const CLI_SET_PIXEL_FORMAT: u8 = 0x00;
pub const CLI_SET_ENCODINGS: u8 = 0x02;
pub const CLI_FRAMEBUFFER_UPDATE_REQ: u8 = 0x03;
pub const CLI_KEY_EVENT: u8 = 0x04;
pub const CLI_POINTER_EVENT: u8 = 0x05;
pub const CLI_CLIENT_CUT_TEXT: u8 = 0x06;
pub const CLI_AUTO_FRAMEBUFFER_UPDATE: u8 = 0x09;
pub const CLI_SET_MODE: u8 = 0x0A;
pub const CLI_CLIPBOARD_REQUEST: u8 = 0x0B;
pub const CLI_SET_ENCRYPTION: u8 = 0x12;
pub const CLI_AUTO_PASTEBOARD: u8 = 0x15;
pub const CLI_MEDIA_NEGOTIATION: u8 = 0x1C;
pub const CLI_VIRTUAL_DISPLAY: u8 = 0x1D;
pub const CLI_VIEWER_INFO: u8 = 0x21;

// Apple RFB 编码号
pub const ENC_RAW: i32 = 0;
pub const ENC_COPYRECT: i32 = 1;
pub const ENC_ZLIB: i32 = 6;
pub const ENC_MEDIA_STREAM_MSG1: i32 = 1010; // 0x3f2
pub const ENC_MVS: i32 = 1011;               // 0x3f3
pub const ENC_ENCRYPTION_INFO: i32 = 1103;   // 0x44f
pub const ENC_CURSOR_IMAGE: i32 = 1104;      // 0x450
pub const ENC_DISPLAY_LAYOUT: i32 = 1105;    // 0x451
pub const ENC_VENDOR_KEYSYMS: i32 = 1107;    // 0x453
pub const ENC_KEYBOARD_SOURCE: i32 = 1109;   // 0x455
pub const ENC_DEVICE_INFO: i32 = 1110;       // 0x456
pub const ENC_DESKTOP_SIZE: i32 = -223;

/// 高性能模式广告的编码列表
pub const HP_ENCODINGS_FULL: &[i32] = &[
    1010, 1011, 1002, 6, 16, 1104, 1100, -223, 1101, 1105, 1107, 1109, 1110,
];

/// 标准 RFB 模式（仅 TCP 帧缓冲：Zlib + CopyRect + Raw + 光标 + 布局）
pub const STANDARD_RFB_ENCODINGS: &[i32] = &[
    ENC_ZLIB,
    ENC_COPYRECT,
    ENC_RAW,
    ENC_CURSOR_IMAGE,
    ENC_DISPLAY_LAYOUT,
    ENC_DESKTOP_SIZE,
    ENC_VENDOR_KEYSYMS,
    ENC_KEYBOARD_SOURCE,
    ENC_DEVICE_INFO,
];

/// Apple 非标准鼠标按键掩码（bit 1 = 右键，bit 2 = 中键，与 RFC 6143 相反）
pub const BTN_LEFT: u8 = 1 << 0;
pub const BTN_RIGHT: u8 = 1 << 1;
pub const BTN_MIDDLE: u8 = 1 << 2;
pub const BTN_SCROLL_UP: u8 = 1 << 3;
pub const BTN_SCROLL_DOWN: u8 = 1 << 4;

/// 32 字节 Apple ViewerInfo command_mask（启用剪贴板推送、心跳、光标等）
pub fn apple_viewer_command_mask() -> [u8; 32] {
    let mut m = [0u8; 32];
    m[0] = 0xB0;
    m[2] = 0x0C;
    m[3] = 0x03;
    m[4] = 0x90;
    m[10] = 0x40;
    m
}

/// 12 字节 0x12 明文紧随包（触发服务端发回 1103 加密密钥）
pub fn build_apple_0x12_followup() -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0] = CLI_SET_ENCRYPTION;
    out[1] = 0;
    out[2..4].copy_from_slice(&1u16.to_be_bytes());
    out[4..6].copy_from_slice(&1u16.to_be_bytes());
    out[6..8].copy_from_slice(&1u16.to_be_bytes());
    out[8..12].copy_from_slice(&1u32.to_be_bytes());
    out
}

/// 8 字节 PostEncryptionToggle（通知服务端切换到 enc1103 加密通道）
pub fn build_post_encryption_toggle() -> [u8; 8] {
    [0x12, 0x00, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00]
}

/// 读取精确字节数
pub fn recv_exact<R: Read>(reader: &mut R, n: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

/// RFB 003.889 握手 + 读取安全类型列表
pub fn do_protocol_handshake(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let banner = recv_exact(stream, 12)?;
    let banner_str = String::from_utf8_lossy(&banner);
    if !banner_str.starts_with("RFB ") {
        bail!("非法的 RFB 服务端版本头: {:?}", banner_str);
    }
    stream.write_all(PROTOCOL_VERSION)?;
    let count = recv_exact(stream, 1)?[0] as usize;
    if count == 0 {
        // 读取服务端错误原因
        if let Ok(len_bytes) = recv_exact(stream, 4) {
            let reason_len = u32::from_be_bytes(len_bytes.try_into().unwrap()) as usize;
            if reason_len > 0 && reason_len < 4096 {
                if let Ok(reason) = recv_exact(stream, reason_len) {
                    bail!("服务端拒绝连接: {}", String::from_utf8_lossy(&reason));
                }
            }
        }
        bail!("服务端返回空安全类型列表 (count = 0)");
    }
    let types = recv_exact(stream, count)?;
    Ok(types)
}

/// Apple 预热探测 TCP（有助于在锁屏/登录/桌面切换时保持主会话不断开）
pub fn warmup_tcp(host: &str, port: u16, dwell: Duration) -> Result<()> {
    let addr = format!("{host}:{port}");
    let mut sock = TcpStream::connect_timeout(
        &std::net::ToSocketAddrs::to_socket_addrs(&addr)?
            .next()
            .ok_or_else(|| anyhow::anyhow!("无法解析地址 {addr}"))?,
        Duration::from_secs(5),
    )?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    sock.set_write_timeout(Some(Duration::from_secs(5)))?;
    let _ = do_protocol_handshake(&mut sock);
    let _ = sock.shutdown(Shutdown::Both);
    drop(sock);
    if !dwell.is_zero() {
        std::thread::sleep(dwell);
    }
    Ok(())
}

/// SetPixelFormat (0x00)：32-bit RGBA/BGRA little-endian（标准 RFB 模式使用）
pub fn build_set_pixel_format_rgba32() -> Vec<u8> {
    let mut buf = Vec::with_capacity(20);
    buf.push(CLI_SET_PIXEL_FORMAT);
    buf.extend_from_slice(&[0, 0, 0]); // padding
    buf.push(32); // bits_per_pixel
    buf.push(24); // depth
    buf.push(0);  // big_endian = 0 (little-endian)
    buf.push(1);  // true_colour = 1
    buf.extend_from_slice(&255u16.to_be_bytes()); // red_max
    buf.extend_from_slice(&255u16.to_be_bytes()); // green_max
    buf.extend_from_slice(&255u16.to_be_bytes()); // blue_max
    buf.push(0);  // red_shift (RGBA: R at byte 0)
    buf.push(8);  // green_shift
    buf.push(16); // blue_shift
    buf.extend_from_slice(&[0, 0, 0]); // padding
    buf
}

/// SetEncodings (0x02)
pub fn build_set_encodings(encodings: &[i32]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4 + encodings.len() * 4);
    buf.push(CLI_SET_ENCODINGS);
    buf.push(0);
    buf.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for &e in encodings {
        buf.extend_from_slice(&e.to_be_bytes());
    }
    buf
}

/// FramebufferUpdateRequest (0x03)
pub fn build_fbu_request(incremental: bool, x: u16, y: u16, w: u16, h: u16) -> [u8; 10] {
    let mut buf = [0u8; 10];
    buf[0] = CLI_FRAMEBUFFER_UPDATE_REQ;
    buf[1] = if incremental { 1 } else { 0 };
    buf[2..4].copy_from_slice(&x.to_be_bytes());
    buf[4..6].copy_from_slice(&y.to_be_bytes());
    buf[6..8].copy_from_slice(&w.to_be_bytes());
    buf[8..10].copy_from_slice(&h.to_be_bytes());
    buf
}

/// AutoFrameBufferUpdate (0x09)
pub fn build_auto_framebuffer_update(width: u16, height: u16) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[0] = CLI_AUTO_FRAMEBUFFER_UPDATE;
    buf[3] = 0x01;
    buf[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
    buf[12..14].copy_from_slice(&width.to_be_bytes());
    buf[14..16].copy_from_slice(&height.to_be_bytes());
    buf
}

/// KeyEvent (0x04)
pub fn build_key_event(down: bool, keysym: u32) -> [u8; 8] {
    let mut buf = [0u8; 8];
    buf[0] = CLI_KEY_EVENT;
    buf[1] = if down { 1 } else { 0 };
    buf[4..8].copy_from_slice(&keysym.to_be_bytes());
    buf
}

/// PointerEvent (0x05)
pub fn build_pointer_event(buttons: u8, x: u16, y: u16) -> [u8; 6] {
    let mut buf = [0u8; 6];
    buf[0] = CLI_POINTER_EVENT;
    buf[1] = buttons;
    buf[2..4].copy_from_slice(&x.to_be_bytes());
    buf[4..6].copy_from_slice(&y.to_be_bytes());
    buf
}

/// ClientCutText (0x06) - 标准 RFB 回退（Latin-1）
pub fn build_client_cut_text(text: &str) -> Vec<u8> {
    let bytes: Vec<u8> = text.chars().map(|c| if (c as u32) <= 0xFF { c as u8 } else { b'?' }).collect();
    let mut buf = Vec::with_capacity(8 + bytes.len());
    buf.push(CLI_CLIENT_CUT_TEXT);
    buf.extend_from_slice(&[0, 0, 0]);
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(&bytes);
    buf
}

/// ViewerInfo (0x21)
pub fn build_viewer_info() -> Vec<u8> {
    let mask = apple_viewer_command_mask();
    let mut buf = Vec::with_capacity(4 + 0x3E);
    buf.push(CLI_VIEWER_INFO);
    buf.push(0);
    buf.extend_from_slice(&0x003Eu16.to_be_bytes()); // msgSize
    buf.extend_from_slice(&1u16.to_be_bytes());      // msgVersion
    buf.extend_from_slice(&2u32.to_be_bytes());      // app_id = Screen Sharing
    buf.extend_from_slice(&6u32.to_be_bytes());      // app_ver major
    buf.extend_from_slice(&1u32.to_be_bytes());      // app_ver minor
    buf.extend_from_slice(&0u32.to_be_bytes());      // app_ver patch
    buf.extend_from_slice(&15u32.to_be_bytes());     // os_ver major (15.3.0)
    buf.extend_from_slice(&3u32.to_be_bytes());      // os_ver minor
    buf.extend_from_slice(&0u32.to_be_bytes());      // os_ver patch
    buf.extend_from_slice(&mask);
    buf
}

/// SetDisplayConfiguration (0x1d) —— 请求 macOS 创建/调整专用虚拟显示器
pub fn build_virtual_display(
    logical_width: u32,
    logical_height: u32,
    hidpi_scale: f32,
    hdr: bool,
    display_name: &str,
) -> Vec<u8> {
    let mode_count: usize = 5;
    let di_size: usize = 0x9C + 28 * mode_count;
    let mut di = vec![0u8; di_size];

    di[0x00..0x02].copy_from_slice(&(di_size as u16).to_be_bytes());

    let name_bytes = display_name.as_bytes();
    let copy_len = name_bytes.len().min(119);
    di[0x02..0x02 + copy_len].copy_from_slice(&name_bytes[..copy_len]);

    // display_flags = 0x01 (DYNAMIC_RESOLUTION)
    di[0x7A..0x7E].copy_from_slice(&1u32.to_be_bytes());
    // display_type = 4 (virtual display)
    di[0x7E..0x82].copy_from_slice(&4u32.to_be_bytes());
    // physical dimensions (mm)
    di[0x82..0x86].copy_from_slice(&369.45456_f32.to_be_bytes());
    di[0x86..0x8A].copy_from_slice(&207.81818_f32.to_be_bytes());
    // max backing size 3840x2160
    di[0x8A..0x8E].copy_from_slice(&3840u32.to_be_bytes());
    di[0x8E..0x92].copy_from_slice(&2160u32.to_be_bytes());
    // current_mode_index = 0, preferred_mode_index = 0
    di[0x92..0x94].copy_from_slice(&0u16.to_be_bytes());
    di[0x94..0x96].copy_from_slice(&0u16.to_be_bytes());
    // rotations/reserved = 7 (matches native Screen Sharing.app)
    di[0x96..0x9A].copy_from_slice(&7u32.to_be_bytes());
    // mode_count
    di[0x9A..0x9C].copy_from_slice(&(mode_count as u16).to_be_bytes());

    const NATIVE_MODES: [(u32, u32); 5] = [
        (1920, 1080),
        (1440, 900),
        (1920, 1080),
        (1440, 810),
        (1312, 848),
    ];

    let pts_w = logical_width.max(320) as f64;
    let pts_h = logical_height.max(240) as f64;
    let sx = pts_w / 1920.0;
    let sy = pts_h / 1080.0;
    let scale = (hidpi_scale.max(1.0)) as f64;
    let mode_flags: u32 = if hdr { 1 } else { 0 };

    for i in 0..mode_count {
        let (base_w, base_h) = NATIVE_MODES[i % NATIVE_MODES.len()];
        let msw = ((base_w as f64) * sx).round() as u32;
        let msh = ((base_h as f64) * sy).round() as u32;
        let mw = ((msw as f64) * scale).round().min(3840.0) as u32;
        let mh = ((msh as f64) * scale).round().min(2160.0) as u32;
        let m = 0x9C + 28 * i;
        di[m..m + 4].copy_from_slice(&mw.to_be_bytes());
        di[m + 4..m + 8].copy_from_slice(&mh.to_be_bytes());
        di[m + 8..m + 12].copy_from_slice(&msw.to_be_bytes());
        di[m + 12..m + 16].copy_from_slice(&msh.to_be_bytes());
        di[m + 16..m + 24].copy_from_slice(&60.0_f64.to_be_bytes());
        di[m + 24..m + 28].copy_from_slice(&mode_flags.to_be_bytes());
    }

    let msg_size = (8 + di_size) as u16;
    let mut out = Vec::with_capacity(4 + msg_size as usize);
    out.push(CLI_VIRTUAL_DISPLAY);
    out.push(0);
    out.extend_from_slice(&msg_size.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // version = 1
    out.extend_from_slice(&1u16.to_be_bytes()); // display_count = 1
    out.extend_from_slice(&0u32.to_be_bytes()); // flags = 0
    out.extend_from_slice(&di);
    out
}

/// AppleDisplayLayout (0x451) 解析结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayLayout {
    pub scaled_width: u16,
    pub scaled_height: u16,
    pub backing_width: u16,
    pub backing_height: u16,
    pub displays: Vec<DisplayRect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayRect {
    pub display_id: u32,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

/// 解析 0x451 AppleDisplayLayout 矩形体（不含前置 u16 payload_len）
pub fn parse_apple_display_layout(payload: &[u8]) -> Option<DisplayLayout> {
    if payload.len() < 20 {
        return None;
    }
    let scaled_width = u16::from_be_bytes([payload[2], payload[3]]);
    let scaled_height = u16::from_be_bytes([payload[4], payload[5]]);
    let backing_width = u16::from_be_bytes([payload[6], payload[7]]);
    let backing_height = u16::from_be_bytes([payload[8], payload[9]]);
    let count = u16::from_be_bytes([payload[18], payload[19]]) as usize;

    let mut displays = Vec::new();
    let mut off = 20usize;
    for _ in 0..count {
        if off + 56 > payload.len() {
            break;
        }
        let did = u32::from_be_bytes(payload[off + 16..off + 20].try_into().ok()?);
        let py0 = u16::from_be_bytes([payload[off + 28], payload[off + 29]]);
        let px0 = u16::from_be_bytes([payload[off + 30], payload[off + 31]]);
        let py1 = u16::from_be_bytes([payload[off + 32], payload[off + 33]]);
        let px1 = u16::from_be_bytes([payload[off + 34], payload[off + 35]]);
        if px1 > px0 && py1 > py0 {
            displays.push(DisplayRect {
                display_id: did,
                x: px0,
                y: py0,
                w: px1 - px0,
                h: py1 - py0,
            });
        }
        off += 56;
    }
    Some(DisplayLayout {
        scaled_width,
        scaled_height,
        backing_width,
        backing_height,
        displays,
    })
}

/// 解码 Apple 0x450 CursorImage STORE 数据（BGRA + 分离 Alpha 平面 -> RGBA8888）
#[derive(Debug, Clone)]
pub struct CursorPixmap {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

pub fn decode_cursor_image_zlib(
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    compressed: &[u8],
) -> Result<CursorPixmap> {
    let pixel_count = (width as usize) * (height as usize);
    let expected = pixel_count * 5; // w*h*4 (BGRA) + w*h (alpha plane)
    let mut out = vec![0u8; expected.max(4096)];
    let mut dec = Decompress::new(true);
    let mut total_out = 0usize;
    let mut in_pos = 0usize;
    while in_pos < compressed.len() {
        if total_out == out.len() {
            out.resize(out.len() * 2, 0);
        }
        let before_in = dec.total_in();
        let before_out = dec.total_out();
        let status = dec.decompress(
            &compressed[in_pos..],
            &mut out[total_out..],
            FlushDecompress::Sync,
        )?;
        let consumed = (dec.total_in() - before_in) as usize;
        let produced = (dec.total_out() - before_out) as usize;
        in_pos += consumed;
        total_out += produced;
        if status == flate2::Status::StreamEnd || (consumed == 0 && produced == 0) {
            break;
        }
    }
    out.truncate(total_out);

    let mut rgba = vec![0u8; pixel_count * 4];
    if out.len() >= pixel_count * 5 {
        let rgb_plane = &out[..pixel_count * 4];
        let alpha_plane = &out[pixel_count * 4..pixel_count * 5];
        for i in 0..pixel_count {
            rgba[i * 4] = rgb_plane[i * 4 + 2];     // R
            rgba[i * 4 + 1] = rgb_plane[i * 4 + 1]; // G
            rgba[i * 4 + 2] = rgb_plane[i * 4];     // B
            rgba[i * 4 + 3] = alpha_plane[i];       // A
        }
    } else if out.len() >= pixel_count * 4 {
        for i in 0..pixel_count {
            rgba[i * 4] = out[i * 4 + 2];
            rgba[i * 4 + 1] = out[i * 4 + 1];
            rgba[i * 4 + 2] = out[i * 4];
            rgba[i * 4 + 3] = out[i * 4 + 3];
        }
    } else {
        bail!(
            "CursorImage 解压字节数不足: got {}, expected {}",
            out.len(),
            pixel_count * 4
        );
    }

    Ok(CursorPixmap {
        width,
        height,
        hotspot_x,
        hotspot_y,
        rgba,
    })
}

/// 标准 RFB Zlib 流状态（一个连接共用持久 zlib 流）
pub struct RfbZlibStream {
    dec: Decompress,
}

impl RfbZlibStream {
    pub fn new() -> Self {
        Self {
            dec: Decompress::new(true),
        }
    }

    pub fn decompress_rect(&mut self, compressed: &[u8], expected_bytes: usize) -> Result<Vec<u8>> {
        let mut out = vec![0u8; expected_bytes];
        let mut in_pos = 0usize;
        let mut out_pos = 0usize;
        while in_pos < compressed.len() && out_pos < expected_bytes {
            let bi = self.dec.total_in();
            let bo = self.dec.total_out();
            let status = self.dec.decompress(
                &compressed[in_pos..],
                &mut out[out_pos..],
                FlushDecompress::Sync,
            )?;
            let ci = (self.dec.total_in() - bi) as usize;
            let co = (self.dec.total_out() - bo) as usize;
            in_pos += ci;
            out_pos += co;
            if status == flate2::Status::StreamEnd || (ci == 0 && co == 0) {
                break;
            }
        }
        out.truncate(out_pos);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_virtual_display_size_matches_rfc() {
        // RFC §7.1: display_count=1, mode_count=5 -> total = 308, message_size = 304
        let msg = build_virtual_display(1920, 1080, 2.0, false, "MirraPC Virtual Display");
        assert_eq!(msg.len(), 308);
        assert_eq!(msg[0], CLI_VIRTUAL_DISPLAY);
        assert_eq!(u16::from_be_bytes([msg[2], msg[3]]), 304);
        // di starts at 0x0c, display_info_size = 0x9c + 5*28 = 296
        assert_eq!(u16::from_be_bytes([msg[0x0c], msg[0x0d]]), 296);
        // display_flags = 1 at 0x0c + 0x7a
        assert_eq!(
            u32::from_be_bytes(msg[0x0c + 0x7a..0x0c + 0x7e].try_into().unwrap()),
            1
        );
        // display_type = 4 at 0x0c + 0x7e
        assert_eq!(
            u32::from_be_bytes(msg[0x0c + 0x7e..0x0c + 0x82].try_into().unwrap()),
            4
        );
        // first mode entry: 3840x2160 backing, 1920x1080 scaled
        let m0 = 0x0c + 0x9c;
        assert_eq!(u32::from_be_bytes(msg[m0..m0 + 4].try_into().unwrap()), 3840);
        assert_eq!(u32::from_be_bytes(msg[m0 + 4..m0 + 8].try_into().unwrap()), 2160);
        assert_eq!(u32::from_be_bytes(msg[m0 + 8..m0 + 12].try_into().unwrap()), 1920);
        assert_eq!(u32::from_be_bytes(msg[m0 + 12..m0 + 16].try_into().unwrap()), 1080);
    }

    #[test]
    fn test_viewer_info_length() {
        let msg = build_viewer_info();
        assert_eq!(msg[0], CLI_VIEWER_INFO);
        assert_eq!(u16::from_be_bytes([msg[2], msg[3]]), 0x3E);
        assert_eq!(msg.len(), 4 + 0x3E);
    }
}
