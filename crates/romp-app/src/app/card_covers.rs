use super::{on_ui, with_controller, Controller};
use crate::covers::{self, Art, Room, Source};
use crate::details::{shelf_height, CARD_COVER, PAGE_COVER, WIDEST_CARD_COVER};
use crate::grid::row_range;
use crate::store::{GameDetail, GameItem};
use crate::GameCard;
use slint::{Color, ComponentHandle, Image, Model, TimerMode};
use std::collections::HashSet;
use std::sync::Arc;

/// What stands in for a cover: the console's icon, and the colour the icon has most of.
#[derive(Clone, Default)]
pub(super) struct Badge {
    pub icon: Option<Image>,
    pub tint: Color,
}

impl Badge {
    /// Shows a card's title on its console's colour, for a game with no cover to show.
    pub fn stand_in(self, card: &mut GameCard) {
        card.has_cover = false;
        card.no_cover = true;
        card.has_icon = self.icon.is_some();
        card.icon = self.icon.unwrap_or_default();
        card.tint = self.tint;
    }
}

pub(super) fn item_source(game: &GameItem) -> Option<Source> {
    let (small, large) = (game.cover_small.as_deref(), game.cover_large.as_deref());
    Source::new(game.id, small, large)
}

pub(super) fn detail_source(game: &GameDetail) -> Option<Source> {
    let (small, large) = (game.cover_small.as_deref(), game.cover_large.as_deref());
    Source::new(game.id, small, large)
}

impl Controller {
    fn room(&self, room: (f32, f32)) -> Option<Room> {
        Some(Room::new(room, self.ui()?.window().scale_factor()))
    }

    /// The room in the library's cards, which grow with the window.
    fn grid_room(&self) -> Option<Room> {
        let (width, height) = CARD_COVER;
        let grown = self.library.borrow().card_width / width;
        self.room((width * grown, height * grown))
    }

    /// The room in the cards of a game's page.
    pub(super) fn card_room(&self) -> Option<Room> {
        self.room(CARD_COVER)
    }

    /// The room thumbnails are kept for, so no width of the window needs another one.
    pub(super) fn kept_room(&self) -> Option<Room> {
        self.room(WIDEST_CARD_COVER)
    }

    /// Loads the covers on screen for the size the cards have now, once they stop changing.
    pub(super) fn sharpen_soon(&self) {
        let sharpen = || {
            with_controller(|c| {
                let rows: Vec<usize> = c.library.borrow().recent.rows().collect();
                for row in rows {
                    c.row_shown(row);
                }
            });
        };
        let wait = std::time::Duration::from_millis(150);
        self.sharpen_timer
            .start(TimerMode::SingleShot, wait, sharpen);
    }

    pub(super) fn page_room(&self) -> Option<Room> {
        self.room(PAGE_COVER)
    }

    pub(super) fn badge(&self, slug: &str) -> Badge {
        if let Some(badge) = self.badges.borrow().get(slug) {
            return badge.clone();
        }
        let icon = self.shared.covers.cached_icon(&self.server(), slug);
        let Some(icon) = icon.and_then(|path| Image::load_from_path(&path).ok()) else {
            if self.icon_requests.borrow_mut().insert(slug.to_string()) {
                self.fetch_icons(vec![slug.to_string()]);
            }
            return Badge::default();
        };
        let tint = icon.to_rgba8().and_then(|pixels| covers::tint(&pixels));
        let badge = Badge {
            icon: Some(icon),
            tint: tint.unwrap_or_default(),
        };
        self.badges
            .borrow_mut()
            .insert(slug.to_string(), badge.clone());
        badge
    }

    /// Gives the cards without a cover their consoles' icons, once those have come.
    pub(super) fn refresh_badges(&self) {
        let games: Vec<(usize, usize, String)> = {
            let lib = self.library.borrow();
            let shown = |(at, game): (usize, &GameItem)| {
                let (row, column) = lib.place(at);
                let card = lib.rows.row_data(row)?.cards.row_data(column)?;
                (card.no_cover && !card.has_icon).then(|| (row, column, game.platform_slug.clone()))
            };
            lib.games.iter().enumerate().filter_map(shown).collect()
        };
        for (row, column, slug) in games {
            let badge = self.badge(&slug);
            if badge.icon.is_some() {
                self.change_card(row, column, |card| badge.stand_in(card));
            }
        }
        if let Some(game) = self.current_game() {
            self.set_page_badge(&game);
        }
    }

    pub(super) fn set_page_badge(&self, game: &GameDetail) {
        let Some(ui) = self.ui() else { return };
        let badge = self.badge(&game.platform_slug);
        ui.set_game_has_icon(badge.icon.is_some());
        ui.set_game_icon(badge.icon.unwrap_or_default());
        ui.set_game_tint(badge.tint);
    }

    fn change_card(&self, row: usize, column: usize, change: impl FnOnce(&mut GameCard)) {
        let rows = self.library.borrow().rows.clone();
        let Some(shown) = rows.row_data(row) else {
            return;
        };
        if let Some(mut card) = shown.cards.row_data(column) {
            change(&mut card);
            shown.cards.set_row_data(column, card);
        }
    }

