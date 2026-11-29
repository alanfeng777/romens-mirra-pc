use eframe::egui;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tracing::info;

use crate::config::{AppConfig, HiDpiMode, MacProfile, ModifierMapMode, VideoMode};
use crate::input::keymap::{
    char_to_x11, egui_key_to_x11, map_modifiers, XK_ALT_L, XK_CONTROL_L, XK_LEFT, XK_RIGHT,
    XK_SHIFT_L, XK_SUPER_L, XK_TAB, XK_UP,
};
use crate::protocol::negotiation::ConnectParams;
use crate::protocol::rfb::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SCROLL_DOWN, BTN_SCROLL_UP};
use crate::session::SessionHandle;

enum ConnectJobState {
    Idle,
    Connecting(Arc<Mutex<Option<Result<Arc<SessionHandle>, String>>>>),
}

pub struct MirraApp {
    config: AppConfig,
    selected_idx: usize,
    connect_job: ConnectJobState,
    error_banner: Option<String>,

    session: Option<Arc<SessionHandle>>,
    active_profile: Option<MacProfile>,

    // GPU 帧纹理 & 光标纹理缓存
    frame_tex: Option<egui::TextureHandle>,
    last_frame_seq: u64,
    cursor_tex: Option<egui::TextureHandle>,
    last_cursor_seq: u64,
    cursor_hotspot: (f32, f32),

    // 输入状态跟踪
    last_buttons: u8,
    last_modifiers: (bool, bool, bool, bool), // (shift, ctrl, alt, cmd)
    hud_visible: bool,

    // 虚拟屏动态窗口尺寸防抖
    last_viewport_size: (u32, u32),
    resize_pending_since: Option<Instant>,
    last_sent_resize: (u32, u32),
}

