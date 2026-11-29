use egui::Key;

use crate::config::ModifierMapMode;

// 常用 X11 Keysyms（Apple screensharingd 协议层使用 X11 Keysym）
pub const XK_BACKSPACE: u32 = 0xFF08;
pub const XK_TAB: u32 = 0xFF09;
pub const XK_RETURN: u32 = 0xFF0D;
pub const XK_ESCAPE: u32 = 0xFF1B;
pub const XK_HOME: u32 = 0xFF50;
pub const XK_LEFT: u32 = 0xFF51;
pub const XK_UP: u32 = 0xFF52;
pub const XK_RIGHT: u32 = 0xFF53;
pub const XK_DOWN: u32 = 0xFF54;
pub const XK_PAGE_UP: u32 = 0xFF55;
pub const XK_PAGE_DOWN: u32 = 0xFF56;
pub const XK_END: u32 = 0xFF57;
pub const XK_INSERT: u32 = 0xFF63;
pub const XK_DELETE: u32 = 0xFFFF;

pub const XK_F1: u32 = 0xFFBE;
pub const XK_F2: u32 = 0xFFBF;
pub const XK_F3: u32 = 0xFFC0;
pub const XK_F4: u32 = 0xFFC1;
pub const XK_F5: u32 = 0xFFC2;
pub const XK_F6: u32 = 0xFFC3;
pub const XK_F7: u32 = 0xFFC4;
pub const XK_F8: u32 = 0xFFC5;
pub const XK_F9: u32 = 0xFFC6;
pub const XK_F10: u32 = 0xFFC7;
pub const XK_F11: u32 = 0xFFC8;
pub const XK_F12: u32 = 0xFFC9;

pub const XK_SHIFT_L: u32 = 0xFFE1;
pub const XK_CONTROL_L: u32 = 0xFFE3;
pub const XK_ALT_L: u32 = 0xFFE9;   // macOS Option (⌥)
pub const XK_SUPER_L: u32 = 0xFFEB; // macOS Command (⌘)

/// 将 egui::Key 转换为 X11 Keysym
pub fn egui_key_to_x11(key: Key, shift: bool) -> Option<u32> {
    let ks = match key {
        Key::Escape => XK_ESCAPE,
        Key::Tab => XK_TAB,
        Key::Backspace => XK_BACKSPACE,
        Key::Enter => XK_RETURN,
        Key::Space => 0x0020,
        Key::Delete => XK_DELETE,
        Key::Insert => XK_INSERT,
        Key::Home => XK_HOME,
        Key::End => XK_END,
        Key::PageUp => XK_PAGE_UP,
        Key::PageDown => XK_PAGE_DOWN,
        Key::ArrowLeft => XK_LEFT,
        Key::ArrowUp => XK_UP,
        Key::ArrowRight => XK_RIGHT,
        Key::ArrowDown => XK_DOWN,
        Key::F1 => XK_F1,
        Key::F2 => XK_F2,
        Key::F3 => XK_F3,
        Key::F4 => XK_F4,
        Key::F5 => XK_F5,
        Key::F6 => XK_F6,
        Key::F7 => XK_F7,
        Key::F8 => XK_F8,
        Key::F9 => XK_F9,
        Key::F10 => XK_F10,
        Key::F11 => XK_F11,
        Key::F12 => XK_F12,
        Key::A => (if shift { b'A' } else { b'a' }) as u32,
        Key::B => (if shift { b'B' } else { b'b' }) as u32,
        Key::C => (if shift { b'C' } else { b'c' }) as u32,
        Key::D => (if shift { b'D' } else { b'd' }) as u32,
        Key::E => (if shift { b'E' } else { b'e' }) as u32,
        Key::F => (if shift { b'F' } else { b'f' }) as u32,
        Key::G => (if shift { b'G' } else { b'g' }) as u32,
        Key::H => (if shift { b'H' } else { b'h' }) as u32,
        Key::I => (if shift { b'I' } else { b'i' }) as u32,
        Key::J => (if shift { b'J' } else { b'j' }) as u32,
        Key::K => (if shift { b'K' } else { b'k' }) as u32,
        Key::L => (if shift { b'L' } else { b'l' }) as u32,
        Key::M => (if shift { b'M' } else { b'm' }) as u32,
        Key::N => (if shift { b'N' } else { b'n' }) as u32,
        Key::O => (if shift { b'O' } else { b'o' }) as u32,
        Key::P => (if shift { b'P' } else { b'p' }) as u32,
        Key::Q => (if shift { b'Q' } else { b'q' }) as u32,
        Key::R => (if shift { b'R' } else { b'r' }) as u32,
        Key::S => (if shift { b'S' } else { b's' }) as u32,
        Key::T => (if shift { b'T' } else { b't' }) as u32,
        Key::U => (if shift { b'U' } else { b'u' }) as u32,
        Key::V => (if shift { b'V' } else { b'v' }) as u32,
        Key::W => (if shift { b'W' } else { b'w' }) as u32,
        Key::X => (if shift { b'X' } else { b'x' }) as u32,
        Key::Y => (if shift { b'Y' } else { b'y' }) as u32,
        Key::Z => (if shift { b'Z' } else { b'z' }) as u32,
        Key::Num0 => (if shift { b')' } else { b'0' }) as u32,
        Key::Num1 => (if shift { b'!' } else { b'1' }) as u32,
        Key::Num2 => (if shift { b'@' } else { b'2' }) as u32,
        Key::Num3 => (if shift { b'#' } else { b'3' }) as u32,
        Key::Num4 => (if shift { b'$' } else { b'4' }) as u32,
        Key::Num5 => (if shift { b'%' } else { b'5' }) as u32,
        Key::Num6 => (if shift { b'^' } else { b'6' }) as u32,
        Key::Num7 => (if shift { b'&' } else { b'7' }) as u32,
        Key::Num8 => (if shift { b'*' } else { b'8' }) as u32,
        Key::Num9 => (if shift { b'(' } else { b'9' }) as u32,
        Key::Minus => (if shift { b'_' } else { b'-' }) as u32,
        Key::Plus => (if shift { b'+' } else { b'=' }) as u32,
        Key::Equals => (if shift { b'+' } else { b'=' }) as u32,
        Key::OpenBracket => (if shift { b'{' } else { b'[' }) as u32,
        Key::CloseBracket => (if shift { b'}' } else { b']' }) as u32,
        Key::Backslash => (if shift { b'|' } else { b'\\' }) as u32,
        Key::Semicolon => (if shift { b':' } else { b';' }) as u32,
        Key::Quote => (if shift { b'"' } else { b'\'' }) as u32,
        Key::Comma => (if shift { b'<' } else { b',' }) as u32,
        Key::Period => (if shift { b'>' } else { b'.' }) as u32,
        Key::Slash => (if shift { b'?' } else { b'/' }) as u32,
        Key::Backtick => (if shift { b'~' } else { b'`' }) as u32,
        _ => return None,
    };
    Some(ks)
}

