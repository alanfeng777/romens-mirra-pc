use anyhow::{anyhow, bail, Context, Result};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::config::VideoMode;

use super::auth::{do_dh30_auth, do_nonsrp_auth, do_srp_auth};
use super::enc1103::StreamCipher;
use super::offers::{
    build_0x1c, create_offers, extract_canvas_dims, GeneratedOffers, NegotiationKeys, OfferCodec,
};
use super::rfb::{
    build_apple_0x12_followup, build_fbu_request, build_post_encryption_toggle,
    build_set_encodings, build_set_pixel_format_rgba32, build_viewer_info, build_virtual_display,
    do_protocol_handshake, recv_exact, warmup_tcp, ENC_ENCRYPTION_INFO, ENC_MEDIA_STREAM_MSG1,
    ENC_MVS, HP_ENCODINGS_FULL, STANDARD_RFB_ENCODINGS,
};

const POST_VIEWERINFO_SETTLE: Duration = Duration::from_millis(120);
const POST_TOGGLE_SETTLE: Duration = Duration::from_millis(200);
const DEGENERATE_RETRY_LIMIT: usize = 12;
const DEGENERATE_RETRY_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub virtual_display: bool,
    pub logical_width: u32,
    pub logical_height: u32,
    pub hidpi_scale: f32,
    pub video_mode: VideoMode,
    pub audio_enabled: bool,
    pub hevc_tiles: u32,
    pub warmup: bool,
}

pub struct NegotiationResult {
    pub stream: TcpStream,
    pub cipher: StreamCipher,
    pub server_width: u16,
    pub server_height: u16,
    pub canvas_width: u32,
    pub canvas_height: u32,
    pub canvas_tiles: u32,
    pub keys: Option<NegotiationKeys>,
    pub offers: Option<GeneratedOffers>,
    pub leftover_msgs: Vec<Vec<u8>>,
    pub actual_mode: VideoMode,
}

fn open_tcp(host: &str, port: u16) -> Result<TcpStream> {
    let addr_str = format!("{host}:{port}");
    let addrs: Vec<_> = addr_str
        .to_socket_addrs()
        .with_context(|| format!("DNS 解析失败: {addr_str}"))?
        .collect();
    // 优先 IPv4，保证 UDP 5900/5901 同族匹配
    let target = addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| anyhow!("无法解析目标地址: {addr_str}"))?;

    let stream = TcpStream::connect_timeout(&target, Duration::from_secs(10))
        .with_context(|| format!("无法连接到 {target}（请确认 Mac 已开启「屏幕共享」）"))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    Ok(stream)
}

fn authenticate(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
) -> Result<(TcpStream, [u8; 16])> {
    // 1. 优先尝试 Type 33 SRP-6a（现代 macOS 14/15+）
    let mut stream = open_tcp(host, port)?;
    let sec_types = do_protocol_handshake(&mut stream)?;
    info!("服务端支持的安全类型: {:?}", sec_types);

    if sec_types.contains(&33) {
        match do_srp_auth(&mut stream, username, password) {
            Ok(key) => return Ok((stream, key)),
            Err(e) => {
                warn!("SRP-6a 认证失败 ({e})，回退到 RSA1+AES 非 SRP 路径");
                drop(stream);
            }
        }
        // 2. 回退 Type 33 非 SRP RSA1+AES
        let mut stream2 = open_tcp(host, port)?;
        let _ = do_protocol_handshake(&mut stream2)?;
        match do_nonsrp_auth(&mut stream2, username, password) {
            Ok(key) => return Ok((stream2, key)),
            Err(e) => {
                warn!("RSA1+AES 认证失败 ({e})");
                drop(stream2);
                if !sec_types.contains(&30) {
                    return Err(e);
                }
            }
        }
    }

    // 3. 回退 Type 30 Apple DH
    if sec_types.contains(&30) {
        let mut stream3 = open_tcp(host, port)?;
        let _ = do_protocol_handshake(&mut stream3)?;
        let key = do_dh30_auth(&mut stream3, username, password)?;
        return Ok((stream3, key));
    }

    bail!(
        "服务端未提供受支持的 Apple 认证方式（收到 {:?}）",
        sec_types
    );
}

