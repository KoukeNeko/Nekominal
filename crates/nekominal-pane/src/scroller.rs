//! The scrollbar of a pane, after the scrollers of macOS (`NSScroller`), in both of their styles:
//!
//! * legacy: a gutter beside the text, always there and as wide as the knob, which shows while there is a scrollback;
//! * overlay: a knob over the text that comes when the user scrolls (output does not bring it) and fades away after. It
//!   widens when the pointer goes over it, and stays while the pointer is there. While it is hidden the pointer has the text
//!   under it.
//!
//! Unlike on macOS the knob is all there is to see: the track is not drawn. A click on it goes a page toward the pointer,
//! again and again while held; with Alt the knob jumps to the pointer. The sizes of the knobs are AppKit's; the times are
//! AppKit's as they look, it does not publish them.

use std::time::{Duration, Instant};

use nekominal_input::MouseButton;
use nekominal_term::{TerminalCore, alacritty_terminal::grid::Scroll};

/// Widths of the knob in DIP: in the gutter, which is no wider, and over the text before and after the pointer went over it.
pub const LEGACY_WIDTH: f32 = 8.0;
const OVERLAY_WIDTH: f32 = 11.0;
const OVERLAY_IDLE_WIDTH: f32 = 7.0;
/// The room around the overlay knob.
const OVERLAY_ROOM: f32 = 2.0;
/// The shortest knob, with the room around it, in DIP.
const LEGACY_MIN_KNOB: f32 = 20.0;
const OVERLAY_MIN_KNOB: f32 = 26.0;
/// How long the overlay scroller stays after the last reason to show it, then how long it fades, and how long it widens.
const STAY: Duration = Duration::from_millis(500);
const FADE: Duration = Duration::from_millis(250);
const WIDEN: Duration = Duration::from_millis(100);
/// Ticks of the drag timer (50 ms) a press on the track is held before it goes on paging.
const TICKS_BEFORE_REPEAT: u32 = 10;

/// Where the shell puts the scrollbar, and which one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub legacy: bool,
    /// The pane in pixels, the gutter included, and the pixels in a DIP.
    pub size: (f32, f32),
    pub scale: f32,
}

/// When the scrollbar looks different by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Never,
    /// It waits to fade.
    Later,
    /// It fades or widens.
    Now,
}

/// The knob to draw: x, y, width and height in pixels of the pane, the opacity from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub legacy: bool,
    pub knob: [f32; 4],
    pub alpha: f32,
    /// The pointer is over it or holds the knob.
    pub lit: bool,
    pub next: Next,
}

#[derive(Debug, Default)]
pub struct Scroller {
    place: Option<Place>,
    /// `TerminalCore::scrolls` as last seen.
    scrolls: u32,
    /// The last moment there was a reason to show the overlay scroller, and whether there still was one then.
    shown_at: Option<Instant>,
    held: bool,
    widened_at: Option<Instant>,
    /// How opaque and how wide (0 to 1) it was last drawn.
    alpha: f32,
    wide: f32,
    over: bool,
    /// The button that went down on the scrollbar: what the pointer does until it is up is the scrollbar's.
    button: Option<MouseButton>,
    /// The knob is held this many pixels below its top.
    grab: Option<f32>,
    /// The track is held at this height, for so many ticks.
    paging: Option<(f32, u32)>,
}

/// How far (0 to 1) something that takes `length` is after `since`.
fn progress(since: Duration, length: Duration) -> f32 {
    (since.as_secs_f32() / length.as_secs_f32()).min(1.0)
}

/// The top and the length of the knob on the track, with the room around it: its way down the track is the scrollback.
fn knob(place: &Place, core: &TerminalCore) -> Option<(f32, f32)> {
    let (history, rows, height) = (core.history_size(), core.rows(), place.size.1);
    if history == 0 {
        return None;
    }
    let shortest = if place.legacy { LEGACY_MIN_KNOB } else { OVERLAY_MIN_KNOB } * place.scale;
    let length = (rows as f32 / (history + rows) as f32 * height).max(shortest).min(height);
    let above = history - core.display_offset().min(history);
    Some((above as f32 / history as f32 * (height - length), length))
}

impl Scroller {
    pub fn place(&mut self, place: Place) {
        self.place = Some(place);
    }

