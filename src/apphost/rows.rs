//! An app's picture on its way from the app server to the desktop: only the rows
//! that differ from the last picture, each as runs of equally styled text. A cell
//! on its own takes about 150 bytes of JSON, a run little more than its text.

use crate::buffer::CellBuffer;
use crate::cell::{Cell, CellAttrs, Rgba};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Rows {
    pub w: i32,
    pub h: i32,
    /// Counts the pictures of one app on one connection, so that a lost one shows.
    pub seq: u64,
    /// Every row is here: it does not build on the last picture.
    pub full: bool,
    pub rows: Vec<Row>,
}

/// The row's number, its text, and the columns that are wide-char spacers.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Row(u32, Vec<Run>, Vec<u32>);

/// One char for each cell, then foreground, background and attributes.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Run(String, u32, u32, u8);

impl Rows {
    /// What turns `old` into `new`.
    pub fn between(old: Option<&CellBuffer>, new: &CellBuffer, seq: u64) -> Rows {
        let (w, h) = (new.width(), new.height());
        let old = old.filter(|o| (o.width(), o.height()) == (w, h));
        let same = |y: i32| old.is_some_and(|o| o.row(y) == new.row(y) && o.spacers_in(y).eq(new.spacers_in(y)));
        let rows = (0..h).filter(|y| !same(*y)).map(|y| Row::of(new, y)).collect();
        Rows { w, h, seq, full: old.is_none(), rows }
    }

    /// Bring `picture` up to date. False, and nothing is changed, when these rows
    /// do not fit it.
    pub fn apply(&self, picture: &mut Option<CellBuffer>) -> bool {
        let fits = |p: &CellBuffer| (p.width(), p.height()) == (self.w, self.h);
        let numbered = |(n, row): (usize, &Row)| !self.full || row.0 as usize == n;
        if self.rows.iter().any(|r| r.cells() != self.w as usize || r.0 as i64 >= self.h as i64)
            || !self.rows.iter().enumerate().all(numbered)
            || if self.full { self.rows.len() as i64 != self.h as i64 } else { !picture.as_ref().is_some_and(fits) }
        {
            return false;
        }
        if self.full {
            *picture = Some(CellBuffer::new(self.w, self.h));
        }
        let Some(picture) = picture else { return false };
        for row in &self.rows {
            row.write(picture);
        }
        true
    }
}

impl Row {
    fn of(picture: &CellBuffer, y: i32) -> Row {
        let mut runs: Vec<(Cell, String)> = Vec::new();
        for cell in picture.row(y) {
            match runs.last_mut() {
                Some((first, text)) if (first.fg, first.bg, first.attrs) == (cell.fg, cell.bg, cell.attrs) => text.push(cell.ch),
                _ => runs.push((*cell, cell.ch.into())),
            }
        }
        let runs = runs.into_iter().map(|(c, text)| Run(text, number(c.fg), number(c.bg), bits(c.attrs))).collect();
        Row(y as u32, runs, picture.spacers_in(y).collect())
    }

    fn cells(&self) -> usize {
        self.1.iter().map(|run| run.0.chars().count()).sum()
    }

    fn write(&self, picture: &mut CellBuffer) {
        let cells = self.1.iter().flat_map(|Run(text, fg, bg, attrs)| {
            text.chars().map(|ch| Cell { ch, fg: color(*fg), bg: color(*bg), attrs: from_bits(*attrs) })
        });
        picture.set_row(self.0 as i32, cells, &self.2);
    }
}

fn number(c: Rgba) -> u32 {
    u32::from_be_bytes([c.r, c.g, c.b, c.a])
}

fn color(n: u32) -> Rgba {
    let [r, g, b, a] = n.to_be_bytes();
    Rgba { r, g, b, a }
}

fn bits(a: CellAttrs) -> u8 {
    a.bold as u8
        | (a.dim as u8) << 1
        | (a.italic as u8) << 2
        | (a.underline as u8) << 3
        | (a.blink as u8) << 4
        | (a.reverse as u8) << 5
        | (a.hidden as u8) << 6
        | (a.strike as u8) << 7
}

