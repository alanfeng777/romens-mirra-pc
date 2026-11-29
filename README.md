# Mirra PC (`mirra-pc`)

面向 **Windows 与 macOS** 的原生 macOS「屏幕共享」高性能远程桌面客户端（Rust + `winit` + `wgpu` + `egui`）。

- **被控 Mac 端零安装**：直连 macOS 自带「系统设置 › 通用 › 共享 › 屏幕共享」，无需安装任何第三方服务端、无需账号、不经过第三方中转。
- **专用虚拟显示器（`0x1d`）**：按当前窗口比例动态创建 macOS 虚拟屏，无黑边，拖拽窗口大小自动重适配分辨率，可选「镜像 Mac 物理屏」。
- **高性能视频流（SRTP/UDP）**：
  - **高性能 H.264（默认推荐）**：内置 `OpenH264` 零依赖解码，Windows / macOS 开箱即用。
  - **高性能 HEVC 4:4:4**：极清文字渲染（需本机 `ffmpeg` / 同目录放置 `ffmpeg.exe`）。
  - **标准 RFB 模式（Zlib / CopyRect / Raw）**：兼容 Intel Mac 或 UDP 5900/5901 受限网络，并在高性能协商超时时自动回退。
- **双平台原生体验**：
  - **Windows**：DirectX 12 / Vulkan 硬件渲染（`wgpu`）、WASAPI 音频输出、自动加载微软雅黑、`Ctrl → ⌘Cmd` / `Win → ⌘Cmd` 一键切换。
  - **macOS**：Metal 硬件渲染（`wgpu`）、**原生 `AudioToolbox` 零依赖 AAC-ELD-SBR 音频解码**、CoreAudio 输出、自动加载苹方字体、原生保留 `⌘Command` / `⌃Control` / `⌥Option` 语义。
- **完整 Apple 协议支持**：
  - 认证：`Type 33` Apple SRP-6a（RFC 5054 4096-bit SHA-512 PBKDF2）→ `Type 33` RSA1+AES → `Type 30` Apple DH。
  - 加密控制通道：`enc1103 (0x44f)` AES-128-ECB 解包 + 双向持久 AES-128-CBC + SHA-1 序列完整性校验。
  - 光标同步（`0x450` STORE/SELECT）、双向富文本 UTF-8 剪贴板（`0x15` / `0x0b` / `0x1f`）、RTCP 反馈与关键帧 FIR 自愈。

---

## 快速构建与运行

### Windows（原生构建）

前置条件：安装 [Rustup](https://rustup.rs/)（MSVC 工具链）与 Visual Studio C++ Build Tools。

```powershell
cargo build --release
.\target\release\mirra-pc.exe
```

### macOS（Apple Silicon / Intel）

```bash
cargo test
cargo build --release
./target/release/mirra-pc
```

### GitHub Actions 双平台自动打包

推送到 GitHub 后，[.github/workflows/build-release.yml](.github/workflows/build-release.yml) 会自动同时构建并导出：
- `mirra-pc-windows-x86_64`（`mirra-pc.exe`）
- `mirra-pc-macos-arm64`（Apple Silicon）
- `mirra-pc-macos-x86_64`（Intel Mac）

---

## 可选增强组件

| 能力 | macOS | Windows |
|---|---|---|
| 高性能 H.264 视频 | **开箱即用**（内置 OpenH264） | **开箱即用**（内置 OpenH264） |
| Mac 同步音频 (AAC-ELD-SBR) | **开箱即用**（系统原生 AudioToolbox） | 将 `libfdk-aac-2.dll` 放到 `mirra-pc.exe` 同目录（未放置时自动静音，不影响画面控制） |
| 高性能 HEVC 4:4:4 | `brew install ffmpeg` | 将 `ffmpeg.exe` 放到 `mirra-pc.exe` 同目录或加入 `PATH` |

---

## 使用前检查

1. 在被控 Mac 上打开 **系统设置 › 通用 › 共享 › 屏幕共享**。
2. 确保主控机（Windows / macOS）与被控 Mac 在同一局域网或 Tailscale / ZeroTier 虚拟内网。
3. 高性能模式使用 **TCP 5900（控制）+ UDP 5900（音频/RTCP）+ UDP 5901（视频/RTCP）**，防火墙弹窗请选择允许。
4. 高性能模式要求被控端为 **Apple Silicon（M 系列）Mac**；被控端为 Intel Mac 时自动回退或直接选「标准 RFB 模式」。

---

## 目录结构

```text
src/
├── main.rs                 # 入口与 eframe/wgpu 跨平台窗口启动
├── config.rs               # 已保存的 Mac 配置、编解码/HiDPI/键位偏好持久化
├── session.rs              # 会话运行时（TCP 控制 + UDP 视频/音频 + RTCP 自愈 + 剪贴板）
├── protocol/
│   ├── rfb.rs              # RFB 003.889、0x1d 虚拟屏、0x450 光标、0x451 布局、标准帧缓冲
│   ├── auth.rs             # Apple Type 33 SRP-6a / RSA1+AES / Type 30 DH 认证
│   ├── enc1103.rs          # 0x44f AES-128-CBC + SHA-1 加密控制记录层
│   ├── offers.rs           # AVConference Protobuf + Binary Plist 媒体 Offer 与 0x1c 协商
│   ├── srtp.rs             # RFC 3711 AES-256-CTR + HMAC-SHA1-80 SRTP/SRTCP
│   ├── rtcp.rs             # SR/RR、Legacy FIR (192)、AVPF FIR/PLI/NACK、LTRP ACK
│   ├── clipboard.rs        # Apple 0x15 / 0x0b / 0x1f 双向富剪贴板
│   └── negotiation.rs      # 完整握手状态机与标准模式自动回退
├── media/
│   ├── rtp_video.rs        # Apple HEVC DONL / H.264 avcC RTP 重组器
│   ├── video_decoder.rs    # 内置 OpenH264 + FFmpeg 低延迟管线解码器
│   └── audio.rs            # macOS 原生 AudioToolbox + Windows/Linux libfdk-aac + cpal 播放
├── input/
│   └── keymap.rs           # egui -> X11 Keysym 与 Windows/macOS 修饰键映射
└── ui/
    └── app.rs              # 主界面、连接管理、GPU 远端视口、浮动 HUD 与快捷键菜单
```
