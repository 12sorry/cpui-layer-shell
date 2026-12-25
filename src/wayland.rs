//! Native Wayland `wlr-layer-shell-unstable-v1` event loop, input, scaling, cursor shapes, and
//! clipboard integration.

// Scope: `libc::poll`, `libc::pipe2`, `libc::read`/`write`, and `xkbcommon` keymap fd mapping.
// Every `unsafe` block carries a `// SAFETY:` comment.
#![allow(unsafe_code)]

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cpui::{App, Context, CursorIcon, FontSet, Key, Offscreen, Shortcut};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{
    self, WpFractionalScaleV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{self, ZwlrLayerShellV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, ZwlrLayerSurfaceV1,
};
use xkbcommon::xkb::{self, Keycode, Keysym};

use crate::shm::{MAX_SLOTS, Slot};
use crate::{
    Anchor, Command, Error, KeyPressCallback, KeyPressEvent, KeyReleaseCallback, KeyReleaseEvent,
    KeyboardInteractivity, Layer, LayerShellHandle, LayerShellOptions, OutputInfo, SurfaceConfig,
    WakeQueue,
};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const MIME_UTF8: &str = "text/plain;charset=utf-8";
const MIME_UTF8_LEGACY: &str = "UTF8_STRING";
const PASTE_TIMEOUT_MS: i32 = 150;
const PASTE_MAX_BYTES: usize = 1024 * 1024;

fn err(msg: impl ToString) -> Error {
    Error(msg.to_string())
}

fn key_repeat_interval(rate_hz: i32) -> Option<Duration> {
    if rate_hz <= 0 {
        return None;
    }
    Some(Duration::from_secs_f64(1.0 / f64::from(rate_hz)))
}

fn cursor_shape_for(icon: CursorIcon) -> Shape {
    match icon {
        CursorIcon::Default => Shape::Default,
        CursorIcon::Pointer => Shape::Pointer,
        CursorIcon::Text => Shape::Text,
        CursorIcon::VerticalText => Shape::VerticalText,
        CursorIcon::Grab => Shape::Grab,
        CursorIcon::Grabbing => Shape::Grabbing,
        CursorIcon::ResizeHorizontal => Shape::EwResize,
        CursorIcon::ResizeVertical => Shape::NsResize,
        CursorIcon::ResizeNwse => Shape::NwseResize,
        CursorIcon::ResizeNesw => Shape::NeswResize,
        CursorIcon::ResizeColumn => Shape::ColResize,
        CursorIcon::ResizeRow => Shape::RowResize,
        CursorIcon::Move => Shape::Move,
        CursorIcon::AllScroll => Shape::AllScroll,
        CursorIcon::Crosshair => Shape::Crosshair,
        CursorIcon::Cell => Shape::Cell,
        CursorIcon::Progress => Shape::Progress,
        CursorIcon::Wait => Shape::Wait,
        CursorIcon::Copy => Shape::Copy,
        CursorIcon::Alias => Shape::Alias,
        CursorIcon::ContextMenu => Shape::ContextMenu,
        CursorIcon::Help => Shape::Help,
        CursorIcon::ZoomIn => Shape::ZoomIn,
        CursorIcon::ZoomOut => Shape::ZoomOut,
        CursorIcon::NotAllowed => Shape::NotAllowed,
        _ => Shape::Default,
    }
}

fn protocol_layer(layer: Layer) -> zwlr_layer_shell_v1::Layer {
    match layer {
        Layer::Background => zwlr_layer_shell_v1::Layer::Background,
        Layer::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
        Layer::Top => zwlr_layer_shell_v1::Layer::Top,
        Layer::Overlay => zwlr_layer_shell_v1::Layer::Overlay,
    }
}

fn protocol_anchor(anchor: Anchor) -> zwlr_layer_surface_v1::Anchor {
    let mut out = zwlr_layer_surface_v1::Anchor::empty();
    if anchor.contains(Anchor::TOP) {
        out |= zwlr_layer_surface_v1::Anchor::Top;
    }
    if anchor.contains(Anchor::BOTTOM) {
        out |= zwlr_layer_surface_v1::Anchor::Bottom;
    }
    if anchor.contains(Anchor::LEFT) {
        out |= zwlr_layer_surface_v1::Anchor::Left;
    }
    if anchor.contains(Anchor::RIGHT) {
        out |= zwlr_layer_surface_v1::Anchor::Right;
    }
    out
}

fn protocol_keyboard(mode: KeyboardInteractivity) -> zwlr_layer_surface_v1::KeyboardInteractivity {
    match mode {
        KeyboardInteractivity::None => zwlr_layer_surface_v1::KeyboardInteractivity::None,
        KeyboardInteractivity::Exclusive => zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        KeyboardInteractivity::OnDemand => zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand,
    }
}

fn make_offscreen(
    logical_width: u32,
    logical_height: u32,
    scale: f32,
    transparent: bool,
    fonts: Option<&FontSet>,
) -> Result<Offscreen, Error> {
    let w = logical_width.max(1) as f32;
    let h = logical_height.max(1) as f32;
    let target = match fonts {
        Some(f) => Offscreen::with_fonts(w, h, scale, f),
        None => Offscreen::new(w, h, scale),
    }
    .map_err(err)?;
    Ok(target.transparent(transparent))
}

fn create_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element stack array for `pipe2`.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `pipe2` returned two newly allocated owned file descriptors.
    unsafe { Some((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

fn read_offer_utf8(connection: &Connection, offer: &WlDataOffer, mime: &str) -> Option<String> {
    let (read_fd, write_fd) = create_pipe()?;
    offer.receive(mime.to_owned(), write_fd.as_fd());
    let _ = connection.flush();
    drop(write_fd);

    let mut file = std::fs::File::from(read_fd);
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_millis(PASTE_TIMEOUT_MS as u64);

    while bytes.len() < PASTE_MAX_BYTES {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let rem_ms = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: valid stack `pollfd` with live pipe read fd.
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if rc <= 0 {
            break;
        }
        let space = PASTE_MAX_BYTES - bytes.len();
        let to_read = buf.len().min(space);
        match file.read(&mut buf[..to_read]) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }

    String::from_utf8(bytes).ok().filter(|s| !s.is_empty())
}

struct BoundOutput {
    global_name: u32,
    proxy: WlOutput,
    xdg_output: Option<ZxdgOutputV1>,
    name: Option<String>,
    logical_pos: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    physical_size: Option<(i32, i32)>,
    scale: i32,
}

impl BoundOutput {
    fn to_info(&self) -> Option<OutputInfo> {
        build_output_info(
            self.global_name,
            self.name.clone(),
            self.logical_pos,
            self.logical_size,
            self.physical_size,
            self.scale,
        )
    }

    fn destroy(mut self) {
        if let Some(xdg) = self.xdg_output.take() {
            xdg.destroy();
        }
        if self.proxy.version() >= 3 {
            self.proxy.release();
        }
    }
}

fn build_output_info(
    global_name: u32,
    name: Option<String>,
    logical_pos: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    physical_size: Option<(i32, i32)>,
    scale: i32,
) -> Option<OutputInfo> {
    let fallback_scale = f64::from(scale.max(1));
    let (logical_width, logical_height) = logical_size.or_else(|| {
        physical_size.map(|(pw, ph)| {
            (
                (f64::from(pw) / fallback_scale).round() as i32,
                (f64::from(ph) / fallback_scale).round() as i32,
            )
        })
    })?;
    if logical_width <= 0 || logical_height <= 0 {
        return None;
    }
    let scale_factor = physical_size
        .map(|(pw, ph)| {
            let max_phys = f64::from(pw.max(ph));
            let max_log = f64::from(logical_width.max(logical_height));
            let ratio = max_phys / max_log;
            if ratio.is_finite() && ratio > 0.25 {
                ratio
            } else {
                fallback_scale
            }
        })
        .unwrap_or(fallback_scale);
    let (logical_x, logical_y) = logical_pos.unwrap_or((0, 0));
    let (physical_width, physical_height) = physical_size.unwrap_or_else(|| {
        (
            (f64::from(logical_width) * scale_factor).round() as i32,
            (f64::from(logical_height) * scale_factor).round() as i32,
        )
    });
    Some(OutputInfo {
        global_name,
        name,
        logical_x,
        logical_y,
        logical_width,
        logical_height,
        physical_width,
        physical_height,
        scale_factor,
    })
}

struct HeldKey {
    raw_key: u32,
    next_repeat: Instant,
}

struct XkbState {
    context: xkb::Context,
    keymap: Option<xkb::Keymap>,
    state: Option<xkb::State>,
}

impl XkbState {
    fn new() -> Self {
        Self {
            context: xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            keymap: None,
            state: None,
        }
    }

    fn load_keymap(&mut self, fd: OwnedFd, size: u32) {
        // SAFETY: compositor-supplied read-only memfd containing the XKB keymap string.
        let keymap = unsafe {
            xkb::Keymap::new_from_fd(
                &self.context,
                fd,
                size as usize,
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        if let Ok(Some(keymap)) = keymap {
            self.state = Some(xkb::State::new(&keymap));
            self.keymap = Some(keymap);
        }
    }

    fn key_repeats(&self, raw_key: u32) -> bool {
        self.keymap
            .as_ref()
            .is_some_and(|km| km.key_repeats(Keycode::new(raw_key + 8)))
    }

    fn mods(&self) -> (bool, bool, bool) {
        let Some(state) = &self.state else {
            return (false, false, false);
        };
        let shift = state.mod_name_is_active(xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE);
        let ctrl = state.mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE);
        let alt = state.mod_name_is_active(xkb::MOD_NAME_ALT, xkb::STATE_MODS_EFFECTIVE);
        (shift, ctrl, alt)
    }
}

struct OfferState {
    has_utf8: bool,
    has_legacy_utf8: bool,
}

impl OfferState {
    fn preferred_mime(&self) -> Option<&'static str> {
        if self.has_utf8 {
            Some(MIME_UTF8)
        } else if self.has_legacy_utf8 {
            Some(MIME_UTF8_LEGACY)
        } else {
            None
        }
    }
}

struct SelectionOffer {
    offer: WlDataOffer,
    mime: &'static str,
}

struct ActiveSurface {
    wl_surface: WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    fractional_scale: Option<WpFractionalScaleV1>,
    configured: bool,
    first_frame: bool,
    logical_width: u32,
    logical_height: u32,
    scale: f32,
}

impl ActiveSurface {
    fn destroy(mut self) {
        if let Some(fs) = self.fractional_scale.take() {
            fs.destroy();
        }
        if let Some(vp) = self.viewport.take() {
            vp.destroy();
        }
        self.layer_surface.destroy();
        self.wl_surface.destroy();
    }

    fn scale_key(&self) -> u32 {
        (self.scale * 120.0).round() as u32
    }

    fn pick_slot_in(
        slots: &mut Vec<Slot>,
        shm: &WlShm,
        qh: &QueueHandle<State>,
        phys_w: u32,
        phys_h: u32,
        format: wl_shm::Format,
    ) -> Option<usize> {
        slots.retain(|s| s.fits(phys_w, phys_h, format) || s.busy.load(Ordering::Acquire));
        let idle = |s: &Slot| s.fits(phys_w, phys_h, format) && !s.busy.load(Ordering::Acquire);
        if let Some(i) = slots.iter().position(idle) {
            return Some(i);
        }
        if slots.len() < MAX_SLOTS {
            let slot = Slot::new(shm, qh, phys_w, phys_h, format)?;
            slots.push(slot);
            return Some(slots.len() - 1);
        }
        None
    }
}

struct Globals {
    connection: Connection,
    compositor: WlCompositor,
    shm: WlShm,
    layer_shell: ZwlrLayerShellV1,
    viewporter: Option<WpViewporter>,
    fractional_scale_mgr: Option<WpFractionalScaleManagerV1>,
}

struct State {
    config: SurfaceConfig,
    namespace: String,
    transparent: bool,
    exit_on_close: bool,
    on_key_press: Option<KeyPressCallback>,
    on_key_release: Option<KeyReleaseCallback>,
    queue: Arc<WakeQueue>,
    format: wl_shm::Format,
    fonts: Option<FontSet>,
    outputs: Vec<BoundOutput>,
    xdg_output_mgr: Option<ZxdgOutputManagerV1>,
    pointer: Option<WlPointer>,
    pointer_enter_serial: Option<u32>,
    pointer_axis_source: Option<wl_pointer::AxisSource>,
    cursor_device: Option<WpCursorShapeDeviceV1>,
    current_cursor: CursorIcon,
    keyboard: Option<WlKeyboard>,
    xkb: XkbState,
    repeat_rate: i32,
    repeat_delay_ms: i32,
    held_key: Option<HeldKey>,
    last_input_serial: Option<u32>,
    data_device: Option<WlDataDevice>,
    data_source: Option<WlDataSource>,
    clipboard_text: Option<String>,
    pending_offers: Vec<(WlDataOffer, OfferState)>,
    selection: Option<SelectionOffer>,
    connection: Option<Connection>,
    cursor_shape_mgr: Option<WpCursorShapeManagerV1>,
    data_device_mgr: Option<WlDataDeviceManager>,
    active: Option<ActiveSurface>,
    // Retained across hide/show so reopening reuses `FontSystem`, glyph caches, and `wl_shm` pools.
    cached_slots: Vec<Slot>,
    cached_target: Option<Offscreen>,
    cached_target_key: (u32, u32, u32),
    should_quit: bool,
    needs_redraw: bool,
    pointer_pos: Option<(f32, f32)>,
    ctx: Context,
}

impl State {
    fn sync_outputs(&self) {
        let infos = self
            .outputs
            .iter()
            .filter_map(BoundOutput::to_info)
            .collect();
        self.queue.set_outputs(infos);
    }

    fn output_mut(&mut self, global_name: u32) -> Option<&mut BoundOutput> {
        self.outputs
            .iter_mut()
            .find(|o| o.global_name == global_name)
    }

    fn output_for(&self, name: Option<&str>) -> Option<&BoundOutput> {
        name.and_then(|wanted| {
            self.outputs
                .iter()
                .find(|o| o.name.as_deref() == Some(wanted))
        })
        .or_else(|| self.outputs.first())
    }

    fn open_surface(&mut self, globals: &Globals, qh: &QueueHandle<State>) {
        if let Some(old) = self.active.take() {
            old.destroy();
        }
        let chosen = self.output_for(self.config.output_name.as_deref());
        let init_scale = chosen.map_or(1.0, |o| (o.scale.max(1)) as f32);
        let wl_output = chosen.map(|o| &o.proxy);

        let wl_surface = globals.compositor.create_surface(qh, ());
        let layer_surface = globals.layer_shell.get_layer_surface(
            &wl_surface,
            wl_output,
            protocol_layer(self.config.layer),
            self.namespace.clone(),
            qh,
            (),
        );
        layer_surface.set_anchor(protocol_anchor(self.config.anchor));
        layer_surface.set_size(self.config.width, self.config.height);
        layer_surface.set_margin(
            self.config.margin.top,
            self.config.margin.right,
            self.config.margin.bottom,
            self.config.margin.left,
        );
        layer_surface.set_exclusive_zone(self.config.exclusive_zone);
        layer_surface
            .set_keyboard_interactivity(protocol_keyboard(self.config.keyboard_interactivity));

        let (viewport, fractional_scale) = if let (Some(vp_mgr), Some(fs_mgr)) =
            (&globals.viewporter, &globals.fractional_scale_mgr)
        {
            let vp = vp_mgr.get_viewport(&wl_surface, qh, ());
            let fs = fs_mgr.get_fractional_scale(&wl_surface, qh, ());
            (Some(vp), Some(fs))
        } else {
            wl_surface.set_buffer_scale(init_scale.round().max(1.0) as i32);
            (None, None)
        };

        wl_surface.commit();
        let _ = globals.connection.flush();

        self.active = Some(ActiveSurface {
            wl_surface,
            layer_surface,
            viewport,
            fractional_scale,
            configured: false,
            first_frame: true,
            logical_width: self.config.width.max(1),
            logical_height: self.config.height.max(1),
            scale: init_scale,
        });
        self.queue.set_visible(true);
        self.needs_redraw = true;
    }

    fn close_surface(&mut self, connection: &Connection) {
        if let Some(active) = self.active.take() {
            active.destroy();
            let _ = connection.flush();
        }
        self.queue.set_visible(false);
        self.pointer_pos = None;
        self.pointer_enter_serial = None;
        self.pointer_axis_source = None;
        self.held_key = None;
        self.ctx.input.pointer = None;
        self.ctx.input.down = false;
        self.ctx.input.pressed = false;
        self.ctx.input.released = false;
        self.needs_redraw = false;
    }

    fn commit_config(&mut self, globals: &Globals) {
        let Some(active) = &self.active else {
            return;
        };
        active
            .layer_surface
            .set_anchor(protocol_anchor(self.config.anchor));
        active
            .layer_surface
            .set_size(self.config.width, self.config.height);
        active.layer_surface.set_margin(
            self.config.margin.top,
            self.config.margin.right,
            self.config.margin.bottom,
            self.config.margin.left,
        );
        active
            .layer_surface
            .set_exclusive_zone(self.config.exclusive_zone);
        active
            .layer_surface
            .set_keyboard_interactivity(protocol_keyboard(self.config.keyboard_interactivity));
        if active.layer_surface.version() >= 2 {
            active
                .layer_surface
                .set_layer(protocol_layer(self.config.layer));
        }
        active.wl_surface.commit();
        let _ = globals.connection.flush();
        self.needs_redraw = true;
    }

    fn apply_command(&mut self, command: Command, globals: &Globals, qh: &QueueHandle<State>) {
        match command {
            Command::Show => {
                if self.active.is_none() {
                    self.open_surface(globals, qh);
                } else {
                    self.needs_redraw = true;
                }
            }
            Command::ShowWith(cfg) => {
                let output_changed = self.config.output_name != cfg.output_name;
                let layer_reopen = self.config.layer != cfg.layer
                    && self
                        .active
                        .as_ref()
                        .is_some_and(|a| a.layer_surface.version() < 2);
                self.config = cfg;
                if self.active.is_none() || output_changed || layer_reopen {
                    self.open_surface(globals, qh);
                } else {
                    self.commit_config(globals);
                }
            }
            Command::Hide => self.close_surface(&globals.connection),
            Command::SetSize(width, height) => {
                self.config.width = width;
                self.config.height = height;
                if let Some(active) = &mut self.active {
                    if width > 0 {
                        active.logical_width = width;
                    }
                    if height > 0 {
                        active.logical_height = height;
                    }
                    active.layer_surface.set_size(width, height);
                    active.wl_surface.commit();
                    let _ = globals.connection.flush();
                    self.needs_redraw = true;
                }
            }
            Command::SetMargin(margin) => {
                self.config.margin = margin;
                if let Some(active) = &self.active {
                    active.layer_surface.set_margin(
                        margin.top,
                        margin.right,
                        margin.bottom,
                        margin.left,
                    );
                    active.wl_surface.commit();
                    let _ = globals.connection.flush();
                }
            }
            Command::SetAnchor(anchor) => {
                self.config.anchor = anchor;
                if let Some(active) = &self.active {
                    active.layer_surface.set_anchor(protocol_anchor(anchor));
                    active.wl_surface.commit();
                    let _ = globals.connection.flush();
                    self.needs_redraw = true;
                }
            }
            Command::SetLayer(layer) => {
                let changed = self.config.layer != layer;
                self.config.layer = layer;
                if let Some(active) = &self.active {
                    if active.layer_surface.version() >= 2 {
                        active.layer_surface.set_layer(protocol_layer(layer));
                        active.wl_surface.commit();
                        let _ = globals.connection.flush();
                    } else if changed {
                        self.open_surface(globals, qh);
                    }
                }
            }
            Command::SetExclusiveZone(zone) => {
                self.config.exclusive_zone = zone;
                if let Some(active) = &self.active {
                    active.layer_surface.set_exclusive_zone(zone);
                    active.wl_surface.commit();
                    let _ = globals.connection.flush();
                }
            }
            Command::SetKeyboardInteractivity(mode) => {
                self.config.keyboard_interactivity = mode;
                if let Some(active) = &self.active {
                    active
                        .layer_surface
                        .set_keyboard_interactivity(protocol_keyboard(mode));
                    active.wl_surface.commit();
                    let _ = globals.connection.flush();
                }
            }
            Command::SetOutput(output_name) => {
                let changed = self.config.output_name != output_name;
                self.config.output_name = output_name;
                if changed && self.active.is_some() {
                    self.open_surface(globals, qh);
                }
            }
            Command::Redraw => {
                if self.active.is_some() {
                    self.needs_redraw = true;
                }
            }
            Command::Close => {
                self.should_quit = true;
            }
        }
    }

    fn apply_cursor(&mut self, icon: CursorIcon) {
        self.current_cursor = icon;
        if let (Some(device), Some(serial)) = (&self.cursor_device, self.pointer_enter_serial) {
            device.set_shape(serial, cursor_shape_for(icon));
        }
    }

    fn set_clipboard(&mut self, text: String, qh: &QueueHandle<State>) {
        self.clipboard_text = Some(text);
        let (Some(mgr), Some(device), Some(serial)) = (
            &self.data_device_mgr,
            &self.data_device,
            self.last_input_serial,
        ) else {
            return;
        };
        if let Some(old) = self.data_source.take() {
            old.destroy();
        }
        let source = mgr.create_data_source(qh, ());
        source.offer(String::from(MIME_UTF8));
        source.offer(String::from(MIME_UTF8_LEGACY));
        device.set_selection(Some(&source), serial);
        self.data_source = Some(source);
    }

    fn try_paste(&mut self) {
        let (Some(connection), Some(selection)) = (&self.connection, &self.selection) else {
            return;
        };
        if let Some(text) = read_offer_utf8(connection, &selection.offer, selection.mime) {
            self.ctx.input.text.push_str(&text);
            self.needs_redraw = true;
        }
    }

    fn push_xkb_key(&mut self, raw_key: u32) {
        let keycode = Keycode::new(raw_key + 8);
        let (shift, ctrl, alt) = self.xkb.mods();
        self.ctx.input.shift = shift;
        self.ctx.input.command = ctrl;

        let Some(xkb_state) = &self.xkb.state else {
            return;
        };
        let keysym = xkb_state.key_get_one_sym(keycode);
        let named = match keysym {
            Keysym::BackSpace => Some(Key::Backspace),
            Keysym::Delete => Some(Key::Delete),
            Keysym::Insert => Some(Key::Insert),
            Keysym::Left => Some(Key::Left),
            Keysym::Right => Some(Key::Right),
            Keysym::Up => Some(Key::Up),
            Keysym::Down => Some(Key::Down),
            Keysym::Home => Some(Key::Home),
            Keysym::End => Some(Key::End),
            Keysym::Return | Keysym::KP_Enter => Some(Key::Enter),
            Keysym::Tab | Keysym::ISO_Left_Tab => Some(Key::Tab),
            Keysym::space => Some(Key::Space),
            Keysym::Escape => Some(Key::Escape),
            Keysym::Page_Up => Some(Key::PageUp),
            Keysym::Page_Down => Some(Key::PageDown),
            Keysym::F1 => Some(Key::F1),
            Keysym::F2 => Some(Key::F2),
            Keysym::F3 => Some(Key::F3),
            Keysym::F4 => Some(Key::F4),
            Keysym::F5 => Some(Key::F5),
            Keysym::F6 => Some(Key::F6),
            Keysym::F7 => Some(Key::F7),
            Keysym::F8 => Some(Key::F8),
            Keysym::F9 => Some(Key::F9),
            Keysym::F10 => Some(Key::F10),
            Keysym::F11 => Some(Key::F11),
            Keysym::F12 => Some(Key::F12),
            _ => None,
        };

        if let Some(key) = named {
            let is_shift_insert_paste = key == Key::Insert && shift && !ctrl && !alt;
            if is_shift_insert_paste {
                self.try_paste();
            }
            let mut sc = Shortcut::new(key);
            if shift {
                sc = sc.shift();
            }
            if ctrl {
                sc = sc.ctrl();
            }
            if alt {
                sc = sc.alt();
            }
            self.ctx.input.push_shortcut(sc);
            self.ctx.input.push_key(key);
            if key == Key::Space && !ctrl && !alt {
                self.ctx.input.text.push(' ');
            }
            self.needs_redraw = true;
            return;
        }

        let utf8 = xkb_state.key_get_utf8(keycode);
        let lower_sym = keysym.raw();
        let is_ctrl_v = ctrl
            && !alt
            && (matches!(lower_sym, 0x0076 | 0x0056)
                || utf8.eq_ignore_ascii_case("v")
                || utf8 == "\x16");
        if is_ctrl_v {
            self.try_paste();
        }

        if !ctrl && !alt && !utf8.is_empty() && utf8.chars().all(|c| !c.is_control()) {
            self.ctx.input.text.push_str(&utf8);
            self.needs_redraw = true;
        } else if (ctrl || alt)
            && let Some(ch) = utf8
                .chars()
                .find(|c| !c.is_control())
                .or_else(|| keysym.key_char().filter(|c| !c.is_control()))
        {
            let mut sc = Shortcut::new(ch.to_ascii_lowercase());
            if shift {
                sc = sc.shift();
            }
            if ctrl {
                sc = sc.ctrl();
            }
            if alt {
                sc = sc.alt();
            }
            self.ctx.input.push_shortcut(sc);
            self.needs_redraw = true;
        }
    }

    fn take_pending_offer(&mut self, offer: &WlDataOffer) -> Option<OfferState> {
        let idx = self.pending_offers.iter().position(|(o, _)| o == offer)?;
        Some(self.pending_offers.swap_remove(idx).1)
    }

    fn pending_offer_mut(&mut self, offer: &WlDataOffer) -> Option<&mut OfferState> {
        self.pending_offers
            .iter_mut()
            .find(|(o, _)| o == offer)
            .map(|(_, s)| s)
    }
}

pub(super) fn run<A: App>(
    options: LayerShellOptions,
    queue: Arc<WakeQueue>,
    handle: LayerShellHandle,
    mut app: A,
    mut on_tick: impl FnMut(&mut A),
) -> Result<(), Error> {
    let connection = Connection::connect_to_env().map_err(err)?;
    let (global_list, mut event_queue): (_, EventQueue<State>) =
        registry_queue_init(&connection).map_err(err)?;
    let qh = event_queue.handle();

    let compositor: WlCompositor = global_list.bind(&qh, 4..=6, ()).map_err(err)?;
    let shm: WlShm = global_list.bind(&qh, 1..=2, ()).map_err(err)?;
    let layer_shell: ZwlrLayerShellV1 = global_list.bind(&qh, 1..=5, ()).map_err(err)?;
    let viewporter: Option<WpViewporter> = global_list.bind(&qh, 1..=1, ()).ok();
    let fractional_scale_mgr: Option<WpFractionalScaleManagerV1> =
        global_list.bind(&qh, 1..=1, ()).ok();
    let cursor_shape_mgr: Option<WpCursorShapeManagerV1> = global_list.bind(&qh, 1..=1, ()).ok();
    let data_device_mgr: Option<WlDataDeviceManager> = global_list.bind(&qh, 1..=3, ()).ok();
    let xdg_output_mgr: Option<ZxdgOutputManagerV1> = global_list.bind(&qh, 1..=3, ()).ok();
    let _seat: Option<WlSeat> = global_list.bind(&qh, 1..=9, ()).ok();

    let mut outputs = Vec::new();
    global_list.contents().with_list(|list| {
        for global in list {
            if global.interface == "wl_output" && global.version >= 1 {
                let proxy: WlOutput = global_list.registry().bind(
                    global.name,
                    global.version.min(4),
                    &qh,
                    global.name,
                );
                let xdg_output = xdg_output_mgr
                    .as_ref()
                    .map(|mgr| mgr.get_xdg_output(&proxy, &qh, global.name));
                outputs.push(BoundOutput {
                    global_name: global.name,
                    proxy,
                    xdg_output,
                    name: None,
                    logical_pos: None,
                    logical_size: None,
                    physical_size: None,
                    scale: 1,
                });
            }
        }
    });

    let format = if options.transparent {
        wl_shm::Format::Argb8888
    } else {
        wl_shm::Format::Xrgb8888
    };

    let globals = Globals {
        connection: connection.clone(),
        compositor,
        shm,
        layer_shell,
        viewporter,
        fractional_scale_mgr,
    };

    let mut ctx = Context::new(options.theme);
    ctx.set_waker(handle.waker());

    let mut state = State {
        config: options.surface_config(),
        namespace: options.namespace,
        transparent: options.transparent,
        exit_on_close: options.exit_on_close,
        on_key_press: options.on_key_press,
        on_key_release: options.on_key_release,
        queue: Arc::clone(&queue),
        format,
        fonts: options.fonts,
        outputs,
        xdg_output_mgr,
        pointer: None,
        pointer_enter_serial: None,
        pointer_axis_source: None,
        cursor_device: None,
        current_cursor: CursorIcon::Default,
        keyboard: None,
        xkb: XkbState::new(),
        repeat_rate: 25,
        repeat_delay_ms: 400,
        held_key: None,
        last_input_serial: None,
        data_device: None,
        data_source: None,
        clipboard_text: None,
        pending_offers: Vec::new(),
        selection: None,
        connection: Some(connection.clone()),
        cursor_shape_mgr,
        data_device_mgr,
        active: None,
        cached_slots: Vec::with_capacity(2),
        cached_target: None,
        cached_target_key: (0, 0, 0),
        should_quit: false,
        needs_redraw: false,
        pointer_pos: None,
        ctx,
    };

    // Initial roundtrip discovers output names/scales, logical geometry, and seat capabilities.
    event_queue.roundtrip(&mut state).map_err(err)?;
    state.sync_outputs();

    if !options.start_hidden {
        state.open_surface(&globals, &qh);
    }

    on_tick(&mut app);
    queue.clear_signal();
    for command in queue.drain() {
        state.apply_command(command, &globals, &qh);
        if state.should_quit {
            break;
        }
    }

    let mut next_wake: Option<Instant> = None;

    while !state.should_quit {
        // Apply any commands queued via `LayerShellHandle`.
        queue.clear_signal();
        for command in queue.drain() {
            state.apply_command(command, &globals, &qh);
            if state.should_quit {
                break;
            }
        }
        if state.should_quit {
            break;
        }

        // Run caller tick even while the layer surface is hidden so external events are drained.
        on_tick(&mut app);
        queue.clear_signal();
        for command in queue.drain() {
            state.apply_command(command, &globals, &qh);
            if state.should_quit {
                break;
            }
        }
        if state.should_quit {
            break;
        }

        // Fire keyboard repeat if held past deadline.
        if let Some(held) = &mut state.held_key
            && let Some(interval) = key_repeat_interval(state.repeat_rate)
            && Instant::now() >= held.next_repeat
        {
            let raw_key = held.raw_key;
            held.next_repeat = Instant::now() + interval;
            state.push_xkb_key(raw_key);
        }

        // Render frame when active surface is configured and needs redraw.
        if state.needs_redraw
            && let Some(active) = state.active.as_mut()
            && active.configured
        {
            let key = (
                active.logical_width,
                active.logical_height,
                active.scale_key(),
            );
            if state.cached_target.is_none() || state.cached_target_key != key {
                state.cached_target = Some(make_offscreen(
                    active.logical_width,
                    active.logical_height,
                    active.scale,
                    state.transparent,
                    state.fonts.as_ref(),
                )?);
                state.cached_target_key = key;
            } else if active.first_frame
                && let Some(target) = state.cached_target.as_mut()
            {
                // Newly opened `wl_surface` needs a full frame even if pixels match the prior show.
                target.invalidate();
            }

            let target = state
                .cached_target
                .as_mut()
                .expect("target initialized above");
            let out = state.ctx.frame(target, &mut app);
            if out.quit || out.close_window {
                state.should_quit = true;
                break;
            }
            if out.hide_window {
                state.close_surface(&globals.connection);
                continue;
            }

            let snap = state
                .cached_target
                .as_ref()
                .expect("target initialized above")
                .snapshot();
            let needs_commit = snap.width > 0
                && snap.height > 0
                && (out.drawn
                    || active.first_frame
                    || !state
                        .cached_slots
                        .iter()
                        .any(|s| s.fits(snap.width, snap.height, state.format)));
            if needs_commit {
                let (pw, ph) = (snap.width, snap.height);
                let slot_idx = ActiveSurface::pick_slot_in(
                    &mut state.cached_slots,
                    &globals.shm,
                    &qh,
                    pw,
                    ph,
                    state.format,
                );
                if let Some(slot_idx) = slot_idx {
                    let slot = &mut state.cached_slots[slot_idx];
                    slot.write_pixels(&snap.pixels, pw as usize, ph as usize, !state.transparent);
                    slot.busy.store(true, Ordering::Release);
                    active.wl_surface.attach(Some(&slot.buffer), 0, 0);
                    if let Some(vp) = &active.viewport {
                        vp.set_destination(
                            active.logical_width.max(1) as i32,
                            active.logical_height.max(1) as i32,
                        );
                    } else {
                        active
                            .wl_surface
                            .set_buffer_scale(active.scale.round().max(1.0) as i32);
                    }
                    if active.wl_surface.version() >= 4 {
                        active.wl_surface.damage_buffer(0, 0, pw as i32, ph as i32);
                    } else {
                        active.wl_surface.damage(0, 0, i32::MAX, i32::MAX);
                    }
                    active.wl_surface.commit();
                    active.first_frame = false;
                    let _ = globals.connection.flush();
                }
            }

            let cursor = out.cursor;
            let clipboard = out.clipboard;
            let repaint = out.repaint;
            let wake = out.wake;

            if cursor != state.current_cursor {
                state.apply_cursor(cursor);
            }
            if let Some(text) = clipboard {
                state.set_clipboard(text, &qh);
            }
            state.needs_redraw = repaint;
            next_wake = wake;
        }

        let _ = event_queue.dispatch_pending(&mut state);
        let _ = globals.connection.flush();
        if state.should_quit {
            break;
        }
        if state.active.is_none() {
            state.needs_redraw = false;
        }
        if state.needs_redraw && state.active.as_ref().is_some_and(|a| a.configured) {
            continue;
        }

        let now = Instant::now();
        let next_repeat = state.held_key.as_ref().map(|h| h.next_repeat);
        let earliest = match (next_wake, next_repeat) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let timeout_ms = match earliest {
            Some(deadline) if deadline <= now => {
                if next_wake.is_some_and(|w| w <= now) {
                    state.needs_redraw = true;
                }
                0
            }
            Some(deadline) => (deadline - now).as_millis().min(i32::MAX as u128) as i32,
            None => -1,
        };

        let wake_fd = queue.raw_fd();
        if let Some(guard) = globals.connection.prepare_read() {
            let mut pfds = [
                libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: valid 2-element stack `pollfd` array with live Wayland and eventfd fds.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
            if rc > 0 && (pfds[0].revents & libc::POLLIN) != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            if rc == 0 && next_wake.is_some_and(|w| w <= Instant::now()) {
                state.needs_redraw = true;
            }
        }
        if event_queue.dispatch_pending(&mut state).is_err() {
            break;
        }
    }

    state.close_surface(&globals.connection);
    state.cached_slots.clear();
    state.cached_target = None;
    if let Some(source) = state.data_source.take() {
        source.destroy();
    }
    if let Some(selection) = state.selection.take() {
        selection.offer.destroy();
    }
    if let Some(device) = state.data_device.take()
        && device.version() >= 2
    {
        device.release();
    }
    if let Some(cursor_dev) = state.cursor_device.take() {
        cursor_dev.destroy();
    }
    for output in state.outputs.drain(..) {
        output.destroy();
    }
    if let Some(mgr) = state.xdg_output_mgr.take() {
        mgr.destroy();
    }
    let _ = globals.connection.flush();
    Ok(())
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wayland_client::protocol::wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" && version >= 1 => {
                if state.outputs.iter().any(|o| o.global_name == name) {
                    return;
                }
                let proxy: WlOutput = registry.bind(name, version.min(4), qh, name);
                let xdg_output = state
                    .xdg_output_mgr
                    .as_ref()
                    .map(|mgr| mgr.get_xdg_output(&proxy, qh, name));
                state.outputs.push(BoundOutput {
                    global_name: name,
                    proxy,
                    xdg_output,
                    name: None,
                    logical_pos: None,
                    logical_size: None,
                    physical_size: None,
                    scale: 1,
                });
                state.sync_outputs();
            }
            wayland_client::protocol::wl_registry::Event::GlobalRemove { name } => {
                if let Some(idx) = state.outputs.iter().position(|o| o.global_name == name) {
                    let removed = state.outputs.swap_remove(idx);
                    removed.destroy();
                    state.sync_outputs();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCompositor, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlCompositor,
        _: wayland_client::protocol::wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlShmPool,
        _: wayland_client::protocol::wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        busy: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            busy.store(false, Ordering::Release);
        }
    }
}

impl Dispatch<WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.output_mut(*global_name) else {
            return;
        };
        let mut sync = false;
        match event {
            wl_output::Event::Name { name } => {
                info.name = Some(name);
                sync = true;
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                info.physical_size = Some((width, height));
                sync = true;
            }
            wl_output::Event::Scale { factor } => {
                let scale = factor.max(1);
                info.scale = scale;
                sync = true;
                if let Some(active) = &mut state.active
                    && active.fractional_scale.is_none()
                {
                    active.scale = scale as f32;
                    state.needs_redraw = true;
                }
            }
            wl_output::Event::Done => sync = true,
            _ => {}
        }
        if sync {
            state.sync_outputs();
        }
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZxdgOutputManagerV1,
        _: wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.output_mut(*global_name) else {
            return;
        };
        let mut sync = false;
        match event {
            zxdg_output_v1::Event::Name { name } => {
                info.name = Some(name);
                sync = true;
            }
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info.logical_pos = Some((x, y));
                sync = true;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                info.logical_size = Some((width, height));
                sync = true;
            }
            zxdg_output_v1::Event::Done => sync = true,
            _ => {}
        }
        if sync {
            state.sync_outputs();
        }
    }
}

impl Dispatch<WpViewporter, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: wayland_protocols::wp::viewporter::client::wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: wayland_protocols::wp::viewporter::client::wp_viewport::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpFractionalScaleManagerV1,
        _: wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(active) = &mut state.active
        {
            let next = (scale as f32 / 120.0).max(0.5);
            if (active.scale - next).abs() > 0.001 {
                active.scale = next;
                state.needs_redraw = true;
            }
        }
    }
}

