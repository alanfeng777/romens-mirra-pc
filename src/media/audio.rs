use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::HeapRb;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: usize = 2;
#[cfg(target_os = "macos")]
const SAMPLES_PER_FRAME: usize = 480;

/// ISO/IEC 14496-3 AAC-ELD-SBR 48kHz Stereo 480-sample AudioSpecificConfig
const AUDIO_SPECIFIC_CONFIG: [u8; 6] = [0xF8, 0xE6, 0x51, 0x32, 0xE0, 0x00];

/// 音频解码后端接口（将 Apple PT=101 AAC-ELD-SBR 帧解为交错 f32 立体声）
trait AacEldBackend: Send {
    fn backend_label(&self) -> &'static str;
    fn decode(&mut self, payload: &[u8]) -> Option<Vec<f32>>;
}

// ── 后端 1: macOS 原生 AudioToolbox（零外部依赖，系统自带） ──────────────────

#[cfg(target_os = "macos")]
mod macos_audiotoolbox {
    use super::{AacEldBackend, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, SAMPLES_PER_FRAME};
    use anyhow::{anyhow, Result};
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use tracing::info;

    const CB_STATUS_QUEUE_EMPTY: i32 = 1;
    const LPCM_FLAGS_F32_PACKED: u32 = 0x09;

