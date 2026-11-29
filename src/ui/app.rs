use eframe::egui;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tracing::info;

use crate::config::{AppConfig, HiDpiMode, MacProfile, ModifierMapMode, VideoMode};
use crate::input::keymap::{
    XK_ALT_L, XK_CONTROL_L, XK_LEFT, XK_RIGHT, XK_SHIFT_L, XK_SUPER_L, XK_TAB, XK_UP, char_to_x11,
    egui_key_to_x11, map_modifiers,
};
use crate::protocol::negotiation::ConnectParams;
use crate::protocol::rfb::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SCROLL_DOWN, BTN_SCROLL_UP};
use crate::session::SessionHandle;
use crate::ui::theme;

/// 主窗口默认标题
pub const APP_TITLE: &str = "Mirra PC";
/// 会话顶部工具栏高度
const HUD_HEIGHT: f32 = 36.0;
/// 虚拟屏窗口尺寸变化后的防抖时长
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(600);
/// 无新画面时刷新统计信息 / 检测断线的兜底间隔
const IDLE_REPAINT: Duration = Duration::from_millis(500);

enum ConnectJobState {
    Idle,
    Connecting(Arc<Mutex<Option<Result<Arc<SessionHandle>, String>>>>),
}

pub struct MirraApp {
    config: AppConfig,
    selected_idx: usize,
    connect_job: ConnectJobState,
    error_banner: Option<String>,
    pending_delete: Option<usize>,
    logo_tex: Option<egui::TextureHandle>,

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
    last_pointer: (u16, u16),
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
        theme::configure_visuals(&cc.egui_ctx);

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
            pending_delete: None,
            logo_tex: theme::load_logo_texture(&cc.egui_ctx),
            session: None,
            active_profile: None,
            frame_tex: None,
            last_frame_seq: 0,
            cursor_tex: None,
            last_cursor_seq: 0,
            cursor_hotspot: (0.0, 0.0),
            last_buttons: 0,
            last_pointer: (0, 0),
            last_modifiers: (false, false, false, false),
            hud_visible: true,
            last_viewport_size: (0, 0),
            resize_pending_since: None,
            last_sent_resize: (0, 0),
        }
    }

    fn is_connecting(&self) -> bool {
        matches!(self.connect_job, ConnectJobState::Connecting(_))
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
        let logical_h = ((rect.height() - HUD_HEIGHT).round() as u32).clamp(600, 2160);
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
                // 后台线程产出新画面 / 光标 / 断线时按需唤醒 UI 重绘
                let ctx_notify = ctx_bg.clone();
                let res = SessionHandle::connect(params, clipboard_sync, move || {
                    ctx_notify.request_repaint()
                })
                .map_err(|e| format!("{e:#}"));
                if let Ok(mut g) = slot_bg.lock() {
                    *g = Some(res);
                }
                ctx_bg.request_repaint();
            })
            .ok();

        self.connect_job = ConnectJobState::Connecting(result_slot);
    }

    fn poll_connect_job(&mut self, ctx: &egui::Context) {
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
                    self.hud_visible = true;
                    let name = self
                        .active_profile
                        .as_ref()
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "Mac".into());
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                        "{name} — {APP_TITLE}"
                    )));
                }
                Err(msg) => {
                    self.error_banner = Some(msg);
                }
            }
        }
    }

    fn disconnect(&mut self, ctx: &egui::Context) {
        if let Some(s) = self.session.take() {
            s.disconnect();
        }
        self.frame_tex = None;
        self.cursor_tex = None;
        self.last_frame_seq = 0;
        self.last_cursor_seq = 0;
        self.last_buttons = 0;
        self.last_modifiers = (false, false, false, false);
        self.resize_pending_since = None;
        self.last_viewport_size = (0, 0);

        if ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(APP_TITLE.into()));
        ctx.request_repaint();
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

    // ───────────────────────────── 首页 ─────────────────────────────

    fn render_home(&mut self, ctx: &egui::Context) {
        let is_connecting = self.is_connecting();

        egui::SidePanel::left("mac_list_panel")
            .resizable(false)
            .exact_width(248.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(14, 16)),
            )
            .show(ctx, |ui| {
                self.render_brand_header(ui);
                ui.add_space(18.0);

                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("已保存的 Mac")
                            .size(12.5)
                            .strong()
                            .color(theme::TEXT_WEAK),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!is_connecting, egui::Button::new("+ 新增").small())
                            .clicked()
                        {
                            let idx = self.config.profiles.len() + 1;
                            let p = MacProfile {
                                name: format!("Mac #{idx}"),
                                ..MacProfile::default()
                            };
                            self.config.profiles.push(p);
                            self.selected_idx = self.config.profiles.len() - 1;
                            let _ = self.config.save();
                        }
                    });
                });
                ui.add_space(6.0);

                egui::ScrollArea::vertical()
                    .auto_shrink([false, true])
                    .max_height(ui.available_height() - 28.0)
                    .show(ui, |ui| {
                        let can_delete = self.config.profiles.len() > 1;
                        for i in 0..self.config.profiles.len() {
                            let selected = i == self.selected_idx;
                            let p = &self.config.profiles[i];
                            match profile_card(ui, i, &p.name, &p.host, selected, can_delete) {
                                CardAction::Select if !is_connecting => self.selected_idx = i,
                                CardAction::Delete if !is_connecting => {
                                    self.pending_delete = Some(i)
                                }
                                _ => {}
                            }
                            ui.add_space(4.0);
                        }
                    });

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(
                        egui::RichText::new(concat!(
                            "v",
                            env!("CARGO_PKG_VERSION"),
                            " · RFB 003.889 / HP SRTP"
                        ))
                        .size(11.0)
                        .color(theme::TEXT_WEAK.gamma_multiply(0.7)),
                    );
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // 表单居中，最大宽度 680，避免大窗口下控件过度拉伸
                    let max_w = 680.0_f32.min(ui.available_width() - 32.0);
                    let side = ((ui.available_width() - max_w) / 2.0).max(16.0);
                    ui.horizontal(|ui| {
                        ui.add_space(side);
                        ui.vertical(|ui| {
                            ui.set_max_width(max_w);
                            self.render_connect_form(ctx, ui, is_connecting);
                        });
                    });
                });
        });

        self.render_delete_confirm(ctx);

        // 回车直接连接
        if !is_connecting
            && self.pending_delete.is_none()
            && ctx.input(|i| i.key_pressed(egui::Key::Enter))
        {
            self.start_connect(ctx);
        }
    }

    fn render_brand_header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(ref logo) = self.logo_tex {
                ui.add(egui::Image::new(logo).fit_to_exact_size(egui::vec2(44.0, 44.0)));
            }
            ui.vertical(|ui| {
                ui.add_space(3.0);
                ui.label(egui::RichText::new("Mirra PC").size(20.0).strong());
                ui.label(
                    egui::RichText::new("macOS 原生屏幕共享客户端")
                        .size(11.5)
                        .color(theme::TEXT_WEAK),
                );
            });
        });
    }

    fn render_connect_form(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, is_connecting: bool) {
        ui.add_space(20.0);
        ui.label(egui::RichText::new("连接配置").size(22.0).strong());
        ui.label(
            egui::RichText::new("被控 Mac 无需安装任何软件，直连系统自带「屏幕共享」")
                .color(theme::TEXT_WEAK),
        );
        ui.add_space(14.0);

        let mut dismiss_error = false;
        if let Some(ref err) = self.error_banner {
            egui::Frame::new()
                .fill(theme::DANGER.gamma_multiply(0.18))
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    theme::DANGER.gamma_multiply(0.6),
                ))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.colored_label(egui::Color32::from_rgb(255, 170, 170), "⚠");
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(err)
                                    .color(egui::Color32::from_rgb(255, 190, 190)),
                            )
                            .wrap(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            if ui.small_button("✕").on_hover_text("关闭").clicked() {
                                dismiss_error = true;
                            }
                        });
                    });
                });
            ui.add_space(12.0);
        }
        if dismiss_error {
            self.error_banner = None;
        }

        let mut connect_clicked = false;
        let mut save_clicked = false;
        {
            let p = self.current_profile_mut();

            theme::section(ui, "连接", |ui| {
                form_grid(ui, "grid_conn", |ui| {
                    ui.label("备注名称");
                    ui.add(egui::TextEdit::singleline(&mut p.name).desired_width(f32::INFINITY));
                    ui.end_row();

                    ui.label("Mac 地址 / IP");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut p.host)
                                .hint_text("例如 192.168.1.10 或 mac.local")
                                .desired_width(ui.available_width() - 110.0),
                        );
                        ui.label("端口");
                        ui.add(egui::DragValue::new(&mut p.port).range(1..=65535));
                    });
                    ui.end_row();

                    ui.label("macOS 用户名");
                    ui.add(
                        egui::TextEdit::singleline(&mut p.username)
                            .hint_text("终端 whoami 显示的短用户名")
                            .desired_width(f32::INFINITY),
                    );
                    ui.end_row();

                    ui.label("macOS 密码");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut p.password)
                                .password(true)
                                .desired_width(ui.available_width() - 100.0),
                        );
                        ui.checkbox(&mut p.remember_password, "记住密码");
                    });
                    ui.end_row();
                });
            });
            ui.add_space(10.0);

            theme::section(ui, "显示与画质", |ui| {
                form_grid(ui, "grid_display", |ui| {
                    ui.label("显示方式");
                    ui.horizontal_wrapped(|ui| {
                        ui.radio_value(
                            &mut p.virtual_display,
                            true,
                            "专用虚拟屏 (铺满窗口 · 熄灭 Mac 屏)",
                        );
                        ui.radio_value(&mut p.virtual_display, false, "镜像 Mac 物理屏");
                    });
                    ui.end_row();

                    ui.label("传输模式");
                    enum_combo(
                        ui,
                        "video_mode_combo",
                        &mut p.video_mode,
                        &[
                            VideoMode::HighPerfH264,
                            VideoMode::HighPerfHevc444,
                            VideoMode::StandardRfb,
                        ],
                        |m| m.label(),
                    );
                    ui.end_row();

                    ui.label("HiDPI 缩放");
                    enum_combo(
                        ui,
                        "hidpi_combo",
                        &mut p.hidpi,
                        &[HiDpiMode::Auto, HiDpiMode::Retina2x, HiDpiMode::Flat1x],
                        |m| m.label(),
                    );
                    ui.end_row();
                });
            });
            ui.add_space(10.0);

            theme::section(ui, "输入与附加功能", |ui| {
                form_grid(ui, "grid_input", |ui| {
                    ui.label("快捷键映射");
                    enum_combo(
                        ui,
                        "mod_combo",
                        &mut p.modifier_map,
                        &[
                            ModifierMapMode::CtrlAsCommand,
                            ModifierMapMode::WinAsCommand,
                        ],
                        |m| m.label(),
                    );
                    ui.end_row();

                    ui.label("附加功能");
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut p.audio_enabled, "同步 Mac 音频");
                        ui.checkbox(&mut p.clipboard_sync, "双向剪贴板");
                        ui.checkbox(&mut p.natural_scroll, "自然滚动");
                    });
                    ui.end_row();
                });
            });

            ui.add_space(18.0);
            ui.horizontal(|ui| {
                let label = if is_connecting {
                    "正在连接 Mac..."
                } else {
                    "立即连接 Mac"
                };
                let btn = theme::primary_button(label).min_size(egui::vec2(168.0, 40.0));
                if ui
                    .add_enabled(!is_connecting, btn)
                    .on_hover_text("快捷键：Enter")
                    .clicked()
                {
                    connect_clicked = true;
                }
                if is_connecting {
                    ui.spinner();
                }
                if ui
                    .add_enabled(
                        !is_connecting,
                        egui::Button::new("保存配置").min_size(egui::vec2(96.0, 40.0)),
                    )
                    .clicked()
                {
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

        ui.add_space(22.0);
        egui::CollapsingHeader::new("首次使用指引（Mac 端零安装）")
            .default_open(false)
            .show(ui, |ui| {
                for line in [
                    "1. 在被控 Mac 上打开「系统设置 › 通用 › 共享」，开启「屏幕共享」。",
                    "2. 确保本机与目标 Mac 在同一局域网（或 Tailscale / ZeroTier 虚拟内网），UDP 5900/5901 未被防火墙拦截。",
                    "3. 高性能模式需 Apple Silicon (M 系列) Mac；Intel Mac 或 UDP 受限时会自动回退标准 RFB 模式。",
                    "4. 音频解码 (AAC-ELD)：macOS 开箱即用（原生 AudioToolbox）；Windows 将 libfdk-aac-2.dll 放在程序同目录即可。HEVC 4:4:4 模式需本机安装 ffmpeg。",
                ] {
                    ui.add(egui::Label::new(egui::RichText::new(line).color(theme::TEXT_WEAK)).wrap());
                }
            });
        ui.add_space(20.0);
    }

    fn render_delete_confirm(&mut self, ctx: &egui::Context) {
        let Some(idx) = self.pending_delete else {
            return;
        };
        let Some(name) = self.config.profiles.get(idx).map(|p| p.name.clone()) else {
            self.pending_delete = None;
            return;
        };

        let mut confirm = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("confirm_delete_profile")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.label(egui::RichText::new("删除这台 Mac？").size(16.0).strong());
            ui.add_space(6.0);
            ui.label(format!(
                "将删除「{name}」的连接配置（含已记住的密码），此操作无法撤销。"
            ));
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme::danger_button("删除")).clicked() {
                    confirm = true;
                }
                if ui.button("取消").clicked() {
                    cancel = true;
                }
            });
        });

        if confirm {
            self.config.profiles.remove(idx);
            if self.selected_idx > idx || self.selected_idx >= self.config.profiles.len() {
                self.selected_idx = self.selected_idx.saturating_sub(1);
            }
            self.config.last_selected = self.selected_idx;
            let _ = self.config.save();
            self.pending_delete = None;
        } else if cancel || modal.should_close() {
            self.pending_delete = None;
        }
    }

    // ───────────────────────────── 会话 ─────────────────────────────

    fn render_session(&mut self, ctx: &egui::Context) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let stats = session.stats();

        if !stats.connected {
            if let Some(err) = stats.error {
                self.error_banner = Some(err);
            }
            self.disconnect(ctx);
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
            should_disconnect = self.render_hud(ctx, &session, &stats);
        }

        if should_disconnect {
            self.disconnect(ctx);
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
                        .fixed_pos(egui::pos2(avail.right() - 92.0, avail.top() + 8.0))
                        .show(ctx, |ui| {
                            let btn =
                                egui::Button::new(egui::RichText::new("▾ 展开菜单").size(12.0))
                                    .fill(egui::Color32::from_black_alpha(160))
                                    .corner_radius(12.0);
                            if ui.add(btn).clicked() {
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
                    self.debounce_virtual_resize(ctx, &session, avail);
                }

                if let Some(ref tex) = self.frame_tex {
                    let tex_size = tex.size_vec2();
                    let scale = (avail.width() / tex_size.x).min(avail.height() / tex_size.y);
                    let draw_size = tex_size * scale;
                    let draw_rect = egui::Rect::from_center_size(avail.center(), draw_size);

                    let response = ui.allocate_rect(draw_rect, egui::Sense::click_and_drag());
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
                    self.render_waiting_first_frame(ui, &stats);
                }
            });

        // 新画面由会话线程主动唤醒重绘；这里只保留低频兜底以刷新 fps 等统计信息
        ctx.request_repaint_after(IDLE_REPAINT);
    }

    /// 绘制顶部 HUD，返回是否点击了「断开」
    fn render_hud(
        &mut self,
        ctx: &egui::Context,
        session: &SessionHandle,
        stats: &crate::session::SessionStats,
    ) -> bool {
        let mut should_disconnect = false;
        egui::TopBottomPanel::top("session_hud")
            .exact_height(HUD_HEIGHT)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG_SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(10, 0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let title = self
                        .active_profile
                        .as_ref()
                        .map(|p| p.name.as_str())
                        .unwrap_or("Mac");
                    let (dot, hint) = if stats.fps >= 1.0 {
                        (theme::SUCCESS, "画面传输中")
                    } else {
                        (theme::WARNING, "等待画面更新")
                    };
                    ui.colored_label(dot, "●").on_hover_text(hint);
                    ui.strong(title);
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.0} fps · {}×{} · {}",
                            stats.fps,
                            stats.backing_width,
                            stats.backing_height,
                            stats.decoder_name
                        ))
                        .size(12.5)
                        .color(theme::TEXT_WEAK),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(theme::danger_button("断开")).clicked() {
                            should_disconnect = true;
                        }

                        let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                        if ui
                            .button(if fullscreen { "退出全屏" } else { "全屏" })
                            .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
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
                            if ui
                                .button(mod_label)
                                .on_hover_text("切换 Windows 键位映射")
                                .clicked()
                            {
                                prof.modifier_map = match prof.modifier_map {
                                    ModifierMapMode::CtrlAsCommand => ModifierMapMode::WinAsCommand,
                                    ModifierMapMode::WinAsCommand => ModifierMapMode::CtrlAsCommand,
                                };
                            }
                        }

                        ui.menu_button("⌘ 快捷键", |ui| {
                            let shortcuts: [(&str, &[u32], u32); 6] = [
                                ("⌘ Space (聚焦搜索)", &[XK_SUPER_L], 0x0020),
                                ("⌘ Tab (切换应用)", &[XK_SUPER_L], XK_TAB),
                                ("⌃ ↑ (调度中心 Mission Control)", &[XK_CONTROL_L], XK_UP),
                                ("⌃ ← (上一个桌面)", &[XK_CONTROL_L], XK_LEFT),
                                ("⌃ → (下一个桌面)", &[XK_CONTROL_L], XK_RIGHT),
                                ("⌃ ⌘ Q (锁定 Mac)", &[XK_CONTROL_L, XK_SUPER_L], b'q' as u32),
                            ];
                            for (label, mods, key) in shortcuts {
                                if ui.button(label).clicked() {
                                    Self::send_shortcut(session, mods, key);
                                    ui.close_menu();
                                }
                            }
                            ui.separator();
                            if ui.button("强制刷新关键帧 (FIR)").clicked() {
                                session.request_keyframe();
                                ui.close_menu();
                            }
                            if ui.button("适应当前窗口分辨率").clicked() {
                                let r = ctx.screen_rect();
                                let lw = (r.width().round() as u32).clamp(640, 3840);
                                let lh =
                                    ((r.height() - HUD_HEIGHT).round() as u32).clamp(400, 2160);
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
        should_disconnect
    }

    fn render_waiting_first_frame(&self, ui: &mut egui::Ui, stats: &crate::session::SessionStats) {
        ui.centered_and_justified(|ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() / 2.0 - 90.0).max(0.0));
                if let Some(ref logo) = self.logo_tex {
                    ui.add(egui::Image::new(logo).fit_to_exact_size(egui::vec2(72.0, 72.0)));
                    ui.add_space(10.0);
                }
                if let Some(ref err) = stats.error {
                    ui.colored_label(egui::Color32::from_rgb(255, 170, 170), err);
                    ui.add_space(4.0);
                    ui.colored_label(theme::TEXT_WEAK, "可点击顶部「断开」返回并切换传输模式");
                } else {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.colored_label(
                        egui::Color32::LIGHT_GRAY,
                        format!(
                            "已连接，等待 Mac 首帧画面... (已收视频包: {})",
                            stats.video_packets
                        ),
                    );
                }
            });
        });
    }

    fn debounce_virtual_resize(
        &mut self,
        ctx: &egui::Context,
        session: &SessionHandle,
        avail: egui::Rect,
    ) {
        let cur_sz = (
            (avail.width().round() as u32).clamp(640, 3840),
            (avail.height().round() as u32).clamp(400, 2160),
        );
        if cur_sz != self.last_viewport_size {
            self.last_viewport_size = cur_sz;
            self.resize_pending_since = Some(Instant::now());
            ctx.request_repaint_after(RESIZE_DEBOUNCE);
        } else if let Some(since) = self.resize_pending_since {
            let elapsed = since.elapsed();
            if elapsed < RESIZE_DEBOUNCE {
                // 按需重绘模式下需主动安排一次到期检查
                ctx.request_repaint_after(RESIZE_DEBOUNCE - elapsed);
            } else {
                if cur_sz != self.last_sent_resize {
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
                }
                self.resize_pending_since = None;
            }
        }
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
        self.last_pointer = (rx, ry);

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
            let up = if natural {
                scroll_y < 0.0
            } else {
                scroll_y > 0.0
            };
            let bit = if up { BTN_SCROLL_UP } else { BTN_SCROLL_DOWN };
            session.send_pointer(buttons | bit, rx, ry);
            session.send_pointer(buttons, rx, ry);
        }
    }

    /// 窗口失焦时释放所有已按下的修饰键与鼠标键，避免 Alt+Tab / ⌘Tab 切走后 Mac 端「粘键」
    fn release_held_inputs(&mut self, session: &SessionHandle) {
        let (shift, ctrl, alt, cmd) = self.last_modifiers;
        for (held, keysym) in [
            (shift, XK_SHIFT_L),
            (ctrl, XK_CONTROL_L),
            (alt, XK_ALT_L),
            (cmd, XK_SUPER_L),
        ] {
            if held {
                session.send_key(false, keysym);
            }
        }
        self.last_modifiers = (false, false, false, false);

        if self.last_buttons != 0 {
            session.send_pointer(0, self.last_pointer.0, self.last_pointer.1);
            self.last_buttons = 0;
        }
    }

    fn handle_keyboard_input(&mut self, ctx: &egui::Context, session: &SessionHandle) {
        let (focused, cur_mods, events) = ctx.input(|i| (i.focused, i.modifiers, i.events.clone()));
        let lost_focus = events
            .iter()
            .any(|e| matches!(e, egui::Event::WindowFocused(false)));
        if !focused || lost_focus {
            self.release_held_inputs(session);
            return;
        }

        let mod_mode = self
            .active_profile
            .as_ref()
            .map(|p| p.modifier_map)
            .unwrap_or(ModifierMapMode::CtrlAsCommand);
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
        self.poll_connect_job(ctx);
        if self.session.is_some() {
            self.render_session(ctx);
        } else {
            self.render_home(ctx);
        }
    }
}

