//! Text utilities tuned for terminal output: ANSI stripping, carriage-return collapsing,
//! bounded tail capture and UTF-8 safe chunking.

/// Strip ANSI/VT escape sequences and collapse carriage-return overwrites
/// (progress bars) so that captured output reads like what the user finally saw.
pub fn clean_terminal_output(input: &[u8]) -> String {
    let text = String::from_utf8_lossy(input);
    let mut out = String::with_capacity(text.len());
    let mut line_start = 0usize; // byte index in `out` where the current line begins
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters/intermediates then a final byte in 0x40..=0x7E
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('_') | Some('^') => {
                    chars.next();
                    // OSC/DCS/APC/PM: terminated by BEL or ST (ESC \)
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' {
                            break;
                        }
                        if n == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    continue; // CRLF -> LF, handled by the '\n' arm
                }
                // Lone CR: the line is about to be overwritten.
                out.truncate(line_start);
            }
            '\n' => {
                out.push('\n');
                line_start = out.len();
            }
            '\u{8}' => {
                // Backspace: drop the previous char on this line.
                if out.len() > line_start {
                    out.pop();
                }
            }
            c if c.is_control() && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

/// Bounded byte buffer that keeps only the last `cap` bytes ever pushed.
/// Amortized O(1) per byte: it grows to 2*cap then drops the front half in one move.
#[derive(Debug, Clone)]
pub struct TailBuffer {
    buf: Vec<u8>,
    cap: usize,
    total: u64,
}

impl TailBuffer {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self { buf: Vec::with_capacity(cap.min(1 << 16)), cap, total: 0 }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.total += data.len() as u64;
        if data.len() >= self.cap {
            self.buf.clear();
            self.buf.extend_from_slice(&data[data.len() - self.cap..]);
            return;
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() > self.cap * 2 {
            let cut = self.buf.len() - self.cap;
            self.buf.drain(..cut);
        }
    }

    /// The last (at most) `cap` bytes.
    pub fn contents(&self) -> &[u8] {
        let n = self.buf.len();
        &self.buf[n.saturating_sub(self.cap)..]
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn truncated(&self) -> bool {
        self.total > self.contents().len() as u64
    }
}

/// Converts a byte stream into valid UTF-8 chunks, carrying incomplete trailing
/// sequences over to the next chunk (Windows consoles reject split code points).
#[derive(Default)]
pub struct Utf8Chunker {
    carry: Vec<u8>,
}

impl Utf8Chunker {
    pub fn push<'a>(&mut self, data: &'a [u8], scratch: &'a mut Vec<u8>) -> std::borrow::Cow<'a, str> {
        let input: &[u8] = if self.carry.is_empty() {
            data
        } else {
            scratch.clear();
            scratch.append(&mut self.carry);
            scratch.extend_from_slice(data);
            scratch.as_slice()
        };
        // Find the longest prefix that does not end in an incomplete sequence.
        let mut end = input.len();
        let start = end.saturating_sub(3);
        for i in (start..end).rev() {
            let b = input[i];
            if b & 0b1100_0000 == 0b1000_0000 {
                continue; // continuation byte
            }
            let need = if b & 0b1000_0000 == 0 {
                1
            } else if b & 0b1110_0000 == 0b1100_0000 {
                2
            } else if b & 0b1111_0000 == 0b1110_0000 {
                3
            } else if b & 0b1111_1000 == 0b1111_0000 {
                4
            } else {
                1
            };
            if i + need > end {
                end = i;
            }
            break;
        }
        self.carry.extend_from_slice(&input[end..]);
        String::from_utf8_lossy(&input[..end])
    }
}

/// Truncate to at most `max` bytes on a char boundary.
pub fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The last at most `max` bytes, on a char boundary.
pub fn tail_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Keep the head and tail of a long text with an elision marker in between.
pub fn head_tail(s: &str, head: usize, tail: usize) -> String {
    if s.len() <= head + tail + 32 {
        return s.to_string();
    }
    let h = truncate_utf8(s, head);
    let t = tail_utf8(s, tail);
    format!("{h}\n… [{} bytes elided] …\n{t}", s.len() - h.len() - t.len())
}

/// Collapse whitespace and cut to `max` chars with an ellipsis.
pub fn one_line(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max + 3));
    let mut count = 0;
    let mut last_space = false;
    for c in s.trim().chars() {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c == ' ' && last_space {
            continue;
        }
        last_space = c == ' ';
        if count == max {
            out.push('…');
            return out;
        }
        out.push(c);
        count += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_progress() {
        let raw = b"\x1b[1;32mok\x1b[0m\r\n 10%\r 50%\r100%\ndone\x1b]0;title\x07!";
        assert_eq!(clean_terminal_output(raw), "ok\n100%\ndone!");
    }

    #[test]
    fn tail_buffer_keeps_last_bytes() {
        let mut t = TailBuffer::new(4);
        t.push(b"ab");
        t.push(b"cdef");
        assert_eq!(t.contents(), b"cdef");
        t.push(b"gh");
        assert_eq!(t.contents(), b"efgh");
        t.push(b"0123456789");
        assert_eq!(t.contents(), b"6789");
        assert_eq!(t.total(), 18);
        assert!(t.truncated());
    }

    #[test]
    fn utf8_chunker_carries_partial_sequences() {
        let s = "héllo→wörld".as_bytes();
        let mut ch = Utf8Chunker::default();
        let mut out = String::new();
        for piece in s.chunks(1) {
            let mut scratch = Vec::new();
            out.push_str(&ch.push(piece, &mut scratch));
        }
        assert_eq!(out, "héllo→wörld");
    }

    #[test]
    fn one_line_collapses() {
        assert_eq!(one_line("  a\n\n b   c ", 10), "a b c");
        assert_eq!(one_line("abcdef", 3), "abc…");
    }
}