impl MirraApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_cjk_fonts(&cc.egui_ctx);
        configure_visuals(&cc.egui_ctx);

        let mut config = AppConfig::load();
        if config.profiles.is_empty() {
            config.profiles.push(MacProfile::default());
        }
        let selected_idx = config
            .last_selected
            .min(config.profiles.len().saturating_sub(1));

        Self {
            config,
            selected_idx,
            connect_job: ConnectJobState::Idle,
            error_banner: None,
            session: None,
            active_profile: None,
            frame_tex: None,
            last_frame_seq: 0,
            cursor_tex: None,
            last_cursor_seq: 0,
            cursor_hotspot: (0.0, 0.0),
            last_buttons: 0,
            last_modifiers: (false, false, false, false),
            hud_visible: true,
            last_viewport_size: (0, 0),
            resize_pending_since: None,
            last_sent_resize: (0, 0),
        }
    }

    fn current_profile_mut(&mut self) -> &mut MacProfile {
        if self.config.profiles.is_empty() {
            self.config.profiles.push(MacProfile::default());
            self.selected_idx = 0;
        }
        if self.selected_idx >= self.config.profiles.len() {
            self.selected_idx = 0;
        }
        &mut self.config.profiles[self.selected_idx]
    }

    fn start_connect(&mut self, ctx: &egui::Context) {
        let profile = self.current_profile_mut().clone();
        if profile.host.trim().is_empty() {
            self.error_banner = Some("请填写 Mac 的 IP 地址或主机名".into());
            return;
        }
        if profile.username.trim().is_empty() {
            self.error_banner = Some("请填写 macOS 用户名（短用户名，如 allen）".into());
            return;
        }

        self.config.last_selected = self.selected_idx;
        let _ = self.config.save();
        self.error_banner = None;

        let rect = ctx.screen_rect();
        let logical_w = (rect.width().round() as u32).clamp(960, 3840);
        let logical_h = ((rect.height() - 36.0).round() as u32).clamp(600, 2160);
        let host_dpi = ctx.pixels_per_point();
        let hidpi_scale = profile.hidpi.resolve_scale(logical_w, logical_h, host_dpi);

        let params = ConnectParams {
            host: profile.host.trim().to_string(),
            port: profile.port,
            username: profile.username.trim().to_string(),
            password: profile.password.clone(),
            virtual_display: profile.virtual_display,
            logical_width: logical_w,
            logical_height: logical_h,
            hidpi_scale,
            video_mode: profile.video_mode,
            audio_enabled: profile.audio_enabled,
            hevc_tiles: profile.hevc_tiles,
            warmup: true,
        };
        let clipboard_sync = profile.clipboard_sync;

        self.active_profile = Some(profile);
        self.last_sent_resize = (logical_w, logical_h);

        let result_slot: Arc<Mutex<Option<Result<Arc<SessionHandle>, String>>>> =
            Arc::new(Mutex::new(None));
        let slot_bg = Arc::clone(&result_slot);
        let ctx_bg = ctx.clone();

        thread::Builder::new()
            .name("mirra-connect".into())
            .spawn(move || {
                let res = SessionHandle::connect(params, clipboard_sync)
                    .map_err(|e| format!("{e:#}"));
                if let Ok(mut g) = slot_bg.lock() {
                    *g = Some(res);
                }
                ctx_bg.request_repaint();
            })
            .ok();

        self.connect_job = ConnectJobState::Connecting(result_slot);
    }

    fn poll_connect_job(&mut self) {
        let done = match &self.connect_job {
            ConnectJobState::Idle => None,
            ConnectJobState::Connecting(slot) => slot.lock().ok().and_then(|mut g| g.take()),
        };

        if let Some(res) = done {
            self.connect_job = ConnectJobState::Idle;
            match res {
                Ok(handle) => {
                    info!("会话已建立");
                    self.session = Some(handle);
                    self.frame_tex = None;
                    self.last_frame_seq = 0;
                    self.cursor_tex = None;
                    self.last_cursor_seq = 0;
                    self.error_banner = None;
                }
                Err(msg) => {
                    self.error_banner = Some(msg);
                }
            }
        }
    }

    fn disconnect(&mut self) {
        if let Some(s) = self.session.take() {
            s.disconnect();
        }
        self.frame_tex = None;
        self.cursor_tex = None;
        self.last_frame_seq = 0;
        self.last_cursor_seq = 0;
        self.last_buttons = 0;
        self.last_modifiers = (false, false, false, false);
    }

    fn send_shortcut(session: &SessionHandle, mods: &[u32], key: u32) {
        for &m in mods {
            session.send_key(true, m);
        }
        session.send_key(true, key);
        session.send_key(false, key);
        for &m in mods.iter().rev() {
            session.send_key(false, m);
        }
    }

    fn render_home(&mut self, ctx: &egui::Context) {
        let is_connecting = matches!(self.connect_job, ConnectJobState::Connecting(_));

        egui::SidePanel::left("mac_list_panel")
            .resizable(false)
            .exact_width(230.0)
            .show(ctx, |ui| {
                ui.add_space(12.0);
                ui.heading("Mirra PC");
                ui.label(
                    egui::RichText::new("Windows / macOS 原生屏幕共享客户端")
                        .size(12.0)
                        .color(egui::Color32::GRAY),
                );
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.strong("已保存的 Mac");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("+ 新增").clicked() && !is_connecting {
                            let idx = self.config.profiles.len() + 1;
                            let mut p = MacProfile::default();
                            p.name = format!("Mac #{idx}");
                            self.config.profiles.push(p);
                            self.selected_idx = self.config.profiles.len() - 1;
                            let _ = self.config.save();
                        }
                    });
                });
                ui.add_space(6.0);

                let mut delete_idx = None;
                for (i, p) in self.config.profiles.iter().enumerate() {
                    let selected = i == self.selected_idx;
                    ui.horizontal(|ui| {
                        let label = format!("{}\n{}", p.name, p.host);
                        if ui
                            .selectable_label(selected, label)
                            .clicked()
                            && !is_connecting
                        {
                            self.selected_idx = i;
                        }
                        if self.config.profiles.len() > 1 {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("×").clicked() && !is_connecting {
                                        delete_idx = Some(i);
                                    }
                                },
                            );
                        }
                    });
                    ui.add_space(4.0);
                }
                if let Some(di) = delete_idx {
                    self.config.profiles.remove(di);
                    if self.selected_idx >= self.config.profiles.len() {
                        self.selected_idx = self.config.profiles.len().saturating_sub(1);
                    }
                    let _ = self.config.save();
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("v0.1.0 · RFB 003.889 / HP SRTP")
                            .size(11.0)
                            .color(egui::Color32::DARK_GRAY),
                    );
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(12.0);
                let mut connect_clicked = false;
                let mut save_clicked = false;

                if let Some(ref err) = self.error_banner {
                    egui::Frame::new()
                        .fill(egui::Color32::from_rgb(70, 24, 24))
                        .corner_radius(6.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.colored_label(egui::Color32::from_rgb(255, 160, 160), err);
                        });
                    ui.add_space(10.0);
                }

                {
                    let p = self.current_profile_mut();

                    ui.heading("连接配置");
                    ui.add_space(8.0);

                    egui::Grid::new("connect_form")
                        .num_columns(2)
                        .spacing([14.0, 10.0])
                        .min_col_width(110.0)
                        .show(ui, |ui| {
                            ui.label("备注名称");
                            ui.add(egui::TextEdit::singleline(&mut p.name).desired_width(280.0));
                            ui.end_row();

                            ui.label("Mac 地址 / IP");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut p.host)
                                        .hint_text("例如 192.168.1.10 或 mac.local")
                                        .desired_width(220.0),
                                );
                                ui.label("端口");
                                ui.add(egui::DragValue::new(&mut p.port).range(1..=65535));
                            });
                            ui.end_row();

                            ui.label("macOS 用户名");
                            ui.add(
                                egui::TextEdit::singleline(&mut p.username)
                                    .hint_text("终端 whoami 显示的短用户名")
                                    .desired_width(280.0),
                            );
                            ui.end_row();

                            ui.label("macOS 密码");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut p.password)
                                        .password(true)
                                        .desired_width(200.0),
                                );
                                ui.checkbox(&mut p.remember_password, "记住密码");
                            });
                            ui.end_row();

                            ui.label("显示方式");
                            ui.horizontal(|ui| {
                                ui.radio_value(
                                    &mut p.virtual_display,
                                    true,
                                    "专用虚拟屏 (铺满窗口 · 熄灭 Mac 屏)",
                                );
                                ui.radio_value(
                                    &mut p.virtual_display,
                                    false,
                                    "镜像 Mac 物理屏",
                                );
                            });
                            ui.end_row();

                            ui.label("传输模式");
                            egui::ComboBox::from_id_salt("video_mode_combo")
                                .selected_text(p.video_mode.label())
                                .width(320.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut p.video_mode,
                                        VideoMode::HighPerfH264,
                                        VideoMode::HighPerfH264.label(),
                                    );
                                    ui.selectable_value(
                                        &mut p.video_mode,
                                        VideoMode::HighPerfHevc444,
                                        VideoMode::HighPerfHevc444.label(),
                                    );
                                    ui.selectable_value(
                                        &mut p.video_mode,
                                        VideoMode::StandardRfb,
                                        VideoMode::StandardRfb.label(),
                                    );
                                });
                            ui.end_row();

                            ui.label("HiDPI 缩放");
                            egui::ComboBox::from_id_salt("hidpi_combo")
                                .selected_text(p.hidpi.label())
                                .width(220.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut p.hidpi,
                                        HiDpiMode::Auto,
                                        HiDpiMode::Auto.label(),
                                    );
                                    ui.selectable_value(
                                        &mut p.hidpi,
                                        HiDpiMode::Retina2x,
                                        HiDpiMode::Retina2x.label(),
                                    );
                                    ui.selectable_value(
                                        &mut p.hidpi,
                                        HiDpiMode::Flat1x,
                                        HiDpiMode::Flat1x.label(),
                                    );
                                });
                            ui.end_row();

                            ui.label("快捷键映射");
                            egui::ComboBox::from_id_salt("mod_combo")
                                .selected_text(p.modifier_map.label())
                                .width(260.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut p.modifier_map,
                                        ModifierMapMode::CtrlAsCommand,
                                        ModifierMapMode::CtrlAsCommand.label(),
                                    );
                                    ui.selectable_value(
                                        &mut p.modifier_map,
                                        ModifierMapMode::WinAsCommand,
                                        ModifierMapMode::WinAsCommand.label(),
                                    );
                                });
                            ui.end_row();

                            ui.label("附加功能");
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut p.audio_enabled, "同步 Mac 音频");
                                ui.checkbox(&mut p.clipboard_sync, "双向剪贴板");
                                ui.checkbox(&mut p.natural_scroll, "自然滚动");
                            });
                            ui.end_row();
                        });

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let btn = egui::Button::new(
                            egui::RichText::new(if is_connecting {
                                "正在连接 Mac..."
                            } else {
                                "立即连接 Mac"
                            })
                            .size(15.0)
                            .strong(),
                        )
                        .min_size(egui::vec2(160.0, 38.0));

                        if ui.add_enabled(!is_connecting, btn).clicked() {
                            connect_clicked = true;
                        }
                        if is_connecting {
                            ui.spinner();
                        }
                        if ui.button("保存配置").clicked() && !is_connecting {
                            save_clicked = true;
                        }
                    });
                }

                if save_clicked {
                    let _ = self.config.save();
                }
                if connect_clicked {
                    self.start_connect(ctx);
                }

                ui.add_space(20.0);
                ui.separator();
                ui.add_space(10.0);

                ui.collapsing("首次使用指引（Mac 端零安装）", |ui| {
                    ui.label("1. 在被控 Mac 上打开「系统设置 › 通用 › 共享」，开启「屏幕共享」。");
                    ui.label("2. 确保本机与目标 Mac 在同一局域网（或 Tailscale / ZeroTier 虚拟内网），UDP 5900/5901 未被防火墙拦截。");
                    ui.label("3. 高性能模式需 Apple Silicon (M 系列) Mac；Intel Mac 或 UDP 受限时会自动回退标准 RFB 模式。");
                    ui.label("4. 音频解码 (AAC-ELD)：macOS 开箱即用（原生 AudioToolbox）；Windows 将 libfdk-aac-2.dll 放在程序同目录即可。HEVC 4:4:4 模式需本机安装 ffmpeg。");
                });
            });
        });
    }

    fn render_session(&mut self, ctx: &egui::Context) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let stats = session.stats();

        if !stats.connected {
            if let Some(err) = stats.error {
                self.error_banner = Some(err);
            }
            self.disconnect();
            return;
        }

        // 1. 拉取最新视频帧并上传到 wgpu 纹理
        if let Some((seq, frame)) = session.latest_frame() {
            if seq != self.last_frame_seq && frame.width > 0 && frame.height > 0 {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                );
                match &mut self.frame_tex {
                    Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
                    None => {
                        self.frame_tex = Some(ctx.load_texture(
                            "mac_remote_frame",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
                self.last_frame_seq = seq;
            }
        }

        // 2. 拉取最新远程光标形状（0x450）
        if let Some((seq, cur)) = session.latest_cursor() {
            if seq != self.last_cursor_seq && cur.width > 0 && cur.height > 0 {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [cur.width as usize, cur.height as usize],
                    &cur.rgba,
                );
                self.cursor_hotspot = (cur.hotspot_x as f32, cur.hotspot_y as f32);
                match &mut self.cursor_tex {
                    Some(tex) => tex.set(image, egui::TextureOptions::NEAREST),
                    None => {
                        self.cursor_tex = Some(ctx.load_texture(
                            "mac_remote_cursor",
                            image,
                            egui::TextureOptions::NEAREST,
                        ));
                    }
                }
                self.last_cursor_seq = seq;
            }
        }

        // 3. 顶部工具栏 HUD
        let mut should_disconnect = false;
        if self.hud_visible {
            egui::TopBottomPanel::top("session_hud")
                .exact_height(34.0)
                .show(ctx, |ui| {
                    ui.horizontal_centered(|ui| {
                        let title = self
                            .active_profile
                            .as_ref()
                            .map(|p| p.name.as_str())
                            .unwrap_or("Mac");
                        ui.colored_label(egui::Color32::from_rgb(80, 220, 120), "●");
                        ui.strong(title);
                        ui.separator();
                        ui.label(format!(
                            "{:.0} fps · {}×{} · {}",
                            stats.fps, stats.backing_width, stats.backing_height, stats.decoder_name
                        ));

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("断开").clicked() {
                                should_disconnect = true;
                            }
                            if ui.button("隐藏栏").clicked() {
                                self.hud_visible = false;
                            }

                            let muted = session.is_muted();
                            if ui
                                .button(if muted { "🔇 静音" } else { "🔊 声音" })
                                .on_hover_text(&stats.audio_status)
                                .clicked()
                            {
                                session.set_muted(!muted);
                            }

                            if let Some(ref mut prof) = self.active_profile {
                                let mod_label = match prof.modifier_map {
                                    ModifierMapMode::CtrlAsCommand => "Ctrl→⌘",
                                    ModifierMapMode::WinAsCommand => "Win→⌘",
                                };
                                if ui.button(mod_label).on_hover_text("切换 Windows 键位映射").clicked() {
                                    prof.modifier_map = match prof.modifier_map {
                                        ModifierMapMode::CtrlAsCommand => ModifierMapMode::WinAsCommand,
                                        ModifierMapMode::WinAsCommand => ModifierMapMode::CtrlAsCommand,
                                    };
                                }
                            }

                            ui.menu_button("⌘ 快捷键", |ui| {
                                if ui.button("⌘ Space (聚焦搜索)").clicked() {
                                    Self::send_shortcut(&session, &[XK_SUPER_L], 0x0020);
                                    ui.close_menu();
                                }
                                if ui.button("⌘ Tab (切换应用)").clicked() {
                                    Self::send_shortcut(&session, &[XK_SUPER_L], XK_TAB);
                                    ui.close_menu();
                                }
                                if ui.button("⌃ ↑ (调度中心 Mission Control)").clicked() {
                                    Self::send_shortcut(&session, &[XK_CONTROL_L], XK_UP);
                                    ui.close_menu();
                                }
                                if ui.button("⌃ ← (上一个桌面)").clicked() {
                                    Self::send_shortcut(&session, &[XK_CONTROL_L], XK_LEFT);
                                    ui.close_menu();
                                }
                                if ui.button("⌃ → (下一个桌面)").clicked() {
                                    Self::send_shortcut(&session, &[XK_CONTROL_L], XK_RIGHT);
                                    ui.close_menu();
                                }
                                if ui.button("⌃ ⌘ Q (锁定 Mac)").clicked() {
                                    Self::send_shortcut(&session, &[XK_CONTROL_L, XK_SUPER_L], b'q' as u32);
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("强制刷新关键帧 (FIR)").clicked() {
                                    session.request_keyframe();
                                    ui.close_menu();
                                }
                                if ui.button("适应当前窗口分辨率").clicked() {
                                    let r = ctx.screen_rect();
                                    let lw = (r.width().round() as u32).clamp(640, 3840);
                                    let lh = ((r.height() - 34.0).round() as u32).clamp(400, 2160);
                                    let scale = self
                                        .active_profile
                                        .as_ref()
                                        .map(|p| p.hidpi.resolve_scale(lw, lh, ctx.pixels_per_point()))
                                        .unwrap_or(1.0);
                                    session.request_dynamic_resize(lw, lh, scale);
                                    self.last_sent_resize = (lw, lh);
                                    ui.close_menu();
                                }
                            });
                        });
                    });
                });
        }

        if should_disconnect {
            self.disconnect();
            return;
        }

        // 4. 远端桌面主视口（GPU 渲染 + 键鼠捕获 + 动态尺寸防抖）
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                let avail = ui.available_rect_before_wrap();

                // 隐藏工具栏时，右上角提供一个极小浮钮恢复
                if !self.hud_visible {
                    egui::Area::new(egui::Id::new("hud_restore_btn"))
                        .fixed_pos(egui::pos2(avail.right() - 88.0, avail.top() + 8.0))
                        .show(ctx, |ui| {
                            if ui.small_button("展开菜单").clicked() {
                                self.hud_visible = true;
                            }
                        });
                }

                // 虚拟屏模式下的窗口动态尺寸防抖（变化停止 600ms 后自动发 0x1d）
                let virtual_enabled = self
                    .active_profile
                    .as_ref()
                    .map(|p| p.virtual_display)
                    .unwrap_or(false);
                if virtual_enabled {
                    let cur_sz = (
                        (avail.width().round() as u32).clamp(640, 3840),
                        (avail.height().round() as u32).clamp(400, 2160),
                    );
                    if cur_sz != self.last_viewport_size {
                        self.last_viewport_size = cur_sz;
                        self.resize_pending_since = Some(Instant::now());
                    } else if let Some(since) = self.resize_pending_since {
                        if since.elapsed() >= Duration::from_millis(600)
                            && cur_sz != self.last_sent_resize
                        {
                            let scale = self
                                .active_profile
                                .as_ref()
                                .map(|p| {
                                    p.hidpi
                                        .resolve_scale(cur_sz.0, cur_sz.1, ctx.pixels_per_point())
                                })
                                .unwrap_or(1.0);
                            session.request_dynamic_resize(cur_sz.0, cur_sz.1, scale);
                            self.last_sent_resize = cur_sz;
                            self.resize_pending_since = None;
                        }
                    }
                }

                if let Some(ref tex) = self.frame_tex {
                    let tex_size = tex.size_vec2();
                    let scale = (avail.width() / tex_size.x).min(avail.height() / tex_size.y);
                    let draw_size = tex_size * scale;
                    let draw_rect = egui::Rect::from_center_size(avail.center(), draw_size);

                    let response =
                        ui.allocate_rect(draw_rect, egui::Sense::click_and_drag());
                    ui.painter().image(
                        tex.id(),
                        draw_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );

                    // 输入坐标基准（Mac 屏幕共享协议使用逻辑或像素坐标系，与 ServerInit/Layout 对齐）
                    let target_w = stats.backing_width.max(1) as f32;
                    let target_h = stats.backing_height.max(1) as f32;

                    self.handle_pointer_input(
                        ctx,
                        ui,
                        &session,
                        draw_rect,
                        target_w,
                        target_h,
                        response.hovered(),
                    );
                    self.handle_keyboard_input(ctx, &session);
                } else {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.spinner();
                            ui.add_space(8.0);
                            ui.colored_label(
                                egui::Color32::LIGHT_GRAY,
                                format!(
                                    "已连接，等待 Mac 首帧画面... (已收视频包: {})",
                                    stats.video_packets
                                ),
                            );
                        });
                    });
                }
            });

        // 持续 60Hz 刷新以呈现低延迟视频帧
        ctx.request_repaint_after(Duration::from_millis(8));
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_pointer_input(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        session: &SessionHandle,
        draw_rect: egui::Rect,
        target_w: f32,
        target_h: f32,
        hovered: bool,
    ) {
        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
        let Some(pos) = pointer_pos else {
            return;
        };
        if !draw_rect.contains(pos) && !hovered {
            return;
        }

        // 若有远端 Mac 光标像素，绘制在鼠标位置并隐藏本地光标
        if let Some(ref ctex) = self.cursor_tex {
            ctx.set_cursor_icon(egui::CursorIcon::None);
            let csz = ctex.size_vec2();
            let cpos = egui::pos2(pos.x - self.cursor_hotspot.0, pos.y - self.cursor_hotspot.1);
            let crect = egui::Rect::from_min_size(cpos, csz);
            ui.painter().image(
                ctex.id(),
                crect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }

        let nx = ((pos.x - draw_rect.left()) / draw_rect.width()).clamp(0.0, 1.0);
        let ny = ((pos.y - draw_rect.top()) / draw_rect.height()).clamp(0.0, 1.0);
        let rx = (nx * target_w).round().clamp(0.0, u16::MAX as f32) as u16;
        let ry = (ny * target_h).round().clamp(0.0, u16::MAX as f32) as u16;

        let (buttons, scroll_y) = ctx.input(|i| {
            let mut mask = 0u8;
            if i.pointer.primary_down() {
                mask |= BTN_LEFT;
            }
            if i.pointer.secondary_down() {
                mask |= BTN_RIGHT;
            }
            if i.pointer.middle_down() {
                mask |= BTN_MIDDLE;
            }
            (mask, i.smooth_scroll_delta.y)
        });

        let moved = ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO);
        if buttons != self.last_buttons || moved {
            self.last_buttons = buttons;
            session.send_pointer(buttons, rx, ry);
        }

        if scroll_y.abs() > 1.0 {
            let natural = self
                .active_profile
                .as_ref()
                .map(|p| p.natural_scroll)
                .unwrap_or(false);
            let up = if natural { scroll_y < 0.0 } else { scroll_y > 0.0 };
            let bit = if up { BTN_SCROLL_UP } else { BTN_SCROLL_DOWN };
            session.send_pointer(buttons | bit, rx, ry);
            session.send_pointer(buttons, rx, ry);
        }
    }

    fn handle_keyboard_input(&mut self, ctx: &egui::Context, session: &SessionHandle) {
        let mod_mode = self
            .active_profile
            .as_ref()
            .map(|p| p.modifier_map)
            .unwrap_or(ModifierMapMode::CtrlAsCommand);

        let (cur_mods, events) = ctx.input(|i| (i.modifiers, i.events.clone()));
        let mapped = map_modifiers(cur_mods, mod_mode);

        // 同步修饰键按下/释放状态
        let sync_mod = |prev: bool, now: bool, ks: u32| {
            if prev != now {
                session.send_key(now, ks);
            }
        };
        sync_mod(self.last_modifiers.0, mapped.0, XK_SHIFT_L);
        sync_mod(self.last_modifiers.1, mapped.1, XK_CONTROL_L);
        sync_mod(self.last_modifiers.2, mapped.2, XK_ALT_L);
        sync_mod(self.last_modifiers.3, mapped.3, XK_SUPER_L);
        self.last_modifiers = mapped;

        let any_shortcut_mod = mapped.1 || mapped.2 || mapped.3;

        for ev in events {
            match ev {
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    // 非快捷键下的可打印字符交给 Event::Text（支持中文/本地输入法）
                    let is_special = matches!(
                        key,
                        egui::Key::Escape
                            | egui::Key::Tab
                            | egui::Key::Backspace
                            | egui::Key::Enter
                            | egui::Key::Delete
                            | egui::Key::Insert
                            | egui::Key::Home
                            | egui::Key::End
                            | egui::Key::PageUp
                            | egui::Key::PageDown
                            | egui::Key::ArrowLeft
                            | egui::Key::ArrowUp
                            | egui::Key::ArrowRight
                            | egui::Key::ArrowDown
                            | egui::Key::F1
                            | egui::Key::F2
                            | egui::Key::F3
                            | egui::Key::F4
                            | egui::Key::F5
                            | egui::Key::F6
                            | egui::Key::F7
                            | egui::Key::F8
                            | egui::Key::F9
                            | egui::Key::F10
                            | egui::Key::F11
                            | egui::Key::F12
                    );
                    if is_special || any_shortcut_mod {
                        if let Some(ks) = egui_key_to_x11(key, modifiers.shift) {
                            session.send_key(pressed, ks);
                        }
                    }
                }
                egui::Event::Text(text) => {
                    if !any_shortcut_mod {
                        for ch in text.chars() {
                            let ks = char_to_x11(ch);
                            session.send_key(true, ks);
                            session.send_key(false, ks);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl eframe::App for MirraApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_connect_job();
        if self.session.is_some() {
            self.render_session(ctx);
        } else {
            self.render_home(ctx);
        }
    }
}

fn configure_visuals(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_corner_radius = egui::CornerRadius::same(8);
    ctx.set_visuals(visuals);
}

/// 加载系统自带中文字体，避免 Windows / macOS 界面出现中文方块乱码
fn setup_cjk_fonts(ctx: &egui::Context) {
    let candidates: &[&str] = &[
        // Windows
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        // macOS
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        // Linux
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    ];

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "system_cjk".to_owned(),
                egui::FontData::from_owned(bytes).into(),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "system_cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("system_cjk".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}
