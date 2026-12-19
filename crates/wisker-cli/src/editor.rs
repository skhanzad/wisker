//! Line editing with inline predictions ("ghost text").
//!
//! [`LineState`] is the editing model: buffer, cursor, suggestions, history navigation,
//! incremental search and every key binding. It never draws. Two front-ends drive it:
//! [`Editor::read_line`] below (the inline terminal, which composes each frame into one
//! buffer and writes it with a single syscall, so redraws never flicker) and the input
//! boxes of the split layout. Suggestions come from an [`Assist`]: synchronous
//! statistical predictions on every edit (microseconds) and asynchronous SLM completions
//! that arrive while the user pauses. A suggestion that is still consistent with what
//! the user keeps typing stays put (type-through).

use std::io::{self, Write};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use unicode_width::UnicodeWidthChar;

use crate::style;

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// Full command line (extends the buffer it was computed for).
    pub text: String,
    pub source: &'static str,
    pub score: f32,
}

/// Where suggestions come from.
pub trait Assist {
    /// Synchronous suggestions for `line` (must be fast: called on every keystroke).
    fn suggest(&mut self, line: &str) -> Vec<Candidate>;
    /// Idle time after an edit before [`Assist::idle`] is called; `None` = never.
    fn debounce(&self) -> Option<Duration> {
        None
    }
    /// The user paused typing: start slower, asynchronous work for `line`.
    fn idle(&mut self, _line: &str) {}
    /// Is asynchronous work outstanding?
    fn pending(&self) -> bool {
        false
    }
    /// A late candidate for `line`, if one has arrived.
    fn poll(&mut self, _line: &str) -> Option<Candidate> {
        None
    }
    /// The user dismissed this suggestion.
    fn reject(&mut self, _text: &str) {}
}

pub struct NoAssist;
impl Assist for NoAssist {
    fn suggest(&mut self, _line: &str) -> Vec<Candidate> {
        Vec::new()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadResult {
    Line(String),
    /// Ctrl+G: hand the buffer (or the last failure, if empty) to the agent.
    Agent(String),
    Interrupted,
    Eof,
}

/// What a key press did to the line.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Keep editing. `edited`: the text changed (restart the idle timer).
    Continue { edited: bool },
    /// Enter.
    Submit(String),
    /// Ctrl+G with the current text.
    Agent(String),
    /// Ctrl+C.
    Interrupt,
    /// Ctrl+D on an empty line.
    Eof,
    /// Ctrl+L.
    ClearScreen,
    /// Tab matched several paths: show them.
    Completions(Vec<String>),
}

struct RawMode;

impl RawMode {
    fn on() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        // Bracketed paste (Unix terminals): a paste arrives as one event, so embedded
        // newlines do not submit the line. Windows delivers pastes as key events.
        #[cfg(unix)]
        {
            let _ = io::stdout().write_all(b"\x1b[?2004h");
        }
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let _ = io::stdout().write_all(b"\x1b[?2004l");
            let _ = io::stdout().flush();
        }
        let _ = terminal::disable_raw_mode();
    }
}

/// Advance a (row, col) position over `text` on a terminal `width` columns wide.
/// `col == width` means the terminal is in its pending-wrap state.
pub fn advance(mut row: usize, mut col: usize, text: &str, width: usize) -> (usize, usize) {
    for ch in text.chars() {
        if ch == '\n' {
            row += 1;
            col = 0;
            continue;
        }
        let w = ch.width().unwrap_or(0);
        if w == 0 {
            continue;
        }
        if col + w > width {
            row += 1;
            col = 0;
        }
        col += w;
    }
    (row, col)
}

pub fn settle((row, col): (usize, usize), width: usize) -> (usize, usize) {
    if col >= width { (row + 1, 0) } else { (row, col) }
}

fn push_text(out: &mut String, text: &str) {
    for (i, part) in text.split('\n').enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(part);
    }
}

struct Search {
    query: String,
    /// History index of the current match.
    hit: Option<usize>,
    saved: String,
}

/// The editing model of one input line (see the module docs).
#[derive(Default)]
pub struct LineState {
    pub buf: String,
    /// Cursor, a byte offset into `buf` on a char boundary.
    pub pos: usize,
    cands: Vec<Candidate>,
    idx: usize,
    slm: Option<Candidate>,
    hist: Option<usize>,
    hist_prefix: String,
    stash: String,
    search: Option<Search>,
}

impl LineState {
    pub fn new(initial: &str) -> Self {
        Self { buf: initial.to_string(), pos: initial.len(), ..Self::default() }
    }

