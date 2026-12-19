//! Draws a [`LineState`] inside a pane: prompt, text, gray ghost suggestion (with its
//! source when that matters), wrapping, and the cursor position.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::scroll::{draw_row, wrap};
use super::theme;
use crate::editor::{LineState, advance, settle};

pub struct InputView<'a> {
    pub prompt: Vec<Span<'a>>,
    pub line: &'a LineState,
    /// Shown in gray while the line is empty.
    pub placeholder: Option<&'a str>,
    /// Draw the suggestion after the cursor.
    pub ghost: bool,
}

impl InputView<'_> {
    fn prompt_spans(&self) -> Vec<Span<'_>> {
        match self.line.search_query() {
            Some(q) => vec![Span::styled(format!("(search) {q}: "), theme::dim())],
            None => self.prompt.clone(),
        }
    }

    fn composed(&self) -> Line<'_> {
        let mut spans = self.prompt_spans();
        let (text, _) = self.line.shown();
        spans.push(Span::raw(text));
        if self.ghost
            && let Some(g) = self.line.ghost()
        {
            spans.push(Span::styled(&g.text[self.line.buf.len()..], theme::dim()));
            if let Some(source) = self.line.ghost_label() {
                spans.push(Span::styled(format!("  · {source}"), theme::dim()));
            }
        } else if text.is_empty()
            && let Some(p) = self.placeholder
        {
            spans.push(Span::styled(p, theme::dim().add_modifier(Modifier::ITALIC)));
        }
        Line::from(spans)
    }

    /// Rows needed at `width` (at least one).
    pub fn height(&self, width: u16) -> u16 {
        wrap(&self.composed(), width.max(1) as usize).len().max(1) as u16
    }

    /// Draw into `area`; returns where the terminal cursor belongs. When the text is taller
    /// than the area, the rows around the cursor are shown.
    pub fn render(&self, area: Rect, buf: &mut Buffer) -> Option<Position> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let width = area.width as usize;
        let rows = wrap(&self.composed(), width);
        let prompt_text: String = self.prompt_spans().iter().map(|s| s.content.as_ref()).collect();
        let (text, cursor) = self.line.shown();
        let (cr, cc) = settle(advance(0, 0, &format!("{prompt_text}{}", &text[..cursor]), width), width);
        let first = (cr + 1).saturating_sub(area.height as usize);
        for (i, row) in rows.iter().skip(first).take(area.height as usize).enumerate() {
            draw_row(buf, area.x, area.y + i as u16, area.right(), row);
        }
        let y = area.y + (cr - first) as u16;
        let x = area.x + (cc as u16).min(area.width.saturating_sub(1));
        Some(Position::new(x, y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_and_places_the_cursor() {
        let mut line = LineState::new("echo hello world");
        line.pos = 5;
        let view = InputView { prompt: vec![Span::raw("~ ❯ ")], line: &line, placeholder: None, ghost: true };
        assert_eq!(view.height(10), 2);
        let area = Rect::new(2, 3, 10, 2);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 10));
        let pos = view.render(area, &mut buf).unwrap();
        // "~ ❯ echo " is 9 columns wide: the cursor sits right after it.
        assert_eq!(pos, Position::new(11, 3));

        let empty = LineState::default();
        let view = InputView { prompt: vec![Span::raw("> ")], line: &empty, placeholder: Some("describe a goal"), ghost: true };
        let mut buf = Buffer::empty(Rect::new(0, 0, 30, 1));
        view.render(Rect::new(0, 0, 30, 1), &mut buf);
        let shown: String = (0..30).map(|x| buf[(x, 0)].symbol().to_string()).collect();
        assert!(shown.starts_with("> describe a goal"), "{shown}");
    }
}
