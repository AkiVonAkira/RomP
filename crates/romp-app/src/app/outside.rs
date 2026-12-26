//! Games that start as programs of their own: Lichii's, a runner's from `runners.toml`, or a
//! native port's from its `romp-port.toml`, with their saves synced around each play.
use super::game::{downloaded_path, fetching_status};
use super::save_sync::{outside_saves_for, sync_before_play, Launch, Start};
use super::{with_controller, Controller};
use crate::bios;
use crate::external::{Ended, Spawn};
use crate::lichii;
use crate::paths;
use crate::play;
use crate::romm::client::Client;
use crate::runners;
use crate::saves::GameSaves;
use crate::store::GameDetail;
use crate::title_saves::Folder;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use tr::tr;

pub(super) enum Outside {
    Lichii,
    Runner(Box<runners::Choice>),
}

/// The player's runner for the platform wins, then a port's own manifest, then Lichii.
pub(super) fn outside_for(detail: &GameDetail, rom: Option<&Path>) -> Option<Outside> {
    let config = runners::Config::load(&paths::data_dir());
    if let Some(choice) = runners::choose(&config, &detail.platform_slug, rom) {
        return Some(Outside::Runner(Box::new(choice)));
    }
    lichii::plays(&detail.platform_slug).then_some(Outside::Lichii)
}

pub(super) struct OutsideStart {
    pub name: String,
    pub spawn: Spawn,
    pub saves: Option<GameSaves>,
}

impl Controller {
    pub(super) fn lichii_home(&self) -> Option<lichii::Home> {
        let who = self.account()?;
        let first = self
            .shared
            .store
            .lock()
            .unwrap()
            .get("lichii_server")
            .as_deref()
            == Some(&self.server());
        Some(lichii::Home(who.lichii(&paths::data_dir(), first)))
    }
}

fn save_folder(
    home: Option<lichii::Home>,
    outside: &Outside,
    rom: &Path,
    save_dir: &Path,
    rom_id: i64,
) -> Option<(String, Folder)> {
    match outside {
        Outside::Lichii => {
            let title = lichii::title_id(&rom.file_name()?.to_string_lossy())?;
            Some(("lichii".into(), home?.save_folder(&title)?))
        }
        Outside::Runner(choice) => {
            let vars = runners::Vars {
                rom,
                save_dir,
                rom_id,
            };
            let plan = runners::plan(choice, &vars).ok()?;
            Some((plan.emulator, plan.saves?))
        }
    }
}

async fn fetch_switch_system(client: &Client, detail: &GameDetail) {
    let system = paths::system_dir();
    if bios::missing(&detail.platform_slug, &system).is_empty() {
        return;
    }
    let (platform, slug) = (detail.platform_id, &detail.platform_slug);
    if let Err(e) = bios::ensure(client, platform, slug, &system, &AtomicBool::new(false)).await {
        tracing::warn!("fetching the Switch keys and firmware: {e}");
    }
}

async fn prepare_lichii(
    library_session: super::LibrarySession,
    home: Option<lichii::Home>,
    http: &reqwest::Client,
    offline: bool,
    detail: &GameDetail,
    rom: &Path,
    fullscreen: bool,
) -> Result<(Spawn, Option<Folder>), String> {
    let id = detail.id;
    let exe = lichii::emulator(paths::cores_dir().join("lichii"))
        .ensure(
            http,
            lichii::releases(),
            offline,
            std::time::SystemTime::now(),
            |f| fetching_status(library_session, id, lichii::NAME, f),
        )
        .await?;
    let system = paths::system_dir();
    let home = home.ok_or_else(super::save_sync::unknown_account_text)?;
    let rom = rom.to_path_buf();
    let name = lichii::NAME;
    tokio::task::spawn_blocking(move || {
        library_session.on_ui(move |c| c.game_status(id, tr!("Setting up {name}…", name)));
        home.install_bios(&system.join(lichii::BIOS_DIR))
            .map_err(|e| tr!("Could not set up {name}'s keys and firmware: {e}", name, e))?;
        let missing = home.missing();
        if !missing.is_empty() {
            return Err(tr!(
                "{name} needs files your server doesn't have: {}. Add them to the Switch platform's firmware in RomM.",
                missing.join("; "),
                name
            ));
        }
        let title = rom
            .file_name()
            .and_then(|n| lichii::title_id(&n.to_string_lossy()));
        let game = rom.parent().unwrap_or(&rom);
        home.configure(title.as_deref(), &lichii::content_dirs(game))
            .map_err(|e| tr!("Could not write {name}'s settings: {e}", name, e))?;
        let Some(title) = title else {
            tracing::warn!("{} has no title ID in its name, so its saves don't sync", rom.display());
            return Ok((home.spawn(&exe, &rom, fullscreen), None));
        };
        for mods in lichii::mod_dirs(game) {
            if let Err(e) = home.install_mods(&title, &mods) {
                tracing::warn!("unpacking the mods in {}: {e}", mods.display());
            }
        }
        home.ensure_profile(std::time::SystemTime::now())
            .map_err(|e| tr!("Could not set up {name}'s user: {e}", name, e))?;
        Ok((home.spawn(&exe, &rom, fullscreen), home.save_folder(&title)))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()))
}