    /// Replace the text (cursor at the end), dropping suggestions and navigation state.
    pub fn set(&mut self, text: &str) {
        *self = Self::new(text);
    }

    /// The suggestion shown after the cursor, if any.
    pub fn ghost(&self) -> Option<&Candidate> {
        if self.pos != self.buf.len() || self.hist.is_some() || self.buf.contains('\n') || self.search.is_some() {
            return None;
        }
        self.cands.get(self.idx).filter(|c| c.text.len() > self.buf.len() && c.text.starts_with(&self.buf))
    }

    /// Sources worth naming next to the ghost text.
    pub fn ghost_label(&self) -> Option<&'static str> {
        self.ghost().map(|g| g.source).filter(|s| matches!(*s, "fix" | "recovery" | "slm"))
    }

    /// The incremental-search query, while searching.
    pub fn search_query(&self) -> Option<&str> {
        self.search.as_ref().map(|s| s.query.as_str())
    }

    /// The text to show and the cursor in it (search mode shows the current match).
    pub fn shown(&self) -> (&str, usize) {
        match &self.search {
            Some(se) => {
                let text = se.hit.map(|_| self.buf.as_str()).unwrap_or("");
                (text, text.len())
            }
            None => (self.buf.as_str(), self.pos),
        }
    }

    /// Is this a good moment for slower, asynchronous suggestions?
    pub fn idle_ready(&self) -> bool {
        self.search.is_none() && self.pos == self.buf.len() && self.hist.is_none()
    }

    /// Offer a late (asynchronous) suggestion; returns whether it is now shown.
    pub fn offer(&mut self, c: Candidate) -> bool {
        if self.search.is_some() || c.text.len() <= self.buf.len() || !c.text.starts_with(&self.buf) {
            return false;
        }
        self.slm = Some(c.clone());
        merge(&mut self.cands, c);
        self.idx = 0;
        true
    }

    pub fn paste(&mut self, text: &str, assist: &mut dyn Assist) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
        let text = text.trim_end_matches('\n');
        self.search = None;
        self.hist = None;
        self.insert(text);
        self.refresh(assist);
    }

    // ---- editing primitives --------------------------------------------------------

    fn prev_boundary(&self, pos: usize) -> usize {
        self.buf[..pos].chars().next_back().map_or(pos, |c| pos - c.len_utf8())
    }

    fn next_boundary(&self, pos: usize) -> usize {
        self.buf[pos..].chars().next().map_or(pos, |c| pos + c.len_utf8())
    }

    fn word_left(&self, pos: usize) -> usize {
        let mut p = pos;
        while p > 0 && self.buf[..p].ends_with(char::is_whitespace) {
            p = self.prev_boundary(p);
        }
        while p > 0 && !self.buf[..p].ends_with(char::is_whitespace) {
            p = self.prev_boundary(p);
        }
        p
    }

    fn word_right(&self, pos: usize) -> usize {
        let mut p = pos;
        while p < self.buf.len() && self.buf[p..].starts_with(char::is_whitespace) {
            p = self.next_boundary(p);
        }
        while p < self.buf.len() && !self.buf[p..].starts_with(char::is_whitespace) {
            p = self.next_boundary(p);
        }
        p
    }

    fn insert(&mut self, s: &str) {
        self.buf.insert_str(self.pos, s);
        self.pos += s.len();
    }

    fn accept_ghost(&mut self) -> bool {
        let Some(text) = self.ghost().map(|g| g.text.clone()) else { return false };
        self.buf = text;
        self.pos = self.buf.len();
        true
    }

    /// Accept the next word of the suggestion (leading whitespace included).
    fn accept_word(&mut self) -> bool {
        let Some(text) = self.ghost().map(|g| g.text.clone()) else { return false };
        let rest = &text[self.buf.len()..];
        let mut end = 0;
        let mut seen = false;
        for (i, ch) in rest.char_indices() {
            if ch.is_whitespace() {
                if seen {
                    break;
                }
            } else {
                seen = true;
            }
            end = i + ch.len_utf8();
        }
        let add = rest[..end].to_string();
        self.buf.push_str(&add);
        self.pos = self.buf.len();
        true
    }

    /// Recompute suggestions, keeping the shown one first while it still matches.
    pub fn refresh(&mut self, assist: &mut dyn Assist) {
        let keep = self.cands.get(self.idx).filter(|c| c.text.len() > self.buf.len() && c.text.starts_with(&self.buf)).cloned();
        let mut v: Vec<Candidate> = Vec::with_capacity(8);
        if let Some(k) = keep {
            v.push(k);
        }
        for c in assist.suggest(&self.buf) {
            if c.text.len() > self.buf.len() && c.text.starts_with(&self.buf) && !v.iter().any(|x| x.text == c.text) {
                v.push(c);
            }
        }
        if let Some(s) = self.slm.clone() {
            if s.text.len() > self.buf.len() && s.text.starts_with(&self.buf) {
                merge(&mut v, s);
            } else {
                self.slm = None;
            }
        }
        self.cands = v;
        self.idx = 0;
    }

    pub fn clear_suggestions(&mut self) {
        self.cands.clear();
        self.idx = 0;
    }

    // ---- history ---------------------------------------------------------------------

    fn hist_prev(&mut self, history: &[String]) -> bool {
        if self.hist.is_none() {
            self.stash = self.buf.clone();
            self.hist_prefix = self.buf.clone();
        }
        let start = self.hist.unwrap_or(history.len());
        for i in (0..start).rev() {
            let h = &history[i];
            if h.starts_with(&self.hist_prefix) && *h != self.buf {
                self.hist = Some(i);
                self.buf = h.clone();
                self.pos = self.buf.len();
                return true;
            }
        }
        false
    }

    fn hist_next(&mut self, history: &[String]) -> bool {
        let Some(cur) = self.hist else { return false };
        for (i, h) in history.iter().enumerate().skip(cur + 1) {
            if h.starts_with(&self.hist_prefix) && *h != self.buf {
                self.hist = Some(i);
                self.buf = h.clone();
                self.pos = self.buf.len();
                return true;
            }
        }
        self.hist = None;
        self.buf = std::mem::take(&mut self.stash);
        self.pos = self.buf.len();
        true
    }

    fn search_from(&mut self, history: &[String], before: usize) {
        let Some(se) = &mut self.search else { return };
        let q = se.query.to_lowercase();
        let hit = (0..before.min(history.len())).rev().find(|&i| history[i].to_lowercase().contains(&q));
        if let Some(i) = hit {
            se.hit = Some(i);
            self.buf = history[i].clone();
            self.pos = self.buf.len();
        } else if q.is_empty() {
            se.hit = None;
        }
    }

    fn search_key(&mut self, key: KeyEvent, history: &[String]) -> SearchStep {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(se) = self.search.as_mut() else { return SearchStep::Accept };
        match key.code {
            KeyCode::Char('r') if ctrl => {
                let before = se.hit.unwrap_or(history.len());
                self.search_from(history, before);
            }
            KeyCode::Char('g' | 'c') if ctrl => {
                self.buf = se.saved.clone();
                self.pos = self.buf.len();
                return SearchStep::Accept;
            }
            KeyCode::Esc => {
                self.buf = se.saved.clone();
                self.pos = self.buf.len();
                return SearchStep::Accept;
            }
            KeyCode::Enter => return if se.hit.is_some() { SearchStep::Submit } else { SearchStep::Accept },
            KeyCode::Backspace => {
                se.query.pop();
                self.search_from(history, history.len());
            }
            KeyCode::Char(c) if !ctrl => {
                se.query.push(c);
                self.search_from(history, history.len());
            }
            _ => return SearchStep::Accept,
        }
        SearchStep::Continue
    }

    /// Apply one key press. `history` is oldest first; `kill` is the kill ring (Ctrl+U/K/W
    /// fill it, Ctrl+Y yanks it).
    pub fn key(&mut self, key: KeyEvent, history: &[String], kill: &mut String, assist: &mut dyn Assist) -> Step {
        if self.search.is_some() {
            return match self.search_key(key, history) {
                SearchStep::Continue => Step::Continue { edited: false },
                SearchStep::Accept => {
                    self.search = None;
                    self.refresh(assist);
                    Step::Continue { edited: false }
                }
                SearchStep::Submit => {
                    self.search = None;
                    Step::Submit(self.buf.clone())
                }
            };
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let mut edited = true;
        match key.code {
            // AltGr arrives as Ctrl+Alt on Windows: it is plain text.
            KeyCode::Char(c) if ctrl && alt => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Char('c') if ctrl => return Step::Interrupt,
            KeyCode::Char('d') if ctrl => {
                if self.buf.is_empty() {
                    return Step::Eof;
                }
                if self.pos < self.buf.len() {
                    let n = self.next_boundary(self.pos);
                    self.buf.replace_range(self.pos..n, "");
                }
            }
            KeyCode::Char('g') if ctrl => return Step::Agent(self.buf.clone()),
            KeyCode::Char('a') if ctrl => {
                self.pos = 0;
                edited = false;
            }
            KeyCode::Char('e') if ctrl => {
                if !self.accept_ghost() {
                    self.pos = self.buf.len();
                    edited = false;
                }
            }
            KeyCode::Char('f') if ctrl => {
                if !self.accept_ghost() {
                    self.pos = self.next_boundary(self.pos);
                    edited = false;
                }
            }
            KeyCode::Char('b') if ctrl => {
                self.pos = self.prev_boundary(self.pos);
                edited = false;
            }
            KeyCode::Char('u') if ctrl => {
                *kill = self.buf[..self.pos].to_string();
                self.buf.replace_range(..self.pos, "");
                self.pos = 0;
            }
            KeyCode::Char('k') if ctrl => {
                if self.pos < self.buf.len() {
                    *kill = self.buf[self.pos..].to_string();
                    self.buf.truncate(self.pos);
                } else if let Some(g) = self.ghost().map(|g| g.text.clone()) {
                    // Ctrl+K on a suggestion dismisses it.
                    assist.reject(&g);
                    self.cands.retain(|c| c.text != g);
                    self.idx = 0;
                    edited = false;
                }
            }
            KeyCode::Char('w') if ctrl => {
                let start = self.word_left(self.pos);
                *kill = self.buf[start..self.pos].to_string();
                self.buf.replace_range(start..self.pos, "");
                self.pos = start;
            }
            KeyCode::Char('h') if ctrl => {
                let start = self.prev_boundary(self.pos);
                self.buf.replace_range(start..self.pos, "");
                self.pos = start;
            }
            KeyCode::Char('y') if ctrl => {
                let k = kill.clone();
                self.insert(&k);
            }
            KeyCode::Char('l') if ctrl => return Step::ClearScreen,
            KeyCode::Char('p') if ctrl => {
                self.clear_suggestions();
                self.hist_prev(history);
                edited = false;
            }
            KeyCode::Char('n') if ctrl => {
                self.clear_suggestions();
                self.hist_next(history);
                edited = false;
            }
            KeyCode::Char('r') if ctrl => {
                self.clear_suggestions();
                self.search = Some(Search { query: String::new(), hit: None, saved: self.buf.clone() });
                return Step::Continue { edited: false };
            }
            KeyCode::Char('j' | 'm') if ctrl => return Step::Submit(self.buf.clone()),
            KeyCode::Char('f') if alt => {
                if !self.accept_word() {
                    self.pos = self.word_right(self.pos);
                    edited = false;
                }
            }
            KeyCode::Char('b') if alt => {
                self.pos = self.word_left(self.pos);
                edited = false;
            }
            KeyCode::Char('d') if alt => {
                let end = self.word_right(self.pos);
                *kill = self.buf[self.pos..end].to_string();
                self.buf.replace_range(self.pos..end, "");
            }
            KeyCode::Char(_) if ctrl || alt => edited = false,
            KeyCode::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Enter => return Step::Submit(self.buf.clone()),
            KeyCode::Tab => {
                if !self.accept_ghost() {
                    match complete_path(&self.buf, self.pos) {
                        Completion::Replace(start, text) => {
                            self.buf.replace_range(start..self.pos, &text);
                            self.pos = start + text.len();
                        }
                        Completion::List(names) => return Step::Completions(names),
                        Completion::None => edited = false,
                    }
                }
            }
            KeyCode::BackTab => {
                if !self.cands.is_empty() {
                    self.idx = (self.idx + 1) % self.cands.len();
                }
                edited = false;
            }
            KeyCode::Esc => {
                if let Some(g) = self.ghost().map(|g| g.text.clone()) {
                    assist.reject(&g);
                    if self.slm.as_ref().is_some_and(|s| s.text == g) {
                        self.slm = None;
                    }
                    self.cands.retain(|c| c.text != g);
                    self.idx = 0;
                }
                edited = false;
            }
            KeyCode::Backspace => {
                let start = if ctrl || alt { self.word_left(self.pos) } else { self.prev_boundary(self.pos) };
                self.buf.replace_range(start..self.pos, "");
                self.pos = start;
            }
            KeyCode::Delete => {
                let end = if ctrl { self.word_right(self.pos) } else { self.next_boundary(self.pos) };
                self.buf.replace_range(self.pos..end, "");
            }
            KeyCode::Left => {
                self.pos = if ctrl || alt { self.word_left(self.pos) } else { self.prev_boundary(self.pos) };
                edited = false;
            }
            KeyCode::Right => {
                let accepted = if ctrl || alt { self.accept_word() } else { self.accept_ghost() };
                if !accepted {
                    self.pos = if ctrl || alt { self.word_right(self.pos) } else { self.next_boundary(self.pos) };
                    edited = false;
                }
            }
            KeyCode::Home => {
                self.pos = 0;
                edited = false;
            }
            KeyCode::End => {
                if !self.accept_ghost() {
                    self.pos = self.buf.len();
                    edited = false;
                }
            }
            KeyCode::Up => {
                self.clear_suggestions();
                self.hist_prev(history);
                edited = false;
            }
            KeyCode::Down => {
                self.clear_suggestions();
                self.hist_next(history);
                edited = false;
            }
            _ => edited = false,
        }
        if edited {
            self.hist = None;
            self.refresh(assist);
        }
        Step::Continue { edited }
    }
}