impl Dispatch<WpCursorShapeManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpCursorShapeManagerV1,
        _: wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpCursorShapeDeviceV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpCursorShapeDeviceV1,
        _: wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                surface.ack_configure(serial);
                if let Some(active) = &mut state.active {
                    if width > 0 {
                        active.logical_width = width;
                    }
                    if height > 0 {
                        active.logical_height = height;
                    }
                    active.configured = true;
                    state.needs_redraw = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(conn) = state.connection.clone() {
                    state.close_surface(&conn);
                }
                if state.exit_on_close {
                    state.should_quit = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                let pointer = seat.get_pointer(qh, ());
                if let Some(mgr) = &state.cursor_shape_mgr {
                    state.cursor_device = Some(mgr.get_pointer(&pointer, qh, ()));
                }
                state.pointer = Some(pointer);
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if state.data_device.is_none()
                && let Some(mgr) = &state.data_device_mgr
            {
                state.data_device = Some(mgr.get_data_device(seat, qh, ()));
            }
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_enter_serial = Some(serial);
                let pos = (surface_x as f32, surface_y as f32);
                state.pointer_pos = Some(pos);
                state.ctx.input.pointer = Some(pos);
                state.apply_cursor(state.current_cursor);
                state.needs_redraw = true;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let pos = (surface_x as f32, surface_y as f32);
                state.pointer_pos = Some(pos);
                state.ctx.input.pointer = Some(pos);
                state.needs_redraw = true;
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_enter_serial = None;
                state.pointer_pos = None;
                state.ctx.input.pointer = None;
                state.needs_redraw = true;
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                state.last_input_serial = Some(serial);
                let pressed = btn_state == wl_pointer::ButtonState::Pressed;
                state.ctx.input.pointer = state.pointer_pos;
                match button {
                    BTN_LEFT => {
                        if pressed {
                            state.ctx.input.pressed = true;
                            state.ctx.input.down = true;
                        } else {
                            state.ctx.input.released = true;
                            state.ctx.input.down = false;
                        }
                    }
                    BTN_RIGHT if pressed => state.ctx.input.secondary = true,
                    BTN_MIDDLE => {
                        if pressed {
                            state.ctx.input.middle_pressed = true;
                            state.ctx.input.middle_down = true;
                        } else {
                            state.ctx.input.middle_released = true;
                            state.ctx.input.middle_down = false;
                        }
                    }
                    _ => {}
                }
                state.needs_redraw = true;
            }
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(source),
            } => {
                state.pointer_axis_source = Some(source);
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => {
                let notched = matches!(
                    state.pointer_axis_source,
                    Some(wl_pointer::AxisSource::Wheel | wl_pointer::AxisSource::WheelTilt)
                );
                let delta = if notched {
                    state.ctx.input.scroll_notches = true;
                    value as f32 * 2.0
                } else {
                    value as f32
                };
                match axis {
                    wl_pointer::Axis::VerticalScroll => {
                        state.ctx.input.scroll += delta;
                    }
                    wl_pointer::Axis::HorizontalScroll => {
                        state.ctx.input.scroll_x += delta;
                    }
                    _ => {}
                }
                state.needs_redraw = true;
            }
            wl_pointer::Event::Frame => {
                state.pointer_axis_source = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                state.xkb.load_keymap(fd, size);
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.repeat_rate = rate;
                state.repeat_delay_ms = delay.max(0);
            }
            wl_keyboard::Event::Leave { .. } => {
                state.held_key = None;
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(xkb_state) = &mut state.xkb.state {
                    xkb_state.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                }
                let (shift, ctrl, _) = state.xkb.mods();
                state.ctx.input.shift = shift;
                state.ctx.input.command = ctrl;
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: WEnum::Value(key_state),
                ..
            } => match key_state {
                wl_keyboard::KeyState::Pressed => {
                    state.last_input_serial = Some(serial);
                    state.push_xkb_key(key);
                    if let Some(cb) = &state.on_key_press {
                        let keycode = key + 8;
                        let keysym = state
                            .xkb
                            .state
                            .as_ref()
                            .map_or(0, |s| s.key_get_one_sym(Keycode::new(keycode)).raw());
                        let base_keysym = state
                            .xkb
                            .keymap
                            .as_ref()
                            .and_then(|km| {
                                km.key_get_syms_by_level(Keycode::new(keycode), 0, 0)
                                    .first()
                                    .copied()
                            })
                            .map_or(keysym, |s| s.raw());
                        let (shift, ctrl, alt) = state.xkb.mods();
                        cb(KeyPressEvent {
                            keycode,
                            keysym,
                            base_keysym,
                            shift,
                            ctrl,
                            alt,
                        });
                        state.needs_redraw = true;
                    }
                    if state.repeat_rate > 0 && state.xkb.key_repeats(key) {
                        let delay = Duration::from_millis(state.repeat_delay_ms.max(0) as u64);
                        state.held_key = Some(HeldKey {
                            raw_key: key,
                            next_repeat: Instant::now() + delay,
                        });
                    }
                }
                wl_keyboard::KeyState::Released => {
                    if state.held_key.as_ref().is_some_and(|h| h.raw_key == key) {
                        state.held_key = None;
                    }
                    if let Some(cb) = &state.on_key_release {
                        let keycode = key + 8;
                        let keysym = state
                            .xkb
                            .state
                            .as_ref()
                            .map_or(0, |s| s.key_get_one_sym(Keycode::new(keycode)).raw());
                        let (shift, ctrl, alt) = state.xkb.mods();
                        cb(KeyReleaseEvent {
                            keycode,
                            keysym,
                            shift,
                            ctrl,
                            alt,
                        });
                        state.needs_redraw = true;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: wayland_client::protocol::wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event_created_child(
        opcode: u16,
        qhandle: &QueueHandle<Self>,
    ) -> Arc<dyn wayland_client::backend::ObjectData> {
        if opcode == wl_data_device::EVT_DATA_OFFER_OPCODE {
            return qhandle.make_data::<WlDataOffer, _>(());
        }
        panic!("unexpected wl_data_device event_created_child opcode {opcode}");
    }

    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.pending_offers.push((
                    id,
                    OfferState {
                        has_utf8: false,
                        has_legacy_utf8: false,
                    },
                ));
            }
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = state.selection.take() {
                    old.offer.destroy();
                }
                if let Some(offer) = id {
                    let mime = state
                        .take_pending_offer(&offer)
                        .and_then(|s| s.preferred_mime());
                    if let Some(mime) = mime {
                        state.selection = Some(SelectionOffer { offer, mime });
                    } else {
                        offer.destroy();
                    }
                }
            }
            wl_data_device::Event::Enter {
                id: Some(offer), ..
            } => {
                let _ = state.take_pending_offer(&offer);
                offer.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataOffer, ()> for State {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event
            && let Some(entry) = state.pending_offer_mut(offer)
        {
            if mime_type == MIME_UTF8 {
                entry.has_utf8 = true;
            } else if mime_type == MIME_UTF8_LEGACY {
                entry.has_legacy_utf8 = true;
            }
        }
    }
}

impl Dispatch<WlDataSource, ()> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                if let Some(text) = &state.clipboard_text {
                    let mut file = std::fs::File::from(fd);
                    let _ = file.write_all(text.as_bytes());
                }
            }
            wl_data_source::Event::Cancelled => {
                if state.data_source.as_ref() == Some(source) {
                    if let Some(old) = state.data_source.take() {
                        old.destroy();
                    }
                } else {
                    source.destroy();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_repeat_interval_calculation() {
        assert_eq!(key_repeat_interval(0), None);
        assert_eq!(key_repeat_interval(-5), None);
        assert_eq!(key_repeat_interval(25), Some(Duration::from_millis(40)));
        assert_eq!(key_repeat_interval(50), Some(Duration::from_millis(20)));
    }

    #[test]
    fn output_info_computes_exact_fractional_and_fallback_scales() {
        let exact = build_output_info(
            1,
            Some(String::from("HDMI-A-2")),
            Some((1600, 0)),
            Some((1920, 1080)),
            Some((1920, 1080)),
            1,
        )
        .expect("valid exact output");
        assert_eq!(exact.logical_x, 1600);
        assert_eq!(exact.logical_width, 1920);
        assert_eq!(exact.physical_width, 1920);
        assert!((exact.scale_factor - 1.0).abs() < 1e-6);

        let frac = build_output_info(
            2,
            Some(String::from("DP-1")),
            Some((0, 0)),
            Some((2048, 1152)),
            Some((2560, 1440)),
            2,
        )
        .expect("valid fractional output");
        assert!((frac.scale_factor - 1.25).abs() < 1e-6);

        let phys_only = build_output_info(
            3,
            Some(String::from("eDP-1")),
            None,
            None,
            Some((2880, 1800)),
            2,
        )
        .expect("valid fallback output");
        assert_eq!(phys_only.logical_width, 1440);
        assert_eq!(phys_only.logical_height, 900);
        assert!((phys_only.scale_factor - 2.0).abs() < 1e-6);
    }

    #[test]
    fn cursor_icon_maps_all_variants() {
        let cases = [
            (CursorIcon::Default, Shape::Default),
            (CursorIcon::Pointer, Shape::Pointer),
            (CursorIcon::Text, Shape::Text),
            (CursorIcon::VerticalText, Shape::VerticalText),
            (CursorIcon::Grab, Shape::Grab),
            (CursorIcon::Grabbing, Shape::Grabbing),
            (CursorIcon::ResizeHorizontal, Shape::EwResize),
            (CursorIcon::ResizeVertical, Shape::NsResize),
            (CursorIcon::ResizeNwse, Shape::NwseResize),
            (CursorIcon::ResizeNesw, Shape::NeswResize),
            (CursorIcon::ResizeColumn, Shape::ColResize),
            (CursorIcon::ResizeRow, Shape::RowResize),
            (CursorIcon::Move, Shape::Move),
            (CursorIcon::AllScroll, Shape::AllScroll),
            (CursorIcon::Crosshair, Shape::Crosshair),
            (CursorIcon::Cell, Shape::Cell),
            (CursorIcon::Progress, Shape::Progress),
            (CursorIcon::Wait, Shape::Wait),
            (CursorIcon::Copy, Shape::Copy),
            (CursorIcon::Alias, Shape::Alias),
            (CursorIcon::ContextMenu, Shape::ContextMenu),
            (CursorIcon::Help, Shape::Help),
            (CursorIcon::ZoomIn, Shape::ZoomIn),
            (CursorIcon::ZoomOut, Shape::ZoomOut),
            (CursorIcon::NotAllowed, Shape::NotAllowed),
        ];
        for (icon, expected) in cases {
            assert_eq!(cursor_shape_for(icon), expected, "{icon:?}");
        }
    }
}
