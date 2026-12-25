//! Native Wayland `wlr-layer-shell-unstable-v1` host for [`cpui`].
//!
//! Runs any [`cpui::App`] directly on a `zwlr_layer_surface_v1` backed by `wl_shm` shared-memory
//! buffers (`memfd_create` with 256-byte row alignment) — completely bypassing `winit` and
//! requiring zero GPU/Vulkan context.
//!
//! Supports dynamic surface lifecycle (`show` / `hide` / `start_hidden`), runtime layout changes
//! (`set_size`, `set_margin`, `set_anchor`, `set_layer`, `set_exclusive_zone`,
//! `set_keyboard_interactivity`, `set_output`), `eventfd`-backed wakeup (`LayerShellHandle::waker`),
//! `HiDPI` & fractional scaling (`wp_fractional_scale_v1` + `wp_viewporter`), cursor shapes
//! (`wp_cursor_shape_v1`), keyboard repeat (`wl_keyboard::repeat_info`), and Wayland clipboard
//! copy/paste (`wl_data_device_manager`).

#[cfg(target_os = "linux")]
mod shm;
#[cfg(target_os = "linux")]
mod wayland;

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use cpui::{FontSet, Theme, Waker};

/// Stacking layer for a `wlr-layer-shell` surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layer {
    /// Behind normal windows (wallpapers).
    Background,
    /// Below normal windows (desktop widgets).
    Bottom,
    /// Above normal windows (bars, docks).
    Top,
    /// Above fullscreen windows (overlays, lockscreens, popups).
    #[default]
    Overlay,
}

/// Edge anchoring bitflags for a `wlr-layer-shell` surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Anchor(u32);

impl Anchor {
    /// No edge anchored.
    pub const EMPTY: Self = Self(0);
    /// Anchored to the top edge of the output.
    pub const TOP: Self = Self(1);
    /// Anchored to the bottom edge of the output.
    pub const BOTTOM: Self = Self(2);
    /// Anchored to the left edge of the output.
    pub const LEFT: Self = Self(4);
    /// Anchored to the right edge of the output.
    pub const RIGHT: Self = Self(8);

    /// Raw protocol bit representation.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns `true` if `other` is contained in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl std::ops::BitOr for Anchor {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Keyboard focus behavior for a `wlr-layer-shell` surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyboardInteractivity {
    /// Never receives keyboard focus.
    None,
    /// Exclusively holds keyboard focus while mapped.
    Exclusive,
    /// Receives keyboard focus on click/demand (good for overlays).
    #[default]
    OnDemand,
}

/// Margins from anchored edges, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Margin {
    /// Top margin in logical pixels.
    pub top: i32,
    /// Right margin in logical pixels.
    pub right: i32,
    /// Bottom margin in logical pixels.
    pub bottom: i32,
    /// Left margin in logical pixels.
    pub left: i32,
}

/// Placement and focus configuration for a `zwlr_layer_surface_v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceConfig {
    /// Stacking layer.
    pub layer: Layer,
    /// Anchored output edges.
    pub anchor: Anchor,
    /// Requested logical width (`0` when anchored to both left and right).
    pub width: u32,
    /// Requested logical height (`0` when anchored to both top and bottom).
    pub height: u32,
    /// Margins from anchored edges.
    pub margin: Margin,
    /// Exclusive zone (`0` respects bars, `-1` ignores exclusive zones for output-relative coords).
    pub exclusive_zone: i32,
    /// Keyboard interactivity mode.
    pub keyboard_interactivity: KeyboardInteractivity,
    /// Optional target Wayland output name (e.g. `"HDMI-A-2"`).
    pub output_name: Option<String>,
}

impl Default for SurfaceConfig {
    fn default() -> Self {
        Self {
            layer: Layer::Overlay,
            anchor: Anchor::TOP | Anchor::RIGHT,
            width: 460,
            height: 640,
            margin: Margin {
                top: 24,
                right: 24,
                bottom: 0,
                left: 0,
            },
            exclusive_zone: 0,
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
            output_name: None,
        }
    }
}