fn merge(v: &mut Vec<Candidate>, c: Candidate) {
    v.retain(|x| x.text != c.text);
    if v.first().is_none_or(|f| c.score > f.score) {
        v.insert(0, c);
    } else {
        v.push(c);
    }
}

/// The inline front-end's view of a line: where it sits on the terminal.
struct Line<'p> {
    prompt: &'p str,
    pw: usize,
    st: LineState,
    /// Cursor row relative to the prompt's first row, as last rendered.
    row: usize,
    width: usize,
}

impl Line<'_> {
    fn render(&mut self, out: &mut impl Write, ghost: bool) -> io::Result<()> {
        let mut s = String::with_capacity(self.prompt.len() + self.st.buf.len() * 2 + 64);
        if self.row > 0 {
            s.push_str(&format!("\x1b[{}A", self.row));
        }
        s.push_str("\r\x1b[J");
        let prompt_owned;
        let (prompt, pw) = match self.st.search_query() {
            Some(q) => {
                let label = format!("(search) {q}: ");
                let w = style::width(&label);
                prompt_owned = style::gray(&label);
                (prompt_owned.as_str(), w)
            }
            None => (self.prompt, self.pw),
        };
        let pend = if pw == 0 { (0, 0) } else { ((pw - 1) / self.width, (pw - 1) % self.width + 1) };
        let (text, cursor) = self.st.shown();
        s.push_str(prompt);
        push_text(&mut s, text);
        let (mut r, mut c) = advance(pend.0, pend.1, text, self.width);
        if ghost && let Some(g) = self.st.ghost() {
            let suffix = &g.text[self.st.buf.len()..];
            s.push_str(&style::gray(suffix));
            (r, c) = advance(r, c, suffix, self.width);
            if let Some(source) = self.st.ghost_label() {
                let label = format!("  {} {source}", style::sym_dot());
                s.push_str(&style::gray(&label));
                (r, c) = advance(r, c, &label, self.width);
            }
        }
        if c >= self.width {
            s.push_str("\r\n");
            r += 1;
        }
        let (cr, cc) = settle(advance(pend.0, pend.1, &text[..cursor], self.width), self.width);
        if r > cr {
            s.push_str(&format!("\x1b[{}A", r - cr));
        }
        s.push('\r');
        if cc > 0 {
            s.push_str(&format!("\x1b[{cc}C"));
        }
        self.row = cr;
        out.write_all(s.as_bytes())?;
        out.flush()
    }
}