fn read_until_enc1103(stream: &mut TcpStream, wrap_key: &[u8; 16]) -> Result<StreamCipher> {
    stream.set_read_timeout(Some(Duration::from_millis(800)))?;
    let mut init = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut tmp = [0u8; 65536];

    while Instant::now() < deadline {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                init.extend_from_slice(&tmp[..n]);
                if let Some((cipher, tail_pos)) = scan_for_enc1103(&init, wrap_key)? {
                    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
                    if tail_pos < init.len() {
                        let _ = cipher.decrypt_stream(&init[tail_pos..]);
                    }
                    return Ok(cipher);
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if !init.is_empty() {
                    break;
                }
            }
            Err(e) => return Err(e.into()),
        }
    }

    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    if let Some((cipher, tail_pos)) = scan_for_enc1103(&init, wrap_key)? {
        if tail_pos < init.len() {
            let _ = cipher.decrypt_stream(&init[tail_pos..]);
        }
        return Ok(cipher);
    }

    bail!("服务端未返回 enc1103 (0x44f) 加密密钥（可能是短暂限流，请等待 10 秒后重试）")
}

fn scan_for_enc1103(init: &[u8], wrap_key: &[u8; 16]) -> Result<Option<(StreamCipher, usize)>> {
    let mut pos = 0usize;
    while pos < init.len() {
        let b = init[pos];
        if b == 0x14 && pos + 8 <= init.len() {
            pos += 8;
            continue;
        }
        if b == 0x00 && pos + 4 <= init.len() {
            let n_rects = u16::from_be_bytes([init[pos + 2], init[pos + 3]]) as usize;
            let mut p = pos + 4;
            for _ in 0..n_rects {
                if p + 12 > init.len() {
                    return Ok(None);
                }
                let enc = i32::from_be_bytes(init[p + 8..p + 12].try_into().unwrap());
                p += 12;
                if enc == ENC_ENCRYPTION_INFO {
                    if p + 36 > init.len() {
                        return Ok(None);
                    }
                    let cipher = StreamCipher::from_1103_blob(&init[p..p + 36], wrap_key)?;
                    p += 36;
                    return Ok(Some((cipher, p)));
                } else if enc == ENC_MEDIA_STREAM_MSG1 || enc == ENC_MVS {
                    if p + 2 > init.len() {
                        return Ok(None);
                    }
                    let sz = u16::from_be_bytes([init[p], init[p + 1]]) as usize;
                    if p + 2 + sz > init.len() {
                        return Ok(None);
                    }
                    p += 2 + sz;
                } else {
                    break;
                }
            }
            break;
        }
        break;
    }
    Ok(None)
}

fn drain_through_cipher(stream: &mut TcpStream, cipher: &StreamCipher) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(350)));
    let mut pre = Vec::new();
    let mut tmp = [0u8; 65536];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => pre.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    if !pre.is_empty() {
        let _ = cipher.decrypt_stream(&pre);
    }
}

fn read_video_answer(
    stream: &mut TcpStream,
    cipher: &StreamCipher,
    leftover: &mut Vec<Vec<u8>>,
) -> Option<(u32, u32, u32)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 65536];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 100 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    if buf.is_empty() {
        return None;
    }
    let (msgs, _) = cipher.decrypt_stream(&buf);
    let mut canvas = None;
    for msg in msgs {
        if canvas.is_none() {
            if let Some(dims) = extract_canvas_dims(&msg) {
                info!(
                    "收到 0x1c 视频画布响应: {}x{} ({} tiles)",
                    dims.0, dims.1, dims.2
                );
                canvas = Some(dims);
                continue;
            }
        }
        leftover.push(msg);
    }
    canvas
}

