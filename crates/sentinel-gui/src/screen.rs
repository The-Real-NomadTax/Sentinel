//! The mirrored phone screen(s), drawn the same way in the main window and the pop-out window.
//!
//! When the mirror accepts input, the mouse acts as a finger on the screen (left button to
//! tap/drag, wheel to scroll, right-click = Back, middle-click = Home), and typing goes to the
//! phone once the screen has been clicked.
//!
//! A device with several screens (e.g. the AYN Thor) shows each one, stacked or side by side,
//! whichever draws them larger, at their real relative sizes. Typing and the buttons under the
//! screens go to the screen that was clicked last.

use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui::{
    AnyElement, BorderStyle, Bounds, Corners, CursorStyle, DevicePixels, DispatchPhase, FocusHandle,
    HitboxBehavior, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, RenderImage, ScrollDelta, ScrollWheelEvent, SharedString,
    Size, Styled, canvas, div, outline, point, prelude::*, px, rgb, size,
};
use sentinel_core::{Controller, Frame, MirrorStatus, TouchAction, control::keycode};

use crate::{
    input,
    theme::{ACCENT, BORDER, ERR, MUTED, PANEL, PANEL_HOVER, TEXT},
};

/// Space between screens, and padding around them.
const GAP: f32 = 12.;
const PADDING: f32 = 16.;
/// Height of a screen's label row when several are shown.
const LABEL_HEIGHT: f32 = 22.;
/// Approximate height of the button bar under the screens.
const NAV_HEIGHT: f32 = 64.;

/// One mirrored screen of the device.
#[derive(Clone)]
pub struct ScreenView {
    pub display_id: u32,
    /// Shown above the screen when more than one is mirrored, e.g. "Screen 2".
    pub label: SharedString,
    /// The display's real size in pixels (any orientation), so screens are drawn at their
    /// relative sizes even though each video is scaled differently.
    pub native_size: (u32, u32),
    pub image: Option<Arc<RenderImage>>,
    pub status: MirrorStatus,
    /// Present while this screen accepts input.
    pub controller: Option<Controller>,
}

impl ScreenView {
    /// The real display's size in its current orientation (taken from the video frame).
    fn oriented_size(&self) -> (f32, f32) {
        let (nw, nh) = (self.native_size.0.max(1) as f32, self.native_size.1.max(1) as f32);
        let Some(image) = &self.image else { return (nw, nh) };
        let s = image.size(0);
        let (fw, fh) = (s.width.0.max(1) as f32, s.height.0.max(1) as f32);
        let long = nw.max(nh);
        if fw >= fh { (long, long * fh / fw) } else { (long * fw / fh, long) }
    }
}

/// What the screen area needs to draw itself. Cheap to clone.
#[derive(Clone)]
pub struct ScreenState {
    /// Empty when not mirroring.
    pub screens: Vec<ScreenView>,
    pub has_device: bool,
    /// Receives typing for the phone once a screen is clicked.
    pub focus: FocusHandle,
    /// The display a finger is currently down on (left button held). Shared across frames and windows.
    pub finger_down: Rc<Cell<Option<u32>>>,
    /// The display typing and the nav buttons go to: the last one clicked.
    pub active: Rc<Cell<u32>>,
}

impl ScreenState {
    pub fn device_name(&self) -> Option<&str> {
        self.screens.iter().find_map(|s| match &s.status {
            MirrorStatus::Streaming { device_name, .. } => Some(device_name.as_str()),
            _ => None,
        })
    }

    /// The screen that typing goes to.
    fn active_screen(&self) -> Option<&ScreenView> {
        let active = self.active.get();
        self.screens.iter().find(|s| s.display_id == active).or(self.screens.first())
    }

    /// A good window size for showing every screen, about `max` on its longer side.
    pub fn preferred_size(&self, max: f32) -> Size<Pixels> {
        if self.screens.is_empty() {
            return size(px(max * 0.5), px(max));
        }
        let probe = size(px(1000.), px(1000.));
        let stacked = stacked(&self.screens, probe);
        let sizes: Vec<_> = self.screens.iter().map(ScreenView::oriented_size).collect();
        let n = sizes.len() as f32;
        let (w, h) = if stacked {
            (sizes.iter().map(|s| s.0).fold(0., f32::max), sizes.iter().map(|s| s.1).sum::<f32>())
        } else {
            (sizes.iter().map(|s| s.0).sum::<f32>(), sizes.iter().map(|s| s.1).fold(0., f32::max))
        };
        let scale = max / w.max(h);
        let labels = if self.screens.len() > 1 { LABEL_HEIGHT * if stacked { n } else { 1. } } else { 0. };
        let gaps = GAP * (n - 1.);
        let chrome_h = 2. * PADDING + NAV_HEIGHT + labels + if stacked { gaps } else { 0. };
        let chrome_w = 2. * PADDING + if stacked { 0. } else { gaps };
        size(px((w * scale + chrome_w).max(420.)), px(h * scale + chrome_h))
    }
}

