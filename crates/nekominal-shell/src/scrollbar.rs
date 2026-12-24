//! The scrollbars of the panes: which of the two styles of macOS the setting asks for, and how they are drawn. What they do
//! is `nekominal_pane::scroller`.

use nekominal_model::settings::Scrollbar;
use nekominal_pane::scroller::{LEGACY_WIDTH, Look};
use nekominal_render::{Theme, contrast::luminance};
use nekominal_ui::{Color, Rect, Ui};

use crate::logic::PxRect;

/// The scrollbar has a gutter of its own beside the text.
pub fn has_gutter(setting: Scrollbar, mouse: bool) -> bool {
    match setting {
        Scrollbar::Auto => mouse,
        Scrollbar::Scrolling => false,
        Scrollbar::Always => true,
    }
}

/// How wide the gutter is, in pixels.
pub fn gutter_px(scale: f32) -> u32 {
    (LEGACY_WIDTH * scale).round() as u32
}

/// Draws the knob of the pane at `pane` (pixels of the window). The colours are those of macOS, for a dark or a light
/// background, translucent so that they fit any colour scheme.
pub fn draw(ui: &mut Ui, pane: PxRect, scale: f32, look: &Look, theme: &Theme) {
    let [x, y, w, h] = look.knob;
    let knob = Rect::new((pane.x as f32 + x) / scale, (pane.y as f32 + y) / scale, w / scale, h / scale);
    // Where black and white stand out alike from the background.
    let dark = luminance(theme.background) < 0.18;
    let shade = |level: u8, alpha: u8| Color::rgba(level, level, level, (f32::from(alpha) * look.alpha).round() as u8);
    let alpha = match (look.legacy, look.lit) {
        (false, _) => 0x80,
        (true, false) => if dark { 0x4C } else { 0x3A },
        (true, true) => if dark { 0x7D } else { 0x80 },
    };
    ui.rrect(knob, knob.w / 2.0, shade(if dark { 255 } else { 0 }, alpha), None);
    if !look.legacy {
        // The faint rings around the knob, against text of its own colour under it.
        let rings: &[(f32, f32, u8, u8)] = if dark { &[(0.5, 0.5, 0, 0x35), (1.0, 0.5, 0, 0x0A)] } else { &[(1.0, 1.0, 255, 0x26)] };
        for &(out, width, level, alpha) in rings {
            let ring = Rect::new(knob.x - out, knob.y - out, knob.w + 2.0 * out, knob.h + 2.0 * out);
            ui.rrect(ring, ring.w / 2.0, Color::TRANSPARENT, Some((shade(level, alpha), width)));
        }
    }
}

/// A mouse is connected, besides any touchpad: what macOS goes by to always show the scrollbars.
// shortcut: a receiver or a keyboard that calls itself a mouse counts as one; the setting is there for those who have one.
#[cfg(windows)]
pub fn mouse_connected() -> bool {
    use windows::Win32::UI::Input::{
        GetRawInputDeviceInfoW, GetRawInputDeviceList, RAWINPUTDEVICELIST, RID_DEVICE_INFO, RID_DEVICE_INFO_TYPE, RIDI_DEVICEINFO, RIDI_DEVICENAME,
        RIM_TYPEHID, RIM_TYPEMOUSE,
    };
    let size = std::mem::size_of::<RAWINPUTDEVICELIST>() as u32;
    let mut count = 0;
    // SAFETY: the first call gives the number of devices, the second fills as many entries at most.
    let devices = unsafe {
        GetRawInputDeviceList(None, &mut count, size);
        let mut devices = vec![RAWINPUTDEVICELIST::default(); count as usize];
        let got = GetRawInputDeviceList(Some(devices.as_mut_ptr()), &mut count, size);
        // u32::MAX: a device came between the two calls. The next look has it.
        devices.truncate(if got == u32::MAX { 0 } else { got as usize });
        devices
    };
    let name = |device: &RAWINPUTDEVICELIST| {
        let mut buffer = [0u16; 512];
        let mut length = buffer.len() as u32;
        // SAFETY: the buffer is as long as said, in characters for a name.
        let got = unsafe { GetRawInputDeviceInfoW(Some(device.hDevice), RIDI_DEVICENAME, Some(buffer.as_mut_ptr().cast()), &mut length) };
        String::from_utf16_lossy(&buffer[..if got == u32::MAX { 0 } else { (got as usize).min(buffer.len()) }])
    };
    let is_touchpad = |device: &RAWINPUTDEVICELIST| {
        let mut info = RID_DEVICE_INFO { cbSize: std::mem::size_of::<RID_DEVICE_INFO>() as u32, ..Default::default() };
        let mut length = info.cbSize;
        // SAFETY: `info` has the size said, and `hid` is what it holds for a device of this type.
        unsafe {
            let got = GetRawInputDeviceInfoW(Some(device.hDevice), RIDI_DEVICEINFO, Some((&raw mut info).cast()), &mut length);
            // The touchpad usage of the digitizer page.
            got != u32::MAX && info.dwType == RID_DEVICE_INFO_TYPE(RIM_TYPEHID.0) && (info.Anonymous.hid.usUsagePage, info.Anonymous.hid.usUsage) == (0x0D, 0x05)
        }
    };
    let of_type = |kind| devices.iter().filter(move |device| device.dwType == kind);
    let mice: Vec<String> = of_type(RIM_TYPEMOUSE).map(name).collect();
    let touchpads: Vec<String> = of_type(RIM_TYPEHID).filter(|device| is_touchpad(device)).map(name).collect();
    has_mouse(&mice, &touchpads)
}

