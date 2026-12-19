//! A pane's scrollback: styled lines, a streaming parser for terminal output (SGR colors,
//! carriage-return progress bars, tabs, backspaces; other escapes are dropped), and a
//! renderer that wraps by character like a terminal and lays out only the rows that are
//! on screen, walking up from the bottom. Cost per frame is proportional to what is
//! visible, not to the length of the history.

use std::collections::VecDeque;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// Lines kept per pane before the oldest are dropped.
pub const DEFAULT_CAP: usize = 20_000;

#[derive(Default)]
enum Esc {
    #[default]
    None,
    Start,
    Csi(String),
    Osc,
    OscTerminator,
    Charset,
}

pub struct Scrollback {
    lines: VecDeque<Line<'static>>,
    /// Absolute index of `lines[0]` (grows as old lines are dropped).
    base: usize,
    cap: usize,
    /// The last line is still receiving streamed text.
    open: bool,
    /// A carriage return is pending: the next text replaces the open line.
    cr: bool,
    /// Display width of the open line (for tab stops).
    col: usize,
    /// SGR state of the stream.
    style: Style,
    esc: Esc,
    /// Indentation for streamed lines.
    prefix: Option<Span<'static>>,
    /// Keep colors from streamed output.
    pub colors: bool,
    /// Wrap at word boundaries with a hanging indent (prose), instead of at any character
    /// like a terminal (command output).
    pub word_wrap: bool,
}