    pub(super) fn change_game_card(&self, id: i64, change: impl FnOnce(&mut GameCard)) {
        if let Some((row, column)) = self.position_of(id) {
            self.change_card(row, column, change);
        }
    }

    pub(super) fn row_shown(&self, row: usize) {
        let sources: Vec<Source> = {
            let mut lib = self.library.borrow_mut();
            let (total, columns) = (lib.games.len(), lib.columns);
            lib.recent.push(row);
            // The rows beside this one are next to be scrolled to.
            let near = |row: usize| [row, row + 1, row.saturating_sub(1)];
            let visible: HashSet<i64> = lib
                .recent
                .rows()
                .flat_map(near)
                .flat_map(|r| lib.games[row_range(r, total, columns)].iter())
                .map(|g| g.id)
                .collect();
            self.shared.covers.grid(&self.server(), visible);
            near(row)
                .into_iter()
                .flat_map(|r| lib.games[row_range(r, total, columns)].iter())
                .filter_map(item_source)
                .collect()
        };
        let client = self.client.borrow().clone();
        let rooms = (self.grid_room(), self.kept_room());
        let (Some(client), (Some(room), Some(kept))) = (client, rooms) else {
            return;
        };
        for source in sources {
            let id = source.id();
            {
                let mut lib = self.library.borrow_mut();
                if lib.covers.touch(id, room) || !lib.loading.insert(id) {
                    continue;
                }
            }
            let covers = self.shared.covers.clone();
            let client = client.clone();
            self.shared.rt.spawn(async move {
                let still = || covers.wanted(client.base().as_str(), id);
                let result = covers.card(&client, &source, room, kept, still).await;
                on_ui(move |c| {
                    if c.server() != client.base().as_str() {
                        return;
                    }
                    c.library.borrow_mut().loading.remove(&id);
                    match result {
                        Ok(Some(art)) => c.show_cover(id, room, &art),
                        Ok(None) => c.ask_again(id),
                        Err(e) => {
                            tracing::debug!("cover {id}: {e}");
                            c.show_no_cover(id);
                        }
                    }
                });
            });
        }
    }

    fn is_wanted(&self, id: i64) -> bool {
        self.shared.covers.wanted(&self.server(), id)
    }

    /// Loads a cover whose turn came while the rows were being laid out anew, and so was skipped.
    fn ask_again(&self, id: i64) {
        if let Some((row, _)) = self.position_of(id).filter(|_| self.is_wanted(id)) {
            self.row_shown(row);
        }
    }

    fn show_no_cover(&self, id: i64) {
        let slug = {
            let lib = self.library.borrow();
            let game = lib.games.iter().find(|g| g.id == id);
            game.map(|g| g.platform_slug.clone())
        };
        if let Some(slug) = slug {
            let badge = self.badge(&slug);
            self.change_game_card(id, |card| badge.stand_in(card));
        }
    }

    fn show_cover(&self, id: i64, room: Room, art: &Art) {
        if !self.is_wanted(id) {
            return;
        }
        // Loaded for a screen or a width the window has left since.
        if self.grid_room() != Some(room) {
            return self.ask_again(id);
        }
        let Some(window) = self.ui().map(|ui| ui.window().size()) else {
            return;
        };
        let shapes = self.prefs.get().cover_shapes();
        self.change_game_card(id, |card| {
            show_art(card, art);
            card.aspect = shapes.aspect(Some(art.aspect()));
        });
        self.fit_shelf(id);
        let evicted = {
            let mut lib = self.library.borrow_mut();
            lib.covers.fit_window(window.width, window.height);
            lib.covers.put(id, art.bytes(), room)
        };
        for old in evicted {
            self.change_game_card(old, |card| {
                card.has_cover = false;
                card.cover = Image::default();
                card.backdrop = Image::default();
            });
        }
    }

    /// Makes a row as tall as its tallest cover, now that one more of them is known.
    fn fit_shelf(&self, id: i64) {
        let Some((row, _)) = self.position_of(id) else {
            return;
        };
        let rows = self.library.borrow().rows.clone();
        let Some(mut shown) = rows.row_data(row) else {
            return;
        };
        let shelf = shelf_height(shown.cards.iter().map(|c| c.aspect));
        if (shelf - shown.shelf).abs() < f32::EPSILON {
            return;
        }
        shown.shelf = shelf;
        self.library.borrow_mut().shelves[row] = shelf;
        rows.set_row_data(row, shown);
    }

    /// The window moved to a screen with other pixels, or its interface changed size.
    pub(super) fn scale_changed(&self) {
        self.rebuild_rows();
        if let Some(game) = self.current_game() {
            self.load_game_cover(&game);
            self.load_similar_covers(game.id);
        }
    }

    pub(super) fn prune_covers(&self) {
        let server = self.server();
        let covers: Arc<_> = self.shared.covers.clone();
        let store = self.shared.store.clone();
        self.shared.rt.spawn_blocking(move || {
            let games = store.lock().unwrap().game_ids();
            covers.prune(&server, &games);
        });
    }
}

pub(super) fn show_art(card: &mut GameCard, art: &Art) {
    card.cover = Image::from_rgba8(art.cover.clone());
    card.backdrop = Image::from_rgba8(art.backdrop.clone());
    card.has_cover = true;
    card.no_cover = false;
}