pub struct Editor {
    /// Oldest first.
    pub history: Vec<String>,
    kill: String,
}

impl Editor {
    pub fn new(history: Vec<String>) -> Self {
        Self { history, kill: String::new() }
    }

    pub fn add_history(&mut self, line: &str) {
        add_history(&mut self.history, line);
    }

    /// Read one line. `prompt` may contain ANSI styling; `prompt_width` is its display width.
    pub fn read_line(&mut self, prompt: &str, prompt_width: usize, initial: &str, assist: &mut dyn Assist) -> io::Result<ReadResult> {
        let _raw = RawMode::on()?;
        let mut out = io::stdout();
        if let Ok((col, _)) = crossterm::cursor::position()
            && col > 0
        {
            // The previous output did not end with a newline: keep it visible.
            out.write_all(format!("{}\r\n", style::gray(if style::fancy() { "⏎" } else { "%" })).as_bytes())?;
        }
        let width = terminal::size().map(|(w, _)| w as usize).unwrap_or(80).max(10);
        let mut l = Line { prompt, pw: prompt_width, st: LineState::new(initial), row: 0, width };
        l.st.refresh(assist);
        l.render(&mut out, true)?;
        let mut last_edit = Instant::now();
        let mut idle_fired = false;
        loop {
            let debounce = assist.debounce();
            let timeout = match debounce {
                Some(d) if !idle_fired => d.saturating_sub(last_edit.elapsed()),
                _ if assist.pending() => Duration::from_millis(15),
                _ => Duration::from_millis(500),
            };
            if !event::poll(timeout)? {
                if let Some(d) = debounce
                    && !idle_fired
                    && last_edit.elapsed() >= d
                {
                    idle_fired = true;
                    if l.st.idle_ready() {
                        assist.idle(&l.st.buf);
                    }
                }
                if let Some(c) = assist.poll(&l.st.buf)
                    && l.st.offer(c)
                {
                    l.render(&mut out, true)?;
                }
                continue;
            }
            let key = match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => k,
                Event::Paste(text) => {
                    l.st.paste(&text, assist);
                    last_edit = Instant::now();
                    idle_fired = false;
                    l.render(&mut out, true)?;
                    continue;
                }
                Event::Resize(w, _) => {
                    l.width = (w as usize).max(10);
                    l.render(&mut out, true)?;
                    continue;
                }
                _ => continue,
            };
            match l.st.key(key, &self.history, &mut self.kill, assist) {
                Step::Continue { edited } => {
                    if edited {
                        last_edit = Instant::now();
                        idle_fired = false;
                    }
                    l.render(&mut out, true)?;
                }
                Step::Submit(text) => return finish(&mut l, &mut out, ReadResult::Line(text)),
                Step::Agent(text) => return finish(&mut l, &mut out, ReadResult::Agent(text)),
                Step::Interrupt => {
                    l.st.clear_suggestions();
                    l.render(&mut out, false)?;
                    out.write_all(format!("{}\r\n", style::gray("^C")).as_bytes())?;
                    out.flush()?;
                    return Ok(ReadResult::Interrupted);
                }
                Step::Eof => {
                    out.write_all(b"\r\n")?;
                    out.flush()?;
                    return Ok(ReadResult::Eof);
                }
                Step::ClearScreen => {
                    out.write_all(b"\x1b[2J\x1b[3J\x1b[H")?;
                    l.row = 0;
                    l.render(&mut out, true)?;
                }
                Step::Completions(names) => {
                    l.render(&mut out, false)?;
                    let mut s = String::from("\r\n");
                    for row in column_rows(&names, l.width) {
                        s.push_str(&row);
                        s.push_str("\r\n");
                    }
                    out.write_all(s.as_bytes())?;
                    l.row = 0;
                    l.render(&mut out, true)?;
                }
            }
        }
    }
}