    const MAGIC_COOKIE: [u8; 43] = [
        0x03, 0x80, 0x80, 0x80, 0x26, 0x00, 0x00, 0x00, 0x04, 0x80, 0x80, 0x80, 0x18, 0x40, 0x14,
        0x00, 0x18, 0x00, 0x00, 0x01, 0x38, 0x80, 0x00, 0x00, 0x00, 0x00, 0x05, 0x80, 0x80, 0x80,
        0x06, 0xf8, 0xe6, 0x51, 0x32, 0xe0, 0x00, 0x06, 0x80, 0x80, 0x80, 0x01, 0x02,
    ];

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        m_sample_rate: f64,
        m_format_id: u32,
        m_format_flags: u32,
        m_bytes_per_packet: u32,
        m_frames_per_packet: u32,
        m_bytes_per_frame: u32,
        m_channels_per_frame: u32,
        m_bits_per_channel: u32,
        m_reserved: u32,
    }

    #[repr(C)]
    struct AudioBuffer {
        m_number_channels: u32,
        m_data_byte_size: u32,
        m_data: *mut c_void,
    }

    #[repr(C)]
    struct AudioBufferList1 {
        m_number_buffers: u32,
        m_buffers: [AudioBuffer; 1],
    }

    #[repr(C)]
    #[derive(Default)]
    struct AudioStreamPacketDescription {
        m_start_offset: i64,
        m_variable_frames_in_packet: u32,
        m_data_byte_size: u32,
    }

    type FillCallback = unsafe extern "C" fn(
        in_audio_converter: *mut c_void,
        io_number_data_packets: *mut u32,
        io_data: *mut AudioBufferList1,
        out_data_packet_description: *mut *mut AudioStreamPacketDescription,
        in_user_data: *mut c_void,
    ) -> i32;

    type AudioConverterNewFn = unsafe extern "C" fn(
        in_source_format: *const AudioStreamBasicDescription,
        in_destination_format: *const AudioStreamBasicDescription,
        out_audio_converter: *mut *mut c_void,
    ) -> i32;

    type AudioConverterSetPropertyFn = unsafe extern "C" fn(
        in_audio_converter: *mut c_void,
        in_property_id: u32,
        in_property_data_size: u32,
        in_property_data: *const c_void,
    ) -> i32;

    type AudioConverterFillComplexBufferFn = unsafe extern "C" fn(
        in_audio_converter: *mut c_void,
        in_input_data_proc: FillCallback,
        in_input_data_proc_user_data: *mut c_void,
        io_output_data_packet_size: *mut u32,
        out_output_data: *mut AudioBufferList1,
        out_packet_description: *mut AudioStreamPacketDescription,
    ) -> i32;

    type AudioConverterDisposeFn = unsafe extern "C" fn(in_audio_converter: *mut c_void) -> i32;

    struct CallbackState {
        queue: VecDeque<Vec<u8>>,
        current_buf: Vec<u8>,
        pkt_desc: AudioStreamPacketDescription,
    }

    unsafe extern "C" fn fill_callback(
        _conv: *mut c_void,
        io_number_data_packets: *mut u32,
        io_data: *mut AudioBufferList1,
        out_data_packet_description: *mut *mut AudioStreamPacketDescription,
        in_user_data: *mut c_void,
    ) -> i32 {
        let state = unsafe { &mut *(in_user_data as *mut CallbackState) };
        let Some(pkt) = state.queue.pop_front() else {
            unsafe {
                *io_number_data_packets = 0;
            }
            return CB_STATUS_QUEUE_EMPTY;
        };
        state.current_buf = pkt;
        let len = state.current_buf.len() as u32;
        unsafe {
            (*io_data).m_buffers[0].m_number_channels = AUDIO_CHANNELS as u32;
            (*io_data).m_buffers[0].m_data_byte_size = len;
            (*io_data).m_buffers[0].m_data = state.current_buf.as_mut_ptr() as *mut c_void;
        }
        state.pkt_desc = AudioStreamPacketDescription {
            m_start_offset: 0,
            m_variable_frames_in_packet: 0,
            m_data_byte_size: len,
        };
        if !out_data_packet_description.is_null() {
            unsafe {
                *out_data_packet_description = &mut state.pkt_desc;
            }
        }
        unsafe {
            *io_number_data_packets = 1;
        }
        0
    }

    pub struct AudioToolboxBackend {
        _lib: libloading::Library,
        converter: *mut c_void,
        fill_fn: AudioConverterFillComplexBufferFn,
        dispose_fn: AudioConverterDisposeFn,
        cb_state: Box<CallbackState>,
        out_f32: Vec<f32>,
    }

    unsafe impl Send for AudioToolboxBackend {}

    impl AudioToolboxBackend {
        pub fn try_new() -> Result<Self> {
            let lib = unsafe {
                libloading::Library::new(
                    "/System/Library/Frameworks/AudioToolbox.framework/AudioToolbox",
                )?
            };
            unsafe {
                let new_fn: AudioConverterNewFn = *lib.get(b"AudioConverterNew\0")?;
                let set_prop_fn: AudioConverterSetPropertyFn =
                    *lib.get(b"AudioConverterSetProperty\0")?;
                let fill_fn: AudioConverterFillComplexBufferFn =
                    *lib.get(b"AudioConverterFillComplexBuffer\0")?;
                let dispose_fn: AudioConverterDisposeFn = *lib.get(b"AudioConverterDispose\0")?;

                let in_fmt = AudioStreamBasicDescription {
                    m_sample_rate: AUDIO_SAMPLE_RATE as f64,
                    m_format_id: u32::from_be_bytes(*b"aacf"), // kAudioFormatMPEG4AAC_ELD_SBR
                    m_format_flags: 0,
                    m_bytes_per_packet: 0,
                    m_frames_per_packet: SAMPLES_PER_FRAME as u32,
                    m_bytes_per_frame: 0,
                    m_channels_per_frame: AUDIO_CHANNELS as u32,
                    m_bits_per_channel: 0,
                    m_reserved: 0,
                };
                let out_fmt = AudioStreamBasicDescription {
                    m_sample_rate: AUDIO_SAMPLE_RATE as f64,
                    m_format_id: u32::from_be_bytes(*b"lpcm"),
                    m_format_flags: LPCM_FLAGS_F32_PACKED,
                    m_bytes_per_packet: (AUDIO_CHANNELS * 4) as u32,
                    m_frames_per_packet: 1,
                    m_bytes_per_frame: (AUDIO_CHANNELS * 4) as u32,
                    m_channels_per_frame: AUDIO_CHANNELS as u32,
                    m_bits_per_channel: 32,
                    m_reserved: 0,
                };

                let mut converter: *mut c_void = std::ptr::null_mut();
                let status = new_fn(&in_fmt, &out_fmt, &mut converter);
                if status != 0 || converter.is_null() {
                    return Err(anyhow!("AudioConverterNew 失败: 0x{:08x}", status as u32));
                }

                // 设置 43 字节 MPEG-4 ES_Descriptor magic cookie
                let st_cookie = set_prop_fn(
                    converter,
                    u32::from_be_bytes(*b"dmgc"),
                    MAGIC_COOKIE.len() as u32,
                    MAGIC_COOKIE.as_ptr() as *const c_void,
                );
                if st_cookie != 0 {
                    dispose_fn(converter);
                    return Err(anyhow!(
                        "AudioConverterSetProperty(MagicCookie) 失败: 0x{:08x}",
                        st_cookie as u32
                    ));
                }

                info!("已启用 macOS 原生 AudioToolbox AAC-ELD-SBR 解码器");
                Ok(Self {
                    _lib: lib,
                    converter,
                    fill_fn,
                    dispose_fn,
                    cb_state: Box::new(CallbackState {
                        queue: VecDeque::new(),
                        current_buf: Vec::new(),
                        pkt_desc: AudioStreamPacketDescription::default(),
                    }),
                    out_f32: vec![0.0f32; SAMPLES_PER_FRAME * AUDIO_CHANNELS],
                })
            }
        }
    }

    impl AacEldBackend for AudioToolboxBackend {
        fn backend_label(&self) -> &'static str {
            "AudioToolbox AAC-ELD-SBR 48kHz Stereo"
        }

        fn decode(&mut self, payload: &[u8]) -> Option<Vec<f32>> {
            if payload.is_empty() {
                return None;
            }
            self.cb_state.queue.push_back(payload.to_vec());

            let byte_cap = (self.out_f32.len() * 4) as u32;
            let mut abl = AudioBufferList1 {
                m_number_buffers: 1,
                m_buffers: [AudioBuffer {
                    m_number_channels: AUDIO_CHANNELS as u32,
                    m_data_byte_size: byte_cap,
                    m_data: self.out_f32.as_mut_ptr() as *mut c_void,
                }],
            };
            let mut n_packets = SAMPLES_PER_FRAME as u32;
            let user_ptr = (&mut *self.cb_state as *mut CallbackState) as *mut c_void;

            let status = unsafe {
                (self.fill_fn)(
                    self.converter,
                    fill_callback,
                    user_ptr,
                    &mut n_packets,
                    &mut abl,
                    std::ptr::null_mut(),
                )
            };
            if (status != 0 && status != CB_STATUS_QUEUE_EMPTY) || n_packets == 0 {
                return None;
            }
            let sample_count = (abl.m_buffers[0].m_data_byte_size as usize) / 4;
            if sample_count == 0 || sample_count > self.out_f32.len() {
                return None;
            }
            Some(self.out_f32[..sample_count].to_vec())
        }
    }

    impl Drop for AudioToolboxBackend {
        fn drop(&mut self) {
            if !self.converter.is_null() {
                unsafe {
                    (self.dispose_fn)(self.converter);
                }
                self.converter = std::ptr::null_mut();
            }
        }
    }
}

