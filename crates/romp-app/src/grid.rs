use crate::covers::Room;
use std::collections::VecDeque;
use std::ops::Range;

pub const RECENT_ROWS: usize = 16;

pub fn row_count(items: usize, columns: usize) -> usize {
    items.div_ceil(columns.max(1))
}

pub fn row_range(row: usize, items: usize, columns: usize) -> Range<usize> {
    let columns = columns.max(1);
    let start = (row * columns).min(items);
    start..(start + columns).min(items)
}

/// Where a card sits in its row on screen: rows run right to left when the layout is mirrored.
pub fn shown_column(column: usize, row_len: usize, rtl: bool) -> usize {
    if rtl {
        row_len.saturating_sub(1 + column)
    } else {
        column
    }
}

pub const ROW_CHROME: f32 = 76.0;

pub fn row_span(shelves: &[f32], row: usize) -> Option<(f32, f32)> {
    let height = shelves.get(row)? + ROW_CHROME;
    let top: f32 = shelves[..row].iter().map(|s| s + ROW_CHROME).sum();
    Some((top, top + height))
}

pub fn row_at(shelves: &[f32], offset: f32) -> Option<usize> {
    let mut bottom = 0.0;
    for (row, shelf) in shelves.iter().enumerate() {
        bottom += shelf + ROW_CHROME;
        if offset < bottom {
            return Some(row);
        }
    }
    shelves.len().checked_sub(1)
}

/// The covers in memory, the longest unseen first. They may take twice the pixels the window has:
/// enough for the ones on screen and in the rows beside them, however large the screen is.
#[derive(Default)]
pub struct CoverSlots {
    capacity: usize,
    used: usize,
    order: VecDeque<Slot>,
}

struct Slot {
    game_id: i64,
    bytes: usize,
    /// The room the cover was sized for.
    room: Room,
}

impl CoverSlots {
    pub fn fit_window(&mut self, width: u32, height: u32) {
        self.capacity = 2 * 4 * width as usize * height as usize;
    }

    pub fn put(&mut self, game_id: i64, bytes: usize, room: Room) -> Vec<i64> {
        if let Some(pos) = self.order.iter().position(|s| s.game_id == game_id) {
            self.used -= self.order.remove(pos).map_or(0, |s| s.bytes);
        }
        self.order.push_back(Slot {
            game_id,
            bytes,
            room,
        });
        self.used += bytes;
        let mut evicted = Vec::new();
        while self.used > self.capacity && self.order.len() > 1 {
            if let Some(slot) = self.order.pop_front() {
                self.used -= slot.bytes;
                evicted.push(slot.game_id);
            }
        }
        evicted
    }

    /// Marks a cover as just seen; `false` when it isn't loaded, or was for another room.
    pub fn touch(&mut self, game_id: i64, room: Room) -> bool {
        let Some(pos) = self.order.iter().position(|s| s.game_id == game_id) else {
            return false;
        };
        let fits = self.order[pos].room == room;
        let slot = self.order.remove(pos);
        self.order.extend(slot);
        fits
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.used = 0;
    }
}

pub struct RecentRows {
    capacity: usize,
    rows: VecDeque<usize>,
}

