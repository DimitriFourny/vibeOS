//! A directory listing: its entries (as loaded), the visible rows (sorted, filtered) and the
//! list model the file view shows. Row texts other than the name are formatted the first
//! time a row is painted and cached in the entry, so a 10 000-entry folder costs only what
//! is on screen.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::OnceCell;
use core::cmp::Ordering;

use vibe_ui::{Column, ListModel, Row, Tone};

use crate::fmt::{self, Clock};
use crate::kinds::{self, FOLDER, OTHER};
use crate::names::{contains_ci, natural_cmp, starts_with_ci};

/// One directory entry.
pub struct Entry {
    pub name: Box<str>,
    /// Bytes for a file; number of entries for a folder.
    pub size: u64,
    /// ns since the Unix epoch (0 = unknown).
    pub mtime: u64,
    /// Index into [`kinds::TYPES`].
    pub ty: u8,
    /// Size and date texts, made on first paint.
    cells: OnceCell<(Box<str>, Box<str>)>,
}

impl Entry {
    pub fn new(name: &str, size: u64, mtime: u64, ty: u8) -> Entry {
        Entry {
            name: Box::from(name),
            size,
            mtime,
            ty,
            cells: OnceCell::new(),
        }
    }

    pub fn is_dir(&self) -> bool {
        self.ty == FOLDER
    }

    pub fn hidden(&self) -> bool {
        self.name.starts_with('.')
    }

    /// Whether the lazily formatted texts exist yet (tests).
    pub fn formatted(&self) -> bool {
        self.cells.get().is_some()
    }

    fn cells(&self, clock: &Clock) -> &(Box<str>, Box<str>) {
        self.cells.get_or_init(|| {
            let size = match self.ty {
                FOLDER => fmt::items(self.size),
                OTHER => String::new(),
                _ => fmt::size(self.size),
            };
            (
                size.into_boxed_str(),
                clock.short(self.mtime).into_boxed_str(),
            )
        })
    }
}

/// A column of the file view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Col {
    Name,
    Size,
    Kind,
    Modified,
}

impl Col {
    fn column(self) -> Column {
        match self {
            Col::Name => Column::flex("Name", 1),
            Col::Size => Column::fixed("Size", 104).right(),
            Col::Kind => Column::fixed("Kind", 156),
            Col::Modified => Column::fixed("Modified", 140),
        }
    }

    /// Which columns fit a list `width` pixels wide (the name keeps at least ~200 px).
    pub fn for_width(width: i32) -> Vec<Col> {
        if width >= 640 {
            vec![Col::Name, Col::Size, Col::Kind, Col::Modified]
        } else if width >= 480 {
            vec![Col::Name, Col::Size, Col::Modified]
        } else if width >= 320 {
            vec![Col::Name, Col::Size]
        } else {
            vec![Col::Name]
        }
    }
}

/// Sort order: folders always come first, then by `col` (`asc` or not), then by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub col: Col,
    pub asc: bool,
}

impl Default for Sort {
    fn default() -> Sort {
        Sort {
            col: Col::Name,
            asc: true,
        }
    }
}

/// Compares two entries in `sort` order.
pub fn compare(a: &Entry, b: &Entry, sort: Sort) -> Ordering {
    let folders = b.is_dir().cmp(&a.is_dir());
    if folders != Ordering::Equal {
        return folders;
    }
    let by = match sort.col {
        Col::Name => Ordering::Equal,
        Col::Size => a.size.cmp(&b.size),
        Col::Kind => kinds::get(a.ty).kind.cmp(kinds::get(b.ty).kind),
        Col::Modified => a.mtime.cmp(&b.mtime),
    };
    let o = by.then_with(|| natural_cmp(&a.name, &b.name));
    if sort.asc { o } else { o.reverse() }
}

/// The model of the file view.
pub struct Listing {
    /// Every entry of the folder, in sort order.
    pub all: Vec<Entry>,
    /// Indices into `all` of the visible rows.
    view: Vec<u32>,
    pub cols: Vec<Col>,
    pub clock: Clock,
    pub sort: Sort,
    /// Lower-case filter text ("" = no filter).
    filter: String,
    pub show_hidden: bool,
}

