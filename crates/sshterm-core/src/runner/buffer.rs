use regex::Regex;

use super::{ExpectPattern, RunnerError};

/// ANSI-stripped bounded output buffer supporting deterministic expect polling.
#[derive(Clone, Debug)]
pub struct OutputBuffer {
    text: String,
    capacity: usize,
    ansi_state: AnsiState,
    /// Output was dropped from the front since the last consume.
    dropped: bool,
}
#[derive(Clone, Copy, Debug, Default)]
enum AnsiState {
    #[default]
    Text,
    Escape,
    Csi,
    Osc,
    OscEscape,
}
impl OutputBuffer {
    pub fn default_capacity() -> usize {
        64 * 1024
    }
    pub fn with_default_capacity() -> Self {
        Self::new(Self::default_capacity())
    }
    pub fn new(capacity: usize) -> Self {
        Self {
            text: String::new(),
            capacity: capacity.max(1),
            ansi_state: AnsiState::Text,
            dropped: false,
        }
    }
    pub fn push(&mut self, s: &str) {
        for c in s.chars() {
            match self.ansi_state {
                AnsiState::Text if c == '\x1b' => self.ansi_state = AnsiState::Escape,
                AnsiState::Text => self.text.push(c),
                AnsiState::Escape => {
                    self.ansi_state = match c {
                        '[' => AnsiState::Csi,
                        ']' => AnsiState::Osc,
                        _ => AnsiState::Text,
                    }
                }
                AnsiState::Csi => {
                    if ('@'..='~').contains(&c) {
                        self.ansi_state = AnsiState::Text;
                    }
                }
                AnsiState::Osc => {
                    if c == '\x07' {
                        self.ansi_state = AnsiState::Text;
                    } else if c == '\x1b' {
                        self.ansi_state = AnsiState::OscEscape;
                    }
                }
                AnsiState::OscEscape => {
                    self.ansi_state = if c == '\\' {
                        AnsiState::Text
                    } else if c == '\x1b' {
                        AnsiState::OscEscape
                    } else {
                        AnsiState::Osc
                    }
                }
            }
        }
        if self.text.len() > self.capacity {
            let mut start = self.text.len() - self.capacity;
            while !self.text.is_char_boundary(start) {
                start += 1
            }
            self.text.drain(..start);
            self.dropped = true;
        }
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    /// Byte range of the first match.
    pub fn find_span(&self, p: &ExpectPattern) -> Result<Option<(usize, usize)>, RunnerError> {
        Ok(match p {
            ExpectPattern::Literal(s) => self.text.find(s).map(|i| (i, i + s.len())),
            ExpectPattern::Regex(s) => {
                let r = Regex::new(s).map_err(|_| RunnerError("invalid expect regex".into()))?;
                r.find(&self.text).map(|m| (m.start(), m.end()))
            }
        })
    }
    /// End offset of the first match.
    pub fn find(&self, p: &ExpectPattern) -> Result<Option<usize>, RunnerError> {
        Ok(self.find_span(p)?.map(|(_, end)| end))
    }
    /// Removes and returns the first `end` bytes, and whether output had been
    /// dropped from the front since the previous consume.
    pub fn take_prefix(&mut self, end: usize) -> (String, bool) {
        let dropped = std::mem::take(&mut self.dropped);
        if end <= self.text.len() && self.text.is_char_boundary(end) {
            (self.text.drain(..end).collect(), dropped)
        } else {
            (String::new(), dropped)
        }
    }
    pub fn consume_prefix(&mut self, end: usize) {
        self.take_prefix(end);
    }
}
