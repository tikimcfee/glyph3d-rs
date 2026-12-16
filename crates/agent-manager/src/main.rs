//! `agent-manager`: the fleet's agents, tasks, friction, usage and sessions in a window of
//! their own. The model is `agent-manager-core`'s; this binary only draws it and turns
//! keys and clicks into its calls. An ordinary Wayland client, so Stage can host it.
//!
//! `--fixture` shows the core's realistic fixture instead of the bus. `--shot DIR` draws
//! every page offscreen into DIR as PNGs and exits.

mod draw;
mod gfx;
mod nav;
mod pages;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use agent_manager_core::{fixture, Model};
use chrono::Utc;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key as WKey, NamedKey};
use winit::window::{Window, WindowId};

use crate::nav::{Key, Nav, Outcome};
use crate::pages::{Filter, Row, Tab};

const USAGE: &str = "usage: agent-manager --fixture [--shot DIR]";

/// The model, where a person is in it, and what they see.
pub struct App {
    pub model: Model,
    pub nav: Nav,
}

impl App {
    pub fn fixture() -> App {
        let now = fixture::default_now();
        let mut model = Model::new();
        model.set_view(fixture::view(now), now);
        App {
            model,
            nav: Nav::default(),
        }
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
                // Fixture mode runs nothing: it says what it would have run.
                self.nav.status = format!("not run (fixture): {}", command.line());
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
    if !fixture {
        eprintln!(
            "agent-manager: only --fixture is wired so far (the bus driver lands next)\n{USAGE}"
        );
        std::process::exit(2);
    }
    let app = App::fixture();
    if let Some(dir) = shot {
        if let Err(e) = gfx::shots(app, &dir) {
            eprintln!("agent-manager: {e}");
            std::process::exit(1);
        }
        return;
    }
    let event_loop = match EventLoop::new() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("agent-manager: no display: {e}");
            std::process::exit(1);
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