    /// `x` (pixels of the pane) is on the strip of the scrollbar, shown or not.
    fn on_strip(&self, x: f32) -> bool {
        self.place.is_some_and(|p| x >= p.size.0 - (if p.legacy { LEGACY_WIDTH } else { OVERLAY_WIDTH + 2.0 * OVERLAY_ROOM } * p.scale).round())
    }

    /// The pointer at `x` is on the scrollbar and not on the text: an overlay scroller has to be in sight.
    pub fn takes(&self, x: f32) -> bool {
        self.on_strip(x) && (self.alpha > 0.0 || self.place.is_some_and(|p| p.legacy))
    }

    /// The knob is in sight at this point.
    pub fn on_knob(&self, core: &TerminalCore, x: f32, y: f32) -> bool {
        self.takes(x) && self.place.and_then(|place| knob(&place, core)).is_some_and(|(top, length)| (top..top + length).contains(&y))
    }

    /// The pointer is over the pane at `x`, or not over it. True when the scrollbar looks different for it.
    pub fn hover(&mut self, x: Option<f32>) -> bool {
        let over = x.is_some_and(|x| self.on_strip(x));
        std::mem::replace(&mut self.over, over) != over
    }

    /// A button went down. True when it did on the scrollbar.
    pub fn press(&mut self, core: &mut TerminalCore, button: MouseButton, x: f32, y: f32, alt: bool) -> bool {
        let Some(place) = self.place.filter(|_| self.takes(x)) else { return false };
        self.button = Some(button);
        if button == MouseButton::Left && let Some((top, length)) = knob(&place, core) {
            if (top..top + length).contains(&y) {
                self.grab = Some(y - top);
            } else if alt {
                self.grab = Some(length / 2.0);
                self.moved(core, y);
            } else {
                self.paging = Some((y, 0));
                self.page(core, y);
            }
        }
        true
    }

    /// The pointer moved. True while it is the scrollbar's: the knob, when held, follows it.
    pub fn moved(&mut self, core: &mut TerminalCore, y: f32) -> bool {
        if let Some((at, _)) = self.paging.as_mut() {
            *at = y;
        }
        if let (Some(grab), Some(place)) = (self.grab, self.place)
            && let Some((_, length)) = knob(&place, core)
        {
            let travel = (place.size.1 - length).max(1.0);
            let history = core.history_size();
            let above = ((y - grab).clamp(0.0, travel) / travel * history as f32).round() as i32;
            let delta = history as i32 - above - core.display_offset() as i32;
            if delta != 0 {
                core.scroll_display(Scroll::Delta(delta));
            }
        }
        self.button.is_some()
    }

    /// A button went up. True when it had gone down on the scrollbar.
    pub fn release(&mut self, button: MouseButton) -> bool {
        let ours = self.button == Some(button);
        if ours {
            self.cancel();
        }
        ours
    }

    pub fn cancel(&mut self) {
        (self.button, self.grab, self.paging) = (None, None, None);
    }

    /// A tick of the timer that runs while a button is held: a press on the track goes on. True when the view moved.
    pub fn tick(&mut self, core: &mut TerminalCore) -> bool {
        let Some((y, ticks)) = self.paging.as_mut() else { return false };
        *ticks += 1;
        let (y, repeats) = (*y, *ticks >= TICKS_BEFORE_REPEAT);
        repeats && self.page(core, y)
    }

    /// A page toward `y`, unless the knob is there.
    fn page(&self, core: &mut TerminalCore, y: f32) -> bool {
        let Some((top, length)) = self.place.and_then(|place| knob(&place, core)) else { return false };
        if (top..top + length).contains(&y) {
            return false;
        }
        core.scroll_display(if y < top { Scroll::PageUp } else { Scroll::PageDown });
        true
    }

