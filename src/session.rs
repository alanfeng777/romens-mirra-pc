use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::config::VideoMode;
use crate::media::audio::AudioPlayer;
use crate::media::rtp_video::{RtpVideoReassembler, StreamCodec};
use crate::media::video_decoder::{create_video_decoder, DecodedRgbaFrame};
use crate::protocol::clipboard::{
    build_auto_pasteboard_msg, build_clipboard_request, build_clipboard_send, ClipboardReassembler,
};
use crate::protocol::enc1103::StreamCipher;
use crate::protocol::negotiation::{connect_and_negotiate, ConnectParams};
use crate::protocol::offers::{build_0x1c, create_offers, NegotiationKeys, OfferCodec};
use crate::protocol::rfb::{
    build_auto_framebuffer_update, build_client_cut_text, build_fbu_request, build_key_event,
    build_pointer_event, build_virtual_display, decode_cursor_image_zlib,
    parse_apple_display_layout, CursorPixmap, RfbZlibStream, ENC_COPYRECT, ENC_CURSOR_IMAGE,
    ENC_DESKTOP_SIZE, ENC_DEVICE_INFO, ENC_DISPLAY_LAYOUT, ENC_KEYBOARD_SOURCE,
    ENC_MEDIA_STREAM_MSG1, ENC_RAW, ENC_VENDOR_KEYSYMS, ENC_ZLIB, SRV_BELL, SRV_CLIPBOARD_SEND,
    SRV_FRAMEBUFFER_UPDATE, SRV_MISC_STATUS, SRV_SERVER_CUT_TEXT, SRV_SET_COLOR_MAP_ENTRIES,
};
use crate::protocol::rtcp::{
    build_empty_sr, build_fir, build_fir_legacy, build_pli, build_rr, build_rtcp_app_ltrp,
    compound_with_rr, parse_sr_arrivals, HEARTBEAT_PAYLOAD,
};
use crate::protocol::srtp::{SrtcpDecryptor, SrtcpEncryptor, SrtpDecryptor, SrtpEncryptor};

#[derive(Debug, Clone)]
pub struct SessionStats {
    pub connected: bool,
    pub mode: VideoMode,
    pub decoder_name: String,
    pub logical_width: u32,
    pub logical_height: u32,
    pub backing_width: u32,
    pub backing_height: u32,
    pub fps: f32,
    pub video_packets: u64,
    pub audio_packets: u64,
    pub audio_status: String,
    pub error: Option<String>,
}

struct SharedState {
    latest_frame: Mutex<Option<(u64, Arc<DecodedRgbaFrame>)>>,
    latest_cursor: Mutex<Option<(u64, Arc<CursorPixmap>)>>,
    stats: Mutex<SessionStats>,
    last_clipboard_text: Mutex<String>,
    sr_arrivals: Mutex<HashMap<u32, (u32, Instant)>>,
    active_video_ssrcs: Mutex<Vec<u32>>,
    audio_muted: AtomicBool,
    stop: AtomicBool,
    frame_seq: AtomicU64,
    cursor_seq: AtomicU64,
    video_packets: AtomicU64,
    audio_packets: AtomicU64,
    pending_resize_reoffer: AtomicBool,
    /// 新画面 / 新光标 / 连接状态变化时唤醒 UI 重绘（取代固定高频轮询）
    notify_ui: Box<dyn Fn() + Send + Sync>,
}

impl SharedState {
    fn publish_frame(&self, frame: Arc<DecodedRgbaFrame>) {
        let seq = self.frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut slot) = self.latest_frame.lock() {
            *slot = Some((seq, frame));
        }
        (self.notify_ui)();
    }

    fn publish_cursor(&self, cursor: Arc<CursorPixmap>) {
        let seq = self.cursor_seq.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut slot) = self.latest_cursor.lock() {
            *slot = Some((seq, cursor));
        }
        (self.notify_ui)();
    }
}

/// 面向 UI 层的线程安全远程会话句柄
pub struct SessionHandle {
    tx_stream: Arc<Mutex<TcpStream>>,
    cipher: Arc<StreamCipher>,
    shared: Arc<SharedState>,
    video_udp: Option<Arc<UdpSocket>>,
    video_peer: Option<SocketAddr>,
    video_rtcp_enc: Option<Arc<Mutex<SrtcpEncryptor>>>,
    video_sender_ssrc: u32,
    fir_seq: Mutex<u8>,
    clipboard_enabled: bool,
    actual_mode: VideoMode,
    hp_keys: Option<Arc<Mutex<NegotiationKeys>>>,
    hp_codec: OfferCodec,
    hevc_tiles: u32,
    audio_enabled: bool,
}

