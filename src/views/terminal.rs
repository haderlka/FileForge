//! Embedded terminal: ConPTY (via portable-pty) + alacritty's VT emulator,
//! rendered with egui.
//!
//! Folder linking works both ways:
//! * shell -> app: each shell is started with a tiny prompt hook that emits
//!   the OSC 7 "current directory" escape sequence; we sniff it from the
//!   output stream.
//! * app -> shell: we type a `cd` command into the shell.

use crate::fsutil;
use crate::plugin::{LinkEvent, View, ViewCtx, ViewFactory, ViewInit};
use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color as AColor, CursorShape, NamedColor, Processor, Rgb};
use eframe::egui::{self, Color32, FontId, Key, Pos2, Rect, Sense, Vec2};
use parking_lot::Mutex;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// ---------------------------------------------------------------------------
// Shell profiles
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShellKind {
    PowerShell,
    Cmd,
    Bash,
    Wsl,
}

#[derive(Clone, Debug)]
pub struct ShellProfile {
    pub id: String,
    pub name: String,
    pub program: PathBuf,
    pub kind: ShellKind,
}

fn which(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(exe)).find(|p| p.is_file())
}

/// Detects installed shells (like VS Code's terminal profile list).
pub fn detect_shells() -> Vec<ShellProfile> {
    let mut v = Vec::new();
    let mut add = |id: &str, name: &str, program: Option<PathBuf>, kind| {
        if let Some(program) = program {
            v.push(ShellProfile {
                id: id.into(),
                name: name.into(),
                program,
                kind,
            });
        }
    };
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".into());
    add(
        "pwsh",
        "PowerShell 7",
        which("pwsh.exe").or_else(|| Some(PathBuf::from(format!("{pf}\\PowerShell\\7\\pwsh.exe"))).filter(|p| p.is_file())),
        ShellKind::PowerShell,
    );
    add("powershell", "Windows PowerShell", which("powershell.exe"), ShellKind::PowerShell);
    add("cmd", "Command Prompt", which("cmd.exe"), ShellKind::Cmd);
    let git_bash = [format!("{pf}\\Git\\bin\\bash.exe"), "C:\\Program Files\\Git\\bin\\bash.exe".into()]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .or_else(|| {
            which("git.exe")
                .and_then(|g| g.parent()?.parent().map(|r| r.join("bin\\bash.exe")))
                .filter(|p| p.is_file())
        });
    add("gitbash", "Git Bash", git_bash, ShellKind::Bash);
    add("wsl", "WSL", which("wsl.exe"), ShellKind::Wsl);
    v
}

fn base64_utf16(s: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

fn build_command(p: &ShellProfile, cwd: &Path) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(&p.program);
    cmd.cwd(cwd);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("TERM_PROGRAM", "FileForge");
    let osc7_bash = r#"printf '\033]7;file://localhost%s\007' "$PWD""#;
    match p.kind {
        ShellKind::PowerShell => {
            // Wrap the user's prompt (incl. oh-my-posh etc.) to also report the cwd.
            let script = r#"
$global:__ff_prompt = $function:prompt
function global:prompt {
  $l = $executionContext.SessionState.Path.CurrentLocation
  $o = ''
  if ($l.Provider.Name -eq 'FileSystem') { $o = "$([char]27)]7;file://localhost/$($l.ProviderPath -replace '\\','/')$([char]7)" }
  $o + (& $global:__ff_prompt)
}"#;
            cmd.args(["-NoLogo", "-NoExit", "-EncodedCommand", &base64_utf16(script)]);
        }
        ShellKind::Cmd => {
            let prompt = std::env::var("PROMPT").unwrap_or_else(|_| "$P$G".into());
            cmd.env("PROMPT", format!("$E]7;file://localhost/$P$E\\{prompt}"));
        }
        ShellKind::Bash => {
            cmd.args(["--login", "-i"]);
            cmd.env("PROMPT_COMMAND", osc7_bash);
            cmd.env("CHERE_INVOKING", "1"); // keep the start dir in Git Bash
        }
        ShellKind::Wsl => {
            cmd.args(["--cd", &cwd.to_string_lossy()]);
            cmd.env("PROMPT_COMMAND", osc7_bash);
            cmd.env("WSLENV", "PROMPT_COMMAND/u:TERM_PROGRAM/u");
        }
    }
    cmd
}