// ───────────────────────────── 组件 ─────────────────────────────

enum CardAction {
    None,
    Select,
    Delete,
}

/// 侧栏中的单台 Mac 资料卡（头像 + 名称 + 地址，悬停显示删除）
fn profile_card(
    ui: &mut egui::Ui,
    idx: usize,
    name: &str,
    host: &str,
    selected: bool,
    can_delete: bool,
) -> CardAction {
    let height = 50.0;
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    let hovered = resp.hovered();

    let painter = ui.painter_at(rect);
    let bg = if selected {
        theme::ACCENT.gamma_multiply(0.22)
    } else if hovered {
        egui::Color32::from_white_alpha(10)
    } else {
        egui::Color32::TRANSPARENT
    };
    painter.rect_filled(rect, 8.0, bg);
    if selected {
        let bar = egui::Rect::from_min_size(
            rect.left_top() + egui::vec2(0.0, 12.0),
            egui::vec2(3.0, height - 24.0),
        );
        painter.rect_filled(bar, 2.0, theme::ACCENT_SOFT);
    }

    // 首字母头像
    let avatar_c = rect.left_center() + egui::vec2(26.0, 0.0);
    let color = theme::AVATAR_COLORS[idx % theme::AVATAR_COLORS.len()];
    painter.circle_filled(avatar_c, 15.0, color.gamma_multiply(0.85));
    let initial = name
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "M".into());
    painter.text(
        avatar_c,
        egui::Align2::CENTER_CENTER,
        initial,
        egui::FontId::proportional(14.0),
        egui::Color32::WHITE,
    );

    let text_x = rect.left() + 50.0;
    let text_w = rect.right() - text_x - if can_delete { 30.0 } else { 8.0 };
    let text_clip = egui::Rect::from_min_max(
        egui::pos2(text_x, rect.top()),
        egui::pos2(text_x + text_w.max(0.0), rect.bottom()),
    );
    let text_painter = ui.painter_at(text_clip);
    let name_color = if selected {
        egui::Color32::WHITE
    } else {
        ui.visuals().text_color()
    };
    text_painter.text(
        egui::pos2(text_x, rect.center().y - 9.0),
        egui::Align2::LEFT_CENTER,
        if name.trim().is_empty() {
            "未命名 Mac"
        } else {
            name
        },
        egui::FontId::proportional(14.0),
        name_color,
    );
    text_painter.text(
        egui::pos2(text_x, rect.center().y + 10.0),
        egui::Align2::LEFT_CENTER,
        if host.trim().is_empty() {
            "未填写地址"
        } else {
            host
        },
        egui::FontId::proportional(11.5),
        theme::TEXT_WEAK,
    );

    let mut action = if resp.clicked() {
        CardAction::Select
    } else {
        CardAction::None
    };

    if can_delete && (hovered || selected) {
        let del_rect = egui::Rect::from_center_size(
            egui::pos2(rect.right() - 16.0, rect.center().y),
            egui::vec2(22.0, 22.0),
        );
        let del = ui
            .interact(
                del_rect,
                ui.id().with(("profile_del", idx)),
                egui::Sense::click(),
            )
            .on_hover_text("删除此配置");
        let del_color = if del.hovered() {
            theme::DANGER
        } else {
            theme::TEXT_WEAK
        };
        if del.hovered() {
            painter.circle_filled(del_rect.center(), 11.0, theme::DANGER.gamma_multiply(0.18));
        }
        painter.text(
            del_rect.center(),
            egui::Align2::CENTER_CENTER,
            "×",
            egui::FontId::proportional(16.0),
            del_color,
        );
        if del.clicked() {
            action = CardAction::Delete;
        }
    }

    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    action
}

/// 双列表单网格（左侧标签固定宽度）
fn form_grid(ui: &mut egui::Ui, id: &str, add_rows: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([16.0, 10.0])
        .min_col_width(96.0)
        .show(ui, add_rows);
}

/// 枚举下拉框
fn enum_combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut T,
    options: &[T],
    label: impl Fn(T) -> &'static str,
) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(label(*value))
        .width(ui.available_width().min(340.0))
        .show_ui(ui, |ui| {
            for &opt in options {
                ui.selectable_value(value, opt, label(opt));
            }
        });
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