// ── 后端 2: 动态加载 libfdk-aac（Windows / Linux 及 macOS 兜底） ──────────────

type FdkOpenFn =
    unsafe extern "C" fn(transport_fmt: i32, nr_of_layers: u32) -> *mut std::ffi::c_void;
type FdkConfigRawFn = unsafe extern "C" fn(
    handle: *mut std::ffi::c_void,
    conf: *const *const u8,
    length: *const u32,
) -> u32;
type FdkFillFn = unsafe extern "C" fn(
    handle: *mut std::ffi::c_void,
    p_buffer: *const *const u8,
    buffer_size: *const u32,
    bytes_valid: *mut u32,
) -> u32;
type FdkDecodeFn = unsafe extern "C" fn(
    handle: *mut std::ffi::c_void,
    p_time_data: *mut i16,
    time_data_size: i32,
    flags: u32,
) -> u32;
type FdkStreamInfoFn = unsafe extern "C" fn(handle: *mut std::ffi::c_void) -> *const i32;
type FdkCloseFn = unsafe extern "C" fn(handle: *mut std::ffi::c_void);

struct LibFdkBackend {
    _lib: libloading::Library,
    handle: *mut std::ffi::c_void,
    fill_fn: FdkFillFn,
    decode_fn: FdkDecodeFn,
    info_fn: FdkStreamInfoFn,
    close_fn: FdkCloseFn,
    out_i16: Vec<i16>,
}