/// 将任意 Unicode 字符转换为 X11 Keysym（ASCII 直接透传，非 ASCII 走 0x0100_0000 | codepoint）
pub fn char_to_x11(ch: char) -> u32 {
    let cp = ch as u32;
    if (0x20..=0x7E).contains(&cp) {
        cp
    } else {
        0x0100_0000 | cp
    }
}

/// 根据 Windows -> macOS 修饰键映射模式，计算需要按下/释放的 macOS 修饰键组合
pub fn map_modifiers(mods: egui::Modifiers, mode: ModifierMapMode) -> (bool, bool, bool, bool) {
    let shift = mods.shift;
    let alt_opt = mods.alt;
    // 在 Windows 上，egui::Modifiers.ctrl 对应 Ctrl，mac_cmd 仅在 macOS 为 true；
    // 统一映射为 (shift, mac_ctrl, mac_opt, mac_cmd)
    let (mac_ctrl, mac_cmd) = match mode {
        ModifierMapMode::CtrlAsCommand => {
            // Windows Ctrl -> Mac Cmd；macOS 本地运行则直接保留 Command/Ctrl 语义
            if cfg!(target_os = "macos") {
                (mods.ctrl, mods.mac_cmd)
            } else {
                (false, mods.ctrl)
            }
        }
        ModifierMapMode::WinAsCommand => {
            if cfg!(target_os = "macos") {
                (mods.ctrl, mods.mac_cmd)
            } else {
                (mods.ctrl, mods.command && !mods.ctrl)
            }
        }
    };
    (shift, mac_ctrl, alt_opt, mac_cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_char_to_x11_unicode() {
        assert_eq!(char_to_x11('a'), 0x61);
        assert_eq!(char_to_x11('中'), 0x0100_4E2D);
    }

    #[test]
    fn test_egui_key_mapping() {
        assert_eq!(egui_key_to_x11(Key::Tab, false), Some(XK_TAB));
        assert_eq!(egui_key_to_x11(Key::A, false), Some(b'a' as u32));
        assert_eq!(egui_key_to_x11(Key::A, true), Some(b'A' as u32));
    }
}