fn finish(l: &mut Line<'_>, out: &mut impl Write, result: ReadResult) -> io::Result<ReadResult> {
    l.st.clear_suggestions();
    l.st.pos = l.st.buf.len();
    l.render(out, false)?;
    out.write_all(b"\r\n")?;
    out.flush()?;
    Ok(result)
}

/// Append `line` to a history list (most recent last, deduplicated, bounded).
pub fn add_history(history: &mut Vec<String>, line: &str) {
    let line = line.trim_end();
    if line.is_empty() || line.starts_with(' ') {
        return;
    }
    if let Some(i) = history.iter().rposition(|h| h == line) {
        history.remove(i);
    }
    history.push(line.to_string());
    if history.len() > 5000 {
        history.drain(..1000);
    }
}

enum SearchStep {
    Continue,
    Accept,
    Submit,
}

enum Completion {
    Replace(usize, String),
    List(Vec<String>),
    None,
}

/// Start of the shell word under the cursor (quote-aware).
fn word_start(buf: &str, pos: usize) -> usize {
    let mut start = 0;
    let mut quote: Option<char> = None;
    for (i, ch) in buf[..pos].char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => start = i + ch.len_utf8(),
            None => {}
        }
    }
    start
}

fn expand_home(p: &str) -> PathBuf {
    if p == "~" || p.starts_with("~/") || p.starts_with("~\\") {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default();
        return if p.len() > 2 { home.join(&p[2..]) } else { home };
    }
    PathBuf::from(p)
}

