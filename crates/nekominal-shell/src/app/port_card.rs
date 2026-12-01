//! The details of the TCP listener whose badge was clicked.

use super::*;
use crate::ports;

const WIDTH: f32 = 360.0;
const PAD: f32 = 16.0;
const BUTTON: f32 = 30.0;
const ACTIONS: [Hit; 2] = [Hit::PortCopy, Hit::PortOpen];

pub(super) struct PortCard {
    tab: u64,
    endpoint: ports::Endpoint,
    anchor: Rect,
    drawn: Option<(Rect, [Rect; 2])>,
    focus: Option<Hit>,
    copied: bool,
}

impl PortCard {
    fn owns(&self, chip: &badges::Chip) -> bool {
        chip.tab == Some(self.tab) && chip.target == badges::Target::Port(self.endpoint)
    }

    pub(super) fn is_anchor(&self, chip: &badges::Chip, rect: Rect) -> bool {
        self.owns(chip) && rect == self.anchor
    }

    pub(super) fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        let (_, buttons) = self.drawn.filter(|(card, _)| card.contains(x, y))?;
        Some(buttons.iter().position(|button| button.contains(x, y)).map_or(Hit::PortCard, |i| ACTIONS[i]))
    }
}

pub(super) fn is_card_hit(hit: Hit) -> bool {
    matches!(hit, Hit::PortCard | Hit::PortCopy | Hit::PortOpen)
}

struct CardView<'a> {
    glass: Glass,
    fill: Color,
    shadow: bool,
    lang: Lang,
    program: Option<&'a str>,
    hover: Hit,
    pressed: Hit,
}

impl App {
    pub(super) fn badge_action(&mut self, index: usize) {
        let Some((anchor, chip)) = self.badge_hits.get(index).cloned() else {
            return;
        };
        let open = self.port_card.as_ref().is_some_and(|card| card.is_anchor(&chip, anchor));
        self.close_port_card();
        match chip.target {
            badges::Target::PullRequest(url) => open_link(&url),
            badges::Target::Port(endpoint) if !open => {
                let Some(tab) = chip.tab else { return };
                self.port_card = Some(PortCard { tab, endpoint, anchor, drawn: None, focus: None, copied: false });
                self.refresh_hover_link(0, 0, None);
                self.redraw();
            }
            badges::Target::Port(_) => {}
        }
    }

    pub(super) fn close_port_card(&mut self) {
        if self.port_card.take().is_some() {
            self.redraw();
        }
    }

