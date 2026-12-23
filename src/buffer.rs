use crate::cell::{Cell, Rgba};

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CellBuffer {
    w: i32,
    h: i32,
    cells: Vec<Cell>,
    /// Cell indices of wide-char SPACER columns (the second column of a wide
    /// char, which the app never wrote and the emulator fills). Apphost proto
    /// v10 (tsk-cwqmjh item 2): the app server marks them so a reader can skip
    /// them instead of reading them as spaces (a CJK prompt's words then match
    /// as one row). Sparse and sorted (review 13185): a dense Vec<bool> of
    /// w*h added ~6 bytes per cell to EVERY frame; this is `#[serde(default,
    /// skip_serializing_if = "Vec::is_empty")]`, so a frame with no wide char
    /// carries no key at all and an older apphost omitting it reads as "no
    /// spacers" (every column is text), the old behaviour. Indices stay sorted
    /// so `is_spacer` is a binary search; `mark_spacer` keeps the order and
    /// drops duplicates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    spacers: Vec<u32>,
}

impl CellBuffer {
    pub fn new(w: i32, h: i32) -> Self {
        let (w, h) = (w.max(0), h.max(0));
        let n = (w * h) as usize;
        Self { w, h, cells: vec![Cell::default(); n], spacers: Vec::new() }
    }
    pub fn width(&self) -> i32 { self.w }
    pub fn height(&self) -> i32 { self.h }
    fn idx(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || y < 0 || x >= self.w || y >= self.h { None }
        else { Some((y * self.w + x) as usize) }
    }
    pub fn get(&self, x: i32, y: i32) -> Option<&Cell> { self.idx(x, y).map(|i| &self.cells[i]) }
    pub fn set(&mut self, x: i32, y: i32, c: Cell) { if let Some(i) = self.idx(x, y) { self.cells[i] = c; } }
    /// The cells of row `y`, which must be inside.
    pub fn row(&self, y: i32) -> &[Cell] {
        let from = (y * self.w) as usize;
        &self.cells[from..from + self.w as usize]
    }
    /// Replace row `y`, which must be inside, and its wide-char spacer columns.
    pub fn set_row(&mut self, y: i32, cells: impl Iterator<Item = Cell>, spacers: &[u32]) {
        let from = (y * self.w) as usize;
        for (old, new) in self.cells[from..from + self.w as usize].iter_mut().zip(cells) {
            *old = new;
        }
        self.spacers.retain(|i| *i as usize / self.w.max(1) as usize != y as usize);
        for x in spacers {
            self.mark_spacer(*x as i32, y);
        }
    }
    /// The wide-char spacer columns of row `y`.
    pub fn spacers_in(&self, y: i32) -> impl Iterator<Item = u32> + '_ {
        let (from, to) = ((y * self.w) as u32, ((y + 1) * self.w) as u32);
        let first = self.spacers.partition_point(|i| *i < from);
        self.spacers[first..].iter().take_while(move |i| **i < to).map(move |i| i - from)
    }
    pub fn fill(&mut self, c: Cell) { self.cells.fill(c); }
    pub fn write_str(&mut self, x: i32, y: i32, s: &str, fg: Rgba, bg: Rgba) {
        for (i, ch) in s.chars().enumerate() {
            self.set(x + i as i32, y, Cell { ch, fg, bg, attrs: Default::default() });
        }
    }
    /// Mark column `x` of row `y` a wide-char spacer (the app never wrote it).
    /// Out-of-range marks are ignored. Keeps `spacers` sorted and duplicate-free
    /// so `is_spacer` can binary-search.
    pub fn mark_spacer(&mut self, x: i32, y: i32) {
        if let Some(i) = self.idx(x, y) {
            let i = i as u32;
            match self.spacers.binary_search(&i) {
                Ok(_) => {}
                Err(pos) => self.spacers.insert(pos, i),
            }
        }
    }
    /// Whether column `x` of row `y` is a wide-char spacer (out of range: no).
    /// Binary search over the sorted sparse marks.
    pub fn is_spacer(&self, x: i32, y: i32) -> bool {
        self.idx(x, y)
            .is_some_and(|i| self.spacers.binary_search(&(i as u32)).is_ok())
    }
}