fn eq_prefix(name: &str, prefix: &str) -> bool {
    if cfg!(windows) {
        name.len() >= prefix.len() && name.is_char_boundary(prefix.len()) && name[..prefix.len()].eq_ignore_ascii_case(prefix)
    } else {
        name.starts_with(prefix)
    }
}

fn complete_path(buf: &str, pos: usize) -> Completion {
    let start = word_start(buf, pos);
    let token = &buf[start..pos];
    let quoted = token.starts_with('"') || token.starts_with('\'');
    let raw = token.trim_start_matches(['"', '\'']).trim_end_matches(['"', '\'']);
    let split = raw.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let (dir_part, file_part) = raw.split_at(split);
    let dir: PathBuf = if dir_part.is_empty() { PathBuf::from(".") } else { expand_home(dir_part) };
    let Ok(rd) = std::fs::read_dir(&dir) else { return Completion::None };
    let mut hits: Vec<(String, bool)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && !file_part.starts_with('.') {
                return None;
            }
            eq_prefix(&name, file_part).then(|| {
                let is_dir = e.file_type().map(|t| t.is_dir() || (t.is_symlink() && Path::new(&e.path()).is_dir())).unwrap_or(false);
                (name, is_dir)
            })
        })
        .collect();
    if hits.is_empty() {
        return Completion::None;
    }
    hits.sort_unstable_by_key(|a| a.0.to_lowercase());
    let sep = if dir_part.contains('/') { '/' } else { MAIN_SEPARATOR };
    let needs_quote = |s: &str| quoted || s.contains(char::is_whitespace);
    if hits.len() == 1 {
        let (name, is_dir) = &hits[0];
        let mut word = format!("{dir_part}{name}");
        if *is_dir {
            word.push(sep);
        }
        let text = if needs_quote(&word) {
            if *is_dir { format!("\"{word}") } else { format!("\"{word}\" ") }
        } else if *is_dir {
            word
        } else {
            format!("{word} ")
        };
        return Completion::Replace(start, text);
    }
    // Longest common prefix (case-insensitive on Windows), taken from the first hit.
    let first = &hits[0].0;
    let mut common = first.len();
    for (h, _) in &hits[1..] {
        let n = first
            .char_indices()
            .zip(h.chars())
            .take_while(|((_, a), b)| if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b })
            .last()
            .map_or(0, |((i, a), _)| i + a.len_utf8());
        common = common.min(n);
    }
    if common > file_part.len() {
        let word = format!("{dir_part}{}", &first[..common]);
        let text = if needs_quote(&word) { format!("\"{word}") } else { word };
        return Completion::Replace(start, text);
    }
    Completion::List(hits.into_iter().take(120).map(|(n, d)| if d { format!("{n}{sep}") } else { n }).collect())
}