impl Scrollback {
    pub fn new(cap: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            base: 0,
            cap: cap.max(16),
            open: false,
            cr: false,
            col: 0,
            style: Style::default(),
            esc: Esc::None,
            prefix: None,
            colors: true,
            word_wrap: false,
        }
    }

    /// Absolute index one past the last line.
    pub fn end(&self) -> usize {
        self.base + self.lines.len()
    }

    pub fn clear(&mut self) {
        self.base += self.lines.len();
        self.lines.clear();
        self.open = false;
        self.cr = false;
        self.col = 0;
    }

    fn trim(&mut self) {
        while self.lines.len() > self.cap {
            self.lines.pop_front();
            self.base += 1;
        }
    }

    /// Append a complete line (ends any streamed line first).
    pub fn push(&mut self, line: Line<'static>) {
        self.close();
        self.lines.push_back(line);
        self.trim();
    }

    /// Append text in one style; `\n` starts new lines.
    pub fn push_str(&mut self, text: &str, style: Style) {
        for part in text.split('\n') {
            self.push(Line::from(Span::styled(part.trim_end_matches('\r').to_string(), style)));
        }
    }

    /// Indent streamed lines with `prefix` (until [`Scrollback::end_stream`]).
    pub fn set_prefix(&mut self, prefix: Option<Span<'static>>) {
        self.prefix = prefix;
    }

    fn close(&mut self) {
        self.open = false;
        self.cr = false;
        self.col = 0;
    }

    /// Finish a stream: close its last line and forget its colors and indentation.
    pub fn end_stream(&mut self) {
        self.close();
        self.style = Style::default();
        self.esc = Esc::None;
        self.prefix = None;
    }

    fn ensure_open(&mut self) {
        if !self.open {
            let line = match &self.prefix {
                Some(p) => Line::from(vec![p.clone()]),
                None => Line::default(),
            };
            self.lines.push_back(line);
            self.trim();
            self.open = true;
            self.col = 0;
        }
    }

    fn clear_open(&mut self) {
        if self.open
            && let Some(last) = self.lines.back_mut()
        {
            last.spans.truncate(usize::from(self.prefix.is_some()));
            self.col = 0;
        }
    }

    fn flush_run(&mut self, run: &mut String) {
        if run.is_empty() {
            return;
        }
        if self.cr {
            self.clear_open();
            self.cr = false;
        }
        self.ensure_open();
        let style = if self.colors { self.style } else { Style::default() };
        self.col += run.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>();
        let last = self.lines.back_mut().expect("open line");
        let own_spans = last.spans.len() > usize::from(self.prefix.is_some());
        match last.spans.last_mut() {
            Some(s) if own_spans && s.style == style => s.content.to_mut().push_str(run),
            _ => last.spans.push(Span::styled(std::mem::take(run), style)),
        }
        run.clear();
    }

    fn backspace(&mut self) {
        if !self.open {
            return;
        }
        let skip = usize::from(self.prefix.is_some());
        let Some(last) = self.lines.back_mut() else { return };
        while last.spans.len() > skip {
            let span = last.spans.last_mut().expect("non-empty");
            if let Some(c) = span.content.to_mut().pop() {
                self.col = self.col.saturating_sub(c.width().unwrap_or(0));
                return;
            }
            last.spans.pop();
        }
    }

    /// Feed a chunk of raw terminal output (escape sequences may span chunks).
    pub fn feed(&mut self, chunk: &str) {
        let mut run = String::new();
        for ch in chunk.chars() {
            match std::mem::take(&mut self.esc) {
                Esc::None => match ch {
                    '\x1b' => {
                        self.flush_run(&mut run);
                        self.esc = Esc::Start;
                    }
                    '\n' => {
                        self.flush_run(&mut run);
                        self.cr = false;
                        self.ensure_open();
                        self.close();
                    }
                    '\r' => {
                        self.flush_run(&mut run);
                        self.cr = true;
                    }
                    '\t' => {
                        let col = self.col + run.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>();
                        let n = 8 - col % 8;
                        run.extend(std::iter::repeat_n(' ', n));
                    }
                    '\x08' => {
                        self.flush_run(&mut run);
                        self.backspace();
                    }
                    c if c.is_control() => {}
                    c => run.push(c),
                },
                Esc::Start => match ch {
                    '[' => self.esc = Esc::Csi(String::new()),
                    ']' => self.esc = Esc::Osc,
                    '(' | ')' | '*' | '+' => self.esc = Esc::Charset,
                    _ => {}
                },
                Esc::Csi(mut params) => {
                    if ('\x40'..='\x7e').contains(&ch) {
                        self.csi(&params, ch);
                    } else {
                        if params.len() < 64 {
                            params.push(ch);
                        }
                        self.esc = Esc::Csi(params);
                    }
                }
                Esc::Osc => match ch {
                    '\x07' => {}
                    '\x1b' => self.esc = Esc::OscTerminator,
                    _ => self.esc = Esc::Osc,
                },
                Esc::OscTerminator | Esc::Charset => {}
            }
        }
        self.flush_run(&mut run);
    }

    fn csi(&mut self, params: &str, fin: char) {
        match fin {
            'm' => apply_sgr(&mut self.style, params),
            // Erase in line: with a pending carriage return this redraws a progress line.
            'K' if self.cr || params == "2" => {
                self.clear_open();
                self.cr = false;
            }
            // Cursor to column 1: same as a carriage return.
            'G' if params.is_empty() || params == "1" => self.cr = true,
            _ => {}
        }
    }

    /// Replace absolute lines `start..end` with one line (e.g. to fold long output).
    pub fn replace_range(&mut self, start: usize, end: usize, with: Line<'static>) {
        self.close();
        let s = start.max(self.base) - self.base;
        let e = end.min(self.end()).saturating_sub(self.base);
        if s < e {
            self.lines.drain(s..e);
            self.lines.insert(s, with);
        }
    }

    /// Draw the view `scroll` rows up from the bottom; `scroll` is clamped to what exists.
    /// Content shorter than the area is top-aligned, like a fresh terminal.
    pub fn render(&self, area: Rect, buf: &mut Buffer, scroll: &mut usize) {
        let (width, height) = (area.width as usize, area.height as usize);
        if width == 0 || height == 0 {
            return;
        }
        let need = *scroll + height;
        // Rows, bottom first.
        let mut rows: Vec<Vec<(Style, String)>> = Vec::with_capacity(need);
        let mut reached_top = true;
        for line in self.lines.iter().rev() {
            let mut r = if self.word_wrap { wrap_words(line, width) } else { wrap(line, width) };
            r.reverse();
            rows.extend(r);
            if rows.len() >= need {
                reached_top = false;
                break;
            }
        }
        if reached_top && rows.len() < need {
            *scroll = rows.len().saturating_sub(height);
        }
        let visible: Vec<_> = rows.into_iter().skip(*scroll).take(height).collect();
        for (i, row) in visible.into_iter().rev().enumerate() {
            draw_row(buf, area.x, area.y + i as u16, area.right(), &row);
        }
    }
}

