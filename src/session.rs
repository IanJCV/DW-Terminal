use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::tty::{self, Shell};
use winit::event_loop::EventLoopProxy;

pub enum UserEvent {
    Term(u64, Event),
    /// The DX12 renderer finished booting on its thread.
    GpuReady,
}

/// Tags every terminal event with the id of the session that produced it.
#[derive(Clone)]
pub struct Proxy {
    pub proxy: EventLoopProxy<UserEvent>,
    pub id: u64,
}

impl EventListener for Proxy {
    fn send_event(&self, event: Event) {
        let _ = self.proxy.send_event(UserEvent::Term(self.id, event));
    }
}

pub struct Session {
    pub term: Arc<FairMutex<Term<Proxy>>>,
    sender: EventLoopSender,
    pub cols: usize,
    pub rows: usize,
    /// Child process id, used to pause a session.
    pub pid: Option<u32>,
}

pub fn window_size(cols: usize, rows: usize, cell_w: f32, cell_h: f32) -> WindowSize {
    WindowSize {
        num_cols: cols as u16,
        num_lines: rows as u16,
        cell_width: cell_w as u16,
        cell_height: cell_h as u16,
    }
}

impl Session {
    pub fn spawn(
        proxy: Proxy,
        program: String,
        args: Vec<String>,
        cols: usize,
        rows: usize,
        cell_w: f32,
        cell_h: f32,
        cwd: Option<std::path::PathBuf>,
    ) -> std::io::Result<Self> {
        let env = HashMap::from([
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLORTERM".to_string(), "truecolor".to_string()),
            ("TERM_PROGRAM".to_string(), "DWTerminal".to_string()),
        ]);
        let options = tty::Options {
            shell: Some(Shell::new(program, args)),
            working_directory: cwd.or_else(|| std::env::current_dir().ok()),
            drain_on_exit: false,
            env,
            escape_args: true,
        };
        let pty = tty::new(&options, window_size(cols, rows, cell_w, cell_h), 0)?;
        let pid = pty.child_watcher().pid().map(|p| p.get());
        let config = Config {
            scrolling_history: 20_000,
            ..Config::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &TermSize::new(cols, rows), proxy.clone())));
        let event_loop = EventLoop::new(term.clone(), proxy, pty, false, false)?;
        let sender = event_loop.channel();
        event_loop.spawn();
        Ok(Self {
            term,
            sender,
            cols,
            rows,
            pid,
        })
    }

    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let _ = self.sender.send(Msg::Input(bytes.into()));
    }

    pub fn resize(&mut self, cols: usize, rows: usize, cell_w: f32, cell_h: f32) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let _ = self.sender.send(Msg::Resize(window_size(cols, rows, cell_w, cell_h)));
        self.term.lock().resize(TermSize::new(cols, rows));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Stops the I/O thread; dropping the PTY then closes ConPTY and ends the child.
        let _ = self.sender.send(Msg::Shutdown);
    }
}