impl SessionHandle {
    /// 建立完整连接并启动后台收发线程。
    ///
    /// `notify_ui` 会在后台线程产出新画面、新光标或连接中断时被调用，
    /// UI 层据此按需重绘（例如传入 `egui::Context::request_repaint`）。
    pub fn connect(
        params: ConnectParams,
        clipboard_sync: bool,
        notify_ui: impl Fn() + Send + Sync + 'static,
    ) -> Result<Arc<Self>> {
        // 1. 若请求高性能模式，必须先绑定 UDP 5900 (音频/RTCP) 和 UDP 5901 (视频/RTCP)
        let (audio_udp, video_udp) = if params.video_mode != VideoMode::StandardRfb {
            let a = bind_udp_port(params.port);
            let v = bind_udp_port(params.port.saturating_add(1));
            match (a, v) {
                (Ok(asock), Ok(vsock)) => (Some(Arc::new(asock)), Some(Arc::new(vsock))),
                (ae, ve) => {
                    warn!(
                        "无法绑定本地 UDP {}/{}（audio={:?}, video={:?}），将使用标准 RFB 模式",
                        params.port,
                        params.port + 1,
                        ae.err(),
                        ve.err()
                    );
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        let mut effective_params = params.clone();
        if video_udp.is_none() && effective_params.video_mode != VideoMode::StandardRfb {
            effective_params.video_mode = VideoMode::StandardRfb;
        }

        // 2. 执行 TCP 握手、认证、虚拟屏、enc1103 和可选 0x1c 媒体协商
        let neg = connect_and_negotiate(&effective_params)?;
        let actual_mode = neg.actual_mode;
        let peer_ip = neg.stream.peer_addr()?.ip();

        let tx_stream = Arc::new(Mutex::new(neg.stream.try_clone()?));
        let rx_stream = neg.stream;
        let cipher = Arc::new(neg.cipher);

        let hp_codec = match actual_mode {
            VideoMode::HighPerfHevc444 => OfferCodec::Hevc,
            _ => OfferCodec::H264,
        };

        let init_stats = SessionStats {
            connected: true,
            mode: actual_mode,
            decoder_name: match actual_mode {
                VideoMode::HighPerfH264 => "OpenH264 (Built-in)".into(),
                VideoMode::HighPerfHevc444 => "FFmpeg (HEVC 4:4:4)".into(),
                VideoMode::StandardRfb => "Standard RFB (Zlib/Raw)".into(),
            },
            logical_width: effective_params.logical_width,
            logical_height: effective_params.logical_height,
            backing_width: neg.canvas_width.max(neg.server_width as u32),
            backing_height: neg.canvas_height.max(neg.server_height as u32),
            fps: 0.0,
            video_packets: 0,
            audio_packets: 0,
            audio_status: if actual_mode == VideoMode::StandardRfb {
                "标准模式无音频".into()
            } else if effective_params.audio_enabled {
                "初始化中...".into()
            } else {
                "已关闭".into()
            },
            error: None,
        };

        let shared = Arc::new(SharedState {
            latest_frame: Mutex::new(None),
            latest_cursor: Mutex::new(None),
            stats: Mutex::new(init_stats),
            last_clipboard_text: Mutex::new(String::new()),
            sr_arrivals: Mutex::new(HashMap::new()),
            active_video_ssrcs: Mutex::new(Vec::new()),
            audio_muted: AtomicBool::new(!effective_params.audio_enabled),
            stop: AtomicBool::new(false),
            frame_seq: AtomicU64::new(0),
            cursor_seq: AtomicU64::new(0),
            video_packets: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            pending_resize_reoffer: AtomicBool::new(false),
            notify_ui: Box::new(notify_ui),
        });

        let video_peer = Some(SocketAddr::new(peer_ip, effective_params.port.saturating_add(1)));
        let audio_peer = Some(SocketAddr::new(peer_ip, effective_params.port));

        let video_rtcp_enc = neg
            .keys
            .as_ref()
            .map(|k| Arc::new(Mutex::new(SrtcpEncryptor::from_blob(&k.video_key_v))));
        let video_sender_ssrc = neg.offers.as_ref().map(|o| o.video_ssrc).unwrap_or(1);
        let audio_sender_ssrc = neg.offers.as_ref().map(|o| o.audio_ssrc).unwrap_or(2);
        let hp_keys = neg.keys.clone().map(|k| Arc::new(Mutex::new(k)));

        // 开启 Apple 自动剪贴板同步（0x15）
        if clipboard_sync {
            if let Ok(mut st) = tx_stream.lock() {
                let _ = cipher.encrypt_and_send(&mut st, &build_auto_pasteboard_msg(true));
                let _ = cipher.encrypt_and_send(&mut st, &build_clipboard_request(false));
            }
        }

        let handle = Arc::new(Self {
            tx_stream: Arc::clone(&tx_stream),
            cipher: Arc::clone(&cipher),
            shared: Arc::clone(&shared),
            video_udp: video_udp.clone(),
            video_peer,
            video_rtcp_enc: video_rtcp_enc.clone(),
            video_sender_ssrc,
            fir_seq: Mutex::new(1),
            clipboard_enabled: clipboard_sync,
            actual_mode,
            hp_keys: hp_keys.clone(),
            hp_codec,
            hevc_tiles: effective_params.hevc_tiles,
            audio_enabled: effective_params.audio_enabled,
        });

        // 3. 启动 TCP 控制接收线程（光标 / 显示器布局 / 剪贴板 / 标准 RFB 画面）
        {
            let h = Arc::clone(&handle);
            let leftover = neg.leftover_msgs;
            let init_w = neg.server_width as u32;
            let init_h = neg.server_height as u32;
            thread::Builder::new()
                .name("mirra-tcp-rx".into())
                .spawn(move || {
                    h.run_tcp_rx_loop(rx_stream, leftover, init_w, init_h);
                })?;
        }

        // 4. 若是高性能模式，启动 UDP 视频、UDP 音频、RTCP/保活线程
        if actual_mode != VideoMode::StandardRfb {
            if let (Some(keys), Some(v_sock), Some(a_sock), Some(v_peer), Some(a_peer)) =
                (neg.keys, video_udp, audio_udp, video_peer, audio_peer)
            {
                // 启动视频 UDP 线程
                {
                    let shared_v = Arc::clone(&shared);
                    let v_sock_rx = Arc::clone(&v_sock);
                    let keys_v = keys.clone();
                    let codec = match actual_mode {
                        VideoMode::HighPerfHevc444 => StreamCodec::Hevc,
                        _ => StreamCodec::H264,
                    };
                    let cw = neg.canvas_width;
                    let ch = neg.canvas_height;
                    let ct = neg.canvas_tiles.max(1);
                    let rtcp_enc_v = video_rtcp_enc.clone();
                    let sender_ssrc = video_sender_ssrc;
                    thread::Builder::new()
                        .name("mirra-udp-video".into())
                        .spawn(move || {
                            run_udp_video_loop(
                                shared_v, v_sock_rx, v_peer, keys_v, codec, cw, ch, ct, rtcp_enc_v,
                                sender_ssrc,
                            );
                        })?;
                }

                // 启动音频 UDP 线程
                {
                    let shared_a = Arc::clone(&shared);
                    let a_sock_rx = Arc::clone(&a_sock);
                    let keys_a = keys.clone();
                    thread::Builder::new()
                        .name("mirra-udp-audio".into())
                        .spawn(move || {
                            run_udp_audio_loop(shared_a, a_sock_rx, keys_a);
                        })?;
                }

                // 启动定期 RTCP / PT=101 保活 / 关键帧自愈线程
                {
                    let h = Arc::clone(&handle);
                    let a_sock_tx = Arc::clone(&a_sock);
                    let v_sock_tx = Arc::clone(&v_sock);
                    let keys_tx = keys;
                    thread::Builder::new()
                        .name("mirra-rtcp-tx".into())
                        .spawn(move || {
                            h.run_rtcp_heartbeat_loop(
                                a_sock_tx,
                                a_peer,
                                v_sock_tx,
                                v_peer,
                                keys_tx,
                                audio_sender_ssrc,
                            );
                        })?;
                }
            }
        }

        // 5. 启动本地剪贴板轮询线程（Windows -> Mac 同步）
        if clipboard_sync {
            let h = Arc::clone(&handle);
            thread::Builder::new()
                .name("mirra-clip-poll".into())
                .spawn(move || {
                    h.run_local_clipboard_poll();
                })?;
        }

        Ok(handle)
    }

    pub fn is_connected(&self) -> bool {
        !self.shared.stop.load(Ordering::Relaxed)
            && self
                .shared
                .stats
                .lock()
                .map(|s| s.connected)
                .unwrap_or(false)
    }

    pub fn stats(&self) -> SessionStats {
        let mut s = self.shared.stats.lock().unwrap().clone();
        s.video_packets = self.shared.video_packets.load(Ordering::Relaxed);
        s.audio_packets = self.shared.audio_packets.load(Ordering::Relaxed);
        s
    }

    pub fn latest_frame(&self) -> Option<(u64, Arc<DecodedRgbaFrame>)> {
        self.shared.latest_frame.lock().ok()?.clone()
    }

    pub fn latest_cursor(&self) -> Option<(u64, Arc<CursorPixmap>)> {
        self.shared.latest_cursor.lock().ok()?.clone()
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.audio_muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.shared.audio_muted.load(Ordering::Relaxed)
    }

    pub fn send_control(&self, payload: &[u8]) -> Result<()> {
        if self.shared.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut st = self.tx_stream.lock().unwrap();
        self.cipher.encrypt_and_send(&mut st, payload)
    }

    pub fn send_key(&self, down: bool, keysym: u32) {
        let _ = self.send_control(&build_key_event(down, keysym));
    }

    pub fn send_pointer(&self, buttons: u8, x: u16, y: u16) {
        let _ = self.send_control(&build_pointer_event(buttons, x, y));
    }

    /// 窗口大小变化时，在线发起动态虚拟屏分辨率调整（RFC §10.9）
    pub fn request_dynamic_resize(&self, logical_w: u32, logical_h: u32, hidpi_scale: f32) {
        let lw = logical_w.clamp(640, 3840);
        let lh = logical_h.clamp(400, 2160);
        info!("发起动态虚拟屏分辨率调整: {lw}x{lh} @{hidpi_scale}x");
        if self.actual_mode != VideoMode::StandardRfb {
            self.shared
                .pending_resize_reoffer
                .store(true, Ordering::Relaxed);
        }
        let msg = build_virtual_display(lw, lh, hidpi_scale, false, "MirraPC Virtual Display");
        let _ = self.send_control(&msg);
    }

    /// 主动向 Mac 发送关键帧请求（Legacy FIR + AVPF FIR + PLI）
    pub fn request_keyframe(&self) {
        let (Some(sock), Some(peer), Some(enc_lock)) =
            (&self.video_udp, self.video_peer, &self.video_rtcp_enc)
        else {
            return;
        };
        let targets: Vec<u32> = self
            .shared
            .active_video_ssrcs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        if targets.is_empty() {
            return;
        }
        let seq = {
            let mut s = self.fir_seq.lock().unwrap();
            let v = *s;
            *s = s.wrapping_add(1);
            v
        };
        if let Ok(mut enc) = enc_lock.lock() {
            for &target in &targets {
                let leg = compound_with_rr(self.video_sender_ssrc, &build_fir_legacy(target));
                let _ = sock.send_to(&enc.protect(&leg), peer);

                let avpf = compound_with_rr(
                    self.video_sender_ssrc,
                    &build_fir(self.video_sender_ssrc, target, seq),
                );
                let _ = sock.send_to(&enc.protect(&avpf), peer);

                let pli = compound_with_rr(
                    self.video_sender_ssrc,
                    &build_pli(self.video_sender_ssrc, target),
                );
                let _ = sock.send_to(&enc.protect(&pli), peer);
            }
        }
    }

    /// 手动把文本推送到 Mac 剪贴板
    pub fn push_clipboard_text(&self, text: &str) {
        if let Ok(mut last) = self.shared.last_clipboard_text.lock() {
            *last = text.to_string();
        }
        if let Ok(msg) = build_clipboard_send(text) {
            let _ = self.send_control(&msg);
        }
        if self.actual_mode == VideoMode::StandardRfb {
            let _ = self.send_control(&build_client_cut_text(text));
        }
    }

    pub fn disconnect(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Ok(mut st) = self.shared.stats.lock() {
            st.connected = false;
        }
        if let Ok(st) = self.tx_stream.lock() {
            let _ = st.shutdown(std::net::Shutdown::Both);
        }
    }

    fn send_media_reoffer(&self) {
        let Some(ref keys_lock) = self.hp_keys else {
            return;
        };
        let keys = keys_lock.lock().unwrap().clone();
        let tiles = if self.hp_codec == OfferCodec::H264 {
            1
        } else {
            self.hevc_tiles.max(1)
        };
        if let Ok(offers) = create_offers(self.hp_codec, tiles, self.audio_enabled) {
            let msg_1c = build_0x1c(&offers.audio_offer, &offers.video_offer, &keys, true);
            info!("收到 0x451 布局变更，重发 0x1c 媒体协商以重建编码画布");
            let _ = self.send_control(&msg_1c);
        }
    }

    fn run_tcp_rx_loop(
        &self,
        mut stream: TcpStream,
        leftover: Vec<Vec<u8>>,
        init_w: u32,
        init_h: u32,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));

        let mut cursor_cache: HashMap<u32, Arc<CursorPixmap>> = HashMap::new();
        let mut clip_reasm = ClipboardReassembler::default();
        let mut rfb_zlib = RfbZlibStream::new();
        let mut fb_w = init_w.max(1) as usize;
        let mut fb_h = init_h.max(1) as usize;
        let mut fb_rgba = vec![0u8; fb_w * fb_h * 4];
        let mut fbu_accum = Vec::new();
        let mut fbu_fps_counter = 0u32;
        let mut fbu_fps_tick = Instant::now();

        for msg in leftover {
            self.dispatch_tcp_message(
                &msg,
                &mut cursor_cache,
                &mut clip_reasm,
                &mut rfb_zlib,
                &mut fb_w,
                &mut fb_h,
                &mut fb_rgba,
                &mut fbu_accum,
                &mut fbu_fps_counter,
                &mut fbu_fps_tick,
            );
        }

        let mut raw_buf = Vec::with_capacity(65536);
        let mut tmp = [0u8; 65536];
        let mut last_fbu_poll = Instant::now();

        while !self.shared.stop.load(Ordering::Relaxed) {
            match stream.read(&mut tmp) {
                Ok(0) => {
                    info!("TCP 控制通道已由远端关闭");
                    break;
                }
                Ok(n) => {
                    raw_buf.extend_from_slice(&tmp[..n]);
                    let (msgs, consumed) = self.cipher.decrypt_stream(&raw_buf);
                    if consumed > 0 {
                        raw_buf.drain(..consumed);
                    }
                    for msg in msgs {
                        self.dispatch_tcp_message(
                            &msg,
                            &mut cursor_cache,
                            &mut clip_reasm,
                            &mut rfb_zlib,
                            &mut fb_w,
                            &mut fb_h,
                            &mut fb_rgba,
                            &mut fbu_accum,
                            &mut fbu_fps_counter,
                            &mut fbu_fps_tick,
                        );
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // 定期发增量 FBU 请求以驱动标准 RFB 刷新或保活光标通道
                    let poll_interval = if self.actual_mode == VideoMode::StandardRfb {
                        Duration::from_millis(33)
                    } else {
                        Duration::from_secs(2)
                    };
                    if last_fbu_poll.elapsed() >= poll_interval {
                        last_fbu_poll = Instant::now();
                        let (w, h) = if self.actual_mode == VideoMode::StandardRfb {
                            (fb_w as u16, fb_h as u16)
                        } else {
                            (1, 1)
                        };
                        let _ = self.send_control(&build_fbu_request(true, 0, 0, w, h));
                    }
                }
                Err(e) => {
                    if !self.shared.stop.load(Ordering::Relaxed) {
                        warn!("TCP 读取异常: {e}");
                        if let Ok(mut st) = self.shared.stats.lock() {
                            st.error = Some(format!("连接中断: {e}"));
                        }
                    }
                    break;
                }
            }
        }

        if let Ok(mut st) = self.shared.stats.lock() {
            st.connected = false;
        }
        (self.shared.notify_ui)();
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_tcp_message(
        &self,
        msg: &[u8],
        cursor_cache: &mut HashMap<u32, Arc<CursorPixmap>>,
        clip_reasm: &mut ClipboardReassembler,
        rfb_zlib: &mut RfbZlibStream,
        fb_w: &mut usize,
        fb_h: &mut usize,
        fb_rgba: &mut Vec<u8>,
        fbu_accum: &mut Vec<u8>,
        fbu_fps_counter: &mut u32,
        fbu_fps_tick: &mut Instant,
    ) {
        if msg.is_empty() {
            return;
        }

        // 1. 多帧 0x1f 剪贴板续帧优先合并
        if clip_reasm.in_progress() || msg[0] == SRV_CLIPBOARD_SEND {
            if let Some(res) = clip_reasm.feed(msg) {
                match res {
                    Ok(Some(text)) => self.apply_remote_clipboard(text),
                    Ok(None) => {}
                    Err(e) => debug!("解析 0x1f 剪贴板失败: {e}"),
                }
            }
            return;
        }

        // 2. 若上次标准 RFB 帧缓冲矩形跨了多个 enc1103 记录，继续拼接
        if !fbu_accum.is_empty() {
            fbu_accum.extend_from_slice(msg);
            if self.try_parse_fbu(
                fbu_accum,
                cursor_cache,
                rfb_zlib,
                fb_w,
                fb_h,
                fb_rgba,
                fbu_fps_counter,
                fbu_fps_tick,
            ) {
                fbu_accum.clear();
            } else if fbu_accum.len() > 16 * 1024 * 1024 {
                fbu_accum.clear();
            }
            return;
        }

        match msg[0] {
            SRV_FRAMEBUFFER_UPDATE => {
                if !self.try_parse_fbu(
                    msg,
                    cursor_cache,
                    rfb_zlib,
                    fb_w,
                    fb_h,
                    fb_rgba,
                    fbu_fps_counter,
                    fbu_fps_tick,
                ) {
                    fbu_accum.extend_from_slice(msg);
                }
            }
            SRV_MISC_STATUS => {
                // 8B: 14 pad len(2) flags(2) cmd(2)
                if msg.len() >= 8 {
                    let cmd = u16::from_be_bytes([msg[6], msg[7]]);
                    if cmd == 2 && self.clipboard_enabled {
                        // 远端 Mac 剪贴板发生变化，发送 0x0b 拉取
                        let _ = self.send_control(&build_clipboard_request(false));
                    }
                }
            }
            SRV_SERVER_CUT_TEXT => {
                if msg.len() >= 8 {
                    let len = u32::from_be_bytes(msg[4..8].try_into().unwrap()) as usize;
                    if 8 + len <= msg.len() {
                        let text: String = msg[8..8 + len].iter().map(|&b| b as char).collect();
                        self.apply_remote_clipboard(text);
                    }
                }
            }
            SRV_BELL | SRV_SET_COLOR_MAP_ENTRIES => {}
            other => {
                debug!("忽略未知服务端控制消息 0x{other:02x} ({}B)", msg.len());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_parse_fbu(
        &self,
        data: &[u8],
        cursor_cache: &mut HashMap<u32, Arc<CursorPixmap>>,
        rfb_zlib: &mut RfbZlibStream,
        fb_w: &mut usize,
        fb_h: &mut usize,
        fb_rgba: &mut Vec<u8>,
        fbu_fps_counter: &mut u32,
        fbu_fps_tick: &mut Instant,
    ) -> bool {
        if data.len() < 4 {
            return false;
        }
        let n_rects = u16::from_be_bytes([data[2], data[3]]) as usize;
        let mut p = 4usize;
        let mut pixels_dirty = false;

        for _ in 0..n_rects {
            if p + 12 > data.len() {
                return false;
            }
            let x = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
            let y = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
            let w = u16::from_be_bytes([data[p + 4], data[p + 5]]) as usize;
            let h = u16::from_be_bytes([data[p + 6], data[p + 7]]) as usize;
            let enc = i32::from_be_bytes(data[p + 8..p + 12].try_into().unwrap());
            p += 12;

            match enc {
                ENC_RAW => {
                    let need = w * h * 4;
                    if p + need > data.len() {
                        return false;
                    }
                    blit_rect(fb_rgba, *fb_w, *fb_h, x, y, w, h, &data[p..p + need]);
                    p += need;
                    pixels_dirty = true;
                }
                ENC_COPYRECT => {
                    if p + 4 > data.len() {
                        return false;
                    }
                    let sx = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
                    let sy = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
                    p += 4;
                    copy_rect(fb_rgba, *fb_w, *fb_h, sx, sy, x, y, w, h);
                    pixels_dirty = true;
                }
                ENC_ZLIB => {
                    if p + 4 > data.len() {
                        return false;
                    }
                    let clen = u32::from_be_bytes(data[p..p + 4].try_into().unwrap()) as usize;
                    p += 4;
                    if p + clen > data.len() {
                        return false;
                    }
                    if let Ok(raw) = rfb_zlib.decompress_rect(&data[p..p + clen], w * h * 4) {
                        blit_rect(fb_rgba, *fb_w, *fb_h, x, y, w, h, &raw);
                        pixels_dirty = true;
                    }
                    p += clen;
                }
                ENC_DESKTOP_SIZE => {
                    if w > 0 && h > 0 {
                        *fb_w = w;
                        *fb_h = h;
                        fb_rgba.resize(w * h * 4, 0);
                        if let Ok(mut st) = self.shared.stats.lock() {
                            st.backing_width = w as u32;
                            st.backing_height = h as u32;
                            st.logical_width = w as u32;
                            st.logical_height = h as u32;
                        }
                    }
                }
                ENC_CURSOR_IMAGE => {
                    if p + 8 > data.len() {
                        return false;
                    }
                    let cache_id = u32::from_be_bytes(data[p..p + 4].try_into().unwrap());
                    let clen = u32::from_be_bytes(data[p + 4..p + 8].try_into().unwrap()) as usize;
                    p += 8;
                    if p + clen > data.len() {
                        return false;
                    }
                    if clen > 0 {
                        if let Ok(pix) = decode_cursor_image_zlib(
                            w as u16,
                            h as u16,
                            x as u16,
                            y as u16,
                            &data[p..p + clen],
                        ) {
                            let arc = Arc::new(pix);
                            cursor_cache.insert(cache_id, Arc::clone(&arc));
                            self.shared.publish_cursor(arc);
                        }
                        p += clen;
                    } else if let Some(cached) = cursor_cache.get(&cache_id) {
                        self.shared.publish_cursor(Arc::clone(cached));
                    }
                }
                ENC_DISPLAY_LAYOUT => {
                    if p + 2 > data.len() {
                        return false;
                    }
                    let plen = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
                    p += 2;
                    if p + plen > data.len() {
                        return false;
                    }
                    if let Some(layout) = parse_apple_display_layout(&data[p..p + plen]) {
                        info!(
                            "AppleDisplayLayout (0x451): logical={}x{}, backing={}x{}",
                            layout.scaled_width,
                            layout.scaled_height,
                            layout.backing_width,
                            layout.backing_height
                        );
                        if let Ok(mut st) = self.shared.stats.lock() {
                            if layout.scaled_width > 0 && layout.scaled_height > 0 {
                                st.logical_width = layout.scaled_width as u32;
                                st.logical_height = layout.scaled_height as u32;
                            }
                            if layout.backing_width > 0 && layout.backing_height > 0 {
                                st.backing_width = layout.backing_width as u32;
                                st.backing_height = layout.backing_height as u32;
                            }
                        }
                        // RFC §8.4/§8.11: 每次 0x451 重新武装光标更新
                        let _ = self.send_control(&build_auto_framebuffer_update(
                            layout.backing_width.max(1),
                            layout.backing_height.max(1),
                        ));
                        let _ = self
                            .send_control(&build_fbu_request(false, 0, 0, 0xFFFF, 0xFFFF));

                        // 若是由客户端发起的动态分辨率切换，补发 0x1c 媒体重协商
                        if self
                            .shared
                            .pending_resize_reoffer
                            .swap(false, Ordering::Relaxed)
                        {
                            self.send_media_reoffer();
                        }
                    }
                    p += plen;
                }
                ENC_VENDOR_KEYSYMS => {
                    // 固定 22 字节
                    if p + 22 > data.len() {
                        return false;
                    }
                    p += 22;
                }
                ENC_KEYBOARD_SOURCE => {
                    if p + 2 > data.len() {
                        return false;
                    }
                    let plen = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
                    p += 2;
                    if p + plen > data.len() {
                        return false;
                    }
                    p += plen;
                }
                ENC_DEVICE_INFO | ENC_MEDIA_STREAM_MSG1 => {
                    if p + 2 > data.len() {
                        return false;
                    }
                    let plen = u16::from_be_bytes([data[p], data[p + 1]]) as usize;
                    p += 2;
                    if p + plen > data.len() {
                        return false;
                    }
                    p += plen;
                }
                _ => {
                    // 遇到未知编码停止解析本条消息剩余部分（不主动断开连接）
                    return true;
                }
            }
        }

        if pixels_dirty && self.actual_mode == VideoMode::StandardRfb {
            self.shared.publish_frame(Arc::new(DecodedRgbaFrame {
                width: *fb_w as u32,
                height: *fb_h as u32,
                rgba: fb_rgba.clone(),
            }));
            *fbu_fps_counter += 1;
            let elapsed = fbu_fps_tick.elapsed().as_secs_f32();
            if elapsed >= 1.0 {
                if let Ok(mut st) = self.shared.stats.lock() {
                    st.fps = (*fbu_fps_counter as f32) / elapsed;
                }
                *fbu_fps_counter = 0;
                *fbu_fps_tick = Instant::now();
            }
            // 请求下一帧增量更新
            let _ = self.send_control(&build_fbu_request(true, 0, 0, *fb_w as u16, *fb_h as u16));
        }

        true
    }

    fn apply_remote_clipboard(&self, text: String) {
        if !self.clipboard_enabled {
            return;
        }
        {
            let mut last = self.shared.last_clipboard_text.lock().unwrap();
            if *last == text {
                return;
            }
            *last = text.clone();
        }
        if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_text(text);
        }
    }

    fn run_local_clipboard_poll(&self) {
        let Ok(mut cb) = arboard::Clipboard::new() else {
            return;
        };
        if let Ok(cur) = cb.get_text() {
            if let Ok(mut last) = self.shared.last_clipboard_text.lock() {
                *last = cur;
            }
        }
        while !self.shared.stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(500));
            if let Ok(cur) = cb.get_text() {
                let changed = {
                    let mut last = self.shared.last_clipboard_text.lock().unwrap();
                    if !cur.is_empty() && *last != cur {
                        *last = cur.clone();
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    if let Ok(msg) = build_clipboard_send(&cur) {
                        let _ = self.send_control(&msg);
                    }
                    if self.actual_mode == VideoMode::StandardRfb {
                        let _ = self.send_control(&build_client_cut_text(&cur));
                    }
                }
            }
        }
    }

    fn run_rtcp_heartbeat_loop(
        &self,
        audio_sock: Arc<UdpSocket>,
        audio_peer: SocketAddr,
        video_sock: Arc<UdpSocket>,
        video_peer: SocketAddr,
        keys: NegotiationKeys,
        audio_sender_ssrc: u32,
    ) {
        let mut audio_srtp = SrtpEncryptor::from_blob(&keys.audio_key_v, audio_sender_ssrc);
        let mut audio_srtcp = SrtcpEncryptor::from_blob(&keys.audio_key_v);
        let mut tick: u64 = 0;
        let mut last_frame_seq = 0u64;
        let mut stalled_ticks = 0u32;

        while !self.shared.stop.load(Ordering::Relaxed) {
            // 1. PT=101 音频保活包（帮助穿透防火墙并保持 AVConference 活跃）
            let hb = audio_srtp.encrypt(&HEARTBEAT_PAYLOAD, 101, false);
            let _ = audio_sock.send_to(&hb, audio_peer);

            // 2. 定期发送视频与音频 RTCP RR（每 5 秒附带空 SR）
            let sources = self
                .shared
                .active_video_ssrcs
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let sr_map = self
                .shared
                .sr_arrivals
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default();

            let rr = build_rr(self.video_sender_ssrc, &sources, &HashMap::new(), &sr_map);
            let mut v_rtcp = rr;
            if tick % 10 == 0 {
                v_rtcp.extend_from_slice(&build_empty_sr(self.video_sender_ssrc));
            }
            if let Some(ref enc_lock) = self.video_rtcp_enc {
                if let Ok(mut enc) = enc_lock.lock() {
                    let _ = video_sock.send_to(&enc.protect(&v_rtcp), video_peer);
                }
            }

            let a_rr = build_rr(audio_sender_ssrc, &[], &HashMap::new(), &HashMap::new());
            let _ = audio_sock.send_to(&audio_srtcp.protect(&a_rr), audio_peer);

            // 3. 看门狗：超过 2.5 秒无新帧时自动发 FIR/PLI 请求关键帧自愈
            let cur_seq = self.shared.frame_seq.load(Ordering::Relaxed);
            if cur_seq == last_frame_seq {
                stalled_ticks += 1;
                if stalled_ticks >= 5 {
                    self.request_keyframe();
                    stalled_ticks = 0;
                }
            } else {
                last_frame_seq = cur_seq;
                stalled_ticks = 0;
            }

            tick += 1;
            thread::sleep(Duration::from_millis(500));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_udp_video_loop(
    shared: Arc<SharedState>,
    sock: Arc<UdpSocket>,
    peer: SocketAddr,
    keys: NegotiationKeys,
    codec: StreamCodec,
    canvas_w: u32,
    canvas_h: u32,
    canvas_tiles: u32,
    rtcp_enc: Option<Arc<Mutex<SrtcpEncryptor>>>,
    sender_ssrc: u32,
) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
    let mut srtp = SrtpDecryptor::from_blob(&keys.video_key_s);
    let srtcp = SrtcpDecryptor::from_blob(&keys.video_key_s);
    let mut reasm = RtpVideoReassembler::new(codec);

    let tiles = canvas_tiles.max(1) as usize;
    let tile_h = (canvas_h / canvas_tiles.max(1)).max(1);
    let mut decoder = match create_video_decoder(codec, canvas_w.max(1), tile_h) {
        Ok(d) => {
            if let Ok(mut st) = shared.stats.lock() {
                st.decoder_name = d.name().to_string();
            }
            d
        }
        Err(e) => {
            if let Ok(mut st) = shared.stats.lock() {
                st.error = Some(format!("视频解码器初始化失败: {e}"));
            }
            (shared.notify_ui)();
            return;
        }
    };

    let mut composite_rgba: Vec<u8> = Vec::new();
    let mut composite_w = 0u32;
    let mut composite_h = 0u32;
    let mut ssrc_to_tile: HashMap<u32, usize> = HashMap::new();
    let mut fps_frames = 0u32;
    let mut fps_tick = Instant::now();
    let mut buf = vec![0u8; 65536];

    while !shared.stop.load(Ordering::Relaxed) {
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        };
        if n < 12 {
            continue;
        }
        let pkt = &buf[..n];
        let pt_byte = pkt[1];

        // 区分 rtcp-mux (PT 200..=207) 与 RTP
        if (200..=207).contains(&pt_byte) {
            if let Some(plain_rtcp) = srtcp.unprotect(pkt) {
                let now = Instant::now();
                let arrivals = parse_sr_arrivals(&plain_rtcp);
                if !arrivals.is_empty() {
                    if let Ok(mut map) = shared.sr_arrivals.lock() {
                        for (s, mid) in arrivals {
                            map.insert(s, (mid, now));
                        }
                    }
                }
            }
            continue;
        }

        let Some(rtp) = srtp.decrypt(pkt) else {
            continue;
        };
        shared.video_packets.fetch_add(1, Ordering::Relaxed);

        // 动态追踪活跃 SSRC 组（每组 1 或 4 个连续 SSRC）
        if !ssrc_to_tile.contains_key(&rtp.ssrc) {
            let group = srtp.primary_ssrc_group(tiles);
            if !group.is_empty() {
                let new_map: HashMap<u32, usize> =
                    group.iter().enumerate().map(|(i, &s)| (s, i)).collect();
                if new_map != ssrc_to_tile {
                    ssrc_to_tile = new_map;
                    if let Ok(mut active) = shared.active_video_ssrcs.lock() {
                        *active = group;
                    }
                }
            }
        }

        let Some(&tile_idx) = ssrc_to_tile.get(&rtp.ssrc) else {
            continue;
        };

        let Some(au) = reasm.push(rtp.ssrc, rtp.seq, rtp.timestamp, rtp.marker, rtp.payload) else {
            continue;
        };

        // HEVC LTRP ACK
        if codec == StreamCodec::Hevc {
            if let (Some(donl), Some(enc_lock)) = (au.donl, &rtcp_enc) {
                if let Ok(mut enc) = enc_lock.lock() {
                    let ack = build_rtcp_app_ltrp(sender_ssrc, donl as u32);
                    let _ = sock.send_to(&enc.protect(&ack), peer);
                }
            }
        }

        match decoder.decode(&au.annex_b) {
            Ok(Some(decoded)) => {
                let final_frame = if tiles <= 1 {
                    Arc::new(decoded)
                } else {
                    let target_w = decoded.width;
                    let target_h = decoded.height * (tiles as u32);
                    if composite_w != target_w || composite_h != target_h {
                        composite_w = target_w;
                        composite_h = target_h;
                        composite_rgba.resize((target_w * target_h * 4) as usize, 255);
                    }
                    let y_off = tile_idx * (decoded.height as usize);
                    let stride = (target_w as usize) * 4;
                    let start = y_off * stride;
                    let end = (start + decoded.rgba.len()).min(composite_rgba.len());
                    if end > start {
                        composite_rgba[start..end].copy_from_slice(&decoded.rgba[..end - start]);
                    }
                    Arc::new(DecodedRgbaFrame {
                        width: composite_w,
                        height: composite_h,
                        rgba: composite_rgba.clone(),
                    })
                };

                shared.publish_frame(final_frame);

                fps_frames += 1;
                let elapsed = fps_tick.elapsed().as_secs_f32();
                if elapsed >= 1.0 {
                    if let Ok(mut st) = shared.stats.lock() {
                        st.fps = (fps_frames as f32) / elapsed;
                    }
                    fps_frames = 0;
                    fps_tick = Instant::now();
                }
            }
            Ok(None) => {}
            Err(e) => {
                debug!("视频帧解码跳过: {e}");
            }
        }
    }
}

fn run_udp_audio_loop(shared: Arc<SharedState>, sock: Arc<UdpSocket>, keys: NegotiationKeys) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
    let mut srtp = SrtpDecryptor::from_blob(&keys.audio_key_s);
    let mut player = AudioPlayer::new();
    if let Ok(mut st) = shared.stats.lock() {
        st.audio_status = player.status_hint.clone();
    }

    let mut buf = vec![0u8; 4096];
    while !shared.stop.load(Ordering::Relaxed) {
        player.muted = shared.audio_muted.load(Ordering::Relaxed);
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        };
        if n < 12 {
            continue;
        }
        if (200..=207).contains(&buf[1]) {
            continue;
        }
        if let Some(rtp) = srtp.decrypt(&buf[..n]) {
            if rtp.pt == 101 {
                shared.audio_packets.fetch_add(1, Ordering::Relaxed);
                player.push_aac_eld_au(&rtp.payload);
            }
        }
    }
}

fn bind_udp_port(port: u16) -> Result<UdpSocket> {
    let addr: SocketAddr = format!("0.0.0.0:{port}")
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| anyhow!("无效 UDP 端口 {port}"))?;
    let sock = UdpSocket::bind(addr).with_context(|| format!("绑定 UDP {addr} 失败"))?;
    Ok(sock)
}

fn blit_rect(
    dst: &mut [u8],
    fb_w: usize,
    fb_h: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    src: &[u8],
) {
    for row in 0..h {
        let dy = y + row;
        if dy >= fb_h {
            break;
        }
        let copy_w = w.min(fb_w.saturating_sub(x));
        let src_off = row * w * 4;
        let dst_off = (dy * fb_w + x) * 4;
        let bytes = copy_w * 4;
        if src_off + bytes <= src.len() && dst_off + bytes <= dst.len() {
            dst[dst_off..dst_off + bytes].copy_from_slice(&src[src_off..src_off + bytes]);
            // 确保 Alpha 不透明
            for px in dst[dst_off..dst_off + bytes].chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
    }
}

fn copy_rect(
    fb: &mut [u8],
    fb_w: usize,
    fb_h: usize,
    sx: usize,
    sy: usize,
    dx: usize,
    dy: usize,
    w: usize,
    h: usize,
) {
    let mut temp = vec![0u8; w * h * 4];
    for row in 0..h {
        if sy + row >= fb_h {
            break;
        }
        let copy_w = w.min(fb_w.saturating_sub(sx));
        let s_off = ((sy + row) * fb_w + sx) * 4;
        let t_off = row * w * 4;
        let bytes = copy_w * 4;
        if s_off + bytes <= fb.len() && t_off + bytes <= temp.len() {
            temp[t_off..t_off + bytes].copy_from_slice(&fb[s_off..s_off + bytes]);
        }
    }
    blit_rect(fb, fb_w, fb_h, dx, dy, w, h, &temp);
}
