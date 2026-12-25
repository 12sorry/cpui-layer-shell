//! Tuff Mono-styled `wlr-layer-shell` overlay demo rendered entirely on the CPU via
//! `cpui-layer-shell`.
//!
//! Pass `--auto-lifecycle-test` to verify `start_hidden -> show -> resize/margin -> hide -> close`
//! and `LayerShellHandle::outputs` / `is_visible` via `eventfd` wakeup.

use std::time::Duration;

use cpui::{App, Color, FontSet, FontSpec, Key, Style, Theme, Ui};
use cpui_layer_shell::{
    Anchor, KeyboardInteractivity, Layer, LayerShellHandle, LayerShellOptions, Margin,
};

fn tuff_mono_theme() -> Theme {
    let mut theme = Theme::dark();
    theme.background = Color::hex(0x1c1d1b);
    theme.surface = Color::hex(0x242523);
    theme.muted = Color::hex(0x2d2f2b);
    theme.foreground = Color::hex(0xc9cbc4);
    theme.muted_foreground = Color::hex(0x8d9088);
    theme.border = Color::hex(0x363834);
    theme.border_strong = Color::hex(0x757871);
    theme.accent = Color::hex(0xe0875a);
    theme.accent_hover = Color::hex(0xea986f);
    theme.accent_active = Color::hex(0xcf7649);
    theme.accent_foreground = Color::hex(0x1c1d1b);
    theme.ring = Color::hex(0xe0875a);
    theme.secondary = Color::hex(0x242523);
    theme.secondary_foreground = Color::hex(0xc9cbc4);
    theme.selection = Color::hex(0x4a4c47);
    theme.radius_sm = 0.0;
    theme.radius = 0.0;
    theme.radius_lg = 0.0;
    theme.motion = 0.0;
    theme
}

struct DemoOverlay {
    handle: LayerShellHandle,
    query: String,
    instant_buyout: bool,
    show_resist: bool,
    show_life: bool,
    tall: bool,
    clicks: u32,
}

impl DemoOverlay {
    fn new(handle: LayerShellHandle) -> Self {
        Self {
            handle,
            query: String::new(),
            instant_buyout: true,
            show_resist: true,
            show_life: true,
            tall: false,
            clicks: 0,
        }
    }
}

impl App for DemoOverlay {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.key_pressed(Key::Escape) {
            self.handle.close();
            return;
        }

        let theme = ui.theme();
        let bg = theme.background;
        let card = theme.surface;
        let border = theme.border_strong;
        let border_subtle = theme.border;
        let muted = theme.muted_foreground;
        let subtle = Color::hex(0x696c65);
        let accent = theme.accent;

        ui.container(
            Style::column()
                .w_fill()
                .h_fill()
                .p(12)
                .gap(8)
                .bg(bg)
                .rounded(0.0)
                .border(1.0, border),
        )
        .children(|ui| {
            ui.container(Style::row().w_fill().gap(8)).children(|ui| {
                ui.heading("CPUI LAYER SHELL");
                ui.spacer();
                ui.text("PoE 2 · CPU").text_color(accent);
            });

            ui.container(
                Style::column()
                    .w_fill()
                    .p(12)
                    .gap(4)
                    .bg(card)
                    .rounded(0.0)
                    .border(1.0, border_subtle),
            )
            .children(|ui| {
                ui.heading("~2.5 exalted");
                ui.text("wl_shm · Tuff Mono · 0 GPU / Vulkan")
                    .text_color(muted);
            });

            ui.checkbox(&mut self.instant_buyout, "Instant buyout");
            ui.checkbox(&mut self.show_resist, "47% total Elemental Resistance");
            ui.checkbox(&mut self.show_life, "+72 total maximum Life");
            ui.text_input(&mut self.query)
                .placeholder("Type or Ctrl+V to test clipboard / repeat...");

            ui.container(Style::row().w_fill().gap(8)).children(|ui| {
                if ui.button(format_args!("Ping ({})", self.clicks)).clicked() {
                    self.clicks += 1;
                }
                if ui
                    .button(if self.tall { "Compact" } else { "Expand" })
                    .clicked()
                {
                    self.tall = !self.tall;
                    let (height, top) = if self.tall { (620, 180) } else { (480, 235) };
                    self.handle.set_size(461, height);
                    self.handle.set_margin(Margin {
                        top,
                        right: 40,
                        bottom: 0,
                        left: 0,
                    });
                }
                ui.spacer();
                if ui.button("Close (Esc)").clicked() {
                    self.handle.close();
                }
            });

            ui.spacer();
            ui.text("wlr-layer-shell · xdg-output · cursor-shape · clipboard")
                .text_color(subtle);
        });
    }
}

fn main() -> Result<(), cpui_layer_shell::Error> {
    let auto_lifecycle_test = std::env::args().any(|a| a == "--auto-lifecycle-test");
    let output_name = std::env::var("CPUI_OUTPUT").ok();

    let mut fonts = FontSet::default();
    fonts.ui = vec![FontSpec::Name(String::from("JetBrains Mono"))];

    let options = LayerShellOptions {
        namespace: String::from("cpui-layer-shell-demo"),
        layer: Layer::Overlay,
        anchor: Anchor::TOP | Anchor::RIGHT,
        width: 461,
        height: 480,
        margin: Margin {
            top: 235,
            right: 40,
            bottom: 0,
            left: 0,
        },
        exclusive_zone: -1,
        keyboard_interactivity: KeyboardInteractivity::OnDemand,
        output_name,
        transparent: false,
        start_hidden: auto_lifecycle_test,
        exit_on_close: !auto_lifecycle_test,
        on_key_press: None,
        on_key_release: None,
        theme: tuff_mono_theme(),
        fonts: Some(fonts),
    };

    cpui_layer_shell::run_with(options, move |handle| {
        if auto_lifecycle_test {
            let h = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let outputs = h.outputs();
                for o in &outputs {
                    println!(
                        "output: {:?} logical={}x{}+{}+{} physical={}x{} scale={:.2}",
                        o.name,
                        o.logical_width,
                        o.logical_height,
                        o.logical_x,
                        o.logical_y,
                        o.physical_width,
                        o.physical_height,
                        o.scale_factor
                    );
                }
                assert!(!h.is_visible(), "must start hidden");
                h.show();
                std::thread::sleep(Duration::from_millis(200));
                assert!(h.is_visible(), "must be visible after show()");
                h.set_size(461, 600);
                h.set_margin(Margin {
                    top: 200,
                    right: 60,
                    bottom: 0,
                    left: 0,
                });
                std::thread::sleep(Duration::from_millis(300));
                h.hide();
                std::thread::sleep(Duration::from_millis(150));
                assert!(!h.is_visible(), "must be hidden after hide()");
                h.close();
            });
        }
        DemoOverlay::new(handle)
    })
}