/// Draw the screens into an area of about `available` (used only to choose between stacking the
/// screens and placing them side by side).
pub fn render(state: &ScreenState, available: Size<Pixels>) -> AnyElement {
    let center = || div().size_full().flex().items_center().justify_center().text_color(rgb(MUTED));

    if state.screens.is_empty() {
        return center()
            .child(if state.has_device {
                "Press “Start mirroring” to see your phone’s screen"
            } else {
                "Connect a device to get started"
            })
            .into_any_element();
    }
    let multi = state.screens.len() > 1;
    if !multi && state.screens[0].image.is_none() {
        // A single screen that isn't showing yet: say why, full size.
        return match &state.screens[0].status {
            MirrorStatus::Failed(err) => center()
                .flex_col()
                .gap_2()
                .p_8()
                .child(div().text_color(rgb(ERR)).child("Mirroring failed"))
                .child(div().text_xs().child(err.clone()))
                .into_any_element(),
            _ => center().child("Connecting to device…").into_any_element(),
        };
    }

    let stack = !multi || stacked(&state.screens, available);
    let keyboard: Vec<(u32, Controller)> =
        state.screens.iter().filter_map(|s| Some((s.display_id, s.controller.clone()?))).collect();
    let active = state.active.clone();
    let slots = state.screens.iter().map(|view| screen_slot(view, state, multi, stack));
    let active_screen = state.active_screen();
    let nav_target = active_screen.filter(|_| multi).map(|s| s.label.clone());

    div()
        .id("screen")
        .size_full()
        .flex()
        .flex_col()
        .track_focus(&state.focus)
        .when(!keyboard.is_empty(), |el| {
            el.on_key_down(move |event: &KeyDownEvent, _, cx| {
                let id = active.get();
                let ctl = keyboard.iter().find(|(d, _)| *d == id).or(keyboard.first()).map(|(_, c)| c);
                if let Some(ctl) = ctl
                    && input::forward_key(ctl, &event.keystroke)
                {
                    cx.stop_propagation();
                }
            })
        })
        .child(
            div()
                .flex_1()
                .min_h_0()
                .p(px(PADDING))
                .flex()
                .gap(px(GAP))
                .when(stack, |el| el.flex_col())
                .children(slots),
        )
        .child(nav_bar(active_screen.and_then(|s| s.controller.clone()), nav_target))
        .into_any_element()
}

/// Stack the screens vertically if that draws them larger than side by side in `available`.
fn stacked(screens: &[ScreenView], available: Size<Pixels>) -> bool {
    let sizes: Vec<_> = screens.iter().map(ScreenView::oriented_size).collect();
    let n = sizes.len() as f32;
    let w = f32::from(available.width) - 2. * PADDING;
    let h = f32::from(available.height) - 2. * PADDING - NAV_HEIGHT;
    let gaps = GAP * (n - 1.);
    let widest = sizes.iter().map(|s| s.0).fold(0., f32::max);
    let tallest = sizes.iter().map(|s| s.1).fold(0., f32::max);
    let total_w: f32 = sizes.iter().map(|s| s.0).sum();
    let total_h: f32 = sizes.iter().map(|s| s.1).sum();
    let column = (w / widest).min((h - gaps - LABEL_HEIGHT * n) / total_h);
    let row = ((w - gaps) / total_w).min((h - LABEL_HEIGHT) / tallest);
    column >= row
}