impl Listing {
    pub fn new(clock: Clock) -> Listing {
        Listing {
            all: Vec::new(),
            view: Vec::new(),
            cols: vec![Col::Name, Col::Size, Col::Kind, Col::Modified],
            clock,
            sort: Sort::default(),
            filter: String::new(),
            show_hidden: false,
        }
    }

    /// Replaces the entries (sorted and filtered here).
    pub fn set_entries(&mut self, entries: Vec<Entry>) {
        self.all = entries;
        self.resort();
    }

    /// Adds entries (a folder still loading).
    pub fn append(&mut self, entries: Vec<Entry>) {
        self.all.extend(entries);
        self.resort();
    }

    pub fn set_sort(&mut self, sort: Sort) {
        if sort != self.sort {
            self.sort = sort;
            self.resort();
        }
    }

    fn resort(&mut self) {
        let s = self.sort;
        // Stable merge sort: cheap on the already-sorted prefix when appending.
        self.all.sort_by(|a, b| compare(a, b, s));
        self.refilter();
    }

    /// Shows only names containing `text` (case-insensitive).
    pub fn set_filter(&mut self, text: &str) {
        let f: String = text.trim().chars().flat_map(char::to_lowercase).collect();
        if f != self.filter {
            self.filter = f;
            self.refilter();
        }
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn set_show_hidden(&mut self, on: bool) {
        if on != self.show_hidden {
            self.show_hidden = on;
            self.refilter();
        }
    }

    fn refilter(&mut self) {
        self.view.clear();
        let (f, hidden) = (self.filter.as_str(), self.show_hidden);
        for (k, e) in self.all.iter().enumerate() {
            if (hidden || !e.hidden()) && contains_ci(&e.name, f) {
                self.view.push(k as u32);
            }
        }
    }

    /// Visible rows.
    pub fn rows(&self) -> usize {
        self.view.len()
    }

    /// Entries in the folder, hidden ones included.
    pub fn total(&self) -> usize {
        self.all.len()
    }

    /// Entries not shown because they are hidden (dot-files) and hidden files are off.
    pub fn hidden_count(&self) -> usize {
        if self.show_hidden {
            0
        } else {
            self.all.iter().filter(|e| e.hidden()).count()
        }
    }

    /// The entry shown at `row`.
    pub fn get(&self, row: usize) -> Option<&Entry> {
        self.view.get(row).map(|&k| &self.all[k as usize])
    }

    /// The row showing `name`.
    pub fn row_of(&self, name: &str) -> Option<usize> {
        self.view
            .iter()
            .position(|&k| &*self.all[k as usize].name == name)
    }

    /// Type-ahead: the first row at or after `from` (wrapping) whose name starts with
    /// `prefix` (lower-case).
    pub fn find_prefix(&self, prefix: &str, from: usize) -> Option<usize> {
        let n = self.view.len();
        (0..n)
            .map(|k| (from + k) % n)
            .find(|&r| starts_with_ci(&self.all[self.view[r] as usize].name, prefix))
    }

    /// The list columns.
    pub fn columns(&self) -> Vec<Column> {
        self.cols.iter().map(|&c| c.column()).collect()
    }

    /// The header's sort arrow (`Ui::set_list_sort`): (column index, descending), or `None`
    /// when the sort column is hidden.
    pub fn sort_arrow(&self) -> Option<(usize, bool)> {
        let k = self.cols.iter().position(|&c| c == self.sort.col)?;
        Some((k, !self.sort.asc))
    }
}

impl ListModel for Listing {
    fn len(&self) -> usize {
        self.view.len()
    }

    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        let Some(e) = self.get(index) else { return };
        let t = kinds::get(e.ty);
        row.icon(t.icon, kinds::tone(e.ty));
        for c in &self.cols {
            match c {
                Col::Name => {
                    row.cell_tone(&e.name, if e.hidden() { Tone::Dim } else { Tone::Normal })
                }
                Col::Size => row.cell(&e.cells(&self.clock).0),
                Col::Kind => row.cell(t.kind),
                Col::Modified => row.cell(&e.cells(&self.clock).1),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{FILE, PROGRAM};
    use std::format;

    fn names(l: &Listing) -> Vec<&str> {
        (0..l.rows()).map(|r| &*l.get(r).unwrap().name).collect()
    }

    fn sample() -> Listing {
        let mut l = Listing::new(Clock::new(0, 0));
        l.set_entries(vec![
            Entry::new("b.txt", 10, 300, kinds::of_file("b.txt", false)),
            Entry::new("Zeta", 2, 100, FOLDER),
            Entry::new("a10.txt", 5, 200, kinds::of_file("a10.txt", false)),
            Entry::new(".hidden", 1, 400, FILE),
            Entry::new("a9.txt", 50, 100, kinds::of_file("a9.txt", false)),
            Entry::new("alpha", 0, 500, FOLDER),
            Entry::new("tool", 9, 0, PROGRAM),
        ]);
        l
    }

    #[test]
    fn sorting_keeps_folders_first() {
        let mut l = sample();
        assert_eq!(
            names(&l),
            ["alpha", "Zeta", "a9.txt", "a10.txt", "b.txt", "tool"]
        );
        l.set_sort(Sort {
            col: Col::Name,
            asc: false,
        });
        assert_eq!(
            names(&l),
            ["Zeta", "alpha", "tool", "b.txt", "a10.txt", "a9.txt"]
        );
        l.set_sort(Sort {
            col: Col::Size,
            asc: true,
        });
        assert_eq!(
            names(&l),
            ["alpha", "Zeta", "a10.txt", "tool", "b.txt", "a9.txt"]
        );
        l.set_sort(Sort {
            col: Col::Modified,
            asc: false,
        });
        assert_eq!(
            names(&l),
            ["alpha", "Zeta", "b.txt", "a10.txt", "a9.txt", "tool"]
        );
        l.set_sort(Sort {
            col: Col::Kind,
            asc: true,
        });
        assert_eq!(
            names(&l),
            ["alpha", "Zeta", "tool", "a9.txt", "a10.txt", "b.txt"]
        );
        assert_eq!(l.columns().len(), 4);
        assert_eq!(l.sort_arrow(), Some((2, false)));
        l.cols = Col::for_width(300);
        assert_eq!(l.sort_arrow(), None);
        l.set_sort(Sort {
            col: Col::Name,
            asc: false,
        });
        assert_eq!(l.sort_arrow(), Some((0, true)));
    }

    #[test]
    fn filtering_hidden_and_type_ahead() {
        let mut l = sample();
        assert_eq!(l.total(), 7);
        assert_eq!(l.hidden_count(), 1);
        l.set_show_hidden(true);
        assert_eq!(l.rows(), 7);
        l.set_show_hidden(false);
        l.set_filter("  A1 ");
        assert_eq!(names(&l), ["a10.txt"]);
        l.set_filter("");
        assert_eq!(l.rows(), 6);
        assert_eq!(l.row_of("b.txt"), Some(4));
        assert_eq!(l.find_prefix("a", 0), Some(0));
        assert_eq!(l.find_prefix("a", 1), Some(2));
        assert_eq!(l.find_prefix("ze", 3), Some(1));
        assert_eq!(l.find_prefix("q", 0), None);
        // Appending keeps the order.
        l.append(vec![Entry::new("a1.txt", 1, 1, FILE)]);
        assert_eq!(l.row_of("a1.txt"), Some(2));
    }

    #[test]
    fn rows_are_formatted_lazily() {
        let mut l = Listing::new(Clock::new(0, 0));
        l.set_entries(
            (0..10_000)
                .map(|i| Entry::new(&format!("f{i}"), i, 0, FILE))
                .collect(),
        );
        assert!(l.all.iter().all(|e| !e.formatted()));
        let mut row = Row::default();
        l.row(9_000, &mut row);
        assert_eq!(l.all.iter().filter(|e| e.formatted()).count(), 1);
        assert!(l.get(9_000).unwrap().formatted());
        assert_eq!(&*l.get(0).unwrap().cells(&l.clock).0, "0 bytes");
        let d = Entry::new("d", 3, 0, FOLDER);
        assert_eq!(&*d.cells(&l.clock).0, "3 items");
        assert_eq!(&*d.cells(&l.clock).1, "\u{2014}");
        assert_eq!(Col::for_width(900).len(), 4);
        assert_eq!(Col::for_width(200), [Col::Name]);
    }
}
