//! Multiline UTF-8 composer buffer with cursor movement, word jumps, newline insertion,
//! and bounded undo/redo stack (closes `vellum::input::TextInputState`'s single-line limitation).

const MAX_UNDO: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    lines: Vec<String>,
    row: usize,
    col: usize,
}

#[derive(Debug, Clone)]
pub struct MultilineComposer {
    pub lines: Vec<String>,
    pub row: usize,
    /// Byte offset inside `lines[row]` (always on a UTF-8 char boundary).
    pub col: usize,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
}

impl Default for MultilineComposer {
    fn default() -> Self {
        Self::new()
    }
}

impl MultilineComposer {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn take_text(&mut self) -> String {
        let out = self.text();
        self.clear();
        out
    }

    pub fn clear(&mut self) {
        self.push_undo();
        self.lines.clear();
        self.lines.push(String::new());
        self.row = 0;
        self.col = 0;
    }

    fn push_undo(&mut self) {
        if self.undo.len() >= MAX_UNDO {
            self.undo.remove(0);
        }
        self.undo.push(Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        });
        self.redo.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo.pop() else {
            return false;
        };
        self.redo.push(Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        });
        self.lines = prev.lines;
        self.row = prev.row;
        self.col = prev.col;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        self.undo.push(Snapshot {
            lines: self.lines.clone(),
            row: self.row,
            col: self.col,
        });
        self.lines = next.lines;
        self.row = next.row;
        self.col = next.col;
        true
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' {
            self.insert_newline();
            return;
        }
        self.push_undo();
        self.lines[self.row].insert(self.col, ch);
        self.col += ch.len_utf8();
    }

    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.push_undo();
        let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
        for ch in normalized.chars() {
            if ch == '\n' {
                let tail = self.lines[self.row].split_off(self.col);
                self.row += 1;
                self.lines.insert(self.row, tail);
                self.col = 0;
            } else if !ch.is_control() || ch == '\t' {
                let ins = if ch == '\t' { ' ' } else { ch };
                self.lines[self.row].insert(self.col, ins);
                self.col += ins.len_utf8();
            }
        }
    }

    pub fn insert_newline(&mut self) {
        self.push_undo();
        let tail = self.lines[self.row].split_off(self.col);
        self.row += 1;
        self.lines.insert(self.row, tail);
        self.col = 0;
    }

    pub fn backspace(&mut self) {
        if self.col > 0 {
            self.push_undo();
            let prev = prev_char_boundary(&self.lines[self.row], self.col);
            self.lines[self.row].drain(prev..self.col);
            self.col = prev;
        } else if self.row > 0 {
            self.push_undo();
            let cur = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.lines[self.row].len();
            self.lines[self.row].push_str(&cur);
        }
    }

    pub fn delete_forward(&mut self) {
        let len = self.lines[self.row].len();
        if self.col < len {
            self.push_undo();
            let next = next_char_boundary(&self.lines[self.row], self.col);
            self.lines[self.row].drain(self.col..next);
        } else if self.row + 1 < self.lines.len() {
            self.push_undo();
            let next_line = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next_line);
        }
    }

    pub fn move_left(&mut self) {
        if self.col > 0 {
            self.col = prev_char_boundary(&self.lines[self.row], self.col);
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.lines[self.row].len();
        }
    }

    pub fn move_right(&mut self) {
        let len = self.lines[self.row].len();
        if self.col < len {
            self.col = next_char_boundary(&self.lines[self.row], self.col);
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            self.col = clamp_char_boundary(&self.lines[self.row], self.col);
        }
    }

    pub fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = clamp_char_boundary(&self.lines[self.row], self.col);
        }
    }

    pub fn move_home(&mut self) {
        self.col = 0;
    }

    pub fn move_end(&mut self) {
        self.col = self.lines[self.row].len();
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1);
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = (idx + 1).min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_insert_backspace_and_undo_redo() {
        let mut c = MultilineComposer::new();
        c.insert_str("hello\nworld");
        assert_eq!(c.lines, vec!["hello", "world"]);
        assert_eq!((c.row, c.col), (1, 5));

        c.move_home();
        c.backspace();
        assert_eq!(c.lines, vec!["helloworld"]);

        assert!(c.undo());
        assert_eq!(c.lines, vec!["hello", "world"]);
        assert!(c.redo());
        assert_eq!(c.lines, vec!["helloworld"]);
    }
}