/// Logical and physical geometry of a Wayland output (`wl_output` + `zxdg_output_v1`).
#[derive(Debug, Clone, PartialEq)]
pub struct OutputInfo {
    /// Wayland global registry name for this output.
    pub global_name: u32,
    /// Connector name reported by the compositor (e.g. `"HDMI-A-2"`).
    pub name: Option<String>,
    /// Logical X position in compositor space.
    pub logical_x: i32,
    /// Logical Y position in compositor space.
    pub logical_y: i32,
    /// Logical width in compositor space.
    pub logical_width: i32,
    /// Logical height in compositor space.
    pub logical_height: i32,
    /// Current mode physical width in pixels.
    pub physical_width: i32,
    /// Current mode physical height in pixels.
    pub physical_height: i32,
    /// Effective scale factor (`physical / logical`, falling back to integer `wl_output::scale`).
    pub scale_factor: f64,
}

/// Physical key press received while the layer surface holds Wayland keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPressEvent {
    /// XKB keycode (`raw_evdev + 8`).
    pub keycode: u32,
    /// Layout-resolved XKB keysym for the pressed key.
    pub keysym: u32,
    /// Group-0 level-0 (unshifted Latin/base layout) XKB keysym, falling back to `keysym`.
    pub base_keysym: u32,
    /// Whether Shift is currently held.
    pub shift: bool,
    /// Whether Control is currently held.
    pub ctrl: bool,
    /// Whether Alt is currently held.
    pub alt: bool,
}

/// Callback invoked on raw Wayland `wl_keyboard` key presses.
pub type KeyPressCallback = Arc<dyn Fn(KeyPressEvent) + Send + Sync>;

/// Physical key release received while the layer surface holds Wayland keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyReleaseEvent {
    /// XKB keycode (`evdev + 8`).
    pub keycode: u32,
    /// Resolved XKB keysym for the released key.
    pub keysym: u32,
    /// Shift modifier state at release.
    pub shift: bool,
    /// Control modifier state at release.
    pub ctrl: bool,
    /// Alt modifier state at release.
    pub alt: bool,
}

/// Callback invoked when a key is released while the layer surface has keyboard focus.
pub type KeyReleaseCallback = Arc<dyn Fn(KeyReleaseEvent) + Send + Sync>;

/// Configuration for creating a `wlr-layer-shell` surface.
#[derive(Clone)]
pub struct LayerShellOptions {
    /// Compositor namespace (e.g. `"cpui-overlay"`).
    pub namespace: String,
    /// Stacking layer.
    pub layer: Layer,
    /// Anchored output edges.
    pub anchor: Anchor,
    /// Requested logical width (`0` when anchored to both left and right).
    pub width: u32,
    /// Requested logical height (`0` when anchored to both top and bottom).
    pub height: u32,
    /// Margins from anchored edges.
    pub margin: Margin,
    /// Exclusive zone (`0` respects bars, `-1` ignores exclusive zones for output-relative coords).
    pub exclusive_zone: i32,
    /// Keyboard interactivity mode.
    pub keyboard_interactivity: KeyboardInteractivity,
    /// Optional target Wayland output name (e.g. `"HDMI-A-2"`).
    pub output_name: Option<String>,
    /// Keep per-pixel alpha using `ARGB8888`.
    pub transparent: bool,
    /// Start unmapped until [`LayerShellHandle::show`] or [`LayerShellHandle::show_with`] is called.
    pub start_hidden: bool,
    /// Exit the event loop when the compositor sends `zwlr_layer_surface_v1::closed`.
    /// Set to `false` for daemon overlays that stay alive while unmapped.
    pub exit_on_close: bool,
    /// Optional callback invoked on physical key presses while the surface holds keyboard focus.
    pub on_key_press: Option<KeyPressCallback>,
    /// Optional callback invoked on physical key releases while the surface holds keyboard focus.
    pub on_key_release: Option<KeyReleaseCallback>,
    /// CPUI color theme.
    pub theme: Theme,
    /// Optional custom fonts.
    pub fonts: Option<FontSet>,
}

impl fmt::Debug for LayerShellOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayerShellOptions")
            .field("namespace", &self.namespace)
            .field("layer", &self.layer)
            .field("anchor", &self.anchor)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("margin", &self.margin)
            .field("exclusive_zone", &self.exclusive_zone)
            .field("keyboard_interactivity", &self.keyboard_interactivity)
            .field("output_name", &self.output_name)
            .field("transparent", &self.transparent)
            .field("start_hidden", &self.start_hidden)
            .field("exit_on_close", &self.exit_on_close)
            .field("has_on_key_press", &self.on_key_press.is_some())
            .field("has_on_key_release", &self.on_key_release.is_some())
            .field("theme", &self.theme)
            .field("has_fonts", &self.fonts.is_some())
            .finish()
    }
}

