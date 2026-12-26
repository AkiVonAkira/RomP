use super::{on_ui, Controller};
use crate::self_update;
use crate::updates::{self, Platform, Problem, Release, State, STATE_KEY};
use tr::tr;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Controller {
    fn update_state(&self) -> State {
        State::from_json(self.shared.store.lock().unwrap().get(STATE_KEY).as_deref())
    }

    fn save_update_state(&self, state: &State) {
        self.shared
            .store
            .lock()
            .unwrap()
            .set(STATE_KEY, &state.to_json());
    }

    /// Asks the release feed for a newer RomP, at most once a day, and tells about one. Nothing
    /// is said when that fails or there is none.
    pub(super) fn check_for_updates(&self) {
        self.show_update();
        if self.prefs.get().check_updates && self.update_state().due(now()) {
            self.ask_for_updates(false);
        }
    }

    /// Asks the release feed now, and always says what came of it.
    pub(super) fn check_updates_now(&self) {
        if self.update_working.get() || self.update_checking.replace(true) {
            return;
        }
        if let Some(ui) = self.ui() {
            ui.set_update_checking(true);
            ui.set_update_check_status(tr!("Checking…").into());
        }
        self.ask_for_updates(true);
    }

    fn ask_for_updates(&self, pressed: bool) {
        let feed = updates::feed();
        self.shared.rt.spawn(async move {
            let found = updates::latest(&feed, Platform::current()).await;
            on_ui(move |c| c.updates_answered(found, pressed));
        });
    }

    fn updates_answered(&self, found: Result<Option<Release>, Problem>, pressed: bool) {
        let said = match found {
            Ok(latest) => {
                let mut state = self.update_state();
                state.checked_at = now();
                state.latest = latest;
                if pressed {
                    state.skipped = None;
                    self.update_dismissed.set(false);
                    self.update_asked.set(true);
                }
                if !self.update_working.get() {
                    self.save_update_state(&state);
                }
                match (state.available(&updates::current_version()), &state.latest) {
                    (Some(newer), _) => tr!("RomP {0} is available.", newer.version),
                    (None, Some(_)) => tr!("You have the newest version."),
                    (None, None) => tr!("There's no release for this computer yet."),
                }
            }
            Err(Problem::Unreachable(e)) => {
                tracing::info!("checking for a newer RomP: {e}");
                tr!("Couldn't reach the update server. Try again later.")
            }
            Err(Problem::Unreadable(e)) => {
                tracing::warn!("checking for a newer RomP: {e}");
                tr!("The update server's answer made no sense. Try again later.")
            }
        };
        if pressed {
            self.update_checking.set(false);
            if let Some(ui) = self.ui() {
                ui.set_update_checking(false);
                ui.set_update_check_status(said.into());
            }
        }
        self.show_update();
    }

    pub(super) fn show_update(&self) {
        let Some(ui) = self.ui() else { return };
        let state = self.update_state();
        let current = updates::current_version();
        let on = self.prefs.get().check_updates || self.update_asked.get();
        let available = state.available(&current).filter(|_| on);
        ui.set_update_version(
            available
                .map(|r| r.version.clone())
                .unwrap_or_default()
                .into(),
        );
        ui.set_update_in_place(self.update_install.is_some() && available.is_some());
        ui.set_update_playing(self.playing.borrow().is_some() || self.preparing.get());
        ui.set_update_working(self.update_working.get());
        let failed = self.update_failed.borrow().clone();
        ui.set_update_failed(failed.is_some());
        ui.set_update_status(failed.unwrap_or_default().into());
        let offered = state.offer(&current).is_some() && on;
        let busy = self.update_working.get() || self.update_failed.borrow().is_some();
        ui.set_update_shown(busy || (offered && !self.update_dismissed.get()));
    }

    /// Downloads the newer RomP and restarts into it, after the person
    /// chose Update.
    pub(super) fn install_update(&self) {
        let (Some(install), Some(release)) = (
            self.update_install.clone(),
            self.update_state()
                .available(&updates::current_version())
                .cloned(),
        ) else {
            return;
        };
        if self.update_working.get() || self.playing.borrow().is_some() || self.preparing.get() {
            return;
        }
        self.update_working.set(true);
        self.update_failed.replace(None);
        if let Some(ui) = self.ui() {
            ui.set_update_progress(0.0);
        }
        self.show_update();
        self.shared.rt.spawn(async move {
            let shown = std::sync::atomic::AtomicU32::new(0);
            let progress = move |done: f32| {
                let percent = (done * 100.0).floor() as u32;
                if shown.swap(percent, std::sync::atomic::Ordering::Relaxed) != percent {
                    on_ui(move |c| {
                        if let Some(ui) = c.ui() {
                            ui.set_update_progress(percent as f32 / 100.0);
                        }
                    });
                }
            };
            let result = async {
                let place = install.clone();
                let staging = tokio::task::spawn_blocking(move || self_update::staging(&place))
                    .await
                    .map_err(|e| e.to_string())??;
                let file = self_update::download(&release, &staging.dir, progress).await?;
                tokio::task::spawn_blocking(move || {
                    self_update::prepare(&install, &file, &release.version)
                        .map(|ready| ready.holding(staging))
                })
                .await
                .map_err(|e| e.to_string())?
            }
            .await;
            on_ui(move |c| c.update_ready(result));
        });
    }

    fn update_ready(&self, result: Result<self_update::Ready, String>) {
        match result {
            // No game starts from here on: `update_working` stays, as RomP is about to be replaced.
            Ok(update) => {
                tracing::info!("the update is ready; restarting into it");
                self.restart_into.replace(Some(update));
                if self.may_quit() {
                    let _ = slint::quit_event_loop();
                }
            }
            Err(e) => {
                tracing::warn!("updating RomP: {e}");
                self.update_working.set(false);
                self.update_failed
                    .replace(Some(tr::tr!("Couldn't update RomP: {e}", e)));
                self.show_update();
            }
        }
    }

    /// Undoes an update that was cut short, and says so, or that the update to `failed` was
    /// undone.
    pub(super) fn recover_update(&self, failed: Option<String>) {
        let undone = self.update_install.as_ref().and_then(self_update::recover);
        if let Some(version) = undone.or(failed) {
            self.update_failed.replace(Some(tr!(
                "The update to RomP {0} didn't work, so you're still on RomP {1}.",
                version,
                env!("CARGO_PKG_VERSION")
            )));
        }
    }

    /// Lets go of the version this RomP replaced, now that this one is open.
    pub(super) fn update_started(&self) {
        let Some(install) = self.update_install.as_ref() else {
            return;
        };
        self_update::started(install);
        if !self.update_working.get() {
            self_update::clean_up(install);
        }
    }

    pub(super) fn download_update(&self) {
        let state = self.update_state();
        let Some(offer) = state.available(&updates::current_version()) else {
            return;
        };
        if let Err(e) = open::that_detached(&offer.url) {
            tracing::warn!("opening {}: {e}", offer.url);
        }
    }

    pub(super) fn show_update_notes(&self) {
        let state = self.update_state();
        if let Some(offer) = state.available(&updates::current_version()) {
            self.show_notes(
                &offer.version,
                crate::whats_new::sections(offer.notes.lines()),
            );
        }
    }

    pub(super) fn skip_update(&self) {
        let mut state = self.update_state();
        state.skipped = state.latest.as_ref().map(|r| r.version.clone());
        self.save_update_state(&state);
        self.show_update();
    }

    pub(super) fn dismiss_update(&self) {
        self.update_dismissed.set(true);
        self.update_failed.replace(None);
        self.show_update();
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_ui::{controller, drive};
    use super::*;
    use slint::Model;
    use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

    const NEXT: &str = "99.0.0-kayzel.1";

    fn record(feed: &str, version: &str) -> ResponseTemplate {
        let platform = Platform::current();
        let (key, kind) = platform.feed_key();
        let file = platform.asset_name(version);
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "version": version, "date": "2026-12-26T20:25:22.795Z",
            "notes": "- Unsaved work comes back.\n\n### Fixed\n\n- A crash.\n",
            "artifacts": [{"platform": key, "kind": kind, "file": file, "size": 9,
                "sha256": "ab".repeat(32), "url": format!("{feed}/{version}/{file}")}],
        }))
    }

    fn feed(c: &Controller, answer: impl FnOnce(&str) -> ResponseTemplate) -> MockServer {
        let server = c.shared.rt.block_on(MockServer::start());
        updates::TEST_FEED.set(server.uri());
        let answer = answer(&server.uri());
        c.shared.rt.block_on(
            Mock::given(path("/stable/release.json"))
                .respond_with(answer)
                .mount(&server),
        );
        server
    }

    #[test]
    fn check_now_says_one_line_and_starting_says_nothing() {
        let (c, ui, _dir) = controller();
        let gone = "Couldn't reach the update server. Try again later.";
        let none = "There's no release for this computer yet.";
        let odd = "The update server's answer made no sense. Try again later.";
        let newest = "You have the newest version.";
        let status = |code| move |_: &str| ResponseTemplate::new(code);
        type Answer = Box<dyn FnOnce(&str) -> ResponseTemplate>;
        let answers: [(Answer, &str); 6] = [
            (Box::new(status(404)), none),
            (Box::new(status(204)), none),
            (Box::new(status(200)), none),
            (Box::new(status(500)), gone),
            (Box::new(|feed| record(feed, "99.0.0")), odd),
            (
                Box::new(|feed| record(feed, &updates::current_version())),
                newest,
            ),
        ];
        for (answer, line) in answers {
            c.save_update_state(&State::default());
            let server = feed(&c, answer);
            ui.set_update_check_status("".into());
            c.check_for_updates();
            let asked = || {
                let requests = c.shared.rt.block_on(server.received_requests());
                requests.unwrap().len()
            };
            drive(&c, |_| asked() == 1);
            let turns = std::cell::Cell::new(0);
            drive(&c, |_| turns.replace(turns.get() + 1) == 20);
            assert_eq!(ui.get_update_check_status(), "");
            assert!(!ui.get_update_shown());
            c.check_updates_now();
            c.check_updates_now();
            assert!(ui.get_update_checking());
            drive(&c, |c| !c.update_checking.get());
            assert_eq!(ui.get_update_check_status(), line);
            assert!(!ui.get_update_shown() && !ui.get_update_checking());
            assert_eq!(asked(), 2, "pressing twice asks once");
        }
        updates::TEST_FEED.set("http://localhost:9".into());
        c.check_updates_now();
        drive(&c, |c| !c.update_checking.get());
        assert_eq!(ui.get_update_check_status(), gone);
    }

    #[test]
    fn check_now_offers_a_release_with_its_notes() {
        let (c, ui, _dir) = controller();
        let mut prefs = c.prefs.get();
        prefs.check_updates = false;
        c.prefs.set(prefs);
        c.save_update_state(&State {
            skipped: Some(NEXT.into()),
            ..State::default()
        });
        let server = feed(&c, |feed| record(feed, NEXT));
        c.check_for_updates();
        assert!(c
            .shared
            .rt
            .block_on(server.received_requests())
            .unwrap()
            .is_empty());
        c.check_updates_now();
        drive(&c, |c| !c.update_checking.get());
        assert!(ui.get_update_shown());
        assert_eq!(ui.get_update_version(), NEXT);
        c.show_update_notes();
        assert!(ui.get_whats_new_open());
        assert_eq!(ui.get_whats_new_version(), NEXT);
        let notes = ui.get_whats_new_notes();
        assert_eq!(notes.row_count(), 2);
        assert_eq!(notes.row_data(0).unwrap().title, "");
        assert_eq!(notes.row_data(1).unwrap().title, "Fixed");
        c.show_changelog();
        assert!(ui.get_whats_new_notes().row_count() > 20);
    }

    #[test]
    fn a_newer_version_that_did_not_open_is_named() {
        let (c, ui, _dir) = controller();
        c.recover_update(Some(NEXT.into()));
        c.show_update();
        assert!(ui.get_update_shown() && ui.get_update_failed());
        assert!(ui.get_update_status().contains(NEXT));
    }
}
