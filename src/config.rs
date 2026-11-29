use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// 视频传输模式与编解码策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VideoMode {
    /// 高性能 H.264 4:2:0 单分片：内置 OpenH264 零依赖硬/软解，Windows 兼容性最好
    #[default]
    HighPerfH264,
    /// 高性能 HEVC RExt 4:4:4（4 分片或单分片）：文字极清晰，需要本机 ffmpeg（支持 D3D11VA/软解）
    HighPerfHevc444,
    /// 标准 RFB 模式（Zlib / Raw 帧缓冲）：兼容 Intel Mac 或 UDP 端口受限场景
    StandardRfb,
}

impl VideoMode {
    pub fn label(self) -> &'static str {
        match self {
            VideoMode::HighPerfH264 => "高性能 H.264 (内置解码 · 推荐)",
            VideoMode::HighPerfHevc444 => "高性能 HEVC 4:4:4 (需 FFmpeg · 极清文字)",
            VideoMode::StandardRfb => "标准 RFB 模式 (兼容 Intel Mac / 仅 TCP)",
        }
    }
}

/// 虚拟显示器 HiDPI 缩放策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HiDpiMode {
    #[default]
    Auto,
    Retina2x,
    Flat1x,
}

impl HiDpiMode {
    pub fn label(self) -> &'static str {
        match self {
            HiDpiMode::Auto => "自动匹配本机 DPI",
            HiDpiMode::Retina2x => "Retina 2× (高清)",
            HiDpiMode::Flat1x => "1× 标准 (省带宽)",
        }
    }

    pub fn resolve_scale(self, logical_w: u32, logical_h: u32, host_dpi: f32) -> f32 {
        match self {
            HiDpiMode::Retina2x => {
                if logical_w * 2 <= 3840 && logical_h * 2 <= 2160 {
                    2.0
                } else {
                    1.0
                }
            }
            HiDpiMode::Flat1x => 1.0,
            HiDpiMode::Auto => {
                if host_dpi >= 1.5 && logical_w * 2 <= 3840 && logical_h * 2 <= 2160 {
                    2.0
                } else {
                    1.0
                }
            }
        }
    }
}

/// Windows -> macOS 修饰键映射模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ModifierMapMode {
    /// Windows Ctrl -> Mac ⌘Command，Win -> Mac ⌃Control，Alt -> Mac ⌥Option（最符合 Windows 肌肉记忆）
    #[default]
    CtrlAsCommand,
    /// Windows Win -> Mac ⌘Command，Ctrl -> Mac ⌃Control，Alt -> Mac ⌥Option（物理键位对应）
    WinAsCommand,
}

impl ModifierMapMode {
    pub fn label(self) -> &'static str {
        match self {
            ModifierMapMode::CtrlAsCommand => "Ctrl → ⌘Cmd (适合 Windows 习惯)",
            ModifierMapMode::WinAsCommand => "Win → ⌘Cmd (原位映射)",
        }
    }
}

/// 单台已保存的 Mac 连接配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MacProfile {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// 仅本地自用保存（默认空，可选择是否记住密码）
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub remember_password: bool,
    /// true = 创建专用虚拟屏（Mac 物理屏熄灭，按窗口比例自适应）；false = 镜像 Mac 物理屏
    #[serde(default = "default_true")]
    pub virtual_display: bool,
    #[serde(default)]
    pub video_mode: VideoMode,
    #[serde(default)]
    pub hidpi: HiDpiMode,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default = "default_true")]
    pub clipboard_sync: bool,
    #[serde(default)]
    pub modifier_map: ModifierMapMode,
    #[serde(default)]
    pub natural_scroll: bool,
    /// HEVC 模式下默认 4 分片（也可设为 1），H.264 强制 1 分片
    #[serde(default = "default_hevc_tiles")]
    pub hevc_tiles: u32,
}

fn default_true() -> bool {
    true
}

fn default_hevc_tiles() -> u32 {
    1
}

impl Default for MacProfile {
    fn default() -> Self {
        Self {
            name: "My Mac".to_string(),
            host: "192.168.1.10".to_string(),
            port: 5900,
            username: String::new(),
            password: String::new(),
            remember_password: false,
            virtual_display: true,
            video_mode: VideoMode::HighPerfH264,
            hidpi: HiDpiMode::Auto,
            audio_enabled: true,
            clipboard_sync: true,
            modifier_map: ModifierMapMode::CtrlAsCommand,
            natural_scroll: false,
            hevc_tiles: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    pub profiles: Vec<MacProfile>,
    pub last_selected: usize,
}

impl AppConfig {
    pub fn config_path() -> Option<PathBuf> {
        ProjectDirs::from("local", "mirra-pc", "mirra-pc")
            .map(|d| d.config_dir().join("config.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let Some(path) = Self::config_path() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut to_save = self.clone();
        for p in &mut to_save.profiles {
            if !p.remember_password {
                p.password.clear();
            }
        }
        let json = serde_json::to_string_pretty(&to_save)?;
        fs::write(path, json)?;
        Ok(())
    }
}