/// One screen with its label, sized along the layout axis in proportion to the real display so
/// the screens keep their relative sizes.
fn screen_slot(view: &ScreenView, state: &ScreenState, multi: bool, stack: bool) -> AnyElement {
    let (w, h) = view.oriented_size();
    let weight = if stack { h } else { w };
    let is_active = state.active.get() == view.display_id;

    let content: AnyElement = match (&view.image, &view.status) {
        (Some(image), _) => screen_canvas(image.clone(), view, state, multi).into_any_element(),
        (None, MirrorStatus::Failed(err)) => div()
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .items_center()
            .justify_center()
            .rounded_md()
            .bg(rgb(PANEL))
            .text_xs()
            .child(div().text_color(rgb(ERR)).child("Mirroring failed"))
            .child(div().text_color(rgb(MUTED)).px_4().child(err.clone()))
            .into_any_element(),
        (None, _) => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .bg(rgb(PANEL))
            .text_sm()
            .text_color(rgb(MUTED))
            .child("Connecting…")
            .into_any_element(),
    };

    div()
        .flex()
        .flex_col()
        .min_w_0()
        .min_h_0()
        .flex_basis(px(0.))
        .map(|mut el| {
            el.style().flex_grow = Some(weight);
            el
        })
        .when(multi, |el| {
            el.child(
                div()
                    .h(px(LABEL_HEIGHT))
                    .flex_none()
                    .flex()
                    .justify_center()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .text_color(rgb(if is_active { TEXT } else { MUTED }))
                    .child(view.label.clone())
                    .when(is_active && view.controller.is_some(), |el| {
                        el.child(div().text_color(rgb(ACCENT)).child("· keys go here"))
                    }),
            )
        })
        .child(div().flex_1().min_h_0().child(content))
        .into_any_element()
}

/// Paints the frame letterboxed into the available space and, when input is enabled, turns
/// mouse events over it into touches. Painting directly (instead of `img()`) keeps the frame
/// fitted in both orientations and gives us the exact on-screen rectangle for mapping clicks.
fn screen_canvas(image: Arc<RenderImage>, view: &ScreenView, state: &ScreenState, multi: bool) -> impl IntoElement {
    let ctl = view.controller.clone();
    let display = view.display_id;
    let focus = state.focus.clone();
    let finger_down = state.finger_down.clone();
    let active = state.active.clone();
    let frame = image.size(0);

    canvas(
        move |bounds, window, _| {
            let target = fit_contain(bounds, frame);
            (target, window.insert_hitbox(target, HitboxBehavior::Normal))
        },
        move |_, (target, hitbox), window, _| {
            window.paint_image(target, Corners::all(px(6.)), image, 0, false).ok();
            // With several screens, only the one typing goes to gets the outline.
            if focus.is_focused(window) && (!multi || active.get() == display) {
                window.paint_quad(outline(target, rgb(ACCENT), BorderStyle::Solid));
            }
            let Some(ctl) = ctl else { return };
            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);

            let (fw, fh) = (frame.width.0 as u32, frame.height.0 as u32);
            let to_device = move |pos: Point<Pixels>| map_point(pos, target, fw, fh);

            {
                let (ctl, finger_down, hitbox, focus, active) =
                    (ctl.clone(), finger_down.clone(), hitbox.clone(), focus.clone(), active.clone());
                window.on_mouse_event(move |e: &MouseDownEvent, phase, window, _| {
                    if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                        return;
                    }
                    window.focus(&focus);
                    if active.replace(display) != display {
                        window.refresh();
                    }
                    match e.button {
                        MouseButton::Left => {
                            let (x, y) = to_device(e.position);
                            ctl.touch(TouchAction::Down, x, y, fw, fh);
                            finger_down.set(Some(display));
                        }
                        MouseButton::Right => ctl.back(),
                        MouseButton::Middle => ctl.press_key(keycode::HOME, 0),
                        MouseButton::Navigate(_) => {}
                    }
                });
            }
            {
                let (ctl, finger_down) = (ctl.clone(), finger_down.clone());
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, _| {
                    // A drag stays with the screen it started on, even when it leaves it.
                    if phase != DispatchPhase::Bubble || finger_down.get() != Some(display) {
                        return;
                    }
                    let (x, y) = to_device(e.position);
                    if e.pressed_button == Some(MouseButton::Left) {
                        ctl.touch(TouchAction::Move, x, y, fw, fh);
                    } else {
                        // The button was released somewhere we didn't see (e.g. outside the window).
                        ctl.touch(TouchAction::Up, x, y, fw, fh);
                        finger_down.set(None);
                    }
                });
            }
            {
                let (ctl, finger_down) = (ctl.clone(), finger_down.clone());
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, _| {
                    if phase == DispatchPhase::Bubble
                        && e.button == MouseButton::Left
                        && finger_down.get() == Some(display)
                    {
                        let (x, y) = to_device(e.position);
                        ctl.touch(TouchAction::Up, x, y, fw, fh);
                        finger_down.set(None);
                    }
                });
            }
            window.on_mouse_event(move |e: &ScrollWheelEvent, phase, window, _| {
                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                    return;
                }
                // Android expects wheel notches; treat ~50px of smooth scrolling as one notch.
                let (h, v) = match e.delta {
                    ScrollDelta::Lines(d) => (d.x, d.y),
                    ScrollDelta::Pixels(d) => (f32::from(d.x) / 50.0, f32::from(d.y) / 50.0),
                };
                let (x, y) = to_device(e.position);
                ctl.scroll(x, y, fw, fh, h, v);
            });
        },
    )
    .size_full()
}