fn cd_command(kind: ShellKind, p: &Path) -> String {
    let s = p.to_string_lossy();
    match kind {
        // Esc clears a half-typed line in PSReadLine / cmd, Ctrl+U in bash.
        ShellKind::PowerShell => format!("\x1bSet-Location -LiteralPath '{}'\r", s.replace('\'', "''")),
        ShellKind::Cmd => format!("\x1bcd /d \"{s}\"\r"),
        ShellKind::Bash => format!("\x15cd '{}'\r", fsutil::to_posix(p).replace('\'', r"'\''")),
        ShellKind::Wsl => format!("\x15cd \"$(wslpath '{}')\"\r", s.replace('\'', r"'\''")),
    }
}

// ---------------------------------------------------------------------------
// OSC 7 / OSC 9;9 sniffer (sequences may be split across reads)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OscSniffer {
    buf: Vec<u8>,
    in_osc: bool,
    esc: bool,
}

impl OscSniffer {
    fn feed(&mut self, data: &[u8], out: &mut Vec<PathBuf>) {
        for &b in data {
            if self.in_osc {
                if b == 0x07 || (self.esc && b == b'\\') {
                    if self.esc {
                        self.buf.pop();
                    }
                    self.finish(out);
                    self.in_osc = false;
                    self.esc = false;
                } else {
                    self.esc = b == 0x1b;
                    self.buf.push(b);
                    if self.buf.len() > 4096 {
                        self.in_osc = false;
                        self.buf.clear();
                    }
                }
            } else if self.esc && b == b']' {
                self.in_osc = true;
                self.esc = false;
                self.buf.clear();
            } else {
                self.esc = b == 0x1b;
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<PathBuf>) {
        let s = String::from_utf8_lossy(&self.buf);
        let payload = s.strip_prefix("7;").or_else(|| s.strip_prefix("9;9;"));
        if let Some(p) = payload {
            let p = p.trim().trim_matches('"');
            if !p.is_empty() {
                let path = fsutil::from_posix(p);
                if path.is_absolute() {
                    out.push(path);
                }
            }
        }
        self.buf.clear();
    }
}

// ---------------------------------------------------------------------------
// Terminal session
// ---------------------------------------------------------------------------

/// Bytes to the shell go through a channel to a dedicated writer thread, so
/// neither the UI nor the reader (which holds the screen lock) ever blocks on
/// the ConPTY input pipe.
type Writer = crossbeam_channel::Sender<Vec<u8>>;

#[derive(Clone)]
struct Listener {
    writer: Writer,
    title: Arc<Mutex<Option<String>>>,
    ctx: egui::Context,
}

impl EventListener for Listener {
    fn send_event(&self, ev: TermEvent) {
        match ev {
            // Answers to terminal queries (cursor position, device attributes...).
            // ConPTY waits for some of these at start-up.
            TermEvent::PtyWrite(s) => {
                let _ = self.writer.send(s.into_bytes());
            }
            TermEvent::Title(t) => *self.title.lock() = Some(t),
            TermEvent::ResetTitle => *self.title.lock() = None,
            TermEvent::ClipboardStore(_, s) => self.ctx.copy_text(s),
            _ => {}
        }
    }
}

struct Session {
    term: Arc<Mutex<Term<Listener>>>,
    writer: Writer,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    exited: Arc<AtomicBool>,
    cwd_reports: Arc<Mutex<Vec<PathBuf>>>,
    title: Arc<Mutex<Option<String>>>,
    size: (u16, u16),
}

impl Session {
    fn spawn(profile: &ShellProfile, cwd: &Path, ctx: &egui::Context) -> Result<Self, String> {
        let pty = native_pty_system();
        let size = PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = pty.openpty(size).map_err(|e| e.to_string())?;
        let child = pair.slave.spawn_command(build_command(profile, cwd)).map_err(|e| e.to_string())?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let mut pty_writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        let (writer, write_rx) = crossbeam_channel::unbounded::<Vec<u8>>();
        std::thread::Builder::new()
            .name("pty-writer".into())
            .spawn(move || {
                for bytes in write_rx {
                    if pty_writer.write_all(&bytes).and_then(|_| pty_writer.flush()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let title = Arc::new(Mutex::new(None));
        let listener = Listener {
            writer: writer.clone(),
            title: title.clone(),
            ctx: ctx.clone(),
        };
        let config = TermConfig {
            scrolling_history: 10_000,
            ..Default::default()
        };
        let term = Arc::new(Mutex::new(Term::new(config, &TermSize::new(80, 24), listener)));
        let exited = Arc::new(AtomicBool::new(false));
        let cwd_reports = Arc::new(Mutex::new(Vec::new()));

        let (t, ex, cr, c) = (term.clone(), exited.clone(), cwd_reports.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut parser: Processor = Processor::new();
                let mut sniffer = OscSniffer::default();
                let mut buf = vec![0u8; 64 * 1024];
                let mut found = Vec::new();
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            sniffer.feed(&buf[..n], &mut found);
                            if !found.is_empty() {
                                cr.lock().append(&mut found);
                            }
                            parser.advance(&mut *t.lock(), &buf[..n]);
                            c.request_repaint();
                        }
                    }
                }
                ex.store(true, Ordering::Relaxed);
                c.request_repaint();
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            term,
            writer,
            master: pair.master,
            child,
            exited,
            cwd_reports,
            title,
            size: (80, 24),
        })
    }

    fn write(&self, bytes: &[u8]) {
        let _ = self.writer.send(bytes.to_vec());
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if (cols, rows) == self.size || cols < 2 || rows < 1 {
            return;
        }
        self.size = (cols, rows);
        self.term.lock().resize(TermSize::new(cols as usize, rows as usize));
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

pub struct TerminalView {
    ctx: egui::Context,
    profile: ShellProfile,
    session: Option<Session>,
    error: Option<String>,
    cwd: PathBuf,
    font_size: f32,
    scroll_accum: f32,
}

impl TerminalView {
    pub fn new(ctx: egui::Context, profile: ShellProfile, cwd: PathBuf) -> Self {
        let mut v = Self {
            ctx,
            profile,
            session: None,
            error: None,
            cwd,
            font_size: 13.5,
            scroll_accum: 0.0,
        };
        v.start();
        v
    }

    fn start(&mut self) {
        let cwd = fsutil::nearest_existing(&self.cwd);
        match Session::spawn(&self.profile, &cwd, &self.ctx) {
            Ok(s) => {
                self.session = Some(s);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn handle_input(&mut self, ui: &egui::Ui) {
        let Some(s) = &self.session else { return };
        let mode = *s.term.lock().mode();
        let app_cursor = mode.contains(TermMode::APP_CURSOR);
        let events = ui.input(|i| i.events.clone());
        let mut out: Vec<u8> = Vec::new();
        for ev in events {
            match ev {
                egui::Event::Text(t) => out.extend_from_slice(t.as_bytes()),
                egui::Event::Copy => out.push(0x03), // Ctrl+C = interrupt, like a real terminal
                egui::Event::Cut => out.push(0x18),
                egui::Event::Paste(t) => {
                    let t = t.replace("\r\n", "\r").replace('\n', "\r");
                    if mode.contains(TermMode::BRACKETED_PASTE) {
                        out.extend_from_slice(b"\x1b[200~");
                        out.extend_from_slice(t.as_bytes());
                        out.extend_from_slice(b"\x1b[201~");
                    } else {
                        out.extend_from_slice(t.as_bytes());
                    }
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers: m,
                    ..
                } => {
                    if m.ctrl && !m.alt {
                        // Ctrl+letter -> control code.
                        let name = key.name();
                        if name.len() == 1 {
                            let c = name.as_bytes()[0];
                            if c.is_ascii_alphabetic() {
                                out.push(c.to_ascii_uppercase() - b'A' + 1);
                                continue;
                            }
                        }
                        if key == Key::OpenBracket {
                            out.push(0x1b);
                            continue;
                        }
                    }
                    let modc = 1 + (m.shift as u8) + 2 * (m.alt as u8) + 4 * (m.ctrl as u8);
                    let arrow = |c: char| -> Vec<u8> {
                        if modc > 1 {
                            format!("\x1b[1;{modc}{c}").into_bytes()
                        } else if app_cursor {
                            format!("\x1bO{c}").into_bytes()
                        } else {
                            format!("\x1b[{c}").into_bytes()
                        }
                    };
                    let tilde = |n: u8| -> Vec<u8> {
                        if modc > 1 {
                            format!("\x1b[{n};{modc}~").into_bytes()
                        } else {
                            format!("\x1b[{n}~").into_bytes()
                        }
                    };
                    let seq: Option<Vec<u8>> = match key {
                        Key::Enter => Some(b"\r".to_vec()),
                        Key::Backspace => Some(if m.ctrl { vec![0x08] } else { vec![0x7f] }),
                        Key::Tab => Some(if m.shift { b"\x1b[Z".to_vec() } else { b"\t".to_vec() }),
                        Key::Escape => Some(vec![0x1b]),
                        Key::ArrowUp => Some(arrow('A')),
                        Key::ArrowDown => Some(arrow('B')),
                        Key::ArrowRight => Some(arrow('C')),
                        Key::ArrowLeft => Some(arrow('D')),
                        Key::Home => Some(arrow('H')),
                        Key::End => Some(arrow('F')),
                        Key::Insert => Some(tilde(2)),
                        Key::Delete => Some(tilde(3)),
                        Key::PageUp if m.shift => {
                            s.term.lock().scroll_display(Scroll::PageUp);
                            None
                        }
                        Key::PageDown if m.shift => {
                            s.term.lock().scroll_display(Scroll::PageDown);
                            None
                        }
                        Key::PageUp => Some(tilde(5)),
                        Key::PageDown => Some(tilde(6)),
                        Key::F1 => Some(b"\x1bOP".to_vec()),
                        Key::F2 => Some(b"\x1bOQ".to_vec()),
                        Key::F3 => Some(b"\x1bOR".to_vec()),
                        Key::F4 => Some(b"\x1bOS".to_vec()),
                        Key::F5 => Some(tilde(15)),
                        Key::F6 => Some(tilde(17)),
                        Key::F7 => Some(tilde(18)),
                        Key::F8 => Some(tilde(19)),
                        Key::F9 => Some(tilde(20)),
                        Key::F10 => Some(tilde(21)),
                        Key::F11 => Some(tilde(23)),
                        Key::F12 => Some(tilde(24)),
                        _ => None,
                    };
                    if let Some(seq) = seq {
                        out.extend_from_slice(&seq);
                    }
                }
                _ => {}
            }
        }
        if !out.is_empty() {
            s.term.lock().scroll_display(Scroll::Bottom);
            s.write(&out);
        }
    }

    fn paint(&mut self, ui: &mut egui::Ui, rect: Rect, focused: bool) {
        let Some(s) = &mut self.session else { return };
        let font = FontId::monospace(self.font_size);
        let (cw, ch) = ui.fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let cols = ((rect.width() - 8.0) / cw).floor().max(2.0) as u16;
        let rows = ((rect.height() - 4.0) / ch).floor().max(1.0) as u16;
        s.resize(cols, rows);

        let painter = ui.painter_at(rect);
        let default_bg = palette(NamedColor::Background as usize);
        painter.rect_filled(rect, 0.0, default_bg);
        let origin = rect.min + Vec2::new(4.0, 2.0);

        let term = s.term.lock();
        let content = term.renderable_content();
        let offset = content.display_offset as i32;
        let colors = content.colors;
        let resolve = |c: AColor| -> Color32 {
            match c {
                AColor::Spec(Rgb { r, g, b }) => Color32::from_rgb(r, g, b),
                AColor::Named(n) => colors[n]
                    .map(|Rgb { r, g, b }| Color32::from_rgb(r, g, b))
                    .unwrap_or_else(|| palette(n as usize)),
                AColor::Indexed(i) => colors[i as usize]
                    .map(|Rgb { r, g, b }| Color32::from_rgb(r, g, b))
                    .unwrap_or_else(|| palette(i as usize)),
            }
        };

        // Group consecutive cells with the same style into runs per line.
        let mut line_runs: Vec<Vec<(usize, Color32, Color32, bool, String)>> = vec![Vec::new(); rows as usize];
        for cell in content.display_iter {
            let row = cell.point.line.0 + offset;
            if row < 0 || row >= rows as i32 {
                continue;
            }
            let col = cell.point.column.0;
            let flags = cell.flags;
            if flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let mut fg = cell.fg;
            if flags.contains(Flags::BOLD) {
                if let AColor::Named(n) = fg {
                    if (n as usize) < 8 {
                        fg = AColor::Indexed(n as u8 + 8);
                    }
                }
            }
            let (mut fg, mut bg) = (resolve(fg), resolve(cell.bg));
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if flags.contains(Flags::DIM) {
                fg = fg.gamma_multiply(0.66);
            }
            let ul = flags.intersects(Flags::ALL_UNDERLINES);
            let ch_ = if flags.contains(Flags::HIDDEN) { ' ' } else { cell.c };
            let runs = &mut line_runs[row as usize];
            match runs.last_mut() {
                Some(r) if r.1 == fg && r.2 == bg && r.3 == ul && r.0 + r.4.chars().count() == col => r.4.push(ch_),
                _ => runs.push((col, fg, bg, ul, ch_.to_string())),
            }
        }
        for (row, runs) in line_runs.iter().enumerate() {
            let y = origin.y + row as f32 * ch;
            for (col, fg, bg, ul, text) in runs {
                let x = origin.x + *col as f32 * cw;
                let w = text.chars().count() as f32 * cw;
                if *bg != default_bg {
                    painter.rect_filled(Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, ch)), 0.0, *bg);
                }
                if !text.trim().is_empty() {
                    painter.text(Pos2::new(x, y), egui::Align2::LEFT_TOP, text, font.clone(), *fg);
                }
                if *ul {
                    painter.line_segment([Pos2::new(x, y + ch - 1.0), Pos2::new(x + w, y + ch - 1.0)], (1.0, *fg));
                }
            }
        }
        // Cursor
        let cur = content.cursor;
        let crow = cur.point.line.0 + offset;
        if cur.shape != CursorShape::Hidden && crow >= 0 && crow < rows as i32 {
            let p = Pos2::new(origin.x + cur.point.column.0 as f32 * cw, origin.y + crow as f32 * ch);
            let r = Rect::from_min_size(p, Vec2::new(cw, ch));
            let c = Color32::from_rgb(220, 220, 220);
            if !focused {
                painter.rect_stroke(r, 0.0, (1.0, c), egui::StrokeKind::Inside);
            } else {
                match cur.shape {
                    CursorShape::Beam => painter.rect_filled(Rect::from_min_size(p, Vec2::new(2.0, ch)), 0.0, c),
                    CursorShape::Underline => {
                        painter.rect_filled(Rect::from_min_size(p + Vec2::new(0.0, ch - 2.0), Vec2::new(cw, 2.0)), 0.0, c)
                    }
                    _ => painter.rect_filled(r, 0.0, c.gamma_multiply(0.7)),
                };
            }
        }
        // Scrollback indicator
        if offset > 0 {
            let total = term.grid().total_lines().saturating_sub(term.screen_lines());
            painter.text(
                rect.right_top() + Vec2::new(-6.0, 4.0),
                egui::Align2::RIGHT_TOP,
                format!("↑ {offset}/{total}"),
                FontId::proportional(11.0),
                Color32::GRAY,
            );
        }
    }
}

/// xterm-ish default palette (dark).
fn palette(i: usize) -> Color32 {
    const BASE: [(u8, u8, u8); 16] = [
        (12, 12, 12),
        (205, 49, 49),
        (13, 188, 121),
        (229, 229, 16),
        (36, 114, 200),
        (188, 63, 188),
        (17, 168, 205),
        (204, 204, 204),
        (102, 102, 102),
        (241, 76, 76),
        (35, 209, 139),
        (245, 245, 67),
        (59, 142, 234),
        (214, 112, 214),
        (41, 184, 219),
        (242, 242, 242),
    ];
    match i {
        0..=15 => {
            let (r, g, b) = BASE[i];
            Color32::from_rgb(r, g, b)
        }
        16..=231 => {
            let i = i - 16;
            let v = |x: usize| if x == 0 { 0 } else { (x * 40 + 55) as u8 };
            Color32::from_rgb(v(i / 36), v((i / 6) % 6), v(i % 6))
        }
        232..=255 => {
            let g = (8 + (i - 232) * 10) as u8;
            Color32::from_rgb(g, g, g)
        }
        _ if i == NamedColor::Foreground as usize || i == NamedColor::BrightForeground as usize => Color32::from_rgb(214, 214, 214),
        _ if i == NamedColor::Background as usize => Color32::from_rgb(24, 24, 27),
        _ if i == NamedColor::Cursor as usize => Color32::from_rgb(220, 220, 220),
        _ if i == NamedColor::DimForeground as usize => Color32::from_rgb(150, 150, 150),
        _ => Color32::from_rgb(214, 214, 214),
    }
}

impl View for TerminalView {
    fn kind(&self) -> &'static str {
        "terminal"
    }

    fn title(&self) -> String {
        let folder = self.cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        format!("▶ {} · {folder}", self.profile.name)
    }

    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>) {
        // Shell reported a new cwd -> broadcast.
        if let Some(s) = &self.session {
            let reports: Vec<PathBuf> = std::mem::take(&mut *s.cwd_reports.lock());
            if let Some(p) = reports.into_iter().last() {
                if !fsutil::same_path(&p, &self.cwd) && p.is_dir() {
                    self.cwd = p.clone();
                    cx.emit(LinkEvent::Navigate(p.clone()));
                    cx.visited(&p);
                }
            }
        }

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                cx.link_button(ui);
                if ui.add(egui::Button::new("⟲").frame(false)).on_hover_text("Restart shell").clicked() {
                    self.session = None;
                    self.start();
                }
                if ui.add(egui::Button::new("A+").frame(false)).clicked() {
                    self.font_size = (self.font_size + 1.0).min(32.0);
                }
                if ui.add(egui::Button::new("A-").frame(false)).clicked() {
                    self.font_size = (self.font_size - 1.0).max(8.0);
                }
                let title = self
                    .session
                    .as_ref()
                    .and_then(|s| s.title.lock().clone())
                    .unwrap_or_else(|| self.cwd.display().to_string());
                ui.add(egui::Label::new(egui::RichText::new(title).weak().small()).truncate());
            });
        });

