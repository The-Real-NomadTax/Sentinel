use std::{
    cell::Cell,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, AppContext, Bounds, ClickEvent, Context, Entity, ExternalPaths, FocusHandle, IntoElement,
    ParentElement, PathPromptOptions, Render, RenderImage, SharedString, Styled, TitlebarOptions,
    Window, WindowBounds, WindowHandle, WindowOptions, div, prelude::*, px, rgb, size,
};
use sentinel_core::{
    Device, DeviceInfo, DeviceState, DisplayInfo, Mirror, MirrorConfig, MirrorStatus, PixelFormat, adb, device_info,
    list_displays, media,
};

use crate::{
    apps::AppsPanel,
    dashboard,
    popout::PopoutWindow,
    screen::{self, ScreenState, ScreenView},
    theme::*,
};

const FRAME_POLL: Duration = Duration::from_millis(8);
const DEVICE_POLL: Duration = Duration::from_secs(2);
const INFO_POLL: Duration = Duration::from_secs(5);
const SIDEBAR_WIDTH: f32 = 280.;
/// A replaced video frame is freed once the windows have rendered this many more times…
const RETIRE_AFTER_RENDERS: u64 = 4;
/// …and this long has passed, or after `RETIRE_MAX_AGE` regardless (no window is drawing).
const RETIRE_MIN_AGE: Duration = Duration::from_millis(50);
const RETIRE_MAX_AGE: Duration = Duration::from_millis(500);
/// Approximate height of the Dashboard/Screen/Apps tab bar.
const TAB_BAR_HEIGHT: f32 = 38.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Screen,
    Apps,
}

enum InstallState {
    Running,
    Done,
    Failed(String),
}

