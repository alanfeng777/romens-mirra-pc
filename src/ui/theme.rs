//! Mirra 品牌主题：流光配色、暗色界面样式与内嵌 Logo

use eframe::egui::{self, Color32, CornerRadius, Stroke};

/// 应用图标（256×256 PNG，源文件见 `assets/icon/mirra-pc.svg`）
pub const LOGO_PNG: &[u8] = include_bytes!("../../assets/icon/mirra-pc-256.png");

// Mirra 流光主色板（与图标渐变一致）
pub const FLOW_BLUE: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
pub const FLOW_VIOLET: Color32 = Color32::from_rgb(0x7C, 0x5C, 0xFA);
pub const FLOW_PINK: Color32 = Color32::from_rgb(0xEC, 0x4F, 0x8E);
pub const FLOW_ORANGE: Color32 = Color32::from_rgb(0xFF, 0xA9, 0x4D);

pub const ACCENT: Color32 = FLOW_VIOLET;
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(0xA8, 0x94, 0xFF);
pub const SUCCESS: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);
pub const WARNING: Color32 = Color32::from_rgb(0xFB, 0xBF, 0x24);
pub const DANGER: Color32 = Color32::from_rgb(0xE5, 0x48, 0x4D);

// 暗色界面层级
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(0x0F, 0x10, 0x15);
pub const BG_PANEL: Color32 = Color32::from_rgb(0x15, 0x16, 0x1D);
pub const BG_CARD: Color32 = Color32::from_rgb(0x1C, 0x1E, 0x27);
pub const BG_INPUT: Color32 = Color32::from_rgb(0x11, 0x12, 0x18);
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x2D, 0x3A);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x3D, 0x41, 0x52);
pub const TEXT_WEAK: Color32 = Color32::from_rgb(0x8B, 0x90, 0xA0);

/// 资料卡头像使用的流光色序列
pub const AVATAR_COLORS: [Color32; 4] = [FLOW_BLUE, FLOW_VIOLET, FLOW_PINK, FLOW_ORANGE];

pub fn configure_visuals(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.style_mut(|style| {
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG_PANEL;
        v.window_fill = BG_CARD;
        v.window_stroke = Stroke::new(1.0_f32, BORDER);
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = BG_INPUT;
        v.faint_bg_color = BG_CARD;
        v.hyperlink_color = ACCENT_SOFT;
        v.selection.bg_fill = ACCENT.gamma_multiply(0.6);
        v.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);

        let radius = CornerRadius::same(6);
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
        v.widgets.noninteractive.corner_radius = radius;
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x25, 0x28, 0x34);
        v.widgets.inactive.bg_fill = Color32::from_rgb(0x25, 0x28, 0x34);
        // 未选中的复选框 / 单选框需要可见描边，避免与卡片底色融为一体
        v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
        v.widgets.inactive.corner_radius = radius;
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x30, 0x33, 0x42);
        v.widgets.hovered.bg_fill = Color32::from_rgb(0x30, 0x33, 0x42);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_SOFT.gamma_multiply(0.6));
        v.widgets.hovered.corner_radius = radius;
        v.widgets.active.weak_bg_fill = ACCENT.gamma_multiply(0.7);
        v.widgets.active.bg_fill = ACCENT.gamma_multiply(0.7);
        v.widgets.active.corner_radius = radius;
        v.widgets.open.corner_radius = radius;
        style.visuals = v;

        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(12.0, 5.0);
        style.spacing.interact_size.y = 26.0;
    });
}

/// 加载内嵌 Logo 为 GPU 纹理（带 mipmap，缩小显示时边缘更平滑）
pub fn load_logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let icon = eframe::icon_data::from_png_bytes(LOGO_PNG).ok()?;
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [icon.width as usize, icon.height as usize],
        &icon.rgba,
    );
    let options = egui::TextureOptions {
        mipmap_mode: Some(egui::TextureFilter::Linear),
        ..egui::TextureOptions::LINEAR
    };
    Some(ctx.load_texture("mirra_logo", image, options))
}

/// 主操作按钮（流光紫填充 + 白字）
pub fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .size(15.0)
            .strong()
            .color(Color32::WHITE),
    )
    .fill(ACCENT)
    .stroke(Stroke::NONE)
    .corner_radius(8.0)
}

/// 危险操作按钮（红色填充 + 白字）
pub fn danger_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text.to_owned()).color(Color32::WHITE))
        .fill(DANGER)
        .stroke(Stroke::NONE)
        .corner_radius(6.0)
}

/// 设置分组卡片
pub fn section<R>(
    ui: &mut egui::Ui,
    title: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(title)
                    .size(12.5)
                    .strong()
                    .color(ACCENT_SOFT),
            );
            ui.add_space(8.0);
            add_contents(ui)
        })
        .inner
}