/// Draw one wrapped row of segments starting at `x`, clipped at `right`.
pub fn draw_row(buf: &mut Buffer, mut x: u16, y: u16, right: u16, row: &[(Style, String)]) {
    for (style, text) in row {
        if x >= right {
            break;
        }
        let (nx, _) = buf.set_stringn(x, y, text, (right - x) as usize, *style);
        x = nx;
    }
}

/// Wrap a line at `width` columns, character by character (like a terminal). `\n` in the
/// content forces a break. Always returns at least one (possibly empty) row.
pub fn wrap(line: &Line<'_>, width: usize) -> Vec<Vec<(Style, String)>> {
    let mut rows: Vec<Vec<(Style, String)>> = vec![Vec::new()];
    let mut col = 0usize;
    for span in &line.spans {
        let style = line.style.patch(span.style);
        let mut seg = String::new();
        for ch in span.content.chars() {
            if ch == '\n' {
                if !seg.is_empty() {
                    rows.last_mut().expect("row").push((style, std::mem::take(&mut seg)));
                }
                rows.push(Vec::new());
                col = 0;
                continue;
            }
            let w = ch.width().unwrap_or(0);
            if w > 0 && col + w > width && col > 0 {
                if !seg.is_empty() {
                    rows.last_mut().expect("row").push((style, std::mem::take(&mut seg)));
                }
                rows.push(Vec::new());
                col = 0;
            }
            seg.push(ch);
            col += w;
        }
        if !seg.is_empty() {
            rows.last_mut().expect("row").push((style, seg));
        }
    }
    rows
}

enum Token {
    Break,
    Run { space: bool, parts: Vec<(Style, String)>, width: usize },
}

fn push_part(row: &mut Vec<(Style, String)>, style: Style, text: &str) {
    match row.last_mut() {
        Some((s, t)) if *s == style => t.push_str(text),
        _ => row.push((style, text.to_string())),
    }
}

/// Wrap prose at `width` columns: break between words, drop the spaces at a break, indent
/// continuation rows like the line's own leading whitespace, and split only words that
/// are wider than a row. Always returns at least one row.
pub fn wrap_words(line: &Line<'_>, width: usize) -> Vec<Vec<(Style, String)>> {
    let mut tokens: Vec<Token> = Vec::new();
    for span in &line.spans {
        let style = line.style.patch(span.style);
        for ch in span.content.chars() {
            if ch == '\n' {
                tokens.push(Token::Break);
                continue;
            }
            let space = ch == ' ';
            let w = ch.width().unwrap_or(0);
            let mut buf = [0u8; 4];
            let s: &str = ch.encode_utf8(&mut buf);
            match tokens.last_mut() {
                Some(Token::Run { space: sp, parts, width }) if *sp == space => {
                    match parts.last_mut() {
                        Some((st, t)) if *st == style => t.push(ch),
                        _ => parts.push((style, s.to_string())),
                    }
                    *width += w;
                }
                _ => tokens.push(Token::Run { space, parts: vec![(style, s.to_string())], width: w }),
            }
        }
    }
    let indent = match tokens.first() {
        Some(Token::Run { space: true, width: w, .. }) if *w < width / 2 => *w,
        _ => 0,
    };
    let mut rows: Vec<Vec<(Style, String)>> = vec![Vec::new()];
    let mut col = 0usize;
    let new_row = |rows: &mut Vec<Vec<(Style, String)>>, col: &mut usize| {
        rows.push(if indent > 0 { vec![(Style::default(), " ".repeat(indent))] } else { Vec::new() });
        *col = indent;
    };
    for t in tokens {
        match t {
            Token::Break => {
                rows.push(Vec::new());
                col = 0;
            }
            Token::Run { space: true, parts, width: w } => {
                if col + w <= width {
                    for (s, text) in &parts {
                        push_part(rows.last_mut().expect("row"), *s, text);
                    }
                    col += w;
                } else {
                    new_row(&mut rows, &mut col);
                }
            }
            Token::Run { space: false, parts, width: w } => {
                if col + w > width && col > indent && indent + w <= width {
                    new_row(&mut rows, &mut col);
                }
                if col + w <= width {
                    for (s, text) in &parts {
                        push_part(rows.last_mut().expect("row"), *s, text);
                    }
                    col += w;
                    continue;
                }
                // A word wider than a row: split it anywhere.
                for (s, text) in &parts {
                    for ch in text.chars() {
                        let cw = ch.width().unwrap_or(0);
                        if col + cw > width && col > indent {
                            new_row(&mut rows, &mut col);
                        }
                        let mut buf = [0u8; 4];
                        push_part(rows.last_mut().expect("row"), *s, ch.encode_utf8(&mut buf));
                        col += cw;
                    }
                }
            }
        }
    }
    rows
}