unsafe impl Send for LibFdkBackend {}

impl LibFdkBackend {
    fn try_load() -> Result<Self> {
        let mut candidates: Vec<String> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("libfdk-aac-2.dll").to_string_lossy().into_owned());
                candidates.push(dir.join("fdk-aac.dll").to_string_lossy().into_owned());
            }
        }
        candidates.extend([
            "libfdk-aac-2.dll".into(),
            "fdk-aac.dll".into(),
            r"C:\msys64\mingw64\bin\libfdk-aac-2.dll".into(),
            r"C:\tools\msys64\mingw64\bin\libfdk-aac-2.dll".into(),
            r"C:\vcpkg\installed\x64-windows\bin\fdk-aac.dll".into(),
            "/opt/homebrew/lib/libfdk-aac.2.dylib".into(),
            "/usr/local/lib/libfdk-aac.2.dylib".into(),
            "libfdk-aac.2.dylib".into(),
            "libfdk-aac.so.2".into(),
            "libfdk-aac.so".into(),
        ]);

        let mut loaded = None;
        for name in &candidates {
            if let Ok(lib) = unsafe { libloading::Library::new(name) } {
                info!("已加载 AAC-ELD 解码库: {name}");
                loaded = Some(lib);
                break;
            }
        }
        let lib = loaded.ok_or_else(|| {
            anyhow!(
                "未找到 libfdk-aac 动态库（Windows 请放置 libfdk-aac-2.dll 到程序同目录）"
            )
        })?;

        unsafe {
            let open_fn: FdkOpenFn = *lib.get(b"aacDecoder_Open\0")?;
            let cfg_fn: FdkConfigRawFn = *lib.get(b"aacDecoder_ConfigRaw\0")?;
            let fill_fn: FdkFillFn = *lib.get(b"aacDecoder_Fill\0")?;
            let decode_fn: FdkDecodeFn = *lib.get(b"aacDecoder_DecodeFrame\0")?;
            let info_fn: FdkStreamInfoFn = *lib.get(b"aacDecoder_GetStreamInfo\0")?;
            let close_fn: FdkCloseFn = *lib.get(b"aacDecoder_Close\0")?;

            let handle = open_fn(0, 1);
            if handle.is_null() {
                return Err(anyhow!("aacDecoder_Open 返回空指针"));
            }

            let asc_ptr = AUDIO_SPECIFIC_CONFIG.as_ptr();
            let asc_len = AUDIO_SPECIFIC_CONFIG.len() as u32;
            let err = cfg_fn(handle, &asc_ptr, &asc_len);
            if err != 0 {
                close_fn(handle);
                return Err(anyhow!("aacDecoder_ConfigRaw 失败: 0x{err:04x}"));
            }

            Ok(Self {
                _lib: lib,
                handle,
                fill_fn,
                decode_fn,
                info_fn,
                close_fn,
                out_i16: vec![0i16; 8192],
            })
        }
    }
}

impl AacEldBackend for LibFdkBackend {
    fn backend_label(&self) -> &'static str {
        "libfdk-aac AAC-ELD-SBR 48kHz Stereo"
    }

    fn decode(&mut self, payload: &[u8]) -> Option<Vec<f32>> {
        if payload.is_empty() {
            return None;
        }
        unsafe {
            let ptr = payload.as_ptr();
            let size = payload.len() as u32;
            let mut valid = size;
            if (self.fill_fn)(self.handle, &ptr, &size, &mut valid) != 0 {
                return None;
            }
            if (self.decode_fn)(
                self.handle,
                self.out_i16.as_mut_ptr(),
                self.out_i16.len() as i32,
                0,
            ) != 0
            {
                return None;
            }
            let info = (self.info_fn)(self.handle);
            if info.is_null() {
                return None;
            }
            let sample_rate = *info.add(0);
            let frame_size = *info.add(1);
            let channels = *info.add(2);
            if frame_size <= 0 || channels <= 0 {
                return None;
            }
            let total = (frame_size * channels) as usize;
            if total > self.out_i16.len() {
                return None;
            }

            let factor = if sample_rate > 0 && (sample_rate as u32) < AUDIO_SAMPLE_RATE {
                (AUDIO_SAMPLE_RATE / (sample_rate as u32)).max(1) as usize
            } else {
                1
            };

            let mut out = Vec::with_capacity((frame_size as usize) * AUDIO_CHANNELS * factor);
            for f in 0..(frame_size as usize) {
                let l = self.out_i16[f * (channels as usize)] as f32 / 32768.0;
                let r = if channels >= 2 {
                    self.out_i16[f * (channels as usize) + 1] as f32 / 32768.0
                } else {
                    l
                };
                for _ in 0..factor {
                    out.push(l);
                    out.push(r);
                }
            }
            Some(out)
        }
    }
}