impl LayerShellOptions {
    /// Extracts the mutable surface placement fields into a [`SurfaceConfig`].
    #[must_use]
    pub fn surface_config(&self) -> SurfaceConfig {
        SurfaceConfig {
            layer: self.layer,
            anchor: self.anchor,
            width: self.width,
            height: self.height,
            margin: self.margin,
            exclusive_zone: self.exclusive_zone,
            keyboard_interactivity: self.keyboard_interactivity,
            output_name: self.output_name.clone(),
        }
    }
}

impl Default for LayerShellOptions {
    fn default() -> Self {
        let cfg = SurfaceConfig::default();
        Self {
            namespace: String::from("cpui-layer-shell"),
            layer: cfg.layer,
            anchor: cfg.anchor,
            width: cfg.width,
            height: cfg.height,
            margin: cfg.margin,
            exclusive_zone: cfg.exclusive_zone,
            keyboard_interactivity: cfg.keyboard_interactivity,
            output_name: cfg.output_name,
            transparent: false,
            start_hidden: false,
            exit_on_close: true,
            on_key_press: None,
            on_key_release: None,
            theme: Theme::dark(),
            fonts: None,
        }
    }
}

/// Control commands sent from [`LayerShellHandle`] to the Wayland loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    Show,
    ShowWith(SurfaceConfig),
    Hide,
    SetSize(u32, u32),
    SetMargin(Margin),
    SetAnchor(Anchor),
    SetLayer(Layer),
    SetExclusiveZone(i32),
    SetKeyboardInteractivity(KeyboardInteractivity),
    SetOutput(Option<String>),
    Redraw,
    Close,
}

/// Thread-safe command queue paired with an OS wake primitive (`eventfd` on Linux).
pub(crate) struct WakeQueue {
    commands: Mutex<VecDeque<Command>>,
    visible: AtomicBool,
    outputs: Mutex<Vec<OutputInfo>>,
    #[cfg(target_os = "linux")]
    event_fd: std::os::fd::OwnedFd,
}