        let rect = ui.available_rect_before_wrap();
        let id = ui.scope_id().with("term");
        let resp = ui.interact(rect, id, Sense::click());
        if resp.clicked() || (cx.is_active && ui.memory(|m| m.focused().is_none())) {
            resp.request_focus();
        }
        let focused = resp.has_focus();
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                )
            });
        }

        if let Some(err) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, format!("Could not start {}: {err}", self.profile.name));
            if ui.button("Retry").clicked() {
                self.start();
            }
            return;
        }

        if focused {
            self.handle_input(ui);
        }
        // Mouse wheel scrolls the scrollback (or sends arrows in full-screen apps).
        if resp.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                if let Some(s) = &self.session {
                    let line_h = self.font_size * 1.2;
                    self.scroll_accum += dy / line_h;
                    let lines = self.scroll_accum.trunc() as i32;
                    if lines != 0 {
                        self.scroll_accum -= lines as f32;
                        let alt = s.term.lock().mode().contains(TermMode::ALT_SCREEN);
                        if alt {
                            let seq = if lines > 0 { "\x1b[A" } else { "\x1b[B" };
                            s.write(seq.repeat(lines.unsigned_abs() as usize).as_bytes());
                        } else {
                            s.term.lock().scroll_display(Scroll::Delta(lines));
                        }
                    }
                }
            }
        }

        self.paint(ui, rect, focused);

        let exited = self.session.as_ref().is_some_and(|s| s.exited.load(Ordering::Relaxed));
        if exited {
            let r = Rect::from_min_size(rect.left_bottom() - Vec2::new(-8.0, 30.0), Vec2::new(260.0, 24.0));
            ui.put(
                r,
                egui::Label::new(egui::RichText::new("[process exited] — press Enter to restart").color(Color32::YELLOW)),
            );
            if focused && ui.input(|i| i.key_pressed(Key::Enter)) {
                self.start();
            }
        }
    }

    fn on_link(&mut self, ev: &LinkEvent) {
        if let LinkEvent::Navigate(p) = ev {
            self.navigate(p);
        }
    }

    fn navigate(&mut self, p: &Path) -> bool {
        if fsutil::same_path(p, &self.cwd) || !p.is_dir() {
            return true;
        }
        self.cwd = p.to_path_buf();
        if let Some(s) = &self.session {
            if !s.exited.load(Ordering::Relaxed) {
                s.write(cd_command(self.profile.kind, p).as_bytes());
            }
        }
        true
    }

    fn current_dir(&self) -> Option<PathBuf> {
        Some(self.cwd.clone())
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::json!({ "shell": self.profile.id, "cwd": self.cwd, "font": self.font_size })
    }

    fn on_close(&mut self) {
        self.session = None;
    }
}