/// 完整握手与协商入口（支持高性能 H.264/HEVC 与标准 RFB 模式）
pub fn connect_and_negotiate(params: &ConnectParams) -> Result<NegotiationResult> {
    if params.warmup {
        if let Err(e) = warmup_tcp(&params.host, params.port, Duration::from_millis(600)) {
            warn!("预热 TCP 失败（忽略继续）: {e}");
        }
    }

    // 1. 认证
    let (mut stream, wrap_key) =
        authenticate(&params.host, params.port, &params.username, &params.password)?;

    // 2. ClientInit (0xC1) + ServerInit
    stream.write_all(&[0xC1])?;
    let head = recv_exact(&mut stream, 24)?;
    let server_width = u16::from_be_bytes([head[0], head[1]]);
    let server_height = u16::from_be_bytes([head[2], head[3]]);
    let name_len = u32::from_be_bytes(head[20..24].try_into().unwrap()) as usize;
    if name_len > 0 && name_len < 4096 {
        let name = recv_exact(&mut stream, name_len)?;
        info!(
            "ServerInit: {}x{}, host={:?}",
            server_width,
            server_height,
            String::from_utf8_lossy(&name)
        );
    }

    // 3. 明文 Prelude: ViewerInfo + 0x12 followup + VirtualDisplay(可选) + SetEncodings
    let mut prelude = build_viewer_info();
    prelude.extend_from_slice(&build_apple_0x12_followup());
    stream.write_all(&prelude)?;
    std::thread::sleep(POST_VIEWERINFO_SETTLE);

    if params.virtual_display {
        let vd = build_virtual_display(
            params.logical_width,
            params.logical_height,
            params.hidpi_scale,
            false,
            "MirraPC Virtual Display",
        );
        stream.write_all(&vd)?;
    }

    let encodings = match params.video_mode {
        VideoMode::StandardRfb => STANDARD_RFB_ENCODINGS,
        _ => HP_ENCODINGS_FULL,
    };
    stream.write_all(&build_set_encodings(encodings))?;

    // 4. 接收 1103 密钥并切入 enc1103 加密记录层
    let cipher = read_until_enc1103(&mut stream, &wrap_key)?;
    stream.write_all(&build_post_encryption_toggle())?;
    std::thread::sleep(POST_TOGGLE_SETTLE);
    drain_through_cipher(&mut stream, &cipher);

    // 5. 加密 SetEncodings
    cipher.encrypt_and_send(&mut stream, &build_set_encodings(encodings))?;

    // 标准 RFB 模式直接走帧缓冲，不发 0x1c
    if params.video_mode == VideoMode::StandardRfb {
        cipher.encrypt_and_send(&mut stream, &build_set_pixel_format_rgba32())?;
        cipher.encrypt_and_send(&mut stream, &build_fbu_request(false, 0, 0, 0xFFFF, 0xFFFF))?;
        return Ok(NegotiationResult {
            stream,
            cipher,
            server_width,
            server_height,
            canvas_width: server_width as u32,
            canvas_height: server_height as u32,
            canvas_tiles: 1,
            keys: None,
            offers: None,
            leftover_msgs: Vec::new(),
            actual_mode: VideoMode::StandardRfb,
        });
    }

    // 6. 高性能模式：发送 0x1c MediaStreamOptions 并读取画布参数
    let offer_codec = match params.video_mode {
        VideoMode::HighPerfHevc444 => OfferCodec::Hevc,
        _ => OfferCodec::H264,
    };
    let tiles = if offer_codec == OfferCodec::H264 {
        1
    } else {
        params.hevc_tiles.max(1)
    };
    let offers = create_offers(offer_codec, tiles, params.audio_enabled)?;
    let keys = NegotiationKeys::random();
    let msg_1c = build_0x1c(&offers.audio_offer, &offers.video_offer, &keys, true);

    cipher.encrypt_and_send(&mut stream, &msg_1c)?;
    // 唤醒 TCP 侧伪编码（如 0x450 光标形状与 0x451 显示器布局）
    let _ = cipher.encrypt_and_send(&mut stream, &build_fbu_request(false, 0, 0, 0xFFFF, 0xFFFF));

    let mut leftover_msgs = Vec::new();
    let mut canvas = read_video_answer(&mut stream, &cipher, &mut leftover_msgs);

    if canvas.is_none() {
        for attempt in 1..=DEGENERATE_RETRY_LIMIT {
            std::thread::sleep(DEGENERATE_RETRY_INTERVAL);
            if cipher.encrypt_and_send(&mut stream, &msg_1c).is_err() {
                break;
            }
            info!("0x1c 媒体协商重试 {attempt}/{DEGENERATE_RETRY_LIMIT}");
            canvas = read_video_answer(&mut stream, &cipher, &mut leftover_msgs);
            if canvas.is_some() {
                break;
            }
        }
    }

    if let Some((cw, ch, ct)) = canvas {
        return Ok(NegotiationResult {
            stream,
            cipher,
            server_width,
            server_height,
            canvas_width: cw,
            canvas_height: ch,
            canvas_tiles: ct,
            keys: Some(keys),
            offers: Some(offers),
            leftover_msgs,
            actual_mode: params.video_mode,
        });
    }

    // 高性能协商未成功（例如 Intel Mac），自动优雅回退到标准 RFB 帧缓冲模式！
    warn!("高性能 0x1c 协商超时（目标 Mac 可能不是 Apple Silicon），自动回退到标准 RFB 模式");
    cipher.encrypt_and_send(&mut stream, &build_set_encodings(STANDARD_RFB_ENCODINGS))?;
    cipher.encrypt_and_send(&mut stream, &build_set_pixel_format_rgba32())?;
    cipher.encrypt_and_send(&mut stream, &build_fbu_request(false, 0, 0, 0xFFFF, 0xFFFF))?;

    Ok(NegotiationResult {
        stream,
        cipher,
        server_width,
        server_height,
        canvas_width: server_width as u32,
        canvas_height: server_height as u32,
        canvas_tiles: 1,
        keys: None,
        offers: None,
        leftover_msgs,
        actual_mode: VideoMode::StandardRfb,
    })
}