fn ansi(n: u16, bright: bool) -> Color {
    match (n, bright) {
        (0, false) => Color::Black,
        (1, false) => Color::Red,
        (2, false) => Color::Green,
        (3, false) => Color::Yellow,
        (4, false) => Color::Blue,
        (5, false) => Color::Magenta,
        (6, false) => Color::Cyan,
        (7, false) => Color::Gray,
        (0, true) => Color::DarkGray,
        (1, true) => Color::LightRed,
        (2, true) => Color::LightGreen,
        (3, true) => Color::LightYellow,
        (4, true) => Color::LightBlue,
        (5, true) => Color::LightMagenta,
        (6, true) => Color::LightCyan,
        _ => Color::White,
    }
}

/// Apply an SGR parameter list (`1;31`, `38;5;208`, `38;2;r;g;b`, empty = reset).
pub fn apply_sgr(style: &mut Style, params: &str) {
    if params.is_empty() {
        *style = Style::default();
        return;
    }
    let nums: Vec<u16> = params.split([';', ':']).map(|p| p.parse().unwrap_or(0)).collect();
    let mut i = 0;
    let extended = |i: &mut usize| -> Option<Color> {
        match nums.get(*i + 1) {
            Some(5) => {
                let c = nums.get(*i + 2).map(|n| Color::Indexed(*n as u8));
                *i += 2;
                c
            }
            Some(2) => {
                let c = match (nums.get(*i + 2), nums.get(*i + 3), nums.get(*i + 4)) {
                    (Some(r), Some(g), Some(b)) => Some(Color::Rgb(*r as u8, *g as u8, *b as u8)),
                    _ => None,
                };
                *i += 4;
                c
            }
            _ => None,
        }
    };
    while i < nums.len() {
        let n = nums[i];
        match n {
            0 => *style = Style::default(),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            8 => *style = style.add_modifier(Modifier::HIDDEN),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            21 | 22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            28 => *style = style.remove_modifier(Modifier::HIDDEN),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            30..=37 => style.fg = Some(ansi(n - 30, false)),
            38 => {
                if let Some(c) = extended(&mut i) {
                    style.fg = Some(c);
                }
            }
            39 => style.fg = None,
            40..=47 => style.bg = Some(ansi(n - 40, false)),
            48 => {
                if let Some(c) = extended(&mut i) {
                    style.bg = Some(c);
                }
            }
            49 => style.bg = None,
            90..=97 => style.fg = Some(ansi(n - 90, true)),
            100..=107 => style.bg = Some(ansi(n - 100, true)),
            _ => {}
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(sb: &Scrollback) -> Vec<String> {
        sb.lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    #[test]
    fn streams_lines_colors_and_progress_bars() {
        let mut sb = Scrollback::new(100);
        sb.feed("Compiling \x1b[1;32mwisker\x1b[0m v0.1\nDownloading 10%");
        sb.feed("\rDownloading 55%\rDownloading 100%\n");
        sb.feed("a\tb\nhalf \x1b[3");
        sb.feed("1mred\x1b[0m\n");
        assert_eq!(text(&sb), vec!["Compiling wisker v0.1", "Downloading 100%", "a       b", "half red"]);
        let bold_green = &sb.lines[0].spans[1];
        assert_eq!(bold_green.content, "wisker");
        assert_eq!(bold_green.style.fg, Some(Color::Green));
        assert!(bold_green.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(sb.lines[3].spans[1].style.fg, Some(Color::Red), "escape split across chunks");
    }

    #[test]
    fn crlf_backspace_osc_and_prefix() {
        let mut sb = Scrollback::new(100);
        sb.set_prefix(Some(Span::raw("  ")));
        sb.feed("line one\r\nab\x08c\n\x1b]0;window title\x07done");
        sb.end_stream();
        assert_eq!(text(&sb), vec!["  line one", "  ac", "  done"]);
        sb.feed("x");
        assert_eq!(text(&sb).last().unwrap(), "x", "prefix ends with the stream");
    }

    #[test]
    fn cap_drops_oldest_and_replace_range_folds() {
        let mut sb = Scrollback::new(16);
        for i in 0..40 {
            sb.push_str(&format!("l{i}"), Style::default());
        }
        assert_eq!(sb.end(), 40);
        assert_eq!(text(&sb)[0], "l24");
        sb.replace_range(30, 38, Line::raw("... 8 lines"));
        let t = text(&sb);
        assert_eq!(t[5], "l29");
        assert_eq!(t[6], "... 8 lines");
        assert_eq!(t[7], "l38");
    }

    #[test]
    fn wraps_by_character_and_renders_from_the_bottom() {
        let line = Line::from(vec![Span::raw("abcdef"), Span::styled("gh", Style::default().fg(Color::Red))]);
        let rows = wrap(&line, 3);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2], vec![(Style::default().fg(Color::Red), "gh".to_string())]);
        assert_eq!(wrap(&Line::raw("界界"), 3).len(), 2, "a wide char that does not fit wraps");

        let mut sb = Scrollback::new(100);
        for i in 0..10 {
            sb.push_str(&format!("row{i}"), Style::default());
        }
        let area = Rect::new(0, 0, 6, 3);
        let mut buf = Buffer::empty(area);
        let mut scroll = 0;
        sb.render(area, &mut buf, &mut scroll);
        let row = |buf: &Buffer, y: u16| (0..6).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        assert_eq!(row(&buf, 2).trim_end(), "row9");
        let mut scroll = 100;
        let mut buf = Buffer::empty(area);
        sb.render(area, &mut buf, &mut scroll);
        assert_eq!(scroll, 7, "clamped to the top");
        assert_eq!(row(&buf, 0).trim_end(), "row0");
    }

    #[test]
    fn prose_wraps_between_words_with_a_hanging_indent() {
        let plain = |rows: Vec<Vec<(Style, String)>>| -> Vec<String> {
            rows.into_iter().map(|r| r.into_iter().map(|(_, t)| t).collect::<String>().trim_end().to_string()).collect()
        };
        let line =
            Line::from(vec![Span::raw("  the agent "), Span::styled("plans", Style::default().fg(Color::Red)), Span::raw(" and verifies")]);
        assert_eq!(plain(wrap_words(&line, 14)), vec!["  the agent", "  plans and", "  verifies"]);
        assert_eq!(plain(wrap_words(&Line::raw("abcdefghij xy"), 4)), vec!["abcd", "efgh", "ij", "xy"], "long words split");
        assert_eq!(plain(wrap_words(&Line::raw(""), 10)), vec![""]);
        let red = wrap_words(&line, 14);
        assert_eq!(red[1][1], (Style::default().fg(Color::Red), "plans".to_string()), "styles survive: {red:?}");
    }
}
