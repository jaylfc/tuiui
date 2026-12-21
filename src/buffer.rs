use crate::cell::{Cell, Rgba};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CellBuffer {
    w: i32,
    h: i32,
    cells: Vec<Cell>,
    /// Per-cell marks for wide-char SPACER columns (the second column of a wide
    /// char, which the app never wrote and the emulator fills). Apphost proto
    /// v10 (tsk-cwqmjh item 2): the app server marks them so a reader can skip
    /// them instead of reading them as spaces (a CJK prompt's words then match
    /// as one row). `#[serde(default)]`: an older apphost omits it and a newer
    /// reader reads it as "no spacers" (every column is text), which is the old
    /// behaviour. Parallel to `cells`; empty = nothing marked.
    #[serde(default)]
    spacers: Vec<bool>,
}

impl CellBuffer {
    pub fn new(w: i32, h: i32) -> Self {
        let (w, h) = (w.max(0), h.max(0));
        let n = (w * h) as usize;
        Self { w, h, cells: vec![Cell::default(); n], spacers: vec![false; n] }
    }
    pub fn width(&self) -> i32 { self.w }
    pub fn height(&self) -> i32 { self.h }
    fn idx(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || y < 0 || x >= self.w || y >= self.h { None }
        else { Some((y * self.w + x) as usize) }
    }
    pub fn get(&self, x: i32, y: i32) -> Option<&Cell> { self.idx(x, y).map(|i| &self.cells[i]) }
    pub fn set(&mut self, x: i32, y: i32, c: Cell) { if let Some(i) = self.idx(x, y) { self.cells[i] = c; } }
    pub fn fill(&mut self, c: Cell) { self.cells.fill(c); }
    pub fn write_str(&mut self, x: i32, y: i32, s: &str, fg: Rgba, bg: Rgba) {
        for (i, ch) in s.chars().enumerate() {
            self.set(x + i as i32, y, Cell { ch, fg, bg, attrs: Default::default() });
        }
    }
    /// Mark column `x` of row `y` a wide-char spacer (the app never wrote it).
    /// Out-of-range marks are ignored.
    pub fn mark_spacer(&mut self, x: i32, y: i32) {
        if let Some(i) = self.idx(x, y) {
            if i < self.spacers.len() {
                self.spacers[i] = true;
            }
        }
    }
    /// Whether column `x` of row `y` is a wide-char spacer (out of range: no).
    pub fn is_spacer(&self, x: i32, y: i32) -> bool {
        self.idx(x, y).is_some_and(|i| self.spacers.get(i).copied().unwrap_or(false))
    }
}