/// Whether one of the `mice` (names of raw input devices) is not the mouse a touchpad also is: the two are collections
/// (`&Col01`, `&Col02`) of one device.
#[cfg(any(windows, test))]
fn has_mouse(mice: &[String], touchpads: &[String]) -> bool {
    // `\\?\HID#ELAN06FA&Col01#5&1d…&0000#{…}`: the device is the second part, up to its collection.
    let device = |name: &String| name.split('#').nth(1).unwrap_or(name).to_ascii_uppercase().split("&COL").next().unwrap_or_default().to_owned();
    let touchpads: Vec<String> = touchpads.iter().map(device).collect();
    mice.iter().any(|mouse| !touchpads.contains(&device(mouse)))
}

/// A mouse is connected, besides any touchpad: what macOS goes by to always show the scrollbars.
#[cfg(unix)]
pub fn mouse_connected() -> bool {
    std::fs::read_to_string("/proc/bus/input/devices").is_ok_and(|devices| lists_mouse(&devices))
}

/// Whether a device of `/proc/bus/input/devices` is a mouse: one that moves by steps (`REL`); a touchpad has places (`ABS`).
#[cfg(any(unix, test))]
fn lists_mouse(devices: &str) -> bool {
    devices.split("\n\n").any(|device| {
        let mouse = device.lines().any(|line| line.starts_with("H: Handlers=") && line.contains("mouse"));
        mouse && device.lines().any(|line| line.starts_with("B: REL="))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_picks_the_style_and_automatic_goes_by_the_mouse() {
        assert!(has_gutter(Scrollbar::Auto, true) && !has_gutter(Scrollbar::Auto, false));
        for mouse in [true, false] {
            assert!(has_gutter(Scrollbar::Always, mouse) && !has_gutter(Scrollbar::Scrolling, mouse));
        }
        assert_eq!([1.0, 1.25, 2.0].map(gutter_px), [8, 10, 16]);
    }

    /// Every look on a dark and a light scheme, side by side in `target/ui-test/scrollbar.png` to look at, and what must
    /// hold of each: the knob is round, stands out from what is under it, and nothing else is drawn.
    #[test]
    fn the_scrollbars_are_drawn_on_dark_and_light_schemes() {
        use nekominal_pane::scroller::Next;
        use nekominal_render::{Rgb, offscreen::{AdapterKind, OffscreenTarget, create_gpu, write_png}};
        const SCALE: f32 = 2.0;
        const PANE: (i32, i32) = (100, 200);
        let gpu = create_gpu(AdapterKind::Warp).expect("software adapter");
        let look = |legacy: bool, width: f32, room: f32, lit: bool| Look { legacy, knob: [PANE.0 as f32 - room - width, 60.0, width, 80.0], alpha: 1.0, lit, next: Next::Never };
        let looks = [look(false, 14.0, 4.0, false), look(false, 22.0, 4.0, true), look(true, 16.0, 0.0, false), look(true, 16.0, 0.0, true)];
        let schemes = ["Tokyo Night", "One Half Light"].map(|name| crate::glass::render_theme(nekominal_model::themes::scheme(name), 1.0));
        let size = ((PANE.0 * looks.len() as i32) as u32, (PANE.1 * schemes.len() as i32) as u32);
        let target = OffscreenTarget::new(&gpu, size.0, size.1);
        gpu.clear(&target.view, [0.0; 4]);
        let mut ui = Ui::new(&gpu).expect("UI");
        ui.begin_frame(size, SCALE);
        for (row, theme) in schemes.iter().enumerate() {
            let Rgb(r, g, b) = theme.background;
            let y = row as i32 * PANE.1;
            ui.fill(Rect::new(0.0, y as f32 / SCALE, size.0 as f32 / SCALE, PANE.1 as f32 / SCALE), Color::rgb(r, g, b));
            for (column, look) in looks.iter().enumerate() {
                draw(&mut ui, PxRect { x: column as i32 * PANE.0, y, w: PANE.0, h: PANE.1 }, SCALE, look, theme);
            }
        }
        ui.end_frame(&target.view);
        let rgba = target.read_rgba(&gpu).expect("readback");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-test/scrollbar.png");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_png(&path, size.0, size.1, &rgba).unwrap();
        for (row, theme) in schemes.iter().enumerate() {
            for (column, look) in looks.iter().enumerate() {
                let level = |x: f32, y: f32| {
                    let at = (((row as i32 * PANE.1) as u32 + y as u32) * size.0 + (column as i32 * PANE.0) as u32 + x as u32) as usize * 4;
                    rgba[at..at + 3].iter().map(|c| i32::from(*c)).sum::<i32>() / 3
                };
                let Rgb(r, g, b) = theme.background;
                let background = (i32::from(r) + i32::from(g) + i32::from(b)) / 3;
                let [x, y, w, h] = look.knob;
                let (beside, middle, corner) = (level(x - 4.0, y + h / 2.0), level(x + w / 2.0, y + h / 2.0), level(x, y));
                assert!((middle - beside).abs() > 40, "row {row}, column {column}: {middle} on {beside}");
                assert!((corner - beside).abs() < (middle - beside).abs() / 2, "row {row}, column {column}: the corner is cut");
                for (x, y) in [(x - 4.0, 100.0), (x + w / 2.0, 20.0), (x + w / 2.0, 180.0)] {
                    assert_eq!(level(x, y), background, "row {row}, column {column}: only the knob is drawn");
                }
            }
        }
    }

    #[test]
    fn the_mouse_of_a_touchpad_is_no_mouse() {
        let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        let pad = names(&[r"\\?\HID#ELAN06FA&Col02#5&1d2f&0&0001#{4d1e55b2}"]);
        let pad_mouse = r"\\?\HID#ELAN06FA&Col01#5&1d2f&0&0000#{378de44c}";
        let mouse = r"\\?\HID#VID_046D&PID_C548&MI_01&Col01#8&128b&0&0000#{378de44c}";
        assert!(!has_mouse(&names(&[pad_mouse]), &pad));
        assert!(has_mouse(&names(&[pad_mouse, mouse]), &pad));
        assert!(has_mouse(&names(&[r"\\?\ACPI#PNP0F13#4&1c#{378de44c}"]), &[]), "an old touchpad that says it is a mouse");
        assert!(!has_mouse(&[], &[]));
    }

    #[test]
    fn on_linux_a_mouse_moves_by_steps_and_a_touchpad_has_places() {
        let pad = "N: Name=\"ELAN06FA Touchpad\"\nH: Handlers=mouse0 event5\nB: PROP=5\nB: EV=1b\nB: ABS=2e0800000000003\n";
        let mouse = "N: Name=\"USB Mouse\"\nH: Handlers=mouse1 event7\nB: PROP=0\nB: EV=17\nB: REL=903\n";
        let keyboard = "N: Name=\"Keyboard\"\nH: Handlers=sysrq kbd event3\nB: EV=1f\nB: REL=1040\n";
        assert!(!lists_mouse(&format!("{keyboard}\n{pad}\n")));
        assert!(lists_mouse(&format!("{keyboard}\n{pad}\n{mouse}\n")));
    }
}