impl Controller {
    pub(super) fn outside_saves(&self, detail: &GameDetail) -> Option<GameSaves> {
        let rom = downloaded_path(detail)?;
        let outside = outside_for(detail, Some(&rom))?;
        let save_dir = self.save_dir(detail.id);
        let (emulator, folder) =
            save_folder(self.lichii_home(), &outside, &rom, &save_dir, detail.id)?;
        let store = self.shared.store.lock().unwrap();
        Some(outside_saves_for(
            &store, detail, &emulator, folder, save_dir,
        ))
    }

    pub(super) fn play_outside(&self, detail: GameDetail, rom: PathBuf, outside: Outside) {
        self.preparing.set(true);
        self.show_update();
        self.game_status(detail.id, tr!("Getting ready…"));
        let http = self.shared.http.clone();
        let client = self.client.borrow().clone();
        let offline = self.offline.get();
        let fullscreen = self.prefs.get().fullscreen;
        let save_dir = self.save_dir(detail.id);
        let device = self.sync_device().filter(|_| !offline);
        let store = self.sync_store();
        let known = self.channels.get();
        let home = self.lichii_home();
        let library_session = self.library_session.get();
        self.shared.rt.spawn(async move {
            let id = detail.id;
            if let (Outside::Lichii, Some(client), false) = (&outside, &client, offline) {
                fetch_switch_system(client, &detail).await;
            }
            let ready = match &outside {
                Outside::Lichii => prepare_lichii(
                    library_session,
                    home,
                    &http,
                    offline,
                    &detail,
                    &rom,
                    fullscreen,
                )
                .await
                .map(|(spawn, folder)| {
                    (
                        lichii::NAME.to_string(),
                        "lichii".to_string(),
                        spawn,
                        folder,
                    )
                }),
                Outside::Runner(choice) => {
                    let vars = runners::Vars {
                        rom: &rom,
                        save_dir: &save_dir,
                        rom_id: id,
                    };
                    runners::plan(choice, &vars).map(|p| (p.name, p.emulator, p.spawn, p.saves))
                }
            };
            let (name, emulator, spawn, folder) = match ready {
                Ok(ready) => ready,
                Err(e) => {
                    library_session.on_ui(move |c| {
                        c.preparing.set(false);
                        c.show_update();
                        c.game_status(id, e);
                    });
                    return;
                }
            };
            let saves = folder
                .map(|folder| {
                    store.with(|store| {
                        outside_saves_for(store, &detail, &emulator, folder, save_dir)
                    })
                })
                .transpose();
            // Signed out meanwhile, so nothing starts.
            let Ok(saves) = saves else { return };
            let sram = match (&client, &device, &saves) {
                (Some(client), Some(device), Some(game)) => {
                    library_session.on_ui(move |c| c.game_status(id, tr!("Syncing your save…")));
                    let (channels, result) =
                        sync_before_play(client, &store, device, game, known, None).await;
                    let base = client.base().clone();
                    library_session.on_ui(move |c| {
                        c.heard_channels(&base, channels);
                    });
                    Some(result)
                }
                _ => None,
            };
            let start = Start::Outside(Box::new(OutsideStart { name, spawn, saves }));
            let note = store.told();
            library_session
                .on_ui(move |c| c.launch_synced(Launch { detail, rom, start }, sram, note));
        });
    }

    pub(super) fn start_outside(
        &self,
        detail: GameDetail,
        start: OutsideStart,
        note: Option<String>,
    ) {
        self.preparing.set(false);
        self.show_update();
        let id = detail.id;
        let mut port = None;
        if let Some(game) = &start.saves {
            let ready = {
                let mut store = self.shared.store.lock().unwrap();
                crate::saves::begin_play(&mut store, game)
            };
            port = match ready {
                Ok(lock) => lock,
                Err(e) => {
                    tracing::warn!("making {}'s save folder: {e}", detail.title);
                    let name = start.name;
                    return self.game_status(id, tr!("Could not start {name}: {e}", name, e));
                }
            };
        }
        let name = start.name.clone();
        let on_exit = move |ended: Ended, log: Vec<String>| {
            let port = match ended {
                Ended::Over(_) => {
                    drop(port);
                    None
                }
                Ended::Unknown => port,
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|c| match ended {
                    Ended::Over(code) => c.external_closed(&name, code, log),
                    Ended::Unknown => c.external_lost(&name, port),
                });
            });
        };
        let is_port = start
            .saves
            .as_ref()
            .and_then(|s| s.folder.as_ref())
            .is_some_and(|f| f.port.is_some());
        let launched = if is_port {
            crate::external::launch_tree(start.spawn.command(), &start.name, on_exit)
        } else {
            crate::external::launch(start.spawn.command(), &start.name, |code, log| {
                on_exit(Ended::Over(code), log);
            })
        };
        match launched {
            Ok(running) => {
                *self.running.borrow_mut() = Some(play::RunningGame::External(running));
                *self.outside_saves.borrow_mut() = start.saves;
                self.game_status(id, note.unwrap_or_default());
                self.record_play(id);
                *self.playing.borrow_mut() = Some(detail);
                self.show_update();
            }
            Err(e) => {
                if let Some(game) = &start.saves {
                    crate::saves::end_play(game);
                }
                let name = start.name;
                self.game_status(id, tr!("Could not start {name}: {e}", name, e));
            }
        }
    }
}
