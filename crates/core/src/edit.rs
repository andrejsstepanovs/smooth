//! A single-line text field without the drawing. Positions count characters, not bytes.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Preedit {
    /// Text being composed by an input method, shown inline at the caret.
    pub text: String,
    /// Caret position inside `text`, in characters.
    pub cursor: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextBox {
    pub text: String,
    pub caret: usize,
    /// The other end of the selection.
    pub anchor: usize,
    /// Active input-method composition, not yet committed to `text`.
    pub preedit: Option<Preedit>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Move {
    Left,
    Right,
    WordLeft,
    WordRight,
    Start,
    End,
}

impl TextBox {
    pub fn new(text: &str) -> Self {
        let n = text.chars().count();
        Self { text: text.into(), caret: n, anchor: n, preedit: None }
    }
    pub fn len(&self) -> usize {
        self.text.chars().count()
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn composing(&self) -> bool {
        self.preedit.as_ref().is_some_and(|p| !p.text.is_empty())
    }
    pub fn set(&mut self, text: &str) {
        *self = Self::new(text);
    }
    pub fn selection(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }
    pub fn selected(&self) -> String {
        let (a, b) = self.selection();
        self.text.chars().skip(a).take(b - a).collect()
    }
    /// The text before a position, for measuring.
    pub fn before(&self, at: usize) -> String {
        self.text.chars().take(at).collect()
    }
    /// Text as it should be drawn, with any active composition inserted at the caret.
    pub fn display_text(&self) -> String {
        let Some(p) = self.preedit.as_ref().filter(|p| !p.text.is_empty()) else {
            return self.text.clone();
        };
        let tail: String = self.text.chars().skip(self.caret).collect();
        self.before(self.caret) + &p.text + &tail
    }
    /// Caret position inside `display_text()`, in characters.
    pub fn display_caret(&self) -> usize {
        match self.preedit.as_ref().filter(|p| !p.text.is_empty()) {
            Some(p) => self.caret + p.cursor.min(p.text.chars().count()),
            None => self.caret,
        }
    }
    /// Character range of the active composition inside `display_text()`.
    pub fn preedit_range(&self) -> Option<(usize, usize)> {
        let p = self.preedit.as_ref().filter(|p| !p.text.is_empty())?;
        Some((self.caret, self.caret + p.text.chars().count()))
    }
    fn clean_line(s: &str) -> String {
        s.trim_end_matches(['\r', '\n']).replace("\r\n", " ").chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
    }
    /// Update the inline input-method composition. An empty string clears it.
    pub fn set_preedit(&mut self, s: &str, cursor: usize) {
        let clean = Self::clean_line(s);
        if clean.is_empty() {
            self.preedit = None;
            return;
        }
        let (a, b) = self.selection();
        if a != b {
            self.replace(a, b, "");
        }
        let n = clean.chars().count();
        self.preedit = Some(Preedit { text: clean, cursor: cursor.min(n) });
    }
    /// Commit composed text from an input method and end the composition.
    pub fn commit_preedit(&mut self, s: &str) {
        self.preedit = None;
        if !s.is_empty() {
            self.insert(s);
        }
    }
    pub fn end_preedit(&mut self) {
        self.preedit = None;
    }
    fn replace(&mut self, a: usize, b: usize, with: &str) {
        let tail: String = self.text.chars().skip(b).collect();
        self.text = self.before(a) + with + &tail;
        self.caret = a + with.chars().count();
        self.anchor = self.caret;
        self.preedit = None;
    }
    pub fn insert(&mut self, s: &str) {
        // One line only: pasted line breaks become spaces.
        let clean = Self::clean_line(s);
        let (a, b) = self.selection();
        // Nothing that is typed here is longer; a whole log pasted by mistake is.
        const MOST: usize = 2000;
        let clean: String = clean.chars().take(MOST.saturating_sub(self.len() - (b - a))).collect();
        self.replace(a, b, &clean);
    }
    fn to(&self, m: Move) -> usize {
        let c: Vec<char> = self.text.chars().collect();
        let mut i = self.caret;
        match m {
            Move::Left => i.saturating_sub(1),
            Move::Right => (i + 1).min(c.len()),
            Move::Start => 0,
            Move::End => c.len(),
            Move::WordLeft => {
                while i > 0 && c[i - 1].is_whitespace() {
                    i -= 1;
                }
                while i > 0 && !c[i - 1].is_whitespace() {
                    i -= 1;
                }
                i
            }
            Move::WordRight => {
                while i < c.len() && !c[i].is_whitespace() {
                    i += 1;
                }
                while i < c.len() && c[i].is_whitespace() {
                    i += 1;
                }
                i
            }
        }
    }
    pub fn go(&mut self, m: Move, select: bool) {
        self.preedit = None;
        let (a, b) = self.selection();
        self.caret = match m {
            // Arrow keys drop a selection at its edge.
            Move::Left if !select && a != b => a,
            Move::Right if !select && a != b => b,
            _ => self.to(m),
        };
        if !select {
            self.anchor = self.caret;
        }
    }
    pub fn place(&mut self, at: usize, select: bool) {
        self.preedit = None;
        self.caret = at.min(self.len());
        if !select {
            self.anchor = self.caret;
        }
    }
    pub fn select_all(&mut self) {
        self.preedit = None;
        (self.anchor, self.caret) = (0, self.len());
    }
    /// Delete the selection, or what `m` jumps over.
    pub fn delete(&mut self, m: Move) {
        self.preedit = None;
        let (a, b) = self.selection();
        if a != b {
            return self.replace(a, b, "");
        }
        let t = self.to(m);
        self.replace(t.min(self.caret), t.max(self.caret), "");
    }
}

/// A small multi-line text editor for transcripts. It stores explicit newlines; the speech panel
/// hard-wraps display lines before editing so every caret position has a fixed row and column.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextArea {
    pub text: String,
    pub caret: usize,
    pub anchor: usize,
}

impl TextArea {
    pub fn new(text: &str) -> Self {
        let mut t = Self::default();
        t.set(text);
        t
    }
    pub fn set(&mut self, text: &str) {
        let clean: String = text.replace("\r\n", "\n").replace('\r', "\n").chars().filter(|c| *c == '\n' || *c == '\t' || !c.is_control()).take(50_000).collect();
        self.text = clean;
        let n = self.text.chars().count();
        self.caret = n;
        self.anchor = n;
    }
    pub fn len(&self) -> usize {
        self.text.chars().count()
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn selection(&self) -> (usize, usize) {
        (self.caret.min(self.anchor), self.caret.max(self.anchor))
    }
    pub fn selected(&self) -> String {
        let (a, b) = self.selection();
        self.text.chars().skip(a).take(b - a).collect()
    }
    pub fn before(&self, at: usize) -> String {
        self.text.chars().take(at).collect()
    }
    fn replace(&mut self, a: usize, b: usize, with: &str) {
        let tail: String = self.text.chars().skip(b).collect();
        self.text = self.before(a) + with + &tail;
        self.caret = a + with.chars().count();
        self.anchor = self.caret;
    }
    /// Insert typed or pasted text. Line breaks are kept; other controls become spaces.
    pub fn insert(&mut self, s: &str) {
        let clean: String = s.replace("\r\n", "\n").replace('\r', "\n").chars().map(|c| if c == '\n' || c == '\t' || !c.is_control() { c } else { ' ' }).take(50_000).collect();
        let (a, b) = self.selection();
        let room = 50_000usize.saturating_sub(self.len() - (b - a));
        let clean: String = clean.chars().take(room).collect();
        self.replace(a, b, &clean);
    }
    fn line_bounds(&self, at: usize) -> (usize, usize) {
        let c: Vec<char> = self.text.chars().collect();
        let at = at.min(c.len());
        let start = c[..at].iter().rposition(|x| *x == '\n').map_or(0, |i| i + 1);
        let end = c[at..].iter().position(|x| *x == '\n').map_or(c.len(), |i| at + i);
        (start, end)
    }
    fn column(&self, at: usize) -> usize {
        at - self.line_bounds(at).0
    }
    fn move_line(&self, up: bool, col: usize) -> usize {
        let (start, end) = self.line_bounds(self.caret);
        if up {
            if start == 0 {
                return 0;
            }
            let prev_end = start - 1;
            let prev_start = self.line_bounds(prev_end).0;
            prev_start + col.min(prev_end - prev_start)
        } else {
            if end >= self.len() {
                return self.len();
            }
            let next_start = end + 1;
            let next_end = self.line_bounds(next_start).1;
            (next_start + col.min(next_end - next_start)).min(self.len())
        }
    }
    pub fn go(&mut self, m: Move, select: bool) {
        let (a, b) = self.selection();
        let target = match m {
            Move::Left if !select && a != b => a,
            Move::Right if !select && a != b => b,
            Move::Left => self.caret.saturating_sub(1),
            Move::Right => (self.caret + 1).min(self.len()),
            Move::WordLeft => {
                let c: Vec<char> = self.text.chars().collect();
                let mut i = self.caret;
                while i > 0 && c[i - 1].is_whitespace() {
                    i -= 1;
                }
                while i > 0 && !c[i - 1].is_whitespace() {
                    i -= 1;
                }
                i
            }
            Move::WordRight => {
                let c: Vec<char> = self.text.chars().collect();
                let mut i = self.caret;
                while i < c.len() && !c[i].is_whitespace() {
                    i += 1;
                }
                while i < c.len() && c[i].is_whitespace() && c[i] != '\n' {
                    i += 1;
                }
                i
            }
            Move::Start => self.line_bounds(self.caret).0,
            Move::End => self.line_bounds(self.caret).1,
        };
        self.caret = target.min(self.len());
        if !select {
            self.anchor = self.caret;
        }
    }
    pub fn up(&mut self, select: bool) {
        let col = self.column(self.caret);
        self.caret = self.move_line(true, col);
        if !select {
            self.anchor = self.caret;
        }
    }
    pub fn down(&mut self, select: bool) {
        let col = self.column(self.caret);
        self.caret = self.move_line(false, col);
        if !select {
            self.anchor = self.caret;
        }
    }
    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.len();
    }
    pub fn delete(&mut self, m: Move) {
        let (a, b) = self.selection();
        if a != b {
            self.replace(a, b, "");
            return;
        }
        let t = match m {
            Move::Left => self.caret.saturating_sub(1),
            Move::Right => (self.caret + 1).min(self.len()),
            _ => {
                self.go(m, false);
                return;
            }
        };
        if t != self.caret {
            let lo = t.min(self.caret);
            let hi = t.max(self.caret);
            self.replace(lo, hi, "");
        }
    }
    /// Newlines currently shown, for scrolling the editor to the caret.
    pub fn line_of(&self, at: usize) -> usize {
        self.text.chars().take(at.min(self.len())).filter(|c| *c == '\n').count()
    }
}

/// Wrap long lines on spaces so the editor never has to map a caret through soft wrapping.
pub fn hard_wrap(text: &str, width: usize) -> String {
    let width = width.max(20);
    let mut out: Vec<String> = vec![];
    for para in text.replace("\r\n", "\n").split('\n') {
        let mut line = String::new();
        for word in para.split(' ') {
            if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            if word.chars().count() > width {
                // A pasted URL or a very long token: split it rather than lose it.
                for ch in word.chars() {
                    if line.chars().count() >= width {
                        out.push(std::mem::take(&mut line));
                    }
                    line.push(ch);
                }
            } else {
                line.push_str(word);
            }
        }
        out.push(line);
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typing_and_deleting_polish() {
        let mut t = TextBox::default();
        for s in ["ż", "ó", "ł", "w", "\n"] {
            t.insert(s);
        }
        assert_eq!((t.text.as_str(), t.caret), ("żółw", 4));
        t.delete(Move::Left);
        t.go(Move::Start, false);
        t.delete(Move::Right);
        assert_eq!((t.text.as_str(), t.caret), ("ół", 0));
    }
    #[test]
    fn selections() {
        let mut t = TextBox::new("one two three");
        t.go(Move::WordLeft, true);
        assert_eq!(t.selected(), "three");
        t.insert("3");
        assert_eq!(t.text, "one two 3");
        t.select_all();
        t.go(Move::Left, false);
        assert_eq!((t.caret, t.selected().as_str()), (0, ""));
        t.go(Move::WordRight, false);
        assert_eq!(t.caret, 4);
        t.delete(Move::WordRight);
        assert_eq!(t.text, "one 3");
        t.insert("a\r\nb");
        assert_eq!(t.text, "one a b3");
    }
    #[test]
    fn ime_composition_and_commit() {
        let mut t = TextBox::new("明天看牙");
        t.place(2, false);
        t.set_preedit("xia'wu", 6);
        assert!(t.composing());
        assert_eq!(t.text, "明天看牙");
        assert_eq!(t.display_text(), "明天xia'wu看牙");
        assert_eq!(t.display_caret(), 8);
        assert_eq!(t.preedit_range(), Some((2, 8)));

        t.commit_preedit("下午");
        assert!(!t.composing());
        assert_eq!(t.text, "明天下午看牙");
        assert_eq!(t.display_text(), "明天下午看牙");
        assert_eq!(t.caret, 4);
        assert_eq!(t.preedit_range(), None);
    }
    #[test]
    fn ime_replaces_selection_and_clears_on_cancel() {
        let mut t = TextBox::new("hello world");
        t.go(Move::WordLeft, true);
        t.set_preedit("shi'jie", 3);
        assert_eq!(t.text, "hello ");
        assert_eq!(t.display_text(), "hello shi'jie");
        assert_eq!(t.display_caret(), 9);
        t.end_preedit();
        assert!(!t.composing());
        assert_eq!(t.display_text(), "hello ");
        t.set_preedit("", 0);
        assert!(!t.composing());
    }
}