impl RecentRows {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            rows: VecDeque::new(),
        }
    }

    pub fn push(&mut self, row: usize) {
        if let Some(pos) = self.rows.iter().position(|&r| r == row) {
            self.rows.remove(pos);
        }
        self.rows.push_back(row);
        while self.rows.len() > self.capacity {
            self.rows.pop_front();
        }
    }

    #[cfg(test)]
    pub fn contains(&self, row: usize) -> bool {
        self.rows.contains(&row)
    }

    pub fn rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.rows.iter().copied()
    }

    pub fn clear(&mut self) {
        self.rows.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_row_at_the_top_of_the_view() {
        let shelves = [230.0, 172.0, 125.0];
        assert_eq!(row_at(&shelves, 0.0), Some(0));
        assert_eq!(row_at(&shelves, 305.0), Some(0));
        assert_eq!(row_at(&shelves, 306.0), Some(1));
        assert_eq!(row_at(&shelves, 600.0), Some(2));
        assert_eq!(row_at(&shelves, 5000.0), Some(2));
        assert_eq!(row_at(&shelves, -20.0), Some(0));
        assert_eq!(row_at(&[], 0.0), None);
    }

    #[test]
    fn rows_stack_by_their_own_heights() {
        let shelves = [230.0, 172.0, 125.0];
        assert_eq!(row_span(&shelves, 0), Some((0.0, 306.0)));
        assert_eq!(row_span(&shelves, 1), Some((306.0, 554.0)));
        assert_eq!(row_span(&shelves, 2), Some((554.0, 755.0)));
        assert_eq!(row_span(&shelves, 3), None);
    }

    #[test]
    fn rows_cover_all_items() {
        assert_eq!(row_count(0, 4), 0);
        assert_eq!(row_count(5, 2), 3);
        assert_eq!(row_count(4, 2), 2);
        assert_eq!(row_range(2, 5, 2), 4..5);
        assert_eq!(row_range(0, 5, 2), 0..2);
        assert_eq!(row_count(3, 0), 3);
    }

    #[test]
    fn cover_slots_let_go_of_the_longest_unseen() {
        let mut s = CoverSlots {
            capacity: 100,
            ..CoverSlots::default()
        };
        let room = Room::new((172.0, 230.0), 1.0);
        let wider = Room::new((190.0, 254.0), 1.0);
        assert!(s.put(1, 40, room).is_empty());
        assert!(s.put(2, 40, room).is_empty());
        assert!(s.touch(1, room));
        assert_eq!(s.put(3, 40, room), vec![2]);
        assert!(!s.touch(2, room));
        assert!(!s.touch(3, wider), "loaded, but for a narrower card");
        assert!(s.put(3, 20, wider).is_empty(), "takes the old one's place");
        assert!(s.touch(3, wider));
        assert!(s.put(4, 40, room).is_empty());
        let evicted = s.put(5, 500, room);
        assert_eq!(evicted, vec![1, 3, 4], "one that's too large still shows");
        assert!(s.touch(5, room));
    }

    #[test]
    fn covers_on_screen_and_beside_it_all_stay_loaded() {
        for (width, height, scale) in [
            (520, 400, 1.0),
            (1100, 700, 1.0),
            (1500, 1030, 1.0),
            (3440, 1440, 1.0),
            (3000, 2060, 2.0),
            (5120, 2880, 2.0),
        ] {
            let cover = Room::new((220.0, 294.2), scale);
            let bytes = (cover.width * cover.height * 4) as usize;
            // What the sidebar and the toolbar leave, with a row cut off at each end and one
            // more loaded past it.
            let columns = ((width as f32 / scale - 268.0) / 236.0) as usize;
            let rows = ((height as f32 / scale - 160.0) / 370.0).ceil() as usize + 3;
            let mut slots = CoverSlots::default();
            slots.fit_window(width, height);
            for id in 0..(columns * rows) as i64 {
                assert!(slots.put(id, bytes, cover).is_empty(), "{width}x{height}");
            }
        }
    }

    #[test]
    fn recent_rows_keep_the_latest_distinct_rows() {
        let mut r = RecentRows::new(3);
        for row in [1, 2, 3, 2, 4] {
            r.push(row);
        }
        assert!(!r.contains(1));
        assert!(r.contains(2) && r.contains(3) && r.contains(4));
        assert_eq!(r.rows().count(), 3);
    }

    #[test]
    fn rows_run_right_to_left_when_the_layout_is_mirrored() {
        assert_eq!(shown_column(0, 4, false), 0);
        assert_eq!(shown_column(0, 4, true), 3);
        assert_eq!(shown_column(3, 4, true), 0);
        assert_eq!(shown_column(1, 2, true), 0);
    }
}