    /// What to draw at `now`; none while an overlay scroller is hidden or there is nothing to scroll.
    pub fn look(&mut self, core: &TerminalCore, now: Instant) -> Option<Look> {
        let place = self.place?;
        let scrolled = std::mem::replace(&mut self.scrolls, core.scrolls()) != core.scrolls();
        let knob = knob(&place, core);
        let mut next = Next::Never;
        if place.legacy {
            (self.alpha, self.wide, self.shown_at, self.widened_at) = (1.0, 1.0, None, None);
        } else {
            let held = self.button.is_some() || (self.over && (scrolled || self.alpha > 0.0));
            // The time counts from when the last reason went, not from the last frame that had one.
            if scrolled || held || std::mem::replace(&mut self.held, held) {
                self.shown_at = Some(now);
            }
            self.held = held;
            let since = self.shown_at.map(|at| now.duration_since(at));
            self.alpha = match since.filter(|_| knob.is_some()) {
                Some(since) => 1.0 - progress(since.saturating_sub(STAY), FADE),
                None => 0.0,
            };
            if self.alpha == 0.0 {
                (self.shown_at, self.widened_at, self.wide) = (None, None, 0.0);
                return None;
            }
            // Once wide it stays so until it is gone, as on macOS.
            if held {
                self.widened_at.get_or_insert(now);
            }
            self.wide = self.widened_at.map_or(0.0, |at| progress(now.duration_since(at), WIDEN));
            if self.alpha < 1.0 || (self.widened_at.is_some() && self.wide < 1.0) {
                next = Next::Now;
            } else if !held {
                next = Next::Later;
            }
        }
        let (top, length) = knob?;
        let (width, room) = if place.legacy {
            ((LEGACY_WIDTH * place.scale).round(), 0.0)
        } else {
            ((OVERLAY_IDLE_WIDTH + (OVERLAY_WIDTH - OVERLAY_IDLE_WIDTH) * self.wide) * place.scale, (OVERLAY_ROOM * place.scale).round())
        };
        Some(Look {
            legacy: place.legacy,
            knob: [place.size.0 - room - width, top + room, width, length - 2.0 * room],
            alpha: self.alpha,
            lit: self.over || self.grab.is_some(),
            next,
        })
    }
}

#[cfg(test)]
mod tests {
    use nekominal_term::CoreConfig;

    use super::*;

    const ALWAYS: Place = Place { legacy: true, size: (200.0, 100.0), scale: 1.0 };
    const SCROLLING: Place = Place { legacy: false, ..ALWAYS };
    /// On the scrollbar of either style, and on the text.
    const BAR: f32 = 195.0;
    const TEXT: f32 = 100.0;

