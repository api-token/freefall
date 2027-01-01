//! The `--background` session indicator: a tiny layer-shell pill at the bottom of the focused
//! monitor. It takes no keyboard focus, lets clicks through, and is not a window, so compositor
//! shortcuts such as "close active window" never reach it.
use std::{
    io::{ErrorKind, Write},
    os::fd::AsFd,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use tiny_skia::{FillRule, Pixmap, Stroke, Transform};
use tokio::{runtime::Handle, sync::watch, time::sleep};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    backend::WaylandError,
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_compositor::WlCompositor,
        wl_region::WlRegion,
        wl_registry,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::{
    bar::MicLevelSmoother,
    ink::{Color, TextBlock, pixmap_to_bgra_in_place, rounded_rect_path},
};

const NAMESPACE: &str = "freefall-pill";
const FRAME: Duration = Duration::from_millis(33);
const REOPEN_DELAY: Duration = Duration::from_millis(500);
const HEIGHT: u32 = 22;
const WIDTH: u32 = 56;
const BOTTOM_MARGIN: i32 = 10;
const NOTICE_FONT: f64 = 12.0;
const NOTICE_MAX_CHARS: usize = 60;
const NOTICE_PADDING: u32 = 12;
/// Relative height of each level bar.
const BARS: [f32; 7] = [0.45, 0.7, 0.9, 1.0, 0.9, 0.7, 0.45];

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum View {
    Hidden,
    Connecting,
    /// In session, with the microphone level or `None` while it is off.
    Live {
        level: Option<f32>,
    },
    Notice(String),
}

pub(crate) struct Pill {
    view: watch::Sender<View>,
}

impl Pill {
    pub(crate) fn start(runtime: &Handle) -> Self {
        let (view, updates) = watch::channel(View::Hidden);
        let runtime = runtime.clone();
        let spawned = thread::Builder::new()
            .name("pill".into())
            .spawn(move || runtime.block_on(serve(updates)));
        if let Err(err) = spawned {
            eprintln!("[PILL] Could not start the session pill: {err}");
        }
        Self { view }
    }

    pub(crate) fn show(&self, view: View) {
        self.view.send_if_modified(|current| {
            let changed = *current != view;
            *current = view;
            changed
        });
    }
}

/// The surface exists only while there is something to show. Ends when `Pill` is dropped.
async fn serve(mut updates: watch::Receiver<View>) {
    while updates.wait_for(|view| *view != View::Hidden).await.is_ok() {
        if let Err(err) = present(&updates).await {
            // The session itself is unaffected, so wait for the next one.
            eprintln!("[PILL] {err:#}");
            if updates
                .wait_for(|view| *view == View::Hidden)
                .await
                .is_err()
            {
                return;
            }
        }
        if updates.has_changed().is_err() {
            return;
        }
    }
}

/// Draw until the pill is hidden or needs another surface.
async fn present(updates: &watch::Receiver<View>) -> Result<()> {
    let size = logical_size(&updates.borrow())?;
    let mut surface = Surface::open(size)?;
    let started = Instant::now();
    let mut smoother = MicLevelSmoother::default();
    loop {
        let view = updates.borrow().clone();
        // A closed channel means the app is quitting.
        if view == View::Hidden || updates.has_changed().is_err() || logical_size(&view)? != size {
            return Ok(());
        }
        if surface.state.closed {
            // Its monitor went away. Move to another one.
            drop(surface);
            sleep(REOPEN_DELAY).await;
            return Ok(());
        }
        let now = Instant::now();
        if let View::Live { level } = view {
            smoother.step(level.unwrap_or(0.0), now);
        }
        let frame = paint(
            &view,
            size,
            surface.state.scale_120 as f32 / 120.0,
            smoother.value(),
            now.duration_since(started).as_secs_f32(),
        )?;
        surface.commit(frame)?;
        sleep(FRAME).await;
        surface.pump()?;
    }
}

fn notice_text(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() <= NOTICE_MAX_CHARS {
        return line.to_owned();
    }
    let cut: String = line.chars().take(NOTICE_MAX_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

fn logical_size(view: &View) -> Result<(u32, u32)> {
    Ok(match view {
        View::Notice(text) => {
            let block = TextBlock::new(&notice_text(text), NOTICE_FONT, i32::MAX / 4)?;
            (
                block.width.max(0) as u32 + 1 + 2 * NOTICE_PADDING,
                HEIGHT + 2,
            )
        }
        _ => (WIDTH, HEIGHT),
    })
}

fn fill(pixmap: &mut Pixmap, rect: [f32; 4], color: Color) {
    let [x, y, w, h] = rect;
    if let Some(path) = rounded_rect_path(x, y, w, h, w.min(h) / 2.0) {
        pixmap.fill_path(
            &path,
            &color.paint(),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn paint(view: &View, size: (u32, u32), scale: f32, level: f32, time: f32) -> Result<Pixmap> {
    let scaled = |v: u32| ((v as f32 * scale).round() as u32).max(1);
    let (w, h) = (scaled(size.0), scaled(size.1));
    let mut pixmap = Pixmap::new(w, h).context("Failed to allocate the pill")?;
    let (w, h) = (w as f32, h as f32);

    let inset = scale / 2.0;
    if let Some(path) = rounded_rect_path(inset, inset, w - scale, h - scale, (h - scale) / 2.0) {
        let stroke = Stroke {
            width: scale,
            ..Default::default()
        };
        let identity = Transform::identity();
        let body = Color(0.06, 0.06, 0.07, 0.92).paint();
        pixmap.fill_path(&path, &body, FillRule::Winding, identity, None);
        let border = match view {
            View::Notice(_) => Color(0.95, 0.35, 0.32, 0.8),
            _ => Color(1.0, 1.0, 1.0, 0.16),
        };
        pixmap.stroke_path(&path, &border.paint(), &stroke, identity, None);
    }

    let (dot, gap) = (2.5 * scale, 2.5 * scale);
    let row = |count: usize| (w - count as f32 * dot - (count - 1) as f32 * gap) / 2.0;
    match view {
        View::Hidden => {}
        View::Connecting => {
            let (dot, gap) = (3.5 * scale, 3.5 * scale);
            let left = (w - 3.0 * dot - 2.0 * gap) / 2.0;
            for i in 0..3 {
                let pulse = 0.5 + 0.5 * (time * 6.0 - i as f32 * 0.9).sin();
                let x = left + i as f32 * (dot + gap);
                let color = Color(1.0, 1.0, 1.0, 0.25 + 0.65 * f64::from(pulse));
                fill(&mut pixmap, [x, (h - dot) / 2.0, dot, dot], color);
            }
        }
        View::Live { level: mic } => {
            let left = row(BARS.len());
            let alpha = if mic.is_some() { 0.95 } else { 0.35 };
            for (i, shape) in BARS.iter().enumerate() {
                let sway = 0.75 + 0.25 * (time * 11.0 + i as f32 * 1.7).sin();
                let reach = (h - 9.0 * scale - dot) * shape * sway;
                let height = dot + reach * level.sqrt();
                let x = left + i as f32 * (dot + gap);
                let color = Color(1.0, 1.0, 1.0, alpha);
                fill(&mut pixmap, [x, (h - height) / 2.0, dot, height], color);
            }
        }
        View::Notice(text) => {
            let font = NOTICE_FONT * f64::from(scale);
            let block = TextBlock::new(&notice_text(text), font, i32::MAX / 4)?;
            block.draw(
                &mut pixmap,
                ((w - block.width as f32) / 2.0).round() as i32,
                ((h - block.height as f32) / 2.0).round() as i32,
                Color(0.96, 0.97, 0.98, 1.0),
            );
        }
    }
    Ok(pixmap)
}

struct State {
    configured: bool,
    closed: bool,
    scale_120: u32,
}

struct Surface {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    size: (u32, u32),
    layer: ZwlrLayerSurfaceV1,
    surface: WlSurface,
    viewport: Option<WpViewport>,
    fractional: Option<WpFractionalScaleV1>,
    shm: WlShm,
    last: Option<Pixmap>,
}

impl Surface {
    fn open(size: (u32, u32)) -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let q = queue.handle();
        let compositor: WlCompositor = globals.bind(&q, 1..=4, ())?;
        let shm: WlShm = globals.bind(&q, 1..=1, ())?;
        let shell: ZwlrLayerShellV1 = globals
            .bind(&q, 1..=4, ())
            .context("The session pill needs a compositor with wlr-layer-shell")?;
        let surface = compositor.create_surface(&q, ());
        // An empty input region passes every click to what is underneath.
        let region = compositor.create_region(&q, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let (viewport, fractional) = match (
            globals.bind::<WpViewporter, _, _>(&q, 1..=1, ()),
            globals.bind::<WpFractionalScaleManagerV1, _, _>(&q, 1..=1, ()),
        ) {
            (Ok(viewporter), Ok(scales)) => (
                Some(viewporter.get_viewport(&surface, &q, ())),
                Some(scales.get_fractional_scale(&surface, &q, ())),
            ),
            _ => (None, None),
        };
        // Without an output the compositor picks the focused monitor.
        let layer =
            shell.get_layer_surface(&surface, None, Layer::Overlay, NAMESPACE.into(), &q, ());
        layer.set_anchor(Anchor::Bottom);
        layer.set_margin(0, 0, BOTTOM_MARGIN, 0);
        layer.set_exclusive_zone(0);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(size.0, size.1);
        surface.commit();
        let mut state = State {
            configured: false,
            closed: false,
            scale_120: 120,
        };
        while !state.configured && !state.closed {
            queue.blocking_dispatch(&mut state)?;
        }
        Ok(Self {
            conn,
            queue,
            state,
            size,
            layer,
            surface,
            viewport,
            fractional,
            shm,
            last: None,
        })
    }

    fn commit(&mut self, mut frame: Pixmap) -> Result<()> {
        // A configure takes effect on the next commit, so it needs one even without a new frame.
        let configured = std::mem::take(&mut self.state.configured);
        if !configured && self.last.as_ref() == Some(&frame) {
            return Ok(());
        }
        self.last = Some(frame.clone());
        pixmap_to_bgra_in_place(&mut frame);
        let mut file = match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) => tempfile::tempfile_in(dir)?,
            None => tempfile::tempfile()?,
        };
        file.write_all(frame.data())?;
        let (w, h) = (frame.width() as i32, frame.height() as i32);
        let q = self.queue.handle();
        let pool = self.shm.create_pool(file.as_fd(), w * 4 * h, &q, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &q, ());
        pool.destroy();
        let size = (self.size.0 as i32, self.size.1 as i32);
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(size.0, size.1);
        }
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage(0, 0, size.0, size.1);
        self.surface.commit();
        self.queue.flush()?;
        Ok(())
    }

    /// Handle whatever the compositor has sent, without waiting for more.
    fn pump(&mut self) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        self.queue.flush()?;
        if let Some(read) = self.queue.prepare_read() {
            match read.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        if let Some(fractional) = self.fractional.take() {
            fractional.destroy();
        }
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        self.layer.destroy();
        self.surface.destroy();
        let _ = self.conn.flush();
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore WpFractionalScaleManagerV1);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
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
            && scale > 0
        {
            state.scale_120 = scale;
        }
    }
}

impl Dispatch<WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_tiny_and_grows_only_for_a_notice() -> Result<()> {
        for view in [View::Connecting, View::Live { level: Some(1.0) }] {
            assert_eq!(logical_size(&view)?, (WIDTH, HEIGHT));
        }
        let (width, height) = logical_size(&View::Notice("word ".repeat(100)))?;
        assert!(width > WIDTH && width < 560, "{width}");
        assert_eq!(height, HEIGHT + 2);
        Ok(())
    }

    #[test]
    fn level_raises_the_bars_within_the_pill() -> Result<()> {
        let lit = |level: f32| -> Result<usize> {
            let view = View::Live { level: Some(level) };
            let frame = paint(&view, (WIDTH, HEIGHT), 2.0, level, 0.0)?;
            assert_eq!((frame.width(), frame.height()), (2 * WIDTH, 2 * HEIGHT));
            Ok(frame.pixels().iter().filter(|p| p.red() > 200).count())
        };
        assert!(lit(1.0)? > 2 * lit(0.0)?);
        Ok(())
    }

    /// Run by hand to look at the pill: `cargo test --lib pill::tests::preview -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "draws on the current Wayland display"]
    async fn preview() {
        let pill = Pill::start(&Handle::current());
        pill.show(View::Connecting);
        sleep(Duration::from_secs(3)).await;
        for step in 0..60 {
            let level = Some((step as f32 * 0.4).sin().abs());
            pill.show(View::Live { level });
            sleep(Duration::from_millis(50)).await;
        }
        pill.show(View::Live { level: None });
        sleep(Duration::from_secs(2)).await;
        pill.show(View::Notice("Backend error: screen capture failed".into()));
        sleep(Duration::from_secs(3)).await;
        pill.show(View::Hidden);
        sleep(Duration::from_millis(300)).await;
    }
}