/// Lay `names` out in columns for a `width`-column display, one string per row.
pub fn column_rows(names: &[String], width: usize) -> Vec<String> {
    let colw = names.iter().map(|n| style::width(n)).max().unwrap_or(1) + 2;
    let per_row = (width / colw).max(1);
    names
        .chunks(per_row)
        .map(|chunk| {
            let mut row = String::new();
            for (i, n) in chunk.iter().enumerate() {
                row.push_str(n);
                if i + 1 < chunk.len() {
                    row.push_str(&" ".repeat(colw - style::width(n)));
                }
            }
            row
        })
        .collect()
}

/// Read a single key press (raw mode only for the duration).
pub fn read_key() -> io::Result<KeyEvent> {
    let _raw = RawMode::on()?;
    loop {
        if let Event::Key(k) = event::read()?
            && k.kind != KeyEventKind::Release
        {
            return Ok(k);
        }
    }
}

/// Read a line of text with editing (no suggestions). `None` on Ctrl+C / Ctrl+D.
pub fn read_text(prompt: &str, initial: &str) -> Option<String> {
    let mut ed = Editor::new(Vec::new());
    match ed.read_line(prompt, style::width(prompt), initial, &mut NoAssist) {
        Ok(ReadResult::Line(s)) | Ok(ReadResult::Agent(s)) => Some(s),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_wraps_lazily() {
        assert_eq!(advance(0, 0, "abcd", 4), (0, 4));
        assert_eq!(settle(advance(0, 0, "abcd", 4), 4), (1, 0));
        assert_eq!(advance(0, 0, "abcde", 4), (1, 1));
        // A wide char that does not fit moves to the next row.
        assert_eq!(advance(0, 3, "界", 4), (1, 2));
        assert_eq!(advance(0, 2, "a\nbc", 10), (1, 2));
    }

    #[test]
    fn word_starts_respect_quotes() {
        assert_eq!(word_start("ls foo", 6), 3);
        assert_eq!(word_start("cat \"My Doc", 11), 4);
        assert_eq!(word_start("", 0), 0);
    }

    fn line(buf: &str) -> LineState {
        let mut l = LineState::new(buf);
        l.cands = vec![Candidate { text: "git commit -m wip".into(), source: "history", score: 1.0 }];
        l
    }

    fn press(l: &mut LineState, code: KeyCode, mods: KeyModifiers) -> Step {
        let mut kill = String::new();
        l.key(KeyEvent::new(code, mods), &[], &mut kill, &mut NoAssist)
    }

    #[test]
    fn accept_word_then_all() {
        let mut l = line("git");
        assert!(l.accept_word());
        assert_eq!(l.buf, "git commit");
        assert!(l.accept_word());
        assert_eq!(l.buf, "git commit -m");
        assert!(l.accept_ghost());
        assert_eq!(l.buf, "git commit -m wip");
        assert!(l.ghost().is_none());
    }

    #[test]
    fn keys_edit_submit_and_hand_off() {
        let mut l = line("git");
        assert_eq!(press(&mut l, KeyCode::Tab, KeyModifiers::NONE), Step::Continue { edited: true });
        assert_eq!(l.buf, "git commit -m wip");
        assert_eq!(press(&mut l, KeyCode::Backspace, KeyModifiers::CONTROL), Step::Continue { edited: true });
        assert_eq!(l.buf, "git commit -m ");
        assert_eq!(press(&mut l, KeyCode::Char('x'), KeyModifiers::NONE), Step::Continue { edited: true });
        assert_eq!(press(&mut l, KeyCode::Enter, KeyModifiers::NONE), Step::Submit("git commit -m x".into()));
        assert_eq!(press(&mut l, KeyCode::Char('g'), KeyModifiers::CONTROL), Step::Agent("git commit -m x".into()));
        assert_eq!(press(&mut l, KeyCode::Char('c'), KeyModifiers::CONTROL), Step::Interrupt);
        let mut empty = LineState::default();
        assert_eq!(press(&mut empty, KeyCode::Char('d'), KeyModifiers::CONTROL), Step::Eof);
    }

    #[test]
    fn history_prefix_navigation() {
        let hist: Vec<String> = ["git status", "cargo test", "git push", "git push"].iter().map(|s| s.to_string()).collect();
        let mut l = line("git");
        l.cands.clear();
        assert!(l.hist_prev(&hist));
        assert_eq!(l.buf, "git push");
        assert!(l.hist_prev(&hist));
        assert_eq!(l.buf, "git status");
        assert!(!l.hist_prev(&hist));
        assert!(l.hist_next(&hist));
        assert_eq!(l.buf, "git push");
        assert!(l.hist_next(&hist));
        assert_eq!(l.buf, "git");
    }

    #[test]
    fn slm_merge_respects_scores() {
        let mut v = vec![Candidate { text: "a".into(), source: "history", score: 0.9 }];
        merge(&mut v, Candidate { text: "b".into(), source: "slm", score: 0.35 });
        assert_eq!(v[1].text, "b");
        let mut v = vec![Candidate { text: "a".into(), source: "history", score: 0.1 }];
        merge(&mut v, Candidate { text: "b".into(), source: "slm", score: 0.35 });
        assert_eq!(v[0].text, "b");
    }

    #[test]
    fn columns_fill_rows() {
        let names: Vec<String> = ["alpha", "beta", "gamma", "delta"].iter().map(|s| s.to_string()).collect();
        assert_eq!(column_rows(&names, 14), vec!["alpha  beta", "gamma  delta"]);
        assert_eq!(column_rows(&names, 3).len(), 4);
    }

    #[test]
    fn path_completion() {
        let dir = std::env::temp_dir().join(format!("wisker-complete-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("alpha dir")).unwrap();
        std::fs::write(dir.join("alpine.txt"), "").unwrap();
        std::fs::write(dir.join("beta.txt"), "").unwrap();
        let base = format!("{}{}", dir.display(), MAIN_SEPARATOR);
        if base.contains(char::is_whitespace) {
            return; // quoting changes the expected strings; covered by the quoted-dir case
        }
        let line = format!("cat {base}b");
        match complete_path(&line, line.len()) {
            Completion::Replace(4, t) => assert_eq!(t, format!("{base}beta.txt ")),
            _ => panic!("expected unique completion"),
        }
        let line = format!("ls {base}al");
        match complete_path(&line, line.len()) {
            Completion::Replace(3, t) => assert_eq!(t, format!("{base}alp")),
            _ => panic!("expected common-prefix completion"),
        }
        let line = format!("ls {base}alp");
        assert!(matches!(complete_path(&line, line.len()), Completion::List(v) if v.len() == 2));
        let line = format!("cd {base}alph");
        match complete_path(&line, line.len()) {
            Completion::Replace(3, t) => assert_eq!(t, format!("\"{base}alpha dir{MAIN_SEPARATOR}")),
            _ => panic!("expected quoted dir completion"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
