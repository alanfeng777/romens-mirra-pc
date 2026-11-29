use anyhow::{anyhow, Context, Result};
use openh264::formats::YUVSource;
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use tracing::{info, warn};

use super::rtp_video::StreamCodec;

#[derive(Debug, Clone)]
pub struct DecodedRgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 视频解码器统一接口
pub trait VideoDecoderBackend: Send {
    fn name(&self) -> &'static str;
    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<DecodedRgbaFrame>>;
}

/// 1. 零依赖内置 OpenH264 解码器（Windows / macOS 开箱即用，解 H.264 4:2:0 单分片）
pub struct OpenH264Decoder {
    decoder: openh264::decoder::Decoder,
}

impl OpenH264Decoder {
    pub fn new() -> Result<Self> {
        let decoder = openh264::decoder::Decoder::new()
            .map_err(|e| anyhow!("初始化 OpenH264 解码器失败: {e:?}"))?;
        info!("已启用内置 OpenH264 视频解码器");
        Ok(Self { decoder })
    }
}

impl VideoDecoderBackend for OpenH264Decoder {
    fn name(&self) -> &'static str {
        "OpenH264 (Built-in)"
    }

    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<DecodedRgbaFrame>> {
        let maybe_yuv = self
            .decoder
            .decode(annex_b)
            .map_err(|e| anyhow!("OpenH264 解码失败: {e:?}"))?;
        let Some(yuv) = maybe_yuv else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let mut rgba = vec![0u8; w * h * 4];
        yuv.write_rgba8(&mut rgba);
        Ok(Some(DecodedRgbaFrame {
            width: w as u32,
            height: h as u32,
            rgba,
        }))
    }
}

/// 2. FFmpeg 低延迟常驻管线解码器（支持 HEVC RExt 4:4:4 与 H.264，跨 FFmpeg 版本零 ABI 冲突）
pub struct FfmpegPipeDecoder {
    child: Child,
    stdin: Option<ChildStdin>,
    latest_frame: Arc<Mutex<Option<DecodedRgbaFrame>>>,
    label: &'static str,
}

impl FfmpegPipeDecoder {
    pub fn spawn(codec: StreamCodec, width: u32, height: u32) -> Result<Self> {
        let fmt = match codec {
            StreamCodec::Hevc => "hevc",
            StreamCodec::H264 => "h264",
        };
        let label = match codec {
            StreamCodec::Hevc => "FFmpeg Pipe (HEVC 4:4:4)",
            StreamCodec::H264 => "FFmpeg Pipe (H.264)",
        };

        let mut cmd = Command::new(find_ffmpeg_binary());
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-analyzeduration",
            "0",
            "-probesize",
            "32768",
            "-f",
            fmt,
            "-i",
            "pipe:0",
            "-vsync",
            "0",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .context("无法启动 ffmpeg（请安装 ffmpeg 并加入 PATH，或将 ffmpeg.exe 放在程序同目录）")?;
        let stdin = child.stdin.take();
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("无法获取 ffmpeg stdout"))?;

        let frame_bytes = (width as usize) * (height as usize) * 4;
        let latest_frame: Arc<Mutex<Option<DecodedRgbaFrame>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&latest_frame);

        thread::Builder::new()
            .name("mirra-ffmpeg-rx".into())
            .spawn(move || {
                let mut buf = vec![0u8; frame_bytes];
                while stdout.read_exact(&mut buf).is_ok() {
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(DecodedRgbaFrame {
                            width,
                            height,
                            rgba: buf.clone(),
                        });
                    }
                }
            })?;

        info!("已启动 {label} 解码管线 ({width}x{height})");
        Ok(Self {
            child,
            stdin,
            latest_frame,
            label,
        })
    }
}

impl VideoDecoderBackend for FfmpegPipeDecoder {
    fn name(&self) -> &'static str {
        self.label
    }

    fn decode(&mut self, annex_b: &[u8]) -> Result<Option<DecodedRgbaFrame>> {
        if let Some(ref mut stdin) = self.stdin {
            stdin.write_all(annex_b)?;
            stdin.flush()?;
        }
        let frame = self.latest_frame.lock().ok().and_then(|mut g| g.take());
        Ok(frame)
    }
}

impl Drop for FfmpegPipeDecoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_ffmpeg_binary() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = if cfg!(target_os = "windows") {
                dir.join("ffmpeg.exe")
            } else {
                dir.join("ffmpeg")
            };
            if local.exists() {
                return local.to_string_lossy().into_owned();
            }
        }
    }
    "ffmpeg".to_string()
}

/// 根据编码和画布尺寸构造最佳视频解码器（HEVC 走 FFmpeg，H.264 优先内置 OpenH264）
pub fn create_video_decoder(
    codec: StreamCodec,
    tile_width: u32,
    tile_height: u32,
) -> Result<Box<dyn VideoDecoderBackend>> {
    match codec {
        StreamCodec::H264 => Ok(Box::new(OpenH264Decoder::new()?)),
        StreamCodec::Hevc => match FfmpegPipeDecoder::spawn(codec, tile_width, tile_height) {
            Ok(dec) => Ok(Box::new(dec)),
            Err(e) => {
                warn!("HEVC FFmpeg 解码器不可用: {e}");
                Err(e)
            }
        },
    }
}