    pub(super) fn port_card_key(&mut self, key: i32, repeat: bool) -> bool {
        let Some(card) = self.port_card.as_mut() else {
            return false;
        };
        match key {
            0x1B => self.close_port_card(), // Esc
            0x09 => {
                // Tab
                if !repeat {
                    card.focus = Some(match card.focus {
                        Some(Hit::PortOpen) => Hit::PortCopy,
                        Some(_) => Hit::PortOpen,
                        None if held().shift => Hit::PortCopy,
                        None => Hit::PortOpen,
                    });
                    self.redraw();
                }
            }
            0x0D => {
                // Enter
                if !repeat {
                    let action = card.focus.unwrap_or(Hit::PortOpen);
                    self.port_card_action(action);
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn port_card_action(&mut self, hit: Hit) {
        let Some(card) = self.port_card.as_mut() else {
            return;
        };
        if hit == Hit::PortCopy {
            card.copied = clipboard::write_text(&card.endpoint.url());
            self.redraw();
        } else if hit == Hit::PortOpen {
            let endpoint = card.endpoint;
            self.close_port_card();
            // A port can be reused between refreshes. Only open if this listener still owns the address.
            if ports::listeners().contains(&endpoint) {
                open_link(&endpoint.url());
            }
        }
    }

    pub(super) fn paint_port_card(&mut self) {
        let Some(state) = self.port_card.as_ref() else {
            return;
        };
        let distance = |rect: Rect| (rect.x - state.anchor.x).abs() + (rect.y - state.anchor.y).abs();
        let anchor = self
            .badge_hits
            .iter()
            .filter(|(_, chip)| state.owns(chip))
            .map(|(rect, _)| *rect)
            .min_by(|a, b| distance(*a).total_cmp(&distance(*b)));
        let Some(anchor) = anchor else {
            self.port_card = None;
            return;
        };
        let view = CardView {
            glass: self.glass,
            fill: self.panel_fill(252),
            shadow: self.panels_failed,
            lang: self.language(),
            program: self.processes.iter().find(|(pid, _, _)| *pid == state.endpoint.pid).map(|(_, _, name)| name.as_str()),
            hover: self.hover,
            pressed: self.pressed,
        };
        let (card, buttons) = paint(&mut self.ui, state, anchor, self.layout.size, view);
        self.panel_shapes.push((card, CORNER_RADIUS));
        if let Some(state) = self.port_card.as_mut() {
            (state.anchor, state.drawn) = (anchor, Some((card, buttons)));
        }
    }
}

fn paint(ui: &mut Ui, state: &PortCard, anchor: Rect, window: (f32, f32), view: CardView<'_>) -> (Rect, [Rect; 2]) {
    let CardView { glass: g, fill, shadow, lang, program, hover, pressed } = view;
    let endpoint = state.endpoint;
    let text = col(g.text());
    let quiet = col(g.text_secondary());
    let accent = col(g.mark(g.cyan));
    let small = ui.line_height(SMALL_SIZE);
    let line = ui.line_height(TEXT_SIZE);
    let width = WIDTH.min((window.0 - 16.0).max(1.0));
    let compact = window.1 < 220.0;
    let pad = if compact { 10.0 } else { PAD };
    let gap = if compact { 6.0 } else { 12.0 };
    let inner = width - 2.0 * pad;
    let url = endpoint.url();
    let url_lines = wrap_by(&mut |part| ui.measure(part, TEXT_SIZE, true), &url, inner, 3);
    let title = format!("TCP {}", endpoint.bound.port());
    let pid = endpoint.pid;
    let process = program.map_or_else(|| format!("PID {pid}"), |name| format!("PID {pid}  ·  {name}"));
    let bound = endpoint.bound.to_string();
    let family = if endpoint.bound.is_ipv4() { "IPv4" } else { "IPv6" };
    let labels = [Text::PortBound, Text::PortFamily, Text::PortProcess].map(|label| label.get(lang));
    let label_w = labels.iter().map(|label| ui.measure(label, SMALL_SIZE, false)).fold(0.0, f32::max) + 12.0;
    let value_w = inner - label_w;
    let values = [
        wrap(ui, &bound, SMALL_SIZE, value_w, 3),
        vec![family.to_owned()],
        vec![subagents_card::fit(ui, &process, SMALL_SIZE, false, value_w)],
    ];
    let row_gap = if compact { 3.0 } else { 6.0 };
    let details_h = values.iter().map(|lines| lines.len() as f32 * small + row_gap).sum::<f32>();
    let height = 2.0 * pad + small + 6.0 + url_lines.len() as f32 * line + gap + details_h + gap + BUTTON;
    let (card, _) = hang(anchor, (width, height), window);
    if shadow {
        ui.shadow(card, CORNER_RADIUS, 14.0, Color([0, 0, 0, 110]));
    }
    ui.rrect(card, CORNER_RADIUS, fill, Some((col(g.divider()), 1.0)));
    let (x, right) = (card.x + pad, card.x + card.w - pad);
    let mut y = card.y + pad;
    ui.text(x, y, &title, SMALL_SIZE, quiet, true);
    let status = Text::PortListening.get(lang);
    let status_x = right - ui.measure(status, SMALL_SIZE, false);
    ui.rrect(Rect::new(status_x - 11.0, y + small / 2.0 - 2.5, 5.0, 5.0), 2.5, col(g.mark(g.success)), None);
    ui.text(status_x, y, status, SMALL_SIZE, quiet, false);
    y += small + 6.0;
    for part in url_lines {
        ui.text(x, y, &part, TEXT_SIZE, accent, true);
        y += line;
    }
    y += gap;
    for (label, lines) in labels.into_iter().zip(values) {
        ui.text(x, y, label, SMALL_SIZE, quiet, false);
        for value in lines {
            ui.text(x + label_w, y, &value, SMALL_SIZE, text, false);
            y += small;
        }
        y += row_gap;
    }
    y += gap;
    let copy_link = Text::CardCopyLink.get(lang);
    let copied = Text::PortCopied.get(lang);
    let copy = if state.copied { copied } else { copy_link };
    let browser = Text::PortOpenBrowser.get(lang);
    let browser_w = ui.measure(browser, SMALL_SIZE, false) + 24.0;
    let copy_w = ui.measure(copy_link, SMALL_SIZE, false).max(ui.measure(copied, SMALL_SIZE, false)) + 24.0;
    let buttons = [Rect::new(right - browser_w - 6.0 - copy_w, y, copy_w, BUTTON), Rect::new(right - browser_w, y, browser_w, BUTTON)];
    for ((button, action), label) in buttons.into_iter().zip(ACTIONS).zip([copy, browser]) {
        widgets::button(ui, &g, button, State { hover: hover == action, pressed: pressed == action, chosen: state.focus == Some(action) });
        let label_w = ui.measure(label, SMALL_SIZE, false);
        let color = if action == Hit::PortOpen { accent } else { text };
        ui.text(button.x + (button.w - label_w) / 2.0, y + (BUTTON - small) / 2.0, label, SMALL_SIZE, color, false);
    }
    (card, buttons)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekominal_render::offscreen::{AdapterKind, OffscreenTarget, create_gpu, write_png};

    #[test]
    fn the_details_and_both_actions_fit_in_the_native_panel() {
        let gpu = create_gpu(AdapterKind::Warp).expect("D3D11 WARP");
        let mut ui = Ui::new(&gpu).expect("UI");
        let glass = Glass::from_scheme(themes::scheme("Tokyo Night"));
        for (lang, window, scale, bound, address) in [
            (Lang::ZhTw, (440.0, 300.0), 1.5, "[::]:5173", "[::1]:5173"),
            (
                Lang::EnUs,
                (260.0, 215.0),
                1.5,
                "[2001:db8:1234:5678:9abc:def0:1234:5678]:5173",
                "[2001:db8:1234:5678:9abc:def0:1234:5678]:5173",
            ),
        ] {
            let (w, h) = ((window.0 * scale) as u32, (window.1 * scale) as u32);
            let target = OffscreenTarget::new(&gpu, w, h);
            gpu.clear(&target.view, [0.06, 0.07, 0.10, 1.0]);
            ui.begin_frame((w, h), scale);
            let anchor = Rect::new(window.0 - 88.0, 12.0, 48.0, 18.0);
            let endpoint = ports::Endpoint { pid: 21540, bound: bound.parse().unwrap(), address: address.parse().unwrap() };
            let mut state = PortCard { tab: 1, endpoint, anchor, drawn: None, focus: None, copied: false };
            let view = CardView {
                glass,
                fill: col(glass.background),
                shadow: true,
                lang,
                program: Some("node.exe"),
                hover: Hit::PortOpen,
                pressed: Hit::None,
            };
            let (card, buttons) = paint(&mut ui, &state, anchor, window, view);
            state.drawn = Some((card, buttons));
            assert!(card.x >= 0.0 && card.y >= 0.0 && card.x + card.w <= window.0 && card.y + card.h <= window.1);
            assert!(buttons[0].x + buttons[0].w < buttons[1].x);
            for (rect, action) in buttons.into_iter().zip(ACTIONS) {
                assert!(card.contains(rect.x, rect.y));
                assert!(card.contains(rect.x + rect.w - 1.0, rect.y + rect.h - 1.0));
                assert_eq!(state.hit(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0), Some(action));
            }
            assert_eq!(state.hit(card.x + 10.0, card.y + 10.0), Some(Hit::PortCard));
            assert_eq!(state.hit(0.0, 0.0), None);
            ui.end_frame(&target.view);
            let rgba = target.read_rgba(&gpu).expect("readback");
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/ui-test/port-card-{}.png", lang.tag()));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            write_png(&path, w, h, &rgba).unwrap();
        }
    }
}