impl WakeQueue {
    pub(crate) fn new() -> Result<Self, Error> {
        #[cfg(target_os = "linux")]
        {
            // Scope: creating an owned non-blocking close-on-exec eventfd.
            #[allow(unsafe_code)]
            let raw = {
                // SAFETY: `eventfd` takes plain integer arguments and returns a new fd or `-1`.
                unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) }
            };
            if raw < 0 {
                return Err(Error(format!(
                    "eventfd failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            // Scope: wrapping the freshly created descriptor in `OwnedFd`.
            #[allow(unsafe_code)]
            let event_fd = {
                // SAFETY: `raw` is a valid owned fd returned by `eventfd`.
                unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) }
            };
            Ok(Self {
                commands: Mutex::new(VecDeque::new()),
                visible: AtomicBool::new(false),
                outputs: Mutex::new(Vec::new()),
                event_fd,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok(Self {
                commands: Mutex::new(VecDeque::new()),
                visible: AtomicBool::new(false),
                outputs: Mutex::new(Vec::new()),
            })
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Release);
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn set_outputs(&self, outputs: Vec<OutputInfo>) {
        *self.outputs.lock().unwrap_or_else(PoisonError::into_inner) = outputs;
    }

    pub(crate) fn outputs(&self) -> Vec<OutputInfo> {
        self.outputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn push(&self, command: Command) {
        let mut queue = self.commands.lock().unwrap_or_else(PoisonError::into_inner);
        queue.push_back(command);
        drop(queue);
        self.signal();
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn drain(&self) -> Vec<Command> {
        let mut queue = self.commands.lock().unwrap_or_else(PoisonError::into_inner);
        queue.drain(..).collect()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn raw_fd(&self) -> std::os::fd::RawFd {
        std::os::fd::AsRawFd::as_raw_fd(&self.event_fd)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn clear_signal(&self) {
        use std::os::fd::AsRawFd;
        let mut value = 0u64;
        // Scope: draining the 8-byte counter from our non-blocking eventfd.
        #[allow(unsafe_code)]
        unsafe {
            // SAFETY: `self.event_fd` is a valid open non-blocking eventfd and `value` is 8 bytes.
            let _ = libc::read(
                self.event_fd.as_raw_fd(),
                (&mut value as *mut u64).cast::<libc::c_void>(),
                size_of::<u64>(),
            );
        }
    }

    #[cfg(target_os = "linux")]
    fn signal(&self) {
        use std::os::fd::AsRawFd;
        let value = 1u64;
        // Scope: writing an 8-byte increment to our non-blocking eventfd.
        #[allow(unsafe_code)]
        unsafe {
            // SAFETY: `self.event_fd` is a valid open non-blocking eventfd and `value` is 8 bytes.
            let _ = libc::write(
                self.event_fd.as_raw_fd(),
                (&value as *const u64).cast::<libc::c_void>(),
                size_of::<u64>(),
            );
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn signal(&self) {}
}

/// Thread-safe handle to control a running `wlr-layer-shell` surface from any thread.
#[derive(Clone)]
pub struct LayerShellHandle {
    queue: Arc<WakeQueue>,
}

impl LayerShellHandle {
    pub(crate) fn new(queue: Arc<WakeQueue>) -> Self {
        Self { queue }
    }

    /// Maps the surface using its current [`SurfaceConfig`] (no-op if already visible).
    pub fn show(&self) {
        self.queue.push(Command::Show);
    }

    /// Updates the [`SurfaceConfig`] and maps the surface (or reconfigures it if already visible).
    pub fn show_with(&self, config: SurfaceConfig) {
        self.queue.push(Command::ShowWith(config));
    }

    /// Unmaps and destroys the Wayland surface and its `wl_shm` buffers without exiting the loop.
    pub fn hide(&self) {
        self.queue.push(Command::Hide);
    }

    /// Updates the surface logical size in pixels.
    pub fn set_size(&self, width: u32, height: u32) {
        self.queue.push(Command::SetSize(width, height));
    }

    /// Updates the surface margins from anchored edges.
    pub fn set_margin(&self, margin: Margin) {
        self.queue.push(Command::SetMargin(margin));
    }

    /// Updates the anchored output edges.
    pub fn set_anchor(&self, anchor: Anchor) {
        self.queue.push(Command::SetAnchor(anchor));
    }

    /// Updates the stacking layer (reopens the surface if the compositor exposes v1 only).
    pub fn set_layer(&self, layer: Layer) {
        self.queue.push(Command::SetLayer(layer));
    }

    /// Updates the exclusive zone (`0` respects bars, `-1` ignores exclusive zones).
    pub fn set_exclusive_zone(&self, zone: i32) {
        self.queue.push(Command::SetExclusiveZone(zone));
    }

    /// Updates keyboard focus interactivity mode.
    pub fn set_keyboard_interactivity(&self, mode: KeyboardInteractivity) {
        self.queue.push(Command::SetKeyboardInteractivity(mode));
    }

    /// Moves the surface onto the named Wayland output (reopening if currently mapped).
    pub fn set_output(&self, output_name: Option<String>) {
        self.queue.push(Command::SetOutput(output_name));
    }

    /// Requests an immediate redraw from a background thread.
    pub fn request_redraw(&self) {
        self.queue.push(Command::Redraw);
    }

    /// Stops the Wayland event loop and closes the host cleanly.
    pub fn close(&self) {
        self.queue.push(Command::Close);
    }

    /// Returns `true` while the layer surface is currently mapped on the compositor.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.queue.is_visible()
    }

    /// Returns a snapshot of the currently known Wayland outputs and their geometry.
    #[must_use]
    pub fn outputs(&self) -> Vec<OutputInfo> {
        self.queue.outputs()
    }

    /// Returns a [`cpui::Waker`] that wakes the event loop and requests a redraw.
    #[must_use]
    pub fn waker(&self) -> Waker {
        let handle = self.clone();
        Waker::new(move || handle.request_redraw())
    }
}

/// Error returned by [`run`] and [`run_with`].
#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// Runs `app` inside a native Wayland `wlr-layer-shell-unstable-v1` surface.
///
/// # Errors
///
/// Returns an [`Error`] if connecting to Wayland fails, the compositor lacks
/// `zwlr_layer_shell_v1` / `wl_shm` / `wl_compositor`, or creating the CPU renderer fails.
pub fn run<A: cpui::App>(options: LayerShellOptions, app: A) -> Result<(), Error> {
    run_with(options, move |_| app)
}

/// Like [`run`], passing a [`LayerShellHandle`] to `build` so the app or background threads can
/// dynamically show, hide, resize, reposition, or close the layer surface.
///
/// # Errors
///
/// Returns an [`Error`] if connecting to Wayland fails, the compositor lacks
/// `zwlr_layer_shell_v1` / `wl_shm` / `wl_compositor`, or creating the CPU renderer fails.
pub fn run_with<A: cpui::App>(
    options: LayerShellOptions,
    build: impl FnOnce(LayerShellHandle) -> A,
) -> Result<(), Error> {
    run_with_tick(options, build, |_| {})
}

/// Like [`run_with`], invoking `on_tick` on every event-loop iteration even while the layer
/// surface is hidden (`start_hidden: true`).
///
/// # Errors
///
/// Returns an [`Error`] if connecting to Wayland fails, the compositor lacks
/// `zwlr_layer_shell_v1` / `wl_shm` / `wl_compositor`, or creating the CPU renderer fails.
#[cfg(target_os = "linux")]
pub fn run_with_tick<A: cpui::App>(
    options: LayerShellOptions,
    build: impl FnOnce(LayerShellHandle) -> A,
    on_tick: impl FnMut(&mut A),
) -> Result<(), Error> {
    let queue = Arc::new(WakeQueue::new()?);
    let handle = LayerShellHandle::new(Arc::clone(&queue));
    let app = build(handle.clone());
    wayland::run(options, queue, handle, app, on_tick)
}

#[cfg(not(target_os = "linux"))]
pub fn run_with_tick<A: cpui::App>(
    _options: LayerShellOptions,
    _build: impl FnOnce(LayerShellHandle) -> A,
    _on_tick: impl FnMut(&mut A),
) -> Result<(), Error> {
    Err(Error(String::from(
        "cpui-layer-shell is only supported on Linux Wayland",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_bitflags_and_defaults() {
        let anchor = Anchor::TOP | Anchor::RIGHT;
        assert!(anchor.contains(Anchor::TOP));
        assert!(anchor.contains(Anchor::RIGHT));
        assert!(!anchor.contains(Anchor::LEFT));
        assert!(!anchor.contains(Anchor::BOTTOM));
        assert_eq!(anchor.bits(), 1 | 8);

        let opts = LayerShellOptions::default();
        assert!(!opts.start_hidden);
        assert!(opts.exit_on_close);
        assert!(opts.on_key_press.is_none());
        assert!(opts.on_key_release.is_none());
        assert_eq!(opts.surface_config().anchor, anchor);
        assert_eq!(opts.surface_config().layer, Layer::Overlay);
    }

    #[test]
    fn handle_reports_visibility_and_outputs() {
        let queue = Arc::new(WakeQueue::new().expect("eventfd works"));
        let handle = LayerShellHandle::new(Arc::clone(&queue));
        assert!(!handle.is_visible());
        assert!(handle.outputs().is_empty());

        queue.set_visible(true);
        assert!(handle.is_visible());

        let sample = vec![OutputInfo {
            global_name: 42,
            name: Some(String::from("HDMI-A-2")),
            logical_x: 1600,
            logical_y: 0,
            logical_width: 1920,
            logical_height: 1080,
            physical_width: 1920,
            physical_height: 1080,
            scale_factor: 1.0,
        }];
        queue.set_outputs(sample.clone());
        assert_eq!(handle.outputs(), sample);

        queue.set_visible(false);
        assert!(!handle.is_visible());
    }

    #[test]
    fn handle_queues_commands_in_order() {
        let queue = Arc::new(WakeQueue::new().expect("eventfd works"));
        let handle = LayerShellHandle::new(Arc::clone(&queue));
        let margin = Margin {
            top: 100,
            right: 50,
            bottom: 0,
            left: 0,
        };
        handle.show();
        handle.set_size(461, 600);
        handle.set_margin(margin);
        handle.set_layer(Layer::Top);
        handle.set_exclusive_zone(-1);
        handle.hide();
        handle.close();

        assert_eq!(
            queue.drain(),
            vec![
                Command::Show,
                Command::SetSize(461, 600),
                Command::SetMargin(margin),
                Command::SetLayer(Layer::Top),
                Command::SetExclusiveZone(-1),
                Command::Hide,
                Command::Close,
            ]
        );
    }
}
