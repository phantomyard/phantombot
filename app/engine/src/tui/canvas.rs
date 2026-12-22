//! A plain text grid the screens draw into: `cols` columns by `rows` rows.
//!
//! Everything the TUI composes is clipped into cells; the frame goldens are
//! this grid rendered with trailing spaces trimmed (`screen_of`).

#[derive(Debug, Clone)]
pub struct Canvas {
    cols: usize,
    rows: Vec<Vec<char>>,
}

impl Canvas {
    pub fn new(cols: usize, rows: usize) -> Self {
        Canvas {
            cols,
            rows: vec![vec![' '; cols]; rows],
        }
    }

    pub fn cols(&self) -> usize {
        self.cols
    }

    pub fn height(&self) -> usize {
        self.rows.len()
    }

    /// Write `text` at `(x, y)`, clipped at the right edge and the canvas.
    pub fn put(&mut self, x: usize, y: usize, text: &str) {
        let Some(row) = self.rows.get_mut(y) else {
            return;
        };
        for (i, c) in text.chars().enumerate() {
            let col = x + i;
            if col >= self.cols {
                break;
            }
            row[col] = c;
        }
    }

    /// One rendered row, trailing spaces trimmed, as the frame goldens are.
    pub fn line(&self, y: usize) -> String {
        let raw: String = self
            .rows
            .get(y)
            .map(|r| r.iter().collect())
            .unwrap_or_default();
        raw.trim_end().to_string()
    }

    /// Every row rendered the way the goldens store them.
    pub fn screen(&self) -> String {
        let mut out = String::new();
        for y in 0..self.rows.len() {
            out.push_str(&self.line(y));
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_clips_at_the_right_edge() {
        let mut c = Canvas::new(5, 2);
        c.put(3, 0, "abcdef");
        assert_eq!(c.line(0), "   ab");
        c.put(10, 0, "x");
        assert_eq!(c.line(0), "   ab");
        c.put(0, 5, "off");
        assert_eq!(c.height(), 2);
    }
}