/// Back / Home / Recents and hardware buttons under the screen. `target` names the screen they
/// act on when there are several.
fn nav_bar(ctl: Option<Controller>, target: Option<SharedString>) -> impl IntoElement {
    type Action = fn(&Controller);
    let buttons: [(&'static str, &'static str, Action); 6] = [
        ("nav-back", "Back", |c| c.back()),
        ("nav-home", "Home", |c| c.press_key(keycode::HOME, 0)),
        ("nav-recents", "Recents", |c| c.press_key(keycode::APP_SWITCH, 0)),
        ("nav-vol-down", "Vol −", |c| c.press_key(keycode::VOLUME_DOWN, 0)),
        ("nav-vol-up", "Vol +", |c| c.press_key(keycode::VOLUME_UP, 0)),
        ("nav-power", "Power", |c| c.press_key(keycode::POWER, 0)),
    ];
    let enabled = ctl.is_some();
    let hint: SharedString = match (enabled, target) {
        (false, _) => "View only".into(),
        (true, None) => "Click the screen to use it and type · right-click = Back · middle-click = Home".into(),
        (true, Some(target)) => {
            format!("Buttons and typing go to {target} · click a screen to switch · right-click = Back").into()
        }
    };

    div()
        .flex()
        .flex_col()
        .flex_none()
        .items_center()
        .gap_1()
        .pb_3()
        .child(div().flex().gap_2().children(buttons.into_iter().map(|(id, label, action)| {
            let ctl = ctl.clone();
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_md()
                .text_sm()
                .text_color(rgb(TEXT))
                .bg(rgb(PANEL))
                .border_1()
                .border_color(rgb(BORDER))
                .when(!enabled, |el| el.opacity(0.4))
                .when_some(ctl, |el, ctl| {
                    el.cursor_pointer().hover(|s| s.bg(rgb(PANEL_HOVER))).on_click(move |_, _, _| action(&ctl))
                })
                .child(label)
        })))
        .child(div().text_xs().text_color(rgb(MUTED)).child(hint))
}

/// Map a window position to device pixels, clamping to the frame.
fn map_point(pos: Point<Pixels>, target: Bounds<Pixels>, fw: u32, fh: u32) -> (u32, u32) {
    let rel_x = f32::from(pos.x - target.origin.x) / f32::from(target.size.width);
    let rel_y = f32::from(pos.y - target.origin.y) / f32::from(target.size.height);
    let x = (rel_x.clamp(0.0, 1.0) * fw as f32) as u32;
    let y = (rel_y.clamp(0.0, 1.0) * fh as f32) as u32;
    (x.min(fw.saturating_sub(1)), y.min(fh.saturating_sub(1)))
}

/// Turn a core frame (already BGRA, which is what GPUI expects) into a GPUI image.
pub fn to_render_image(frame: Frame) -> RenderImage {
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, frame.data)
        .expect("frame buffer size matches dimensions");
    RenderImage::new(vec![image::Frame::new(buffer)])
}

/// Largest rectangle with the image's aspect ratio that fits in `bounds`, centered.
fn fit_contain(bounds: Bounds<Pixels>, image: Size<DevicePixels>) -> Bounds<Pixels> {
    let (iw, ih) = (image.width.0 as f32, image.height.0 as f32);
    let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    if iw <= 0. || ih <= 0. {
        return bounds;
    }
    let scale = (bw / iw).min(bh / ih);
    let (w, h) = (iw * scale, ih * scale);
    let origin = bounds.origin + point(px((bw - w) / 2.), px((bh - h) / 2.));
    Bounds::new(origin, size(px(w), px(h)))
}
