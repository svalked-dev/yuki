//! niri-snow — анимированные обои «падающий снег на чёрном фоне».
//!
//! Программа создаёт по одному wlr-layer-shell слою `background` на каждый
//! выход (монитор), растянутый на весь экран, и рисует в него снег через
//! wl_shm. Работает в niri и любом другом композиторе с wlr-layer-shell.

mod snow;

use std::time::{Duration, Instant};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    delegate_noop,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
    Connection, QueueHandle,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use crate::snow::Snow;

/// Целевая частота кадров по умолчанию. Снег медленный, 30 fps достаточно
/// для плавности и в разы снижает нагрузку на CPU/композитор.
fn env_f32(name: &str, default: f32) -> f32 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(default)
}

/// Имя слоя (namespace) — по нему можно писать layer-rule в конфиге niri.
const NAMESPACE: &str = "snow";

fn main() {
    if let Err(err) = run() {
        eprintln!("niri-snow: ошибка: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut event_queue) = registry_queue_init::<App>(&conn)?;
    let qh = event_queue.handle();

    let compositor_state = CompositorState::bind(&globals, &qh)?;
    let layer_shell = LayerShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let output_state = OutputState::new(&globals, &qh);
    let downscale = env_f32("SNOW_DSF", 1.0).clamp(1.0, 16.0);
    let viewporter_enabled =
        downscale > 1.0 && std::env::var("SNOW_VIEWPORT").map(|v| v != "0").unwrap_or(true);
    let viewporter: Option<WpViewporter> = if viewporter_enabled {
        globals.bind(&qh, 1..=1, ()).ok()
    } else {
        None
    };
    let fps = env_f32("SNOW_FPS", 30.0).clamp(1.0, 240.0);

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        output_state,
        compositor_state,
        layer_shell,
        shm,
        viewporter,
        frame_interval: Duration::from_secs_f32(1.0 / fps),
        downscale,
        surfaces: Vec::new(),
    };

    // Первый roundtrip: получаем список выходов, создаём на них слои.
    // Configure-события придут уже во время roundtrip или в цикле ниже.
    event_queue.roundtrip(&mut app)?;

    loop {
        event_queue.blocking_dispatch(&mut app)?;
    }
}

/// Слой с снегом, привязанный к одному выходу (монитору).
struct OutputSurface {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    /// Растягивает уменьшенный буфер на весь логический размер поверхности.
    viewport: Option<WpViewport>,
    downscale: f32,
    pool: SlotPool,
    /// Логический размер поверхности (из configure).
    width: u32,
    height: u32,
    /// Масштаб буфера (1, 2, ...).
    scale: i32,
    configured: bool,
    /// Запрошен ли frame callback, который ещё не пришёл.
    frame_pending: bool,
    snow: Snow,
    last_draw: Option<Instant>,
}

impl OutputSurface {
    fn draw(&mut self, qh: &QueueHandle<App>) {
        if !self.configured || self.frame_pending || self.width == 0 || self.height == 0 {
            return;
        }

        let now = Instant::now();
        let dt = self
            .last_draw
            .map(|prev| now.duration_since(prev).as_secs_f32().min(0.1))
            .unwrap_or(0.0);
        self.last_draw = Some(now);
        self.snow.update(dt);

        let scale = self.scale.max(1) as f32;
        // Без wp_viewporter уменьшать буфер нельзя — он занял бы часть экрана.
        let downscale = if self.viewport.is_some() {
            self.downscale
        } else {
            1.0
        };
        let render_scale = scale / downscale;
        let buf_w = ((self.width as f32 * render_scale).ceil() as u32).max(1);
        let buf_h = ((self.height as f32 * render_scale).ceil() as u32).max(1);
        let stride = (buf_w * 4) as i32;

        let (buffer, canvas) = match self.pool.create_buffer(
            buf_w as i32,
            buf_h as i32,
            stride,
            wl_shm::Format::Xrgb8888,
        ) {
            Ok(buffer) => buffer,
            Err(err) => {
                eprintln!("niri-snow: не удалось создать буфер: {err}");
                return;
            }
        };

        self.snow.render(canvas, buf_w, buf_h, render_scale);

        let surface = self.layer.wl_surface();
        surface.damage_buffer(0, 0, buf_w as i32, buf_h as i32);

        if let Err(err) = buffer.attach_to(surface) {
            eprintln!("niri-snow: не удалось прикрепить буфер: {err}");
            return;
        }

        // Следующий кадр нарисуем по frame callback от композитора.
        surface.frame(qh, surface.clone());
        self.frame_pending = true;
        self.layer.commit();
    }
}

struct App {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor_state: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    viewporter: Option<WpViewporter>,
    frame_interval: Duration,
    downscale: f32,
    surfaces: Vec<OutputSurface>,
}

impl App {
    fn add_output(&mut self, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.surfaces.iter().any(|s| s.output == output) {
            return;
        }

        let scale = self
            .output_state
            .info(&output)
            .map(|info| info.scale_factor.max(1))
            .unwrap_or(1);

        let surface = self.compositor_state.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Background,
            Some(NAMESPACE),
            Some(&output),
        );

        // Фон на весь экран, без фокуса ввода.
        layer.set_anchor(Anchor::all());
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_exclusive_zone(-1);
        layer.set_size(0, 0);
        layer.wl_surface().set_buffer_scale(scale);
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(layer.wl_surface(), qh, ()));

        // Первичный commit без буфера — ждём configure от композитора.
        layer.commit();

        let pool = match SlotPool::new(4096, &self.shm) {
            Ok(pool) => pool,
            Err(err) => {
                eprintln!("niri-snow: не удалось создать пул памяти: {err}");
                return;
            }
        };

        self.surfaces.push(OutputSurface {
            output,
            layer,
            viewport,
            downscale: self.downscale,
            pool,
            width: 0,
            height: 0,
            scale,
            configured: false,
            frame_pending: false,
            snow: Snow::new(),
            last_draw: None,
        });
    }

    fn surface_index(&self, wl: &wl_surface::WlSurface) -> Option<usize> {
        self.surfaces
            .iter()
            .position(|s| s.layer.wl_surface() == wl)
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if new_factor < 1 {
            return;
        }
        let Some(idx) = self.surface_index(surface) else {
            return;
        };
        let os = &mut self.surfaces[idx];
        if os.scale != new_factor {
            os.scale = new_factor;
            surface.set_buffer_scale(new_factor);
            // Перерисуем в новом масштабе без паузы (если кадр уже в пути —
            // по callback'у).
            os.last_draw = None;
            os.draw(qh);
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        let interval = self.frame_interval;
        let Some(idx) = self.surface_index(surface) else {
            return;
        };
        let os = &mut self.surfaces[idx];
        os.frame_pending = false;
        // Frame callback приходит на каждом vblank (120 Гц). Вместо пустых
        // commit'ов между кадрами спим остаток интервала и только потом рисуем
        // и запрашиваем следующий callback — композитор получает меньше commit/с.
        if let Some(prev) = os.last_draw {
            let elapsed = Instant::now().duration_since(prev);
            if elapsed < interval {
                std::thread::sleep(interval - elapsed);
            }
        }
        os.draw(qh);
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.add_output(qh, output);
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let Some(info) = self.output_state.info(&output) else {
            return;
        };
        let scale = info.scale_factor.max(1);
        let Some(idx) = self.surfaces.iter().position(|s| s.output == output) else {
            return;
        };
        let os = &mut self.surfaces[idx];
        if os.scale != scale {
            os.scale = scale;
            os.layer.wl_surface().set_buffer_scale(scale);
            os.last_draw = None;
            os.draw(qh);
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.surfaces.retain(|s| s.output != output);
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        self.surfaces.retain(|s| &s.layer != layer);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(idx) = self.surfaces.iter().position(|s| &s.layer == layer) else {
            return;
        };

        let (mut w, mut h) = configure.new_size;
        if w == 0 || h == 0 {
            // Композитор оставил размер на наше усмотрение — берём логический
            // размер выхода (или оставляем прежний).
            let logical = self
                .output_state
                .info(&self.surfaces[idx].output)
                .and_then(|info| info.logical_size);
            if w == 0 {
                w = logical
                    .map(|(lw, _)| lw.max(0) as u32)
                    .unwrap_or(self.surfaces[idx].width);
            }
            if h == 0 {
                h = logical
                    .map(|(_, lh)| lh.max(0) as u32)
                    .unwrap_or(self.surfaces[idx].height);
            }
        }
        if w == 0 || h == 0 {
            return;
        }

        let os = &mut self.surfaces[idx];
        if os.width != w || os.height != h {
            os.width = w;
            os.height = h;
            os.snow.resize(w as f32, h as f32);
            os.last_draw = None;
        }
        if let Some(viewport) = &os.viewport {
            viewport.set_destination(w as i32, h as i32);
        }
        os.configured = true;
        os.draw(qh);
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_layer!(App);
delegate_registry!(App);
delegate_noop!(App: ignore WpViewporter);
delegate_noop!(App: ignore WpViewport);
