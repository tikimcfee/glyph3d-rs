//! `agent-manager`: the fleet's agents, tasks, friction, usage and sessions in a window of
//! their own. The model is `agent-manager-core`'s; this binary only draws it and turns
//! keys and clicks into its calls. An ordinary Wayland client, so Stage can host it.
//!
//! `--bus PATH` follows the bus at PATH (`<bus_dir>/control.sock`) through
//! `fleet_client::Fleet`; `--fixture` shows the core's realistic fixture instead. `--shot DIR`
//! draws every page offscreen into DIR as PNGs and exits.

mod draw;
mod gfx;
#[cfg(test)]
mod live_tests;
mod nav;
mod pages;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use agent_manager_core::{fixture, Model, Slice};
use chrono::Utc;
use fleet_client::Fleet;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key as WKey, NamedKey};
use winit::window::{Window, WindowId};

use crate::nav::{Key, Nav, Outcome};
use crate::pages::{Filter, Row, Tab};

const USAGE: &str = "usage: agent-manager (--bus <control.sock> | --fixture) [--shot DIR]";

/// The pages it follows on the bus.
const SLICES: [Slice; 5] = [
    Slice::Agents,
    Slice::Tasks,
    Slice::Friction,
    Slice::Usage,
    Slice::Sessions,
];

/// The model, where a person is in it, and what they see.
pub struct App {
    /// The fleet's last published model (or the fixture's).
    pub model: Model,
    pub nav: Nav,
    /// The bus driver; `None` shows the fixture and runs nothing.
    fleet: Option<Fleet>,
    version: u64,
}

impl App {
    pub fn fixture() -> App {
        let now = fixture::default_now();
        let mut model = Model::new();
        model.set_view(fixture::view(now), now);
        App {
            model,
            nav: Nav::default(),
            fleet: None,
            version: 0,
        }
    }

    /// Follows the bus at `socket`; `wake` runs on the driver's thread after each change.
    pub fn live(socket: PathBuf, wake: fleet_client::Wake) -> Result<App, String> {
        let fleet = Fleet::start(socket, "agent-manager", wake, &SLICES)?;
        let mut app = App {
            model: Model::new(),
            nav: Nav::default(),
            fleet: Some(fleet),
            version: 0,
        };
        app.sync();
        Ok(app)
    }

    /// Takes the driver's latest model and the answers to what this app sent.
    pub fn sync(&mut self) {
        let Some(fleet) = &self.fleet else { return };
        let snap = fleet.snapshot();
        if snap.version != self.version {
            self.version = snap.version;
            self.model = snap.model.clone();
            if let Some(e) = snap.last_error.as_ref().filter(|_| !snap.connected) {
                self.nav.status = format!("bus down: {e}");
            }
        }
        for reply in fleet.take_replies() {
            self.nav.status = match reply.result {
                Ok(_) => "done".to_string(),
                Err(e) => format!("failed: {e}"),
            };
        }
    }

    /// Sends a confirmed command to the bus, or says what it would send.
    fn run(&mut self, command: &agent_manager_core::commands::Command) {
        let rpc = command.action().map(|a| a.to_rpc());
        self.nav.status = match (&self.fleet, rpc) {
            (None, _) => format!("not run (fixture): {}", command.line()),
            (Some(fleet), Some(Ok(rpc))) => {
                fleet.rpc(rpc.target.as_str(), rpc.op, rpc.payload);
                format!("sent: {}", command.line())
            }
            (Some(_), Some(Err(e))) => format!("can't send: {e}"),
            (Some(_), None) => format!("can't send: {}", command.line()),
        };
    }

    pub fn rows(&self) -> Vec<Row> {
        self.rows_for(self.nav.tab(), &self.nav.filter)
    }

    fn rows_for(&self, tab: Tab, filter: &Filter) -> Vec<Row> {
        pages::rows(&self.model, tab, filter, self.now())
    }

    fn now(&self) -> chrono::DateTime<Utc> {
        self.model.read_at.unwrap_or_else(Utc::now)
    }

    /// Handles a key; true when the window should close.
    pub fn key(&mut self, key: Key) -> bool {
        let rows = self.rows();
        match self.nav.key(key, &rows, &self.model.view) {
            Outcome::Run(command) => {
                self.run(&command);
                false
            }
            Outcome::Quit => true,
            Outcome::Same | Outcome::Redraw => false,
        }
    }

    /// Handles a click on the hit box named `id`.
    pub fn click(&mut self, id: &str) {
        if let Some(i) = id
            .strip_prefix("tab:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.nav.tab_index = i.min(Tab::ALL.len() - 1);
        } else if let Some(i) = id.strip_prefix("row:").and_then(|s| s.parse().ok()) {
            self.nav.select_row(i);
        } else {
            let key = match id {
                "host" => Key::Char('h'),
                "search" => Key::Char('/'),
                "approve" => Key::Char('a'),
                "deny" => Key::Char('d'),
                "confirm:yes" => Key::Enter,
                "confirm:no" => Key::Escape,
                _ => return,
            };
            if id == "host" || id == "search" {
                self.nav.confirm = None;
                self.nav.searching = false;
            }
            self.key(key);
        }
    }

