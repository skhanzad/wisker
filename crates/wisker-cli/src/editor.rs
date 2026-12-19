//! Line editor with inline predictions ("ghost text").
//!
//! Every frame is composed into one buffer and written with a single syscall, starting
//! from the prompt's first row, so redraws never flicker. Suggestions come from an
//! [`Assist`]: synchronous statistical predictions on every edit (microseconds) and
//! asynchronous SLM completions that arrive while the user pauses. A suggestion that
//! is still consistent with what the user keeps typing stays put (type-through).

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
fn advance(mut row: usize, mut col: usize, text: &str, width: usize) -> (usize, usize) {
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

fn settle((row, col): (usize, usize), width: usize) -> (usize, usize) {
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

struct Line<'p> {
    prompt: &'p str,
    pw: usize,
    buf: String,
    pos: usize,
    cands: Vec<Candidate>,
    idx: usize,
    slm: Option<Candidate>,
    /// Cursor row relative to the prompt's first row, as last rendered.
    row: usize,
    width: usize,
    hist: Option<usize>,
    hist_prefix: String,
    stash: String,
    search: Option<Search>,
}

impl Line<'_> {
    fn ghost(&self) -> Option<&Candidate> {
        if self.pos != self.buf.len() || self.hist.is_some() || self.buf.contains('\n') {
            return None;
        }
        self.cands.get(self.idx).filter(|c| c.text.len() > self.buf.len() && c.text.starts_with(&self.buf))
    }


    fn render(&mut self, out: &mut impl Write, ghost: bool) -> io::Result<()> {
        let mut s = String::with_capacity(self.prompt.len() + self.buf.len() * 2 + 64);
        if self.row > 0 {
            s.push_str(&format!("\x1b[{}A", self.row));
        }
        s.push_str("\r\x1b[J");
        let (text, cursor, prompt_owned);
        let (prompt, pw) = match &self.search {
            Some(se) => {
                let label = format!("(search) {}: ", se.query);
                let w = style::width(&label);
                prompt_owned = style::gray(&label);
                (prompt_owned.as_str(), w)
            }
            None => (self.prompt, self.pw),
        };
        let pend = if pw == 0 { (0, 0) } else { ((pw - 1) / self.width, (pw - 1) % self.width + 1) };
        match &self.search {
            Some(se) => {
                text = se.hit.map(|_| self.buf.as_str()).unwrap_or("");
                cursor = text.len();
            }
            None => {
                text = self.buf.as_str();
                cursor = self.pos;
            }
        }
        s.push_str(prompt);
        push_text(&mut s, text);
        let (mut r, mut c) = advance(pend.0, pend.1, text, self.width);
        if ghost && self.search.is_none()
            && let Some(g) = self.ghost() {
                let suffix = &g.text[self.buf.len()..];
                s.push_str(&style::gray(suffix));
                (r, c) = advance(r, c, suffix, self.width);
                if matches!(g.source, "fix" | "recovery" | "slm") {
                    let label = format!("  {} {}", style::sym_dot(), g.source);
                    s.push_str(&style::gray(&label));
                    (r, c) = advance(r, c, &label, self.width);
                }
            }
        if c >= self.width {
            s.push_str("\r\n");
            r += 1;
            c = 0;
        }
        let _ = c;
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
    fn refresh(&mut self, assist: &mut dyn Assist) {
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

    fn clear_suggestions(&mut self) {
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
}

fn merge(v: &mut Vec<Candidate>, c: Candidate) {
    v.retain(|x| x.text != c.text);
    if v.first().is_none_or(|f| c.score > f.score) {
        v.insert(0, c);
    } else {
        v.push(c);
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
        let line = line.trim_end();
        if line.is_empty() || line.starts_with(' ') {
            return;
        }
        if let Some(i) = self.history.iter().rposition(|h| h == line) {
            self.history.remove(i);
        }
        self.history.push(line.to_string());
        if self.history.len() > 5000 {
            self.history.drain(..1000);
        }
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
        let mut l = Line {
            prompt,
            pw: prompt_width,
            buf: initial.to_string(),
            pos: initial.len(),
            cands: Vec::new(),
            idx: 0,
            slm: None,
            row: 0,
            width,
            hist: None,
            hist_prefix: String::new(),
            stash: String::new(),
            search: None,
        };
        l.refresh(assist);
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
                    if l.search.is_none() && l.pos == l.buf.len() && l.hist.is_none() {
                        assist.idle(&l.buf);
                    }
                }
                if let Some(c) = assist.poll(&l.buf)
                    && l.search.is_none()
                    && c.text.len() > l.buf.len()
                    && c.text.starts_with(&l.buf)
                {
                    l.slm = Some(c.clone());
                    merge(&mut l.cands, c);
                    l.idx = 0;
                    l.render(&mut out, true)?;
                }
                continue;
            }
            let key = match event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => k,
                Event::Paste(text) => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
                    let text = text.trim_end_matches('\n');
                    l.search = None;
                    l.hist = None;
                    l.insert(text);
                    l.refresh(assist);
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
            if l.search.is_some() {
                match self.search_key(&mut l, key) {
                    SearchStep::Continue => {
                        l.render(&mut out, false)?;
                        continue;
                    }
                    SearchStep::Accept => {
                        l.search = None;
                        l.refresh(assist);
                        l.render(&mut out, true)?;
                        continue;
                    }
                    SearchStep::Submit => {
                        l.search = None;
                        let text = l.buf.clone();
                        return self.finish(&mut l, &mut out, ReadResult::Line(text));
                    }
                }
            }
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            let mut edited = true;
            match key.code {
                // AltGr arrives as Ctrl+Alt on Windows: it is plain text.
                KeyCode::Char(c) if ctrl && alt => l.insert(c.encode_utf8(&mut [0; 4])),
                KeyCode::Char('c') if ctrl => {
                    l.clear_suggestions();
                    l.render(&mut out, false)?;
                    out.write_all(format!("{}\r\n", style::gray("^C")).as_bytes())?;
                    out.flush()?;
                    return Ok(ReadResult::Interrupted);
                }
                KeyCode::Char('d') if ctrl => {
                    if l.buf.is_empty() {
                        out.write_all(b"\r\n")?;
                        out.flush()?;
                        return Ok(ReadResult::Eof);
                    }
                    if l.pos < l.buf.len() {
                        let n = l.next_boundary(l.pos);
                        l.buf.replace_range(l.pos..n, "");
                    }
                }
                KeyCode::Char('g') if ctrl => {
                    let text = l.buf.clone();
                    return self.finish(&mut l, &mut out, ReadResult::Agent(text));
                }
                KeyCode::Char('a') if ctrl => {
                    l.pos = 0;
                    edited = false;
                }
                KeyCode::Char('e') if ctrl => {
                    if !l.accept_ghost() {
                        l.pos = l.buf.len();
                        edited = false;
                    }
                }
                KeyCode::Char('f') if ctrl => {
                    if !l.accept_ghost() {
                        l.pos = l.next_boundary(l.pos);
                        edited = false;
                    }
                }
                KeyCode::Char('b') if ctrl => {
                    l.pos = l.prev_boundary(l.pos);
                    edited = false;
                }
                KeyCode::Char('u') if ctrl => {
                    self.kill = l.buf[..l.pos].to_string();
                    l.buf.replace_range(..l.pos, "");
                    l.pos = 0;
                }
                KeyCode::Char('k') if ctrl => {
                    if l.pos < l.buf.len() {
                        self.kill = l.buf[l.pos..].to_string();
                        l.buf.truncate(l.pos);
                    } else if let Some(g) = l.ghost().map(|g| g.text.clone()) {
                        // Ctrl+K on a suggestion dismisses it.
                        assist.reject(&g);
                        l.cands.retain(|c| c.text != g);
                        l.idx = 0;
                        edited = false;
                    }
                }
                KeyCode::Char('w') if ctrl => {
                    let start = l.word_left(l.pos);
                    self.kill = l.buf[start..l.pos].to_string();
                    l.buf.replace_range(start..l.pos, "");
                    l.pos = start;
                }
                KeyCode::Char('h') if ctrl => {
                    let start = l.prev_boundary(l.pos);
                    l.buf.replace_range(start..l.pos, "");
                    l.pos = start;
                }
                KeyCode::Char('y') if ctrl => {
                    let k = self.kill.clone();
                    l.insert(&k);
                }
                KeyCode::Char('l') if ctrl => {
                    out.write_all(b"\x1b[2J\x1b[3J\x1b[H")?;
                    l.row = 0;
                    edited = false;
                }
                KeyCode::Char('p') if ctrl => {
                    l.clear_suggestions();
                    l.hist_prev(&self.history);
                    edited = false;
                }
                KeyCode::Char('n') if ctrl => {
                    l.clear_suggestions();
                    l.hist_next(&self.history);
                    edited = false;
                }
                KeyCode::Char('r') if ctrl => {
                    l.clear_suggestions();
                    l.search = Some(Search { query: String::new(), hit: None, saved: l.buf.clone() });
                    l.render(&mut out, false)?;
                    continue;
                }
                KeyCode::Char('j' | 'm') if ctrl => return self.submit(&mut l, &mut out),
                KeyCode::Char('f') if alt => {
                    if !l.accept_word() {
                        l.pos = l.word_right(l.pos);
                        edited = false;
                    }
                }
                KeyCode::Char('b') if alt => {
                    l.pos = l.word_left(l.pos);
                    edited = false;
                }
                KeyCode::Char('d') if alt => {
                    let end = l.word_right(l.pos);
                    self.kill = l.buf[l.pos..end].to_string();
                    l.buf.replace_range(l.pos..end, "");
                }
                KeyCode::Char(_) if ctrl || alt => edited = false,
                KeyCode::Char(c) => l.insert(c.encode_utf8(&mut [0; 4])),
                KeyCode::Enter => return self.submit(&mut l, &mut out),
                KeyCode::Tab => {
                    if !l.accept_ghost() {
                        match complete_path(&l.buf, l.pos) {
                            Completion::Replace(start, text) => {
                                l.buf.replace_range(start..l.pos, &text);
                                l.pos = start + text.len();
                            }
                            Completion::List(names) => {
                                l.render(&mut out, false)?;
                                let mut s = String::from("\r\n");
                                s.push_str(&columns(&names, l.width));
                                out.write_all(s.as_bytes())?;
                                l.row = 0;
                                edited = false;
                            }
                            Completion::None => edited = false,
                        }
                    }
                }
                KeyCode::BackTab => {
                    if !l.cands.is_empty() {
                        l.idx = (l.idx + 1) % l.cands.len();
                    }
                    edited = false;
                }
                KeyCode::Esc => {
                    if let Some(g) = l.ghost().map(|g| g.text.clone()) {
                        assist.reject(&g);
                        if l.slm.as_ref().is_some_and(|s| s.text == g) {
                            l.slm = None;
                        }
                        l.cands.retain(|c| c.text != g);
                        l.idx = 0;
                    }
                    edited = false;
                }
                KeyCode::Backspace => {
                    let start = if ctrl || alt { l.word_left(l.pos) } else { l.prev_boundary(l.pos) };
                    l.buf.replace_range(start..l.pos, "");
                    l.pos = start;
                }
                KeyCode::Delete => {
                    let end = if ctrl { l.word_right(l.pos) } else { l.next_boundary(l.pos) };
                    l.buf.replace_range(l.pos..end, "");
                }
                KeyCode::Left => {
                    l.pos = if ctrl || alt { l.word_left(l.pos) } else { l.prev_boundary(l.pos) };
                    edited = false;
                }
                KeyCode::Right => {
                    let accepted = if ctrl || alt { l.accept_word() } else { l.accept_ghost() };
                    if !accepted {
                        l.pos = if ctrl || alt { l.word_right(l.pos) } else { l.next_boundary(l.pos) };
                        edited = false;
                    }
                }
                KeyCode::Home => {
                    l.pos = 0;
                    edited = false;
                }
                KeyCode::End => {
                    if !l.accept_ghost() {
                        l.pos = l.buf.len();
                        edited = false;
                    }
                }
                KeyCode::Up => {
                    l.clear_suggestions();
                    l.hist_prev(&self.history);
                    edited = false;
                }
                KeyCode::Down => {
                    l.clear_suggestions();
                    l.hist_next(&self.history);
                    edited = false;
                }
                _ => edited = false,
            }
            if edited {
                l.hist = None;
                l.refresh(assist);
                last_edit = Instant::now();
                idle_fired = false;
            }
            l.render(&mut out, true)?;
        }
    }

    fn submit(&mut self, l: &mut Line<'_>, out: &mut impl Write) -> io::Result<ReadResult> {
        let text = l.buf.clone();
        self.finish(l, out, ReadResult::Line(text))
    }

    fn finish(&mut self, l: &mut Line<'_>, out: &mut impl Write, result: ReadResult) -> io::Result<ReadResult> {
        l.clear_suggestions();
        l.pos = l.buf.len();
        l.render(out, false)?;
        out.write_all(b"\r\n")?;
        out.flush()?;
        Ok(result)
    }

    fn search_key(&mut self, l: &mut Line<'_>, key: KeyEvent) -> SearchStep {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(se) = l.search.as_mut() else { return SearchStep::Accept };
        match key.code {
            KeyCode::Char('r') if ctrl => {
                let before = se.hit.unwrap_or(self.history.len());
                l.search_from(&self.history, before);
            }
            KeyCode::Char('g' | 'c') if ctrl => {
                l.buf = se.saved.clone();
                l.pos = l.buf.len();
                return SearchStep::Accept;
            }
            KeyCode::Esc => {
                l.buf = se.saved.clone();
                l.pos = l.buf.len();
                return SearchStep::Accept;
            }
            KeyCode::Enter => return if se.hit.is_some() { SearchStep::Submit } else { SearchStep::Accept },
            KeyCode::Backspace => {
                se.query.pop();
                let n = self.history.len();
                l.search_from(&self.history, n);
            }
            KeyCode::Char(c) if !ctrl => {
                se.query.push(c);
                let n = self.history.len();
                l.search_from(&self.history, n);
            }
            _ => return SearchStep::Accept,
        }
        SearchStep::Continue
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

fn columns(names: &[String], width: usize) -> String {
    let colw = names.iter().map(|n| style::width(n)).max().unwrap_or(1) + 2;
    let per_row = (width / colw).max(1);
    let mut s = String::new();
    for (i, n) in names.iter().enumerate() {
        s.push_str(n);
        if (i + 1) % per_row == 0 || i + 1 == names.len() {
            s.push_str("\r\n");
        } else {
            s.push_str(&" ".repeat(colw - style::width(n)));
        }
    }
    s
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

    fn line(buf: &str) -> Line<'static> {
        Line {
            prompt: "",
            pw: 0,
            buf: buf.into(),
            pos: buf.len(),
            cands: vec![Candidate { text: "git commit -m wip".into(), source: "history", score: 1.0 }],
            idx: 0,
            slm: None,
            row: 0,
            width: 80,
            hist: None,
            hist_prefix: String::new(),
            stash: String::new(),
            search: None,
        }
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