fn from_bits(n: u8) -> CellAttrs {
    CellAttrs {
        bold: n & 1 != 0,
        dim: n & 2 != 0,
        italic: n & 4 != 0,
        underline: n & 8 != 0,
        blink: n & 16 != 0,
        reverse: n & 32 != 0,
        hidden: n & 64 != 0,
        strike: n & 128 != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Always the same numbers, so that a failure comes back.
    struct Dice(u64);

    impl Dice {
        fn up_to(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn cell(&mut self) -> Cell {
            let ch = ['a', ' ', '"', '\\', '\u{1}', '界', '\u{301}', '🙂'][self.up_to(8) as usize];
            Cell { ch, fg: color(self.up_to(3) as u32 * 0x01ff_80ff), bg: color(self.up_to(2) as u32 * 0xffff_ffff), attrs: from_bits(self.up_to(16) as u8) }
        }
    }

    fn over_the_socket(rows: &Rows) -> Rows {
        serde_json::from_slice(&serde_json::to_vec(rows).unwrap()).unwrap()
    }

    #[test]
    fn every_picture_arrives_as_it_was() {
        let mut dice = Dice(20261223);
        let (mut sent, mut shown): (Option<CellBuffer>, _) = (None, None);
        for seq in 0..400 {
            let mut new = match &sent {
                Some(p) if dice.up_to(10) > 0 => p.clone(),
                _ => CellBuffer::new(dice.up_to(12) as i32, dice.up_to(6) as i32),
            };
            for _ in 0..dice.up_to(6) {
                let (x, y) = (dice.up_to(12) as i32, dice.up_to(6) as i32);
                new.set(x, y, dice.cell());
                if dice.up_to(3) == 0 {
                    new.mark_spacer(x, y);
                }
            }
            if dice.up_to(4) == 0 && new.height() > 0 {
                let y = dice.up_to(new.height() as u64) as i32;
                let cells: Vec<Cell> = new.row(y).to_vec();
                new.set_row(y, cells.into_iter(), &[]);
            }
            let rows = over_the_socket(&Rows::between(sent.as_ref(), &new, seq));
            assert!(rows.apply(&mut shown), "{rows:?}");
            assert_eq!(shown.as_ref(), Some(&new), "picture {seq}");
            sent = Some(new);
        }
    }

    #[test]
    fn only_the_changed_row_is_sent() {
        let old = CellBuffer::new(200, 50);
        let mut new = old.clone();
        new.set(7, 3, Cell { ch: 'x', ..Default::default() });
        let rows = Rows::between(Some(&old), &new, 1);
        assert_eq!((rows.full, rows.rows.iter().map(|r| r.0).collect::<Vec<_>>()), (false, vec![3]));
        assert_eq!(Rows::between(Some(&new), &new, 2).rows, []);
        let other_size = Rows::between(Some(&old), &CellBuffer::new(200, 49), 1);
        assert_eq!((other_size.full, other_size.rows.len()), (true, 49));
    }

    /// Another style in each cell is the worst that can come.
    #[test]
    fn the_worst_picture_is_still_smaller_than_the_old_form() {
        let mut p = CellBuffer::new(200, 50);
        for i in 0..200 * 50 {
            let shade = 0xff00_00ff + ((i as u32 % 200) << 8);
            p.set(i % 200, i / 200, Cell { ch: 'x', fg: color(shade), bg: color(shade), attrs: Default::default() });
        }
        let (rows, old) = (serde_json::to_vec(&Rows::between(None, &p, 0)).unwrap().len(), serde_json::to_vec(&p).unwrap().len());
        println!("another colour in every cell: {rows} bytes, as single cells {old}");
        assert!(rows * 3 < old, "{rows} of {old}");
    }

    #[test]
    fn rows_that_do_not_fit_change_nothing() {
        let picture = CellBuffer::new(3, 2);
        let mut other = CellBuffer::new(3, 2);
        other.set(0, 1, Cell { ch: 'x', ..Default::default() });
        let good = Rows::between(Some(&picture), &other, 1);
        let full = Rows::between(None, &other, 1);
        // Right in themselves, but for a picture of another size.
        let of_size = |w, h| {
            let old = CellBuffer::new(w, h);
            let mut new = old.clone();
            new.set(0, 0, Cell { ch: 'x', ..Default::default() });
            Rows::between(Some(&old), &new, 1)
        };
        let bad = [
            of_size(2, 2),
            of_size(3, 1),
            Rows { w: 4, ..good.clone() },
            Rows { h: 1, ..good.clone() },
            Rows { w: -1, h: -1, ..full.clone() },
            Rows { h: i32::MAX, ..full.clone() },
            Rows { rows: vec![full.rows[1].clone(), full.rows[1].clone()], ..full.clone() },
        ];
        for rows in bad {
            let mut shown = Some(picture.clone());
            assert!(!rows.apply(&mut shown), "{rows:?}");
            assert_eq!(shown.as_ref(), Some(&picture));
        }
        assert!(!good.apply(&mut None), "nothing to build on");
    }
}