    /// A terminal of 5 rows with `lines` lines written, and a scroller in `place`.
    fn rig(place: Place, lines: usize) -> (TerminalCore, Scroller) {
        let mut core = TerminalCore::new(20, 5, CoreConfig::default());
        core.feed("line\r\n".repeat(lines).as_bytes());
        let mut scroller = Scroller::default();
        scroller.place(place);
        (core, scroller)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_overlay_comes_when_the_user_scrolls_stays_a_moment_and_fades() {
        let (mut core, mut scroller) = rig(SCROLLING, 45);
        let start = Instant::now();
        assert_eq!(scroller.look(&core, start), None, "nothing scrolled yet");
        core.feed(b"more\r\nand more\r\n");
        assert_eq!(scroller.look(&core, start), None, "output does not bring it");
        core.scroll_display(Scroll::Delta(3));
        let look = scroller.look(&core, start).expect("the user scrolled");
        assert_eq!((look.alpha, look.knob[2], look.next), (1.0, 7.0, Next::Later), "as thin as on macOS");
        assert_eq!(scroller.look(&core, start + ms(490)).unwrap().alpha, 1.0);
        let fading = scroller.look(&core, start + ms(625)).unwrap();
        assert!((fading.alpha - 0.5).abs() < 0.01 && fading.next == Next::Now, "{fading:?}");
        assert_eq!(scroller.look(&core, start + ms(760)), None, "gone, though the view is still scrolled up");
        core.scroll_display(Scroll::Bottom);
        assert!(scroller.look(&core, start + ms(800)).is_some());
    }

    #[test]
    fn the_overlay_widens_under_the_pointer_and_stays_until_the_pointer_has_left() {
        let (mut core, mut scroller) = rig(SCROLLING, 45);
        let start = Instant::now();
        assert!(scroller.hover(Some(BAR)));
        assert_eq!(scroller.look(&core, start), None, "the pointer alone does not bring it");
        assert!(!scroller.press(&mut core, MouseButton::Left, BAR, 5.0, false), "hidden, it leaves the press to the text");
        scroller.hover(Some(TEXT));
        core.scroll_display(Scroll::Delta(3));
        scroller.look(&core, start);
        assert!(scroller.hover(Some(BAR)) && scroller.takes(BAR) && !scroller.takes(TEXT));
        assert_eq!(scroller.look(&core, start + ms(100)).unwrap().next, Next::Now, "it widens");
        let wide = scroller.look(&core, start + ms(5000)).expect("the pointer is on it");
        assert_eq!((wide.alpha, wide.knob[2], wide.next), (1.0, 11.0, Next::Never));
        scroller.hover(None);
        let left = scroller.look(&core, start + ms(9000)).expect("it stays a moment after the pointer left");
        assert_eq!((left.alpha, left.knob[2]), (1.0, 11.0));
        assert_eq!(scroller.look(&core, start + ms(9800)), None);
    }


    #[test]
    fn the_gutter_is_always_there_and_has_a_knob_only_with_a_scrollback() {
        let (mut core, mut scroller) = rig(ALWAYS, 2);
        assert_eq!(scroller.look(&core, Instant::now()), None, "nothing to scroll");
        assert!(scroller.press(&mut core, MouseButton::Left, BAR, 50.0, false), "the gutter is not the text's");
        assert!(scroller.moved(&mut core, 60.0) && scroller.release(MouseButton::Left) && !scroller.moved(&mut core, 60.0));
        core.feed("line\r\n".repeat(45).as_bytes());
        let look = scroller.look(&core, Instant::now()).unwrap();
        assert_eq!((look.knob, look.next), ([192.0, 80.0, 8.0, 20.0], Next::Never), "at the bottom, the shortest there is, as wide as the gutter");
        assert!(scroller.on_knob(&core, BAR, 85.0) && !scroller.on_knob(&core, BAR, 50.0) && !scroller.on_knob(&core, TEXT, 85.0));
    }

    #[test]
    fn the_knob_follows_the_pointer_from_the_oldest_line_to_the_screen() {
        let (mut core, mut scroller) = rig(ALWAYS, 45);
        let history = core.history_size();
        core.scroll_display(Scroll::Top);
        // The knob is 20 of the 100 pixels, at the top.
        assert!(scroller.press(&mut core, MouseButton::Left, BAR, 5.0, false));
        assert_eq!(core.display_offset(), history, "taking the knob moves nothing");
        scroller.moved(&mut core, 5.0 + 80.0);
        assert_eq!(core.display_offset(), 0);
        scroller.moved(&mut core, 5.0 + 40.0);
        assert_eq!(core.display_offset(), history - (history as f32 / 2.0).round() as usize, "half way, half the scrollback");
        scroller.moved(&mut core, -300.0);
        assert_eq!(core.display_offset(), history, "above the track: the oldest line");
        assert!(scroller.release(MouseButton::Left));
        scroller.moved(&mut core, 90.0);
        assert_eq!(core.display_offset(), history, "let go of");
    }

    #[test]
    fn a_press_on_the_track_pages_and_goes_on_until_the_knob_is_under_the_pointer_and_alt_jumps_there() {
        let (mut core, mut scroller) = rig(ALWAYS, 45);
        scroller.press(&mut core, MouseButton::Left, BAR, 40.0, false);
        assert_eq!(core.display_offset(), 5, "a page up at once");
        assert!((1..TICKS_BEFORE_REPEAT).all(|_| !scroller.tick(&mut core)), "then a pause");
        assert!(scroller.tick(&mut core));
        assert_eq!(core.display_offset(), 10);
        while scroller.tick(&mut core) {}
        let (top, length) = knob(&ALWAYS, &core).unwrap();
        assert!((top..top + length).contains(&40.0), "{top}");
        scroller.release(MouseButton::Left);
        assert!(!scroller.tick(&mut core));

        scroller.press(&mut core, MouseButton::Left, BAR, 95.0, true);
        assert_eq!(core.display_offset(), 0, "the middle of the knob goes to the pointer");
        scroller.moved(&mut core, 0.0);
        assert_eq!(core.display_offset(), core.history_size(), "and is held");
    }
}