pub struct TerminalFactory {
    pub shells: Vec<ShellProfile>,
    pub default_shell: Option<String>,
}

impl TerminalFactory {
    fn profile(&self, id: Option<&str>) -> ShellProfile {
        id.or(self.default_shell.as_deref())
            .and_then(|id| self.shells.iter().find(|s| s.id == id))
            .or_else(|| self.shells.first())
            .cloned()
            .unwrap_or(ShellProfile {
                id: "cmd".into(),
                name: "Command Prompt".into(),
                program: "cmd.exe".into(),
                kind: ShellKind::Cmd,
            })
    }
}

impl ViewFactory for TerminalFactory {
    fn kind(&self) -> &'static str {
        "terminal"
    }
    fn display_name(&self) -> String {
        "Terminal".into()
    }
    fn icon(&self) -> &'static str {
        "▶"
    }
    fn variants(&self) -> Vec<(String, Option<String>)> {
        self.shells.iter().map(|s| (format!("▶ {}", s.name), Some(s.id.clone()))).collect()
    }
    fn create(&self, init: ViewInit) -> Box<dyn View> {
        Box::new(TerminalView::new(init.ctx, self.profile(init.extra.as_deref()), init.dir))
    }
    fn restore(&self, state: &serde_json::Value, init: ViewInit) -> Box<dyn View> {
        let shell = state.get("shell").and_then(|s| s.as_str());
        let cwd = state.get("cwd").and_then(|p| p.as_str()).map(PathBuf::from).unwrap_or(init.dir);
        let mut v = TerminalView::new(init.ctx, self.profile(shell), cwd);
        if let Some(f) = state.get("font").and_then(|f| f.as_f64()) {
            v.font_size = f as f32;
        }
        Box::new(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn osc7() {
        let mut s = OscSniffer::default();
        let mut out = vec![];
        s.feed(b"hello\x1b]7;file://localhost/C:/Us", &mut out);
        s.feed(b"ers\x07more\x1b]7;file://localhost/c/x\x1b\\", &mut out);
        assert_eq!(out, vec![PathBuf::from("C:\\Users"), PathBuf::from("C:\\x")]);
    }
}