impl Drop for LibFdkBackend {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                (self.close_fn)(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

fn select_audio_backend() -> Result<Box<dyn AacEldBackend>> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(at) = macos_audiotoolbox::AudioToolboxBackend::try_new() {
            return Ok(Box::new(at));
        }
    }
    Ok(Box::new(LibFdkBackend::try_load()?))
}

/// 实时音频输出播放器（AAC-ELD 解码 -> 环形缓冲区 -> cpal WASAPI / CoreAudio）
pub struct AudioPlayer {
    backend: Option<Box<dyn AacEldBackend>>,
    producer: Arc<Mutex<ringbuf::HeapProd<f32>>>,
    _stream: Option<cpal::Stream>,
    pub muted: bool,
    pub available: bool,
    pub status_hint: String,
}

impl AudioPlayer {
    pub fn new() -> Self {
        let rb = HeapRb::<f32>::new(AUDIO_SAMPLE_RATE as usize * AUDIO_CHANNELS / 2);
        let (prod, mut cons) = rb.split();
        let producer = Arc::new(Mutex::new(prod));

        let backend = match select_audio_backend() {
            Ok(b) => b,
            Err(e) => {
                warn!("音频解码器未就绪（将静音运行）: {e}");
                return Self {
                    backend: None,
                    producer,
                    _stream: None,
                    muted: false,
                    available: false,
                    status_hint: e.to_string(),
                };
            }
        };
        let label = backend.backend_label().to_string();

        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            return Self {
                backend: Some(backend),
                producer,
                _stream: None,
                muted: false,
                available: false,
                status_hint: "未检测到系统音频输出设备".to_string(),
            };
        };

        let config = cpal::StreamConfig {
            channels: AUDIO_CHANNELS as u16,
            sample_rate: cpal::SampleRate(AUDIO_SAMPLE_RATE),
            buffer_size: cpal::BufferSize::Default,
        };

        let stream = device.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                for sample in data.iter_mut() {
                    *sample = cons.try_pop().unwrap_or(0.0);
                }
            },
            |err| warn!("音频输出流错误: {err}"),
            None,
        );

        match stream {
            Ok(s) => {
                if let Err(e) = s.play() {
                    warn!("启动音频输出失败: {e}");
                    return Self {
                        backend: Some(backend),
                        producer,
                        _stream: None,
                        muted: false,
                        available: false,
                        status_hint: format!("音频启动失败: {e}"),
                    };
                }
                Self {
                    backend: Some(backend),
                    producer,
                    _stream: Some(s),
                    muted: false,
                    available: true,
                    status_hint: label,
                }
            }
            Err(e) => {
                warn!("创建 cpal 音频流失败: {e}");
                Self {
                    backend: Some(backend),
                    producer,
                    _stream: None,
                    muted: false,
                    available: false,
                    status_hint: format!("创建音频输出失败: {e}"),
                }
            }
        }
    }

    pub fn push_aac_eld_au(&mut self, payload: &[u8]) {
        if self.muted || !self.available {
            return;
        }
        if payload.len() <= 4 && payload.iter().all(|&b| b == 0) {
            return;
        }
        let Some(ref mut backend) = self.backend else {
            return;
        };
        if let Some(samples) = backend.decode(payload) {
            if let Ok(mut prod) = self.producer.lock() {
                for s in samples {
                    let _ = prod.try_push(s);
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::macos_audiotoolbox::AudioToolboxBackend;

    #[test]
    fn test_macos_audiotoolbox_initializes() {
        let backend = AudioToolboxBackend::try_new();
        assert!(backend.is_ok(), "AudioToolbox should initialize on macOS: {:?}", backend.err());
    }
}