    pub fn draw(&self, size: (f32, f32), aspect: f32) -> glyph_ui::UiDrawList {
        draw::screen(
            &self.model,
            &self.nav,
            &self.rows(),
            size,
            aspect,
            self.now(),
        )
    }
}

struct Windowed {
    app: App,
    gfx: Option<gfx::Window>,
    window: Option<Arc<Window>>,
    pointer: (f32, f32),
    hits: Vec<glyph_ui::UiHitBox>,
}

impl ApplicationHandler for Windowed {
    /// The bus driver published a change.
    fn user_event(&mut self, _: &ActiveEventLoop, (): ()) {
        self.app.sync();
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Agent Manager")
            .with_inner_size(winit::dpi::LogicalSize::new(1440.0, 900.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("agent-manager: no window: {e}");
                event_loop.exit();
                return;
            }
        };
        self.gfx = Some(gfx::Window::new(Arc::clone(&window)));
        window.request_redraw();
        self.window = Some(window);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let (Some(window), Some(gfx)) = (&self.window, &mut self.gfx) else {
            return;
        };
        let scale = window.scale_factor() as f32;
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                gfx.resize(size.width, size.height);
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let s = window.inner_size();
                let logical = (s.width as f32 / scale, s.height as f32 / scale);
                let dl = self.app.draw(logical, gfx.aspect());
                gfx.present(&dl, scale);
                self.hits = dl.hit_boxes;
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let key = match &event.logical_key {
                    WKey::Named(NamedKey::ArrowUp) => Key::Up,
                    WKey::Named(NamedKey::ArrowDown) => Key::Down,
                    WKey::Named(NamedKey::PageUp) => Key::PageUp,
                    WKey::Named(NamedKey::PageDown) => Key::PageDown,
                    WKey::Named(NamedKey::Home) => Key::Home,
                    WKey::Named(NamedKey::End) => Key::End,
                    WKey::Named(NamedKey::Enter) => Key::Enter,
                    WKey::Named(NamedKey::Escape) => Key::Escape,
                    WKey::Named(NamedKey::Backspace) => Key::Backspace,
                    WKey::Named(NamedKey::Tab) => Key::Tab,
                    WKey::Named(NamedKey::Space) => Key::Char(' '),
                    WKey::Character(s) => match s.chars().next() {
                        Some(c) => Key::Char(c),
                        None => return,
                    },
                    _ => return,
                };
                if self.app.key(key) {
                    event_loop.exit();
                }
                window.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = (position.x as f32 / scale, position.y as f32 / scale);
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                let (px, py) = self.pointer;
                let hit = self.hits.iter().rev().find(|h| {
                    let [x, y, w, hh] = h.rect;
                    px >= x && px < x + w && py >= y && py < y + hh
                });
                if let Some(id) = hit.map(|h| h.id.clone()) {
                    self.app.click(&id);
                    window.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 30.0,
                };
                let key = if lines > 0.0 { Key::Up } else { Key::Down };
                for _ in 0..(lines.abs().round() as usize).max(1) {
                    self.app.key(key.clone());
                }
                window.request_redraw();
            }
            _ => {}
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fixture = args.iter().any(|a| a == "--fixture");
    let shot = args
        .iter()
        .position(|a| a == "--shot")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return;
    }
    let bus = args
        .iter()
        .position(|a| a == "--bus")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    if let (true, Some(dir)) = (fixture, &shot) {
        if let Err(e) = gfx::shots(App::fixture(), dir) {
            eprintln!("agent-manager: {e}");
            std::process::exit(1);
        }
        return;
    }
    let event_loop = match EventLoop::<()>::with_user_event().build() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("agent-manager: no display: {e}");
            std::process::exit(1);
        }
    };
    let app = match (fixture, bus) {
        (true, _) => App::fixture(),
        (false, Some(socket)) => {
            let proxy = event_loop.create_proxy();
            let wake: fleet_client::Wake = Arc::new(move || {
                // The window is gone when this fails; nothing is left to wake.
                let _ = proxy.send_event(());
            });
            match App::live(socket, wake) {
                Ok(app) => app,
                Err(e) => {
                    eprintln!("agent-manager: {e}");
                    std::process::exit(1);
                }
            }
        }
        (false, None) => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let mut w = Windowed {
        app,
        gfx: None,
        window: None,
        pointer: (0.0, 0.0),
        hits: Vec::new(),
    };
    if let Err(e) = event_loop.run_app(&mut w) {
        eprintln!("agent-manager: {e}");
        std::process::exit(1);
    }
}
