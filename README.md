# cpui-layer-shell

Native Wayland `wlr-layer-shell-unstable-v1` host for [`cpui`](https://github.com/DEEIX-AI/cpui).

Runs any `cpui::App` directly on a `zwlr_layer_surface_v1` backed by `wl_shm` shared-memory buffers (`memfd_create`, 256-byte row alignment) — without `winit` and without creating a GPU/Vulkan context.

## Supported Protocols

- **`zwlr_layer_shell_v1`** — `Layer`, `Anchor`, `Margin`, `exclusive_zone`, `KeyboardInteractivity`, and output targeting.
- **`wl_shm`** — triple-buffered `XRGB8888` / `ARGB8888` surfaces with sealed anonymous `memfd` pools.
- **`zxdg_output_manager_v1`** + **`wl_output`** — multi-monitor geometry, logical/physical dimensions, effective scale factors, and hotplug tracking.
- **`wp_fractional_scale_v1`** + **`wp_viewporter`** — crisp fractional HiDPI rendering with fallback to `wl_surface.set_buffer_scale`.
- **`wp_cursor_shape_v1`** — maps all 25 `cpui::CursorIcon` shapes.
- **`wl_keyboard`** + `xkbcommon` — layout-aware UTF-8 typing, shortcuts, `repeat_info` key repeat, and optional `on_key_release` callback.
- **`wl_pointer`** — motion, left/right/middle buttons, wheel (`scroll_notches`) and trackpad scrolling.
- **`wl_data_device_manager`** — UTF-8 clipboard copy and paste (`Ctrl+V` / `Shift+Insert`).

## Usage

```rust,no_run
use cpui::{App, Ui};
use cpui_layer_shell::{Anchor, Layer, LayerShellOptions};

struct Panel;
impl App for Panel {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.heading("Overlay");
    }
}

fn main() -> Result<(), cpui_layer_shell::Error> {
    let options = LayerShellOptions {
        namespace: String::from("my-overlay"),
        layer: Layer::Overlay,
        anchor: Anchor::TOP | Anchor::RIGHT,
        width: 460,
        height: 480,
        start_hidden: false,
        exit_on_close: true,
        ..Default::default()
    };
    cpui_layer_shell::run_with(options, |handle| {
        let _outputs = handle.outputs();
        Panel
    })
}
```

For daemons that start hidden (`start_hidden: true`) and need to drain background events before the surface is opened, use `cpui_layer_shell::run_with_tick(options, build, on_tick)`. `on_tick` runs on every event-loop wakeup even while hidden, and any queued handle commands (`show_with`, `hide`, `close`) are applied immediately in the same iteration.

## Example

```bash
CPUI_OUTPUT=HDMI-A-2 cargo run --example overlay
CPUI_OUTPUT=HDMI-A-2 cargo run --example overlay -- --auto-lifecycle-test
```

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