/// Result of the last screenshot/recording, shown under the buttons.
enum MediaNotice {
    Busy(&'static str),
    Saved { what: &'static str, path: PathBuf },
    Failed(String),
}

struct InstallJob {
    file_name: String,
    state: InstallState,
}

/// Mirroring of one of the device's screens.
struct Session {
    mirror: Mirror,
    image: Option<Arc<RenderImage>>,
    /// The session has stopped or failed, and that has been handled.
    ended: bool,
}

pub struct SentinelApp {
    devices: Vec<Device>,
    device_error: Option<String>,
    selected: Option<String>,
    /// The selected device's screens (empty until listed, or if listing failed: then only the
    /// main screen is offered).
    displays: Vec<DisplayInfo>,
    /// Device whose screens are in `displays` (or being listed).
    displays_for: Option<String>,
    displays_in_flight: bool,
    /// Screens the user chose to show; `None` = all of them.
    shown_displays: Option<Vec<u32>>,
    /// One per shown screen while mirroring, in display order.
    sessions: Vec<Session>,
    /// Keyboard focus for sending typing to the phone.
    screen_focus: FocusHandle,
    finger_down: Rc<Cell<Option<u32>>>,
    /// The screen typing and the buttons under the screens go to.
    active_display: Rc<Cell<u32>>,
    /// The pop-out screen window, while the screen is popped out.
    popout: Option<WindowHandle<PopoutWindow>>,
    /// A pop-out window has been requested but not opened yet.
    popout_opening: bool,
    installs: Vec<InstallJob>,
    /// The Apps tab (installed apps and APK export).
    apps: Entity<AppsPanel>,
    tab: Tab,
    /// Dashboard data for the selected device.
    info: Option<DeviceInfo>,
    info_error: Option<String>,
    info_in_flight: bool,
    /// Start mirroring as soon as a device is available (`--mirror` flag).
    auto_mirror: bool,
    media_notice: Option<MediaNotice>,
    screenshot_in_flight: bool,
    /// Record was pressed before the mirror was streaming; start as soon as it is.
    record_when_ready: bool,
    /// Last repaint for the recording timer.
    last_tick: Instant,
    /// Video frames no longer shown, waiting until the GPU is surely done drawing them. GPUI
    /// destroys an image's texture immediately, and destroying one that a frame still in
    /// flight uses hangs the GPU (seen on NVIDIA: the window freezes for good).
    retired_images: Vec<(Arc<RenderImage>, u64, Instant)>,
    /// Renders of any window showing the screens, to tell when retired frames are safe to free.
    render_count: Cell<u64>,
    _quit_subscription: gpui::Subscription,
}

impl SentinelApp {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::spawn_device_poller(cx);
        Self::spawn_frame_poller(cx);
        Self::spawn_info_poller(cx);
        // Stop the stream on quit so the phone-side server and the adb port forward are cleaned up.
        let quit = cx.on_app_quit(|this, _| {
            let sessions = std::mem::take(&mut this.sessions);
            async move { drop(sessions) }
        });
        Self {
            devices: Vec::new(),
            device_error: None,
            selected: None,
            displays: Vec::new(),
            displays_for: None,
            displays_in_flight: false,
            shown_displays: None,
            sessions: Vec::new(),
            screen_focus: cx.focus_handle(),
            finger_down: Rc::new(Cell::new(None)),
            active_display: Rc::new(Cell::new(0)),
            popout: None,
            popout_opening: false,
            installs: Vec::new(),
            apps: cx.new(AppsPanel::new),
            tab: Tab::Dashboard,
            info: None,
            info_error: None,
            info_in_flight: false,
            auto_mirror: std::env::args().any(|a| a == "--mirror"),
            media_notice: None,
            screenshot_in_flight: false,
            record_when_ready: false,
            last_tick: Instant::now(),
            retired_images: Vec::new(),
            render_count: Cell::new(0),
            _quit_subscription: quit,
        }
    }

    /// Everything a window needs to draw the mirrored screens.
    pub fn screen_state(&self) -> ScreenState {
        let screens: Vec<ScreenView> = self
            .sessions
            .iter()
            .map(|session| {
                let id = session.mirror.display_id();
                let info = self.displays.iter().find(|d| d.id == id);
                let native_size = info.map(|d| (d.width, d.height)).unwrap_or((1080, 1920));
                ScreenView {
                    display_id: id,
                    label: DisplayInfo::label(&self.displays, id).into(),
                    native_size,
                    image: session.image.clone(),
                    status: session.mirror.status(),
                    controller: session.mirror.controller(),
                }
            })
            .collect();
        // Typing goes to a screen that's actually shown.
        if !screens.iter().any(|s| s.display_id == self.active_display.get())
            && let Some(first) = screens.first()
        {
            self.active_display.set(first.display_id);
        }
        ScreenState {
            screens,
            has_device: self.selected.is_some(),
            focus: self.screen_focus.clone(),
            finger_down: self.finger_down.clone(),
            active: self.active_display.clone(),
        }
    }

    fn mirroring(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// Ids of the screens to mirror: the user's choice, or every screen.
    fn effective_displays(&self) -> Vec<u32> {
        if self.displays.is_empty() {
            return vec![0];
        }
        let all = self.displays.iter().map(|d| d.id);
        let chosen: Vec<u32> = match &self.shown_displays {
            Some(shown) => all.filter(|id| shown.contains(id)).collect(),
            None => all.collect(),
        };
        if chosen.is_empty() { vec![self.displays[0].id] } else { chosen }
    }

    // ---- background loops -------------------------------------------------------------

    fn spawn_device_poller(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let result = cx.background_executor().spawn(async { adb::list_devices() }).await;
                let alive = this.update(cx, |this, cx| {
                    this.set_devices(result, cx);
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(DEVICE_POLL).await;
            }
        })
        .detach();
    }

    fn spawn_frame_poller(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(FRAME_POLL).await;
                let alive = this.update(cx, |this, cx| this.pull_frame(cx));
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn spawn_info_poller(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(INFO_POLL).await;
                if this.update(cx, |this, cx| this.refresh_info(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Fetch dashboard data for the selected device in the background.
    fn refresh_info(&mut self, cx: &mut Context<Self>) {
        let ready = self.selected.as_ref().filter(|s| self.devices.iter().any(|d| &&d.serial == s && d.is_ready()));
        let Some(serial) = ready.cloned() else { return };
        if self.info_in_flight {
            return;
        }
        self.info_in_flight = true;
        cx.spawn(async move |this, cx| {
            let fetch_serial = serial.clone();
            let result = cx.background_executor().spawn(async move { device_info(&fetch_serial) }).await;
            this.update(cx, |this, cx| {
                this.info_in_flight = false;
                // Ignore results for a device that's no longer selected.
                if this.selected.as_deref() != Some(serial.as_str()) {
                    return;
                }
                match result {
                    Ok(info) => {
                        this.info = Some(info);
                        this.info_error = None;
                    }
                    Err(err) => this.info_error = Some(format!("{err:#}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_devices(&mut self, result: anyhow::Result<Vec<Device>>, cx: &mut Context<Self>) {
        match result {
            Ok(devices) => {
                self.device_error = None;
                // Keep the selection if the device is still there; otherwise pick the first ready one.
                let still_there =
                    self.selected.as_ref().is_some_and(|s| devices.iter().any(|d| &d.serial == s));
                if !still_there {
                    self.selected = devices.iter().find(|d| d.is_ready()).map(|d| d.serial.clone());
                    self.info = None;
                    self.info_error = None;
                }
                let fetch_now = self.info.is_none() && self.info_error.is_none();
                if self.auto_mirror && !self.mirroring() && let Some(serial) = self.selected.clone() {
                    self.auto_mirror = false;
                    self.start_mirror(serial, cx);
                    self.tab = Tab::Screen;
                }
                if self.devices != devices {
                    self.devices = devices;
                    cx.notify();
                }
                if fetch_now {
                    self.refresh_info(cx);
                }
                self.sync_apps_device(cx);
                if self.displays_for != self.selected {
                    self.refresh_displays(cx);
                }
            }
            Err(err) => {
                self.device_error = Some(format!("{err:#}"));
                cx.notify();
            }
        }
    }

    fn pull_frame(&mut self, cx: &mut Context<Self>) {
        self.try_start_recording(cx);
        if self.is_recording() && self.last_tick.elapsed() >= Duration::from_millis(500) {
            // Keep the recording timer moving even when the screen is static.
            self.last_tick = Instant::now();
            cx.notify();
        }
        let mut finished = Vec::new();
        let mut retired = Vec::new();
        for session in &mut self.sessions {
            if let Some(frame) = session.mirror.take_frame() {
                let image = Arc::new(screen::to_render_image(frame));
                if let Some(old) = session.image.replace(image) {
                    retired.push(old);
                }
                cx.notify();
            } else if !session.ended
                && !matches!(session.mirror.status(), MirrorStatus::Streaming { .. } | MirrorStatus::Starting)
            {
                // The session ended (e.g. phone unplugged): report any recording it finished,
                // and repaint once so a failure/stop message shows up.
                session.ended = true;
                finished.extend(session.mirror.stop_recording());
                cx.notify();
            }
        }
        for image in retired {
            self.retire_image(image);
        }
        self.free_retired_images(cx);
        if !finished.is_empty() {
            self.report_recordings(finished, cx);
        }
    }

    /// A window that draws the screens is rendering a new frame.
    pub fn note_render(&self) {
        self.render_count.set(self.render_count.get() + 1);
    }

    /// Stop showing `image`; its GPU texture is freed later by [`Self::free_retired_images`].
    fn retire_image(&mut self, image: Arc<RenderImage>) {
        self.retired_images.push((image, self.render_count.get(), Instant::now()));
    }

    /// Free the GPU textures of retired frames that no frame in flight can still be drawing.
    /// GPUI waits for the previous frame's GPU work before drawing the next, so a few renders
    /// after an image was replaced, nothing uses it any more. Without freeing, every frame
    /// would leak a texture.
    fn free_retired_images(&mut self, cx: &mut Context<Self>) {
        let renders = self.render_count.get();
        let now = Instant::now();
        let (free, keep): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.retired_images).into_iter().partition(|(_, retired_at, when)| {
                let age = now - *when;
                (renders >= retired_at + RETIRE_AFTER_RENDERS && age >= RETIRE_MIN_AGE) || age >= RETIRE_MAX_AGE
            });
        self.retired_images = keep;
        for (image, _, _) in free {
            cx.drop_image(image, None);
        }
    }

    // ---- actions ----------------------------------------------------------------------

    fn select_device(&mut self, serial: String, cx: &mut Context<Self>) {
        if self.selected.as_deref() != Some(serial.as_str()) {
            self.stop_mirror(cx);
            self.selected = Some(serial);
            self.info = None;
            self.info_error = None;
            self.refresh_info(cx);
            self.sync_apps_device(cx);
            self.refresh_displays(cx);
            cx.notify();
        }
    }

    /// List the selected device's screens in the background, then update the mirrored ones.
    fn refresh_displays(&mut self, cx: &mut Context<Self>) {
        if self.displays_for != self.selected {
            // Another device: forget the old one's screens and the user's choice of them.
            self.displays.clear();
            self.shown_displays = None;
            self.displays_for = self.selected.clone();
        }
        let ready = self.selected.as_ref().filter(|s| self.devices.iter().any(|d| &&d.serial == s && d.is_ready()));
        let Some(serial) = ready.cloned() else {
            // Not ready yet: try again once it is.
            self.displays_for = None;
            return;
        };
        if self.displays_in_flight {
            return;
        }
        self.displays_in_flight = true;
        cx.spawn(async move |this, cx| {
            let fetch_serial = serial.clone();
            let result = cx.background_executor().spawn(async move { list_displays(&fetch_serial) }).await;
            this.update(cx, |this, cx| {
                this.displays_in_flight = false;
                if this.selected.as_deref() != Some(serial.as_str()) {
                    // The selection changed meanwhile; list the new device's screens instead.
                    this.refresh_displays(cx);
                    return;
                }
                match result {
                    Ok(displays) => {
                        if this.displays != displays {
                            this.displays = displays;
                            this.sync_sessions(cx);
                            cx.notify();
                        }
                    }
                    // Without a list, the main screen is all we offer.
                    Err(err) => eprintln!("couldn't list displays: {err:#}"),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Show or hide one of the device's screens (at least one stays shown).
    fn toggle_display(&mut self, id: u32, cx: &mut Context<Self>) {
        let mut shown = self.effective_displays();
        if let Some(ix) = shown.iter().position(|d| *d == id) {
            if shown.len() == 1 {
                return;
            }
            shown.remove(ix);
        } else {
            shown.push(id);
            self.active_display.set(id);
        }
        self.shown_displays = Some(shown);
        self.sync_sessions(cx);
        cx.notify();
    }

    /// While mirroring, start and stop sessions so exactly the shown screens are mirrored.
    fn sync_sessions(&mut self, cx: &mut Context<Self>) {
        if !self.mirroring() {
            return;
        }
        let Some(serial) = self.sessions.first().map(|s| s.mirror.serial().to_string()) else { return };
        let wanted = self.effective_displays();
        let mut old: Vec<Session> = std::mem::take(&mut self.sessions);
        for id in wanted {
            match old.iter().position(|s| s.mirror.display_id() == id) {
                Some(ix) => self.sessions.push(old.remove(ix)),
                None => self.sessions.push(Self::start_session(&serial, id)),
            }
        }
        // Screens no longer shown: finish their recordings, then stop them off the UI thread.
        let finished: Vec<_> = old.iter().filter_map(|s| s.mirror.stop_recording()).collect();
        for session in old {
            self.drop_session(session, cx);
        }
        if !finished.is_empty() {
            self.report_recordings(finished, cx);
        }
    }

    fn start_session(serial: &str, display_id: u32) -> Session {
        // GPUI textures are BGRA, so ask core to convert while decoding.
        let config = MirrorConfig { pixel_format: PixelFormat::Bgra8, display_id, ..Default::default() };
        Session { mirror: Mirror::start(serial, config), image: None, ended: false }
    }

    fn drop_session(&mut self, session: Session, cx: &mut Context<Self>) {
        if let Some(old) = session.image {
            self.retire_image(old);
        }
        let mirror = session.mirror;
        // Stopping joins the decode thread; do it off the UI thread.
        cx.background_executor().spawn(async move { drop(mirror) }).detach();
    }

    /// Tell the Apps tab which device to list (only once it's ready to talk to).
    fn sync_apps_device(&mut self, cx: &mut Context<Self>) {
        let ready = self.selected.clone().filter(|s| self.devices.iter().any(|d| &d.serial == s && d.is_ready()));
        self.apps.update(cx, |apps, cx| apps.set_device(ready, cx));
    }

    fn show_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == Tab::Apps {
            // Typing goes straight into the search box.
            let focus = self.apps.read(cx).search_focus.clone();
            window.focus(&focus);
        }
        cx.notify();
    }

    fn toggle_mirror(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.mirroring() {
            self.stop_mirror(cx);
        } else if let Some(serial) = self.selected.clone() {
            self.start_mirror(serial, cx);
            self.tab = Tab::Screen;
        }
        cx.notify();
    }

    fn start_mirror(&mut self, serial: String, cx: &mut Context<Self>) {
        self.sessions = self.effective_displays().into_iter().map(|id| Self::start_session(&serial, id)).collect();
        // Pick up screens that were switched on or connected since they were last listed.
        self.refresh_displays(cx);
    }

    fn stop_mirror(&mut self, cx: &mut Context<Self>) {
        self.record_when_ready = false;
        self.stop_recording(cx);
        self.pop_in(cx);
        for session in std::mem::take(&mut self.sessions) {
            self.drop_session(session, cx);
        }
    }

    /// Name used in screenshot/recording file names; includes the screen on a multi-screen device.
    fn device_label(&self, display_id: u32) -> String {
        let serial = self.selected.clone().unwrap_or_default();
        let model = self
            .devices
            .iter()
            .find(|d| d.serial == serial)
            .and_then(|d| d.model.clone())
            .unwrap_or(serial);
        if self.displays.len() > 1 {
            format!("{model}_{}", DisplayInfo::label(&self.displays, display_id))
        } else {
            model
        }
    }

    /// Save full-resolution screenshots of the shown screens on this computer (works without
    /// mirroring).
    fn take_screenshot(&mut self, cx: &mut Context<Self>) {
        let Some(serial) = self.selected.clone() else { return };
        if self.screenshot_in_flight {
            return;
        }
        self.screenshot_in_flight = true;
        self.media_notice = Some(MediaNotice::Busy("Taking screenshot…"));
        let targets: Vec<(Option<u64>, String)> = self
            .effective_displays()
            .into_iter()
            .map(|id| {
                let physical = self.displays.iter().find(|d| d.id == id).and_then(|d| d.physical_id);
                (physical.filter(|_| self.displays.len() > 1), self.device_label(id))
            })
            .collect();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    targets
                        .iter()
                        .map(|(physical, name)| media::save_screenshot(&serial, *physical, name))
                        .collect::<anyhow::Result<Vec<_>>>()
                })
                .await;
            this.update(cx, |this, cx| {
                this.screenshot_in_flight = false;
                this.media_notice = Some(match result {
                    Ok(paths) => MediaNotice::Saved {
                        what: if paths.len() > 1 { "Screenshots" } else { "Screenshot" },
                        path: paths[0].clone(),
                    },
                    Err(err) => MediaNotice::Failed(format!("Screenshot failed: {err:#}")),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn is_recording(&self) -> bool {
        self.sessions.iter().any(|s| s.mirror.recording_status().is_some())
    }

    fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        if self.is_recording() {
            self.stop_recording(cx);
            return;
        }
        if self.record_when_ready {
            // Pressed again while waiting for the mirror: cancel.
            self.record_when_ready = false;
            cx.notify();
            return;
        }
        let Some(serial) = self.selected.clone() else { return };
        if !self.mirroring() {
            self.start_mirror(serial, cx);
            self.tab = Tab::Screen;
        }
        self.record_when_ready = true;
        self.media_notice = None;
        self.try_start_recording(cx);
        cx.notify();
    }

    /// Start recording each screen as soon as it's streaming (each to its own file).
    fn try_start_recording(&mut self, cx: &mut Context<Self>) {
        if !self.record_when_ready {
            return;
        }
        let mut waiting = false;
        for session in &self.sessions {
            let mirror = &session.mirror;
            match mirror.status() {
                MirrorStatus::Starting => waiting = true,
                MirrorStatus::Streaming { .. } if mirror.recording_status().is_none() => {
                    let path = media::default_recording_path(&self.device_label(mirror.display_id()));
                    if let Err(err) = mirror.start_recording(path) {
                        self.media_notice = Some(MediaNotice::Failed(format!("Couldn't start recording: {err:#}")));
                    }
                    self.last_tick = Instant::now();
                    cx.notify();
                }
                _ => {}
            }
        }
        if !waiting {
            self.record_when_ready = false;
        }
    }

    /// Stop recording (if any) and finish the files.
    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        let results: Vec<_> = self.sessions.iter().filter_map(|s| s.mirror.stop_recording()).collect();
        if !results.is_empty() {
            self.report_recordings(results, cx);
        }
    }

    /// Show the outcome of finished recordings (one result per screen).
    fn report_recordings(&mut self, results: Vec<anyhow::Result<Vec<PathBuf>>>, cx: &mut Context<Self>) {
        let mut files = Vec::new();
        for result in results {
            match result {
                Ok(f) => files.extend(f),
                Err(err) => {
                    self.media_notice = Some(MediaNotice::Failed(format!("{err:#}")));
                    cx.notify();
                    return;
                }
            }
        }
        self.media_notice = Some(match files.first() {
            None => MediaNotice::Failed("Nothing was recorded: no video arrived".into()),
            Some(first) => MediaNotice::Saved {
                what: if files.len() > 1 { "Recordings" } else { "Recording" },
                path: first.clone(),
            },
        });
        cx.notify();
    }

    fn render_media(&self, cx: &mut Context<Self>) -> AnyElement {
        let has_device = self.selected.as_ref().is_some_and(|s| self.devices.iter().any(|d| &d.serial == s && d.is_ready()));
        let statuses: Vec<_> = self.sessions.iter().filter_map(|s| s.mirror.recording_status()).collect();
        let recording = statuses.first().cloned();
        let record_label: SharedString = match (&recording, self.record_when_ready) {
            (Some(status), _) => {
                let secs = status.duration.as_secs();
                format!("Stop  {}:{:02}", secs / 60, secs % 60).into()
            }
            (None, true) => "Starting…".into(),
            (None, false) => "Record".into(),
        };
        let record_color = if recording.is_some() || self.record_when_ready { RECORD } else { PANEL_HOVER };

        let status_line: Option<AnyElement> = if let Some(status) = &recording {
            let file = status.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let text = match (&status.error, status.waiting_for_key_frame) {
                (Some(err), _) => format!("Recording error: {err}"),
                (None, true) => "Waiting for the first frame…".into(),
                (None, false) if statuses.len() > 1 => format!("● REC  {} screens", statuses.len()),
                (None, false) => format!("● REC  {file}"),
            };
            let color = if status.error.is_some() { ERR } else { RECORD };
            Some(div().text_xs().text_color(rgb(color)).truncate().child(text).into_any_element())
        } else {
            match &self.media_notice {
                None => None,
                Some(MediaNotice::Busy(msg)) => Some(div().text_xs().text_color(rgb(MUTED)).child(*msg).into_any_element()),
                Some(MediaNotice::Failed(msg)) => {
                    Some(div().text_xs().text_color(rgb(ERR)).child(msg.clone()).into_any_element())
                }
                Some(MediaNotice::Saved { what, path }) => {
                    let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let reveal = path.clone();
                    Some(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .text_xs()
                            .child(div().text_color(rgb(OK)).child(format!("{what} saved")))
                            .child(div().text_color(rgb(MUTED)).truncate().child(file))
                            .child(
                                div()
                                    .id("reveal-media")
                                    .text_color(rgb(ACCENT))
                                    .cursor_pointer()
                                    .hover(|s| s.underline())
                                    .on_click(move |_, _, cx| cx.reveal_path(&reveal))
                                    .child("Show in folder"),
                            )
                            .into_any_element(),
                    )
                }
            }
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1().child(button(
                        "screenshot",
                        if self.screenshot_in_flight { "Capturing…" } else { "Screenshot" },
                        has_device && !self.screenshot_in_flight,
                        true,
                        cx.listener(|this, _, _, cx| this.take_screenshot(cx)),
                    )))
                    .child(div().flex_1().child(colored_button(
                        "record",
                        record_label,
                        has_device,
                        record_color,
                        cx.listener(|this, _, _, cx| this.toggle_recording(cx)),
                    ))),
            )
            .children(status_line)
            .into_any_element()
    }

    /// Move the screen into its own window. The main window keeps running.
    fn pop_out(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.popout {
            // Already out: just bring it to the front.
            handle.update(cx, |_, window, _| window.activate_window()).ok();
            return;
        }
        if self.popout_opening {
            return;
        }
        let state = self.screen_state();
        // Room for every shown screen; the header bar adds about 45px.
        let mut window_size = state.preferred_size(900.);
        window_size.height += px(45.);
        let title = match state.device_name() {
            Some(name) => format!("{name} - Sentinel"),
            None => "Screen - Sentinel".into(),
        };
        let bounds = Bounds::centered(None, window_size, cx);
        let app = cx.entity();
        let weak_app = app.downgrade();
        self.popout_opening = true;

        // `open_window` renders the new window immediately, and the pop-out reads this entity
        // while rendering. We're inside this entity's update right now, so open it afterwards.
        cx.defer(move |cx| {
            let result = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions { title: Some(title.into()), ..Default::default() }),
                    app_id: Some("sentinel".into()),
                    ..Default::default()
                },
                {
                    let app = app.clone();
                    move |window, cx| {
                        // Closing the window with the window manager's close button counts as popping back in.
                        window.on_window_should_close(cx, move |_, cx| {
                            weak_app.update(cx, |app, cx| app.popout_closed(cx)).ok();
                            true
                        });
                        cx.new(|cx| PopoutWindow::new(app, cx))
                    }
                },
            );
            app.update(cx, |this, cx| {
                this.popout_opening = false;
                match result {
                    Ok(handle) => this.popout = Some(handle),
                    Err(err) => eprintln!("failed to open pop-out window: {err:#}"),
                }
                cx.notify();
            });
        });
    }

    /// Close the pop-out window (if any) and show the screen in the main window again.
    /// Must not be called from inside the pop-out window itself; that uses [`Self::popout_closed`].
    fn pop_in(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.popout.take() {
            handle.update(cx, |_, window, _| window.remove_window()).ok();
            cx.notify();
        }
    }

    /// The pop-out window closed itself (its button, or the window manager).
    pub fn popout_closed(&mut self, cx: &mut Context<Self>) {
        self.popout = None;
        cx.notify();
    }

    fn pick_apks(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Install".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                this.update(cx, |this, cx| this.install(paths, cx)).ok();
            }
        })
        .detach();
    }

    fn install(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(serial) = self.selected.clone() else { return };
        for path in paths {
            let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if path.is_dir() {
                // A folder of split APKs, e.g. one exported from the Apps tab.
                self.install_split(serial.clone(), path, file_name, cx);
                continue;
            }
            if !file_name.to_lowercase().ends_with(".apk") {
                self.installs.push(InstallJob {
                    file_name,
                    state: InstallState::Failed("not an .apk file".into()),
                });
                continue;
            }
            let ix = self.installs.len();
            self.installs.push(InstallJob { file_name, state: InstallState::Running });

            let serial = serial.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { adb::install_apk(&serial, &path) })
                    .await;
                this.update(cx, |this, cx| {
                    this.installs[ix].state = match result {
                        Ok(_) => InstallState::Done,
                        Err(err) => InstallState::Failed(format!("{err:#}")),
                    };
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    fn install_split(&mut self, serial: String, dir: PathBuf, file_name: String, cx: &mut Context<Self>) {
        let ix = self.installs.len();
        self.installs.push(InstallJob { file_name: format!("{file_name}/"), state: InstallState::Running });
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let apks = adb::apks_in_dir(&dir)?;
                    if apks.is_empty() {
                        anyhow::bail!("no .apk files in this folder");
                    }
                    adb::install_apks(&serial, &apks)
                })
                .await;
            this.update(cx, |this, cx| {
                this.installs[ix].state = match result {
                    Ok(_) => InstallState::Done,
                    Err(err) => InstallState::Failed(format!("{err:#}")),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- rendering --------------------------------------------------------------------

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_device = self.selected.is_some();
        let mirroring = self.mirroring();
        let popped_out = self.popout.is_some();
        let media = self.render_media(cx);
        let display_picker = self.render_display_picker(cx);

        let mut devices = div().flex().flex_col().gap_1();
        if let Some(err) = &self.device_error {
            devices = devices.child(div().text_xs().text_color(rgb(ERR)).child(err.clone()));
        } else if self.devices.is_empty() {
            devices = devices.child(
                div().text_sm().text_color(rgb(MUTED)).child("No devices. Plug in a phone with USB debugging on."),
            );
        }
        for (ix, device) in self.devices.iter().enumerate() {
            let selected = self.selected.as_deref() == Some(device.serial.as_str());
            let (dot, note) = match &device.state {
                DeviceState::Device => (OK, None),
                DeviceState::Unauthorized => (WARN, Some("Accept the debugging prompt on the phone")),
                DeviceState::Offline => (ERR, Some("Offline")),
                DeviceState::Other(_) => (WARN, None),
            };
            let serial = device.serial.clone();
            let ready = device.is_ready();
            devices = devices.child(
                div()
                    .id(("device", ix))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(if selected { ACCENT } else { BORDER }))
                    .bg(rgb(if selected { PANEL_HOVER } else { PANEL }))
                    .when(ready, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(rgb(PANEL_HOVER)))
                            .on_click(cx.listener(move |this, _, _, cx| this.select_device(serial.clone(), cx)))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().size_2().rounded_full().bg(rgb(dot)))
                            .child(div().text_sm().child(device.model.clone().unwrap_or_else(|| device.serial.clone()))),
                    )
                    .child(div().text_xs().text_color(rgb(MUTED)).child(device.serial.clone()))
                    .children(note.map(|n| div().text_xs().text_color(rgb(WARN)).child(n))),
            );
        }

        let installs = self.installs.iter().rev().take(8).map(|job| {
            let (color, label): (u32, SharedString) = match &job.state {
                InstallState::Running => (MUTED, "Installing…".into()),
                InstallState::Done => (OK, "Installed".into()),
                InstallState::Failed(e) => (ERR, e.clone().into()),
            };
            div()
                .flex()
                .flex_col()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(rgb(PANEL))
                .child(div().text_xs().truncate().child(job.file_name.clone()))
                .child(div().text_xs().text_color(rgb(color)).child(label))
        });

        div()
            .flex()
            .flex_col()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .gap_4()
            .p_4()
            .bg(rgb(SIDEBAR))
            .border_r_1()
            .border_color(rgb(BORDER))
            .child(div().text_xl().font_weight(gpui::FontWeight::BOLD).child("Sentinel"))
            .child(section_label("Devices"))
            .child(devices)
            .child(section_label("Screen"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(display_picker)
                    .child(button(
                        "mirror",
                        if mirroring { "Stop mirroring" } else { "Start mirroring" },
                        has_device,
                        mirroring,
                        cx.listener(Self::toggle_mirror),
                    ))
                    .child(button(
                        "pop-toggle",
                        if popped_out { "Pop back in" } else { "Pop out screen" },
                        mirroring,
                        true,
                        cx.listener(|this, _, _, cx| {
                            if this.popout.is_some() { this.pop_in(cx) } else { this.pop_out(cx) }
                        }),
                    ))
                    .child(media),
            )
            .child(section_label("Apps"))
            .child(button("install", "Install APK…", has_device, false, cx.listener(Self::pick_apks)))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("…or drop .apk files (or a folder of split APKs) anywhere on the window"),
            )
            .child(button(
                "export-apks",
                "Export installed APKs…",
                has_device,
                true,
                cx.listener(|this, _, window, cx| this.show_tab(Tab::Apps, window, cx)),
            ))
            .child(div().flex().flex_col().gap_1().children(installs))
    }

    /// Chips to choose which screens to show, on a device with more than one.
    fn render_display_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.displays.len() < 2 {
            return None;
        }
        let shown = self.effective_displays();
        let chips = self.displays.iter().map(|d| {
            let on = shown.contains(&d.id);
            let id = d.id;
            let detail = format!("{}×{}{}", d.width, d.height, if d.off { " · off" } else { "" });
            div()
                .id(("display", d.id as usize))
                .flex_1()
                .min_w(px(100.))
                .flex()
                .flex_col()
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(rgb(if on { ACCENT } else { BORDER }))
                .bg(rgb(if on { PANEL_HOVER } else { PANEL }))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(PANEL_HOVER)))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_display(id, cx)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_sm()
                        .child(div().size_2().rounded_full().bg(rgb(if on { ACCENT } else { BORDER })))
                        .child(DisplayInfo::label(&self.displays, d.id)),
                )
                .child(div().text_xs().text_color(rgb(MUTED)).child(detail))
        });
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().text_color(rgb(MUTED)).child("Screens to show"))
                .child(div().flex().flex_wrap().gap_2().children(chips))
                .into_any_element(),
        )
    }

    fn render_main_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tab = |id: &'static str, label: &'static str, which: Tab, cx: &mut Context<Self>| {
            let active = self.tab == which;
            div()
                .id(id)
                .px_4()
                .py_2()
                .text_sm()
                .border_b_2()
                .border_color(rgb(if active { ACCENT } else { BG }))
                .text_color(rgb(if active { TEXT } else { MUTED }))
                .cursor_pointer()
                .hover(|s| s.text_color(rgb(TEXT)))
                .on_click(cx.listener(move |this, _, window, cx| this.show_tab(which, window, cx)))
                .child(label)
        };
        let tabs = div()
            .flex()
            .flex_none()
            .px_4()
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(tab("tab-dashboard", "Dashboard", Tab::Dashboard, cx))
            .child(tab("tab-screen", "Screen", Tab::Screen, cx))
            .child(tab("tab-apps", "Apps", Tab::Apps, cx));

        let content = match self.tab {
            Tab::Dashboard => dashboard::render(self.info.as_ref(), self.info_error.as_deref(), self.selected.is_some()),
            Tab::Screen => self.render_screen_tab(window, cx),
            Tab::Apps => self.apps.clone().into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(tabs)
            .child(div().flex_1().min_h_0().overflow_hidden().child(content))
            .into_any_element()
    }

    fn render_screen_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.popout.is_none() {
            // The screen area: the window minus the sidebar and the tab bar.
            let mut available = window.viewport_size();
            available.width -= px(SIDEBAR_WIDTH);
            available.height -= px(TAB_BAR_HEIGHT);
            return screen::render(&self.screen_state(), available);
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .items_center()
            .justify_center()
            .text_color(rgb(MUTED))
            .child("The screen is open in its own window")
            .child(
                div().flex().gap_2().child(div().w(px(150.)).child(button(
                    "show-popout",
                    "Show window",
                    true,
                    true,
                    cx.listener(|this, _, _, cx| this.pop_out(cx)),
                )))
                .child(div().w(px(150.)).child(button(
                    "pop-in-main",
                    "Pop back in",
                    true,
                    false,
                    cx.listener(|this, _, _, cx| this.pop_in(cx)),
                ))),
            )
            .into_any_element()
    }
}

impl Render for SentinelApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.note_render();
        div()
            .id("root")
            .flex()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(rgb(DROP_HIGHLIGHT)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.install(paths.paths().to_vec(), cx);
            }))
            .child(self.render_sidebar(cx))
            .child(div().flex_1().min_w_0().h_full().overflow_hidden().child(self.render_main_pane(window, cx)))
    }
}

/// Open the main Sentinel window.
pub fn open_main_window(cx: &mut App) -> WindowHandle<SentinelApp> {
    let bounds = Bounds::centered(None, size(px(1100.), px(760.)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Sentinel".into()), ..Default::default() }),
            app_id: Some("sentinel".into()),
            ..Default::default()
        },
        |_, cx| cx.new(SentinelApp::new),
    )
    .expect("failed to open window")
}
