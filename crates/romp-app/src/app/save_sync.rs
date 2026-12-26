use super::{on_ui, Controller};
use crate::channels::{self, ChannelConflict, Outcome, Session};
use crate::cores::{is_default_core, CoreInfo};
use crate::paths;
use crate::play::CoreIdentity;
use crate::romm::client::{Client, Error};
use crate::romm::types::RomDetail;
use crate::saves::{self, GameSaves, Keep, SramConflict, SramOutcome};
use crate::session::Ending;
use crate::store::{GameDetail, Store, SyncStore};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tr::tr;

/// A game ready to start, held while the player is asked something first.
pub(super) struct Launch {
    pub detail: GameDetail,
    pub rom: PathBuf,
    pub start: Start,
}

/// What a launch starts: one of RomP's cores, or a program of its own.
pub(super) enum Start {
    Core {
        core: &'static CoreInfo,
        core_path: PathBuf,
    },
    Outside(Box<super::outside::OutsideStart>),
}

/// Whether a failed sync before playing is worth asking about: offline play needs no answer, and
/// asking about a link would be the same question at every start.
pub(super) fn asks_before_playing(e: &Error) -> bool {
    !matches!(e, Error::Unreachable | Error::Linked(_))
}

pub(super) fn linked_text(link: &Path) -> String {
    tr!(
        "This game's saves aren't synced: {} is a link, and RomP doesn't follow links to saves. Put the folder itself there to sync them.",
        link.display()
    )
}

pub(super) struct PendingLaunch {
    pub launch: Launch,
    pub conflict: Conflict,
}

/// What the player is asked about before a game starts.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Conflict {
    /// From the sync servers before RomM 5.5 take, and from a 5.5 channel's first sync.
    Sram(SramConflict),
    Channel(ChannelConflict),
}

/// What a sync came to, whichever sync RomM takes.
#[derive(Debug, PartialEq)]
pub(super) enum Synced {
    Sram(SramOutcome),
    Channel(ChannelConflict),
}

impl Synced {
    pub(super) fn conflict(self) -> Option<Conflict> {
        match self {
            Synced::Sram(SramOutcome::Conflict(c)) => Some(Conflict::Sram(c)),
            Synced::Channel(c) => Some(Conflict::Channel(c)),
            _ => None,
        }
    }
}

pub(super) fn from_channel(outcome: Outcome) -> Result<Synced, Error> {
    Ok(match outcome {
        Outcome::InSync => Synced::Sram(SramOutcome::InSync),
        Outcome::Uploaded => Synced::Sram(SramOutcome::Uploaded),
        Outcome::Downloaded => Synced::Sram(SramOutcome::Downloaded { backup: None }),
        Outcome::OldConflict(c) => Synced::Sram(SramOutcome::Conflict(c)),
        Outcome::Conflict(c) => Synced::Channel(c),
        Outcome::Unreadable => Synced::Sram(SramOutcome::Unreadable),
        Outcome::UnknownFile => return Err(Error::Status(404)),
    })
}

pub(super) fn unknown_account_text() -> String {
    tr!("RomP could not open your save folder. Check that you can write to it and that the disk has space.")
}

pub(super) fn unreadable_text() -> String {
    tr!("This save can't be read by this emulator")
}

/// Whether a failed sync may work when tried again: RomM away, busy or briefly failing, or
/// this device not signed in yet.
pub(super) fn retry_later(e: &Error) -> bool {
    match e {
        Error::Unreachable | Error::Cancelled | Error::Unauthorized | Error::Refused(_) => true,
        Error::Status(status) => *status >= 500 || matches!(status, 408 | 429),
        Error::Decode(_) | Error::Conflict | Error::Linked(_) => false,
    }
}

/// Whether the queue goes on to the next game: not once RomM can't be reached, so quitting
/// doesn't wait for one timeout per game, nor once the player has signed out.
pub(super) fn keeps_retrying(result: &Result<Synced, Error>) -> bool {
    !matches!(result, Err(Error::Unreachable | Error::Cancelled))
}

/// Whether a game stays queued after a sync: a conflict is asked about at the next play.
pub(super) fn stays_queued(result: &Result<Synced, Error>) -> bool {
    result.as_ref().err().is_some_and(retry_later)
}

/// The saves being synced right now, by the title of the game they belong to.
#[derive(Default)]
pub(super) struct Syncs {
    next: u64,
    running: std::collections::BTreeMap<u64, (i64, String)>,
}

impl Syncs {
    pub(super) fn begin(&mut self, rom_id: i64, title: String) -> u64 {
        self.next += 1;
        self.running.insert(self.next, (rom_id, title));
        self.next
    }

    pub(super) fn syncing(&self, rom_id: i64) -> bool {
        self.running.values().any(|(id, _)| *id == rom_id)
    }

    pub(super) fn end(&mut self, token: u64) {
        self.running.remove(&token);
    }

    pub(super) fn titles(&self) -> Vec<String> {
        self.running
            .values()
            .map(|(_, title)| title.clone())
            .collect()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.running.is_empty()
    }
}

/// What the quit dialog says is syncing: the game, or how many.
pub(super) fn syncing_label(titles: &[String]) -> String {
    match titles {
        [one] => one.clone(),
        many => tr!("{} games", many.len()),
    }
}

fn when(t: &Option<String>) -> String {
    t.as_deref()
        .and_then(crate::sync::parse_iso)
        .map(|ms| {
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64);
            crate::sync::iso_utc(time)
                .replace('T', " ")
                .replace("+00:00", " UTC")
        })
        .unwrap_or_else(|| tr!("unknown"))
}

pub(super) fn conflict_text(conflict: &SramConflict) -> String {
    tr!(
        "This computer: {0}. Server: {1}. The one you don't choose is kept as a backup.",
        when(&conflict.local_updated_at),
        when(&conflict.server_updated_at)
    )
}

pub(super) fn channel_conflict_text(conflict: &ChannelConflict) -> String {
    let text = tr!(
        "This computer: {0}. Server: {1}. The one you don't choose stays in this game's history.",
        when(&conflict.local_at),
        when(&conflict.server_at)
    );
    if conflict.hardcore {
        tr!(
            "The save on the server was made in hardcore mode. {0}",
            text
        )
    } else {
        text
    }
}

fn prompt_text(conflict: &Conflict) -> String {
    match conflict {
        Conflict::Sram(c) => conflict_text(c),
        Conflict::Channel(c) => channel_conflict_text(c),
    }
}

fn conflict_notice() -> String {
    tr!("The save here and the one on RomM differ. You'll be asked which to keep next time you play.")
}

/// What a game's page says once the sync after playing it is done.
pub(super) fn after_play_status(id: i64, result: Result<Synced, Error>) -> String {
    match result {
        Ok(Synced::Sram(SramOutcome::Conflict(_)) | Synced::Channel(_)) => conflict_notice(),
        Ok(Synced::Sram(SramOutcome::Unreadable)) => unreadable_text(),
        Ok(Synced::Sram(_)) => tr!("In-game save and save states synced."),
        Err(e) if retry_later(&e) && !matches!(e, Error::Refused(_)) => {
            tracing::info!("syncing saves for {id} again later: {e}");
            tr!("Saves will sync when the server is reachable.")
        }
        Err(Error::Linked(link)) => linked_text(&link),
        Err(e) => {
            tracing::warn!("syncing saves for {id}: {e}");
            tr!("Couldn't sync saves: {e}.", e)
        }
    }
}

/// A status with what the sync also has to tell the player.
pub(super) fn with_note(status: String, note: Option<String>) -> String {
    match note {
        Some(note) if status.is_empty() => note,
        Some(note) => format!("{note} {status}"),
        None => status,
    }
}

/// Whether RomM syncs saves by channel, from its heartbeat; None when it can't be asked.
pub(super) async fn channels_on(client: &Client) -> Option<bool> {
    match client.heartbeat().await {
        Ok(heartbeat) => Some(heartbeat.save_sync.is_some()),
        Err(e) => {
            tracing::info!("asking RomM which save sync it takes: {e}");
            None
        }
    }
}

/// The file of a game RomM keys its channels to, as its detail last said.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct ChannelFile {
    pub id: i64,
    pub name: Option<String>,
}

fn channel_file_key(rom_id: i64) -> String {
    format!("channel_file:{rom_id}")
}

pub(super) fn channel_file(store: &Store, rom_id: i64) -> Option<ChannelFile> {
    serde_json::from_str(&store.get(&channel_file_key(rom_id))?).ok()
}

/// Written on each read of the game's detail: a page's achievements or first file list, a play
/// with achievements, a sync with no entry or whose file RomM no longer knows. Nothing else
/// RomM sends names the file.
pub(super) fn remember_channel_file(
    store: &SyncStore,
    rom: &RomDetail,
) -> Result<Option<ChannelFile>, Error> {
    let file = rom.channel_file_id.map(|id| ChannelFile {
        id,
        name: rom
            .files
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.file_name.clone()),
    });
    let key = channel_file_key(rom.id);
    store.with(|store| match &file {
        Some(file) => {
            let json = serde_json::to_string(file).expect("a channel file serializes");
            store.set(&key, &json);
        }
        None => store.remove(&key),
    })?;
    Ok(file)
}

/// `game` with its channel file, read from RomM when no page of the game was ever opened.
pub(super) async fn with_channel_file(
    client: &Client,
    store: &SyncStore,
    game: &GameSaves,
) -> Result<GameSaves, Error> {
    let mut game = game.clone();
    if game.channel_file_id.is_none() {
        if let Some(file) = remember_channel_file(store, &client.rom_detail(game.rom_id).await?)? {
            game.channel_file_id = Some(file.id);
            game.channel_file_name = file.name;
        }
    }
    Ok(game)
}

/// Runs `run` on `game` with its channel file, and once more if RomM knows no file by that id
/// but the game's detail now names another, as after RomM rescanned the game.
pub(super) async fn on_channel_file<E, F, Fut>(
    client: &Client,
    store: &SyncStore,
    game: &GameSaves,
    run: F,
) -> Result<Outcome, E>
where
    E: From<Error>,
    F: Fn(GameSaves) -> Fut,
    Fut: std::future::Future<Output = Result<Outcome, E>>,
{
    let mut game = with_channel_file(client, store, game).await?;
    let outcome = run(game.clone()).await?;
    if outcome != Outcome::UnknownFile {
        return Ok(outcome);
    }
    let file = remember_channel_file(store, &client.rom_detail(game.rom_id).await?)?;
    if file.as_ref().map(|f| f.id) == game.channel_file_id {
        return Ok(outcome);
    }
    game.channel_file_id = file.as_ref().map(|f| f.id);
    game.channel_file_name = file.and_then(|f| f.name);
    run(game).await
}

async fn channel_sync(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    session: Session<'_>,
) -> Result<Synced, Error> {
    let outcome = on_channel_file(client, store, game, |game| async move {
        channels::sync_channel(client, store, device_id, &game, session).await
    })
    .await?;
    from_channel(outcome)
}

/// The default emulator's key is the one RomP used before a platform had a second emulator.
pub(super) fn version_key(game: &GameSaves) -> String {
    match &game.states_core {
        Some(core) => format!("core_version:{}:{core}", game.rom_id),
        None => format!("core_version:{}", game.rom_id),
    }
}

/// `channels` is whether RomM takes channels, None until its heartbeat says.
pub(super) async fn sync_game(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    channels: Option<bool>,
    session: Session<'_>,
) -> Result<Synced, Error> {
    match channels {
        None => Err(Error::Unreachable),
        Some(true) => channel_sync(client, store, device_id, game, session).await,
        Some(false) => saves::sync_legacy(client, store, device_id, game, session.core_version)
            .await
            .map(Synced::Sram),
    }
}

/// One game of the queue: synced, and off the queue unless trying again may help. A queued
/// sync has no play session behind it.
pub(super) async fn sync_queued(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    channels: Option<bool>,
    core_version: Option<&str>,
) -> Result<Synced, Error> {
    let session = Session {
        hardcore: false,
        core_version,
    };
    let result = sync_game(client, store, device_id, game, channels, session).await;
    if !stays_queued(&result) {
        store.with(|store| store.remove_pending(game.rom_id))?;
    }
    result
}

/// Whether RomM takes channels: as already known, or asked now. None only when RomM could not
/// say, which the sync that needed it treats as RomM out of reach.
pub(super) async fn known_or_ask(client: &Client, known: Option<bool>) -> Option<bool> {
    match known {
        Some(known) => Some(known),
        None => channels_on(client).await,
    }
}

/// The sync before a game starts, with what RomM said of channels if it was asked. Before
/// RomM 5.5 it is the in-game save's alone.
pub(super) async fn sync_before_play(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    known: Option<bool>,
    core_version: Option<&str>,
) -> (Option<bool>, Result<Synced, Error>) {
    let channels = known_or_ask(client, known).await;
    let session = Session {
        hardcore: false,
        core_version,
    };
    (
        channels,
        sync_game(client, store, device_id, game, channels, session).await,
    )
}

/// The sync after a game closes. `version` is the one the emulator reported this session.
pub(super) async fn sync_after_play(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    known: Option<bool>,
    hardcore: bool,
    version: Option<String>,
) -> (Option<bool>, Result<Synced, Error>) {
    let channels = known_or_ask(client, known).await;
    let version = match (version, channels) {
        (Some(version), _) => Some(version),
        // A channel sync goes ahead with the version this emulator last reported.
        (None, Some(true)) => match store.with(|store| store.get(&version_key(game))) {
            Ok(version) => version,
            Err(e) => return (channels, Err(e)),
        },
        (None, _) => None,
    };
    let session = Session {
        hardcore,
        core_version: version.as_deref(),
    };
    let result = sync_game(client, store, device_id, game, channels, session).await;
    (channels, result)
}

/// How the sync after deleting a state runs beside the game's other syncs.
#[derive(Debug, PartialEq)]
pub(super) enum DeleteSync {
    /// The older server's, which sends only the deletion, or none at all without a device.
    Free,
    /// RomM 5.5's, a whole sync of the game, which launches, restores and quitting wait for.
    Guarded,
    /// Left to the queue, as the game is syncing already and two syncs of it must not overlap.
    Queued,
}

/// `known` is whether RomM takes channels; unknown counts as yes, as the sync may learn it.
pub(super) fn delete_sync(known: Option<bool>, has_device: bool, syncing: bool) -> DeleteSync {
    match (known, has_device) {
        (Some(false), _) | (_, false) => DeleteSync::Free,
        _ if syncing => DeleteSync::Queued,
        _ => DeleteSync::Guarded,
    }
}

/// Sends a state deleted here to RomM: on 5.5 as a snapshot whose bank lacks it, before that
/// as the states sync, which needs the emulator's version.
pub(super) async fn sync_after_delete(
    client: &Client,
    store: &SyncStore,
    device_id: Option<&str>,
    game: &GameSaves,
    known: Option<bool>,
    core_version: Option<&str>,
) -> (Option<bool>, Result<(), Error>) {
    if known.is_none() && device_id.is_none() && core_version.is_none() {
        // Neither sync could run, so RomM is not asked.
        return (None, Ok(()));
    }
    let channels = known_or_ask(client, known).await;
    let result = match (channels, device_id, core_version) {
        (None, _, _) => Err(Error::Unreachable),
        (Some(true), Some(device_id), _) => {
            let session = Session {
                hardcore: false,
                core_version,
            };
            channel_sync(client, store, device_id, game, session)
                .await
                .map(|_| ())
        }
        (Some(false), _, Some(_)) => saves::sync_states(client, store, game, device_id)
            .await
            .map(|_| ()),
        _ => Ok(()),
    };
    (channels, result)
}

fn selected_saves(
    store: &Store,
    detail: &GameDetail,
    core: &'static CoreInfo,
    base: PathBuf,
    allow_channels: bool,
) -> std::io::Result<GameSaves> {
    let mut variant = store
        .chosen_file(detail.id)
        .map(|file| saves::file_variant(&base, &file, &store.file_choices(detail.id)[1..]))
        .transpose()?;
    let mut base_dir = base;
    let mut playthrough = None;
    let mut patched = false;
    if variant.is_none() && allow_channels {
        if let Some(patch) = super::patches::selected(store, detail.id) {
            patched = true;
            base_dir = base_dir.join(saves::PATCHES);
            variant = Some(patch.save_label());
        } else if let Some(id) = store.get(&super::playthroughs::key(detail.id, core.id)) {
            base_dir = base_dir.join(saves::PLAYTHROUGHS);
            variant = Some(format!("channel-{:016x}", paths::fnv1a(id.as_bytes())));
            playthrough = Some(id);
        }
    }
    let mut game = saves_for(
        detail,
        core,
        base_dir,
        variant,
        channel_file(store, detail.id),
    );
    game.patched = patched;
    game.playthrough = playthrough;
    Ok(game)
}

/// The saves of a game a program outside RomP keeps, synced as one zip in RomP's save folder.
pub(super) fn outside_saves_for(
    store: &Store,
    detail: &GameDetail,
    emulator: &str,
    folder: crate::title_saves::Folder,
    dir: PathBuf,
) -> GameSaves {
    let channel_file = channel_file(store, detail.id);
    GameSaves {
        rom_id: detail.id,
        dir,
        title: detail.title.clone(),
        emulator: emulator.to_string(),
        save_file: format!("{emulator}{}", saves::OUTSIDE_SAVE),
        save_emulator: emulator.to_string(),
        variant: None,
        playthrough: None,
        patched: false,
        states_core: None,
        state_base: crate::saves::state_base(detail.local_path.as_deref(), &detail.title),
        channel_file_id: channel_file.as_ref().map(|f| f.id),
        channel_file_name: channel_file.and_then(|f| f.name),
        platform_slug: detail.platform_slug.clone(),
        folder: Some(folder),
    }
}

fn saves_for(
    detail: &GameDetail,
    core: &'static CoreInfo,
    base: PathBuf,
    variant: Option<String>,
    channel_file: Option<ChannelFile>,
) -> GameSaves {
    let dir = match &variant {
        Some(variant) => saves::variant_dir(&base, variant),
        None => base,
    };
    if core.id == "melondsds" {
        if let Err(e) = crate::saves::adopt_desmume_saves(&dir) {
            tracing::warn!("moving {}'s DeSmuME save to melonDS: {e}", detail.title);
        }
    }
    let rom = detail.local_path.as_deref().map(std::path::Path::new);
    let (save_file, save_emulator) = crate::saves::in_game_save(core.id, &dir, rom);
    GameSaves {
        rom_id: detail.id,
        dir,
        title: detail.title.clone(),
        emulator: core.id.to_string(),
        save_file,
        save_emulator,
        patched: false,
        playthrough: None,
        variant,
        states_core: (!is_default_core(&detail.platform_slug, core.id))
            .then(|| core.id.to_string()),
        state_base: crate::saves::state_base(detail.local_path.as_deref(), &detail.title),
        channel_file_id: channel_file.as_ref().map(|f| f.id),
        channel_file_name: channel_file.and_then(|f| f.name),
        platform_slug: detail.platform_slug.clone(),
        folder: None,
    }
}

impl Controller {
    pub(super) fn check_save_folder(&self, id: i64) -> bool {
        let path = self.save_dir(id);
        let checked = crate::azahar_saves::is_save_folder(&path).and_then(|exists| {
            if exists {
                crate::azahar_saves::files_in(&path, &mut Vec::new())?;
            }
            Ok(())
        });
        if let Err(e) = checked {
            self.game_status(id, tr!("Could not check the saves. {e}", e));
            return false;
        }
        true
    }

    /// The store for a sync begun now.
    pub(super) fn sync_store(&self) -> SyncStore {
        SyncStore::new(&self.shared.store, self.account())
    }

    pub(super) fn sync_device(&self) -> Option<String> {
        self.account()?.player?;
        let store = self.shared.store.lock().unwrap();
        let scopes = store.get("scopes")?;
        scopes
            .split(' ')
            .any(|s| s == "devices.write")
            .then(|| store.get("device_uuid"))
            .flatten()
    }

    pub(super) fn update_pairing_prompt(&self) {
        let signed_in = self.client.borrow().is_some();
        let prompt = if self.sync_device().is_none() {
            Some(tr!("Pair again to turn on save sync"))
        } else if !self.has_scope("collections.write") {
            Some(tr!("Pair again to use favorites and collections"))
        } else if !self.has_scope("roms.user.write") {
            Some(tr!("Pair again to share when you last played"))
        } else if !self.has_scope("roms.user.read") {
            Some(tr!("Pair again to see how long you've played"))
        } else if self.ra_account().is_some() && !self.has_scope("me.write") {
            Some(tr!(
                "Pair again to keep RetroAchievements progress current in RomM"
            ))
        } else {
            None
        };
        if let Some(ui) = self.ui() {
            ui.set_needs_pairing(signed_in && prompt.is_some());
            ui.set_pair_prompt(prompt.unwrap_or_default().into());
        }
    }

    pub(super) fn pair_again(&self) {
        let Some(server) = self.client.borrow().as_ref().map(|c| c.base().to_string()) else {
            return;
        };
        if let Some(ui) = self.ui() {
            ui.set_server_url(server.trim_end_matches('/').into());
        }
        self.connect();
    }

    pub(super) fn game_saves(&self, detail: &GameDetail) -> Option<GameSaves> {
        if let Some(game) = self.outside_saves(detail) {
            return Some(game);
        }
        let core =
            crate::console_settings::chosen_core(&self.console_choices(), &detail.platform_slug)?;
        self.game_saves_for(detail, core)
    }

    /// A game's saves as `core` keeps them, whichever emulator is chosen now.
    pub(super) fn game_saves_for(
        &self,
        detail: &GameDetail,
        core: &'static CoreInfo,
    ) -> Option<GameSaves> {
        let base = self.save_dir(detail.id);
        let result = selected_saves(
            &self.shared.store.lock().unwrap(),
            detail,
            core,
            base,
            self.channels.get() != Some(false),
        );
        result.inspect_err(|e| {
            let message=if e.kind()==std::io::ErrorKind::StorageFull {
                tr!("RomP couldn't separate these saves. Free up disk space and start the game again.")
            } else {
                tr!("RomP couldn't start the game because it couldn't separate its saves. {e}",e)
            };
            self.game_status(detail.id,message);
        }).ok()
    }

    /// Asks RomM which save sync it takes, once a session, then syncs what waits for that.
    pub(super) fn learn_channels(&self) {
        if self.channels.get().is_some() || self.asking_channels.replace(true) {
            return;
        }
        let client = self.client.borrow().clone();
        let Some(client) = client.filter(|_| !self.offline.get()) else {
            return self.asking_channels.set(false);
        };
        self.shared.rt.spawn(async move {
            let known = channels_on(&client).await;
            let base = client.base().clone();
            on_ui(move |c| {
                c.asking_channels.set(false);
                if !c.heard_channels(&base, known) {
                    return c.learn_channels();
                }
                if known.is_some() {
                    c.sync_pending();
                }
            });
        });
    }

    /// Keeps whether `base` takes channels, unless RomP moved to another server while it was
    /// asked, as the answer would be the old server's. Returns whether `base` is still current.
    pub(super) fn heard_channels(&self, base: &url::Url, known: Option<bool>) -> bool {
        let same = self
            .client
            .borrow()
            .as_ref()
            .is_some_and(|now| now.base() == base);
        if same && known.is_some() {
            self.channels.set(known);
        }
        same
    }

    fn needs_answer(&self, id: i64) -> bool {
        self.account()
            .is_some_and(crate::accounts::SignIn::unconfirmed)
            || saves::awaiting_answer(&self.save_dir(id))
    }

    pub(super) fn can_modify_saves(&self, id: i64) -> bool {
        if self.needs_answer(id) {
            self.game_status(
                id,
                tr!("Play this game and choose the save on this PC before changing it."),
            );
            return false;
        }
        self.can_change_game(id)
    }

    pub(super) fn can_change_game(&self, id: i64) -> bool {
        if self.pending_launch.borrow().is_some() {
            return false;
        }
        if self.running.borrow().is_some() || self.preparing.get() {
            self.game_status(id, tr!("Close the running game first."));
            return false;
        }
        true
    }

    /// Whether the save an emulator left may be synced. One that may be half written is marked
    /// as not synced instead, and the player told.
    pub(super) fn trusted(&self, game: &GameSaves, ending: Ending) -> bool {
        if ending.trusts(game) {
            saves::end_play(game);
            if let Err(e) = saves::prepare_port(
                &self.shared.store.lock().unwrap(),
                game,
                saves::PortAction::Pack,
            ) {
                self.game_status(
                    game.rom_id,
                    tr!(
                        "Could not pack the save. The files are still in the download. {e}",
                        e
                    ),
                );
                return false;
            }
            return true;
        }
        tracing::warn!(
            rom_id = game.rom_id,
            ?ending,
            "the save is not synced, as it may be cut short"
        );
        if ending == Ending::Unknown {
            // The next start settles it as a play that was cut short.
            return false;
        }
        {
            let mut store = self.shared.store.lock().unwrap();
            if let Err(e) = saves::keep_cut_short(&mut store, game) {
                tracing::warn!("keeping {}'s last whole save: {e}", game.title);
            }
            if ending == Ending::Hung && Ending::CutShort.trusts(game) {
                saves::end_play(game);
            }
            saves::forget_synced(&mut store, game);
            store.remove_pending(game.rom_id);
        }
        self.game_status(
            game.rom_id,
            tr!("The emulator stopped before it finished saving, so this save wasn't synced. If RomM's is different, you'll be asked which to keep next time you play."),
        );
        false
    }

    pub(super) fn clear_conflict(&self) {
        if matches!(
            *self.dialog.borrow(),
            Some(super::collections::DialogAction::PlayUnsynced(..))
        ) {
            self.close_dialog();
        }
        if self.pending_launch.borrow_mut().take().is_some() {
            self.preparing.set(false);
            self.show_update();
        }
        if let Some(ui) = self.ui() {
            ui.set_save_conflict(false);
        }
    }

    pub(super) fn on_game_page(&self, id: i64) -> bool {
        self.current_game_id() == Some(id)
            && self
                .ui()
                .is_some_and(|ui| ui.get_screen() == super::SCREEN_GAME)
    }

    pub(super) fn show_conflict(&self, pending: PendingLaunch) {
        let id = pending.launch.detail.id;
        if !self.on_game_page(id) {
            self.preparing.set(false);
            self.show_update();
            return self.game_status(id, conflict_notice());
        }
        self.game_status(id, String::new());
        if let Some(ui) = self.ui() {
            let unconfirmed = self.needs_answer(id);
            let local_only = unconfirmed
                && match &pending.conflict {
                    Conflict::Sram(q) => q.save_id.is_none(),
                    Conflict::Channel(q) => q.snapshot_id.is_none(),
                };
            ui.set_local_only(local_only);
            let text = if !unconfirmed {
                prompt_text(&pending.conflict)
            } else if !self.sync_store().unconfirmed() {
                if local_only {
                    tr!("This save was already on this PC. Choose it to sync this game to RomM.")
                } else {
                    prompt_text(&pending.conflict)
                }
            } else if local_only {
                tr!("This save was already on this PC. Choose it to make this folder yours and sync it to RomM.")
            } else {
                tr!(
                    "This save was already on this PC. Choose it to make this folder yours.\n{}",
                    prompt_text(&pending.conflict)
                )
            };
            ui.set_conflict_text(text.into());
            ui.set_save_conflict(true);
        }
        *self.pending_launch.borrow_mut() = Some(pending);
    }

    pub(super) fn keep_save(&self, keep: Keep) {
        let Some(pending) = self.pending_launch.borrow_mut().take() else {
            return;
        };
        let id = pending.launch.detail.id;
        if let Some(ui) = self.ui() {
            ui.set_save_conflict(false);
        }
        let game = match &pending.launch.start {
            Start::Core { core, .. } => self.game_saves_for(&pending.launch.detail, core),
            Start::Outside(start) => start.saves.clone(),
        };
        let (Some(game), Some(client), Some(device)) = (
            game.filter(|_| self.on_game_page(id)),
            self.client.borrow().clone(),
            self.sync_device(),
        ) else {
            self.preparing.set(false);
            self.show_update();
            return;
        };
        if self.syncs.borrow().syncing(id)
            || self.running.borrow().is_some()
            || self.update_working.get()
        {
            self.preparing.set(false);
            self.show_update();
            return self.game_status(id, conflict_notice());
        }
        self.preparing.set(true);
        self.show_update();
        self.game_status(id, tr!("Syncing your save…"));
        let store = self.sync_store();
        let version = self.shared.store.lock().unwrap().get(&version_key(&game));
        let library_session = self.library_session.get();
        let server = self.server();
        let data = paths::data_dir();
        let needs_claim = keep == Keep::Local && self.needs_answer(id);
        self.shared.rt.spawn(async move {
            let result = match &pending.conflict {
                Conflict::Sram(question) => {
                    saves::answer_save(&client, &store, &device, &game, question, keep)
                        .await
                        .map(Synced::Sram)
                }
                Conflict::Channel(conflict) => {
                    let session = Session {
                        hardcore: false,
                        core_version: version.as_deref(),
                    };
                    on_channel_file(&client, &store, &game, |game| {
                        let (client, store, device) = (&client, &store, &device);
                        async move {
                            channels::resolve_channel(
                                client, store, device, &game, session, conflict, keep,
                            )
                            .await
                        }
                    })
                    .await
                    .and_then(from_channel)
                }
            };
            let result = match result {
                Ok(outcome)
                    if needs_claim
                        && matches!(
                            outcome,
                            Synced::Sram(SramOutcome::Uploaded | SramOutcome::InSync)
                        ) =>
                {
                    let who = store.with(|s| s.account()).ok().flatten();
                    if let Some((who, player)) = who.and_then(|w| Some((w, w.player?))) {
                        let claim_store = store.clone();
                        let claimed = tokio::task::spawn_blocking(move || {
                            who.claim(&data, &server, player, Some(id), &claim_store)
                        })
                        .await
                        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
                        match claimed {
                            Ok(confirmed) => Ok((outcome, Some((who, confirmed)))),
                            Err(e) => Err(Error::Refused(e.to_string())),
                        }
                    } else {
                        Ok((outcome, None))
                    }
                }
                Ok(outcome) => Ok((outcome, None)),
                Err(e) => Err(e),
            };
            library_session.on_ui(move |c| {
                let result = result.map(|(outcome, claimed)| {
                    if let Some((before, confirmed)) =
                        claimed.filter(|(b, _)| c.account() == Some(*b))
                    {
                        if confirmed != before {
                            c.account.set(Some(confirmed));
                        }
                        c.sync_pending_except(Some(id));
                    }
                    outcome
                });
                c.answered(pending, result, store.told());
            });
        });
    }

    fn answered(
        &self,
        pending: PendingLaunch,
        result: Result<Synced, Error>,
        note: Option<String>,
    ) {
        let id = pending.launch.detail.id;
        let message = match result {
            // Neither save replaced the other and trying again would end the same, so the way on
            // is to play with the one here.
            Err(e @ (Error::Refused(_) | Error::Decode(_) | Error::Status(404)))
                if self.on_game_page(id) =>
            {
                return self.open_dialog(super::collections::DialogAction::PlayUnsynced(
                    Box::new(pending.launch),
                    e.to_string(),
                ));
            }
            Err(e) => tr!("Couldn't sync saves: {e}.", e),
            Ok(Synced::Sram(SramOutcome::Unreadable)) => unreadable_text(),
            Ok(synced) => {
                if let Some(conflict) = synced.conflict() {
                    return self.show_conflict(PendingLaunch {
                        launch: pending.launch,
                        conflict,
                    });
                }
                if self.on_game_page(id) {
                    return self.begin(pending.launch, note);
                }
                self.game_status(id, note.unwrap_or_default());
                self.preparing.set(false);
                return self.show_update();
            }
        };
        self.preparing.set(false);
        self.show_update();
        if self.on_game_page(id) {
            self.show_conflict(pending);
        }
        self.game_status(id, message);
    }

    pub(super) fn after_play(
        &self,
        detail: GameDetail,
        game: Option<GameSaves>,
        identity: Option<CoreIdentity>,
        hardcore: bool,
        launch_failed: bool,
    ) {
        let note = self.play_note.take();
        let Some(game) = game else {
            return;
        };
        if let Some((_, version)) = &identity {
            self.shared
                .store
                .lock()
                .unwrap()
                .set(&version_key(&game), version);
        }
        let not_now = |why: String, note| {
            self.shared.store.lock().unwrap().add_pending(detail.id);
            self.game_status(detail.id, with_note(why, note));
        };
        let Some(device) = self.sync_device() else {
            let why = tr!(
                "Save sync is off. Choose \"{}\" in the library.",
                tr!("Pair again to turn on save sync")
            );
            return not_now(why, note);
        };
        let client = self.client.borrow().clone();
        let Some(client) = client.filter(|_| !self.offline.get()) else {
            let why = tr!("Saves will sync when the server is reachable.");
            return not_now(why, note);
        };
        let store = self.sync_store();
        if let Some(note) = note {
            store.tell(note);
        }
        let known = self.channels.get();
        let version = identity.map(|(_, v)| v);
        let id = detail.id;
        self.shared.store.lock().unwrap().add_pending(id);
        let token = self.syncs.borrow_mut().begin(id, detail.title.clone());
        let library_session = self.library_session.get();
        self.shared.rt.spawn(async move {
            let (channels, result) =
                sync_after_play(&client, &store, &device, &game, known, hardcore, version).await;
            let base = client.base().clone();
            on_ui(move |c| {
                c.sync_ended(token);
                if c.library_session.get() == library_session && c.heard_channels(&base, channels) {
                    c.after_play_synced(id, result, store.told(), launch_failed);
                }
            });
        });
    }

    pub(super) fn sync_ended(&self, token: u64) {
        self.syncs.borrow_mut().end(token);
        if !self.quitting.get() {
            return;
        }
        if self.syncs.borrow().is_empty() {
            let _ = slint::quit_event_loop();
        } else if let Some(ui) = self.ui() {
            ui.set_quit_waiting_games(syncing_label(&self.syncs.borrow().titles()).into());
        }
    }

    /// Whether RomP may quit now; otherwise it waits for the saves syncing, saying so.
    pub(super) fn may_quit(&self) -> bool {
        let titles = self.syncs.borrow().titles();
        if titles.is_empty() {
            return true;
        }
        self.quitting.set(true);
        if let Some(ui) = self.ui() {
            ui.set_quit_waiting_games(syncing_label(&titles).into());
            ui.set_quit_waiting(true);
        }
        false
    }

    fn after_play_synced(
        &self,
        id: i64,
        result: Result<Synced, Error>,
        note: Option<String>,
        launch_failed: bool,
    ) {
        if !stays_queued(&result) {
            self.shared.store.lock().unwrap().remove_pending(id);
        }
        if !launch_failed {
            self.game_status(id, with_note(after_play_status(id, result), note));
        }
        if let Some(detail) = self.current_game().filter(|d| d.id == id) {
            self.show_save_slots(&detail);
        }
        self.retry_after_close();
    }

    fn queued_synced(&self, id: i64, result: Result<Synced, Error>, note: Option<String>) {
        self.game_status(id, with_note(after_play_status(id, result), note));
        if let Some(detail) = self.current_game().filter(|d| d.id == id) {
            self.show_history(&detail);
        }
    }

    pub(super) fn sync_pending(&self) {
        self.sync_pending_except(None);
    }

    fn sync_pending_except(&self, launching: Option<i64>) {
        let busy = self.running.borrow().is_some()
            || (self.preparing.get() && launching.is_none())
            || self.pending_launch.borrow().is_some()
            || !self.syncs.borrow().is_empty();
        let (Some(client), Some(device)) = (self.client.borrow().clone(), self.sync_device())
        else {
            return;
        };
        let Some(channels) = self.channels.get() else {
            return self.learn_channels();
        };
        if busy {
            return;
        }
        let details: Vec<GameDetail> = {
            let store = self.shared.store.lock().unwrap();
            store
                .pending()
                .into_iter()
                .filter(|id| Some(*id) != launching)
                .filter_map(|id| store.game(id))
                .collect()
        };
        let jobs: Vec<(GameSaves, Option<String>, u64)> = details
            .iter()
            .filter(|detail| self.check_save_folder(detail.id))
            .filter_map(|detail| self.game_saves(detail))
            .map(|game| {
                let version = self.shared.store.lock().unwrap().get(&version_key(&game));
                let token = self
                    .syncs
                    .borrow_mut()
                    .begin(game.rom_id, game.title.clone());
                (game, version, token)
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        let store = self.sync_store();
        let library_session = self.library_session.get();
        self.shared.rt.spawn(async move {
            let mut jobs = jobs.into_iter();
            for (game, version, token) in jobs.by_ref() {
                let result = sync_queued(
                    &client,
                    &store,
                    &device,
                    &game,
                    Some(channels),
                    version.as_deref(),
                )
                .await;
                let id = game.rom_id;
                if let Err(e) = &result {
                    tracing::warn!("pending save sync for {id}: {e}");
                }
                let go_on = keeps_retrying(&result);
                let note = store.told();
                on_ui(move |c| {
                    if c.library_session.get() == library_session {
                        c.queued_synced(id, result, note);
                    }
                    c.sync_ended(token);
                });
                if !go_on {
                    break;
                }
            }
            let left: Vec<u64> = jobs.map(|(_, _, token)| token).collect();
            on_ui(move |c| left.into_iter().for_each(|token| c.sync_ended(token)));
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_local_choice_confirms_the_folder() {
        use super::super::test_ui::{controller, drive, signed_in_as_ada};
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let (c, ui, _dir) = controller();
        let server = c.shared.rt.block_on(MockServer::start());
        let url = format!("{}/", server.uri());
        let dir = paths::server_saves_dir(&paths::data_dir(), &url).join("1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("game.srm"), b"mine").unwrap();
        signed_in_as_ada(&c, &url);
        {
            let store = c.shared.store.lock().unwrap();
            store.set("scopes", "devices.write");
            store.set("device_uuid", "dev");
        }
        c.channels.set(Some(false));
        for keep in [Keep::Server, Keep::Local] {
            if keep == Keep::Local {
                std::fs::write(dir.join("game.srm"), b"new progress").unwrap();
            }
            let remote = serde_json::json!({"id":4,"rom_id":1,"file_name":"First.srm","slot":"autosave",
                "updated_at":"2020-01-01T00:00:00Z","content_hash":saves::content_hash(b"theirs"),"emulator":"snes9x"});
            c.shared.rt.block_on(async {
                server.reset().await;
                let listed: Vec<_> = (keep == Keep::Server)
                    .then_some(remote.clone())
                    .into_iter()
                    .collect();
                Mock::given(method("GET"))
                    .and(path("/api/saves"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(listed))
                    .mount(&server)
                    .await;
                Mock::given(path("/api/saves/4/content"))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(b"theirs".to_vec()))
                    .mount(&server)
                    .await;
                Mock::given(method("POST"))
                    .and(path("/api/saves"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(remote))
                    .expect(2 * u64::from(keep == Keep::Local))
                    .mount(&server)
                    .await;
            });
            if keep == Keep::Local {
                let other = c.save_dir(2);
                let detail = c.shared.store.lock().unwrap().game(2).unwrap();
                let game = c
                    .game_saves_for(&detail, crate::cores::core_for_platform("snes").unwrap())
                    .unwrap();
                saves::begin_play(&mut c.shared.store.lock().unwrap(), &game).unwrap();
                std::fs::write(other.join("game.srm"), b"waiting").unwrap();
                saves::end_play(&game);
                c.shared.store.lock().unwrap().add_pending(2);
                c.sync_pending();
                drive(&c, |c| c.syncs.borrow().is_empty());
                assert!(c.shared.store.lock().unwrap().pending().is_empty());
            }
            c.open_game(1);
            let detail = c.current_game().unwrap();
            let game = c
                .game_saves_for(&detail, crate::cores::core_for_platform("snes").unwrap())
                .unwrap();
            let client = c.client.borrow().clone().unwrap();
            let outcome = c
                .shared
                .rt
                .block_on(saves::sync_sram(&client, &c.sync_store(), "dev", &game))
                .unwrap();
            let SramOutcome::Conflict(q) = outcome else {
                panic!("{outcome:?}")
            };
            let mut pending = pending_launch(&detail);
            pending.conflict = Conflict::Sram(q);
            c.show_conflict(pending);
            assert!(ui.get_conflict_text().contains("already on this PC"));
            assert_eq!(ui.get_local_only(), keep == Keep::Local);
            c.keep_save(keep);
            c.back_to_library();
            drive(&c, |c| !c.preparing.get() && c.syncs.borrow().is_empty());
            if keep == Keep::Local {
                let store = c.shared.store.lock().unwrap();
                assert_eq!(
                    store.in_game_save_record(2, "").unwrap().md5,
                    saves::content_hash(b"waiting")
                );
            }
            assert_eq!(c.sync_store().unconfirmed(), keep == Keep::Server);
            assert_eq!(
                std::fs::read(dir.join("backup/before-pairing/game.srm")).unwrap(),
                b"mine"
            );
            if keep == Keep::Server {
                assert_eq!(std::fs::read(dir.join("game.srm")).unwrap(), b"theirs");
            }
        }
        c.sign_out();
        let another = crate::accounts::Account {
            id: 2,
            created_us: 1,
        };
        assert!(
            crate::accounts::SignIn::pair(&paths::data_dir(), &url, another)
                .unwrap()
                .personal()
        );
    }

    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            saves::set_before_claim_hook(None);
        }
    }

    fn unconfirmed_local_conflict() -> (
        std::rc::Rc<Controller>,
        crate::AppWindow,
        tempfile::TempDir,
        wiremock::MockServer,
        String,
        PathBuf,
    ) {
        use super::super::test_ui::{controller, signed_in_as_ada};
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let (c, ui, dir_guard) = controller();
        let data = paths::data_dir();
        let server = c.shared.rt.block_on(MockServer::start());
        let url = format!("{}/", server.uri());
        let dir = paths::server_saves_dir(&data, &url).join("1");
        let numeric = data.join("saves/9");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&numeric).unwrap();
        std::fs::write(dir.join("game.srm"), b"mine").unwrap();
        std::fs::write(numeric.join("game.srm"), b"old numeric").unwrap();
        signed_in_as_ada(&c, &url);
        {
            let store = c.shared.store.lock().unwrap();
            store.set("scopes", "devices.write");
            store.set("device_uuid", "dev");
        }
        c.channels.set(Some(false));
        let remote = serde_json::json!({"id":4,"rom_id":1,"file_name":"First.srm","slot":"autosave",
            "updated_at":"2020-01-01T00:00:00Z","content_hash":saves::content_hash(b"mine"),"emulator":"snes9x"});
        c.shared.rt.block_on(async {
            Mock::given(method("GET"))
                .and(path("/api/saves"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/saves"))
                .respond_with(ResponseTemplate::new(200).set_body_json(remote))
                .mount(&server)
                .await;
        });
        c.open_game(1);
        let detail = c.current_game().unwrap();
        let game = c
            .game_saves_for(&detail, crate::cores::core_for_platform("snes").unwrap())
            .unwrap();
        let client = c.client.borrow().clone().unwrap();
        let SramOutcome::Conflict(q) = c
            .shared
            .rt
            .block_on(saves::sync_sram(&client, &c.sync_store(), "dev", &game))
            .unwrap()
        else {
            panic!("expected conflict");
        };
        let mut pending = pending_launch(&detail);
        pending.conflict = Conflict::Sram(q);
        c.show_conflict(pending);
        (c, ui, dir_guard, server, url, numeric)
    }

    static CLAIM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn keep_local_copies_numeric_saves_off_ui_thread_without_locking_store() {
        use super::super::test_ui::drive;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let _serial = CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _clear = ClearHook;
        let (c, _ui, _dir, _server, url, numeric) = unconfirmed_local_conflict();
        let data = paths::data_dir();
        let ui_thread = std::thread::current().id();
        let flags = Arc::new([const { AtomicBool::new(false) }; 4]);
        let store_ref = c.shared.store.clone();
        let (hook_data, hook_url, flags_c) = (data.clone(), url.clone(), flags.clone());
        saves::set_before_claim_hook(Some(Arc::new(move |copied| {
            if !copied.starts_with(&hook_data) || flags_c[0].swap(true, Ordering::SeqCst) {
                return;
            }
            flags_c[1].store(std::thread::current().id() != ui_thread, Ordering::SeqCst);
            flags_c[2].store(store_ref.try_lock().is_ok(), Ordering::SeqCst);
            let bo = crate::accounts::Account {
                id: 2,
                created_us: 1,
            };
            flags_c[3].store(
                crate::accounts::SignIn::pair(&hook_data, &hook_url, bo).is_err(),
                Ordering::SeqCst,
            );
        })));

        c.keep_save(Keep::Local);
        c.back_to_library();
        drive(&c, |c| !c.preparing.get() && c.syncs.borrow().is_empty());

        assert!(flags[0].load(Ordering::SeqCst), "before_claim did not run");
        assert!(
            flags[1].load(Ordering::SeqCst),
            "before_claim ran on the UI thread"
        );
        assert!(
            flags[2].load(Ordering::SeqCst),
            "before_claim held the store lock while copying"
        );
        assert!(
            flags[3].load(Ordering::SeqCst),
            "another window paired while before_claim ran"
        );
        assert!(!c.sync_store().unconfirmed());
        assert!(numeric.join("backup/before-pairing/game.srm").is_file());
        assert!(saves::awaiting_answer(&numeric));
    }

    #[test]
    fn sign_out_during_before_claim_aborts_claim_without_gap() {
        use super::super::test_ui::drive;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Condvar, Mutex,
        };
        let _serial = CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _clear = ClearHook;
        let (c, _ui, _dir, _server, url, numeric) = unconfirmed_local_conflict();
        let data = paths::data_dir();
        let ui_thread = std::thread::current().id();
        let entered = Arc::new(AtomicBool::new(false));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        struct OpenGate(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for OpenGate {
            fn drop(&mut self) {
                *self.0 .0.lock().unwrap() = true;
                self.0 .1.notify_all();
            }
        }
        let _open_gate = OpenGate(gate.clone());
        let (hook_data, entered_c, gate_c) = (data.clone(), entered.clone(), gate.clone());
        saves::set_before_claim_hook(Some(Arc::new(move |copied| {
            if !copied.starts_with(&hook_data)
                || std::thread::current().id() == ui_thread
                || entered_c.swap(true, Ordering::SeqCst)
            {
                return;
            }
            let (lock, cv) = &*gate_c;
            let _guard = cv.wait_while(lock.lock().unwrap(), |go| !*go).unwrap();
        })));

        c.keep_save(Keep::Local);
        drive(&c, |c| entered.load(Ordering::SeqCst) || !c.preparing.get());
        assert!(
            entered.load(Ordering::SeqCst),
            "before_claim never ran off the UI thread"
        );

        c.sign_out();
        let bo = crate::accounts::Account {
            id: 2,
            created_us: 1,
        };
        assert!(
            crate::accounts::SignIn::pair(&data, &url, bo).is_err(),
            "another sign-in paired while before_claim held the account lock"
        );
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        drive(&c, |_| crate::accounts::lock(&data).is_ok());

        let who = crate::accounts::SignIn::pair(&data, &url, bo).unwrap();
        assert!(
            who.unconfirmed(),
            "aborted claim wrote save-owner after sign-out"
        );
        assert!(
            !saves::awaiting_answer(&numeric),
            "aborted claim left .romp-confirm behind"
        );
    }

    use super::*;

    fn pending_launch(detail: &GameDetail) -> PendingLaunch {
        PendingLaunch {
            launch: Launch {
                detail: detail.clone(),
                rom: PathBuf::new(),
                start: Start::Core {
                    core: crate::cores::core_for_platform("snes").unwrap(),
                    core_path: PathBuf::new(),
                },
            },
            conflict: Conflict::Sram(SramConflict {
                save_id: Some(1),
                server_updated_at: None,
                local_updated_at: None,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn conflicts_stay_on_the_launching_page() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        let detail = c.current_game().unwrap();
        let pending = || pending_launch(&detail);
        c.preparing.set(true);
        c.game_status(1, "Syncing".into());
        c.show_conflict(pending());
        assert!(ui.get_save_conflict());
        c.back_to_library();
        c.open_game(1);
        assert_eq!(ui.get_game_status(), "");
        assert!(!c.preparing.get());

        c.preparing.set(true);
        c.open_game(2);
        c.game_status(2, "Paused".into());
        c.show_conflict(pending());
        assert_eq!(ui.get_game_status(), "Paused");
        assert!(!ui.get_save_conflict());
        assert!(!c.preparing.get());
        c.open_game(1);
        assert_eq!(ui.get_game_status(), conflict_notice());
    }

    #[test]
    fn the_question_whether_to_play_unsynced_stays_on_its_page_and_server() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        let detail = c.current_game().unwrap();
        let fails = || {
            c.preparing.set(true);
            let refused = Error::Refused("a web page".into());
            c.launch_synced(pending_launch(&detail).launch, Some(Err(refused)), None);
        };
        let asks = || {
            let asks = matches!(
                *c.dialog.borrow(),
                Some(super::super::collections::DialogAction::PlayUnsynced(..))
            );
            assert_eq!(ui.get_dialog_open(), asks);
            assert_eq!(c.preparing.get(), asks);
            asks
        };
        fails();
        assert!(asks());
        let question = ui.get_dialog_message();
        assert!(question.contains("a web page"), "{question}");
        c.close_dialog();
        assert!(ui.get_game_status().contains("a web page"));
        fails();
        assert!(asks());
        c.open_game(2);
        assert!(!asks(), "the question is still open over another game");
        fails();
        assert!(!asks(), "the question opened over another game");
        c.open_game(1);
        assert!(ui.get_game_status().contains("a web page"));
        fails();
        assert!(asks());
        c.sign_out();
        assert!(!asks(), "the question is still open on another server");
    }

    #[test]
    fn opening_settings_ends_an_open_question_until_the_game_starts_again() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        let detail = c.current_game().unwrap();
        for _ in 0..2 {
            c.preparing.set(true);
            c.show_conflict(pending_launch(&detail));
            assert!(ui.get_save_conflict());
            c.open_settings();
            assert!(!ui.get_save_conflict());
            assert!(!c.preparing.get(), "updates and other games still wait");
            assert!(
                c.pending_launch.borrow().is_none(),
                "queued saves still wait"
            );
            c.back_to_library();
            c.open_game(1);
        }
    }

    #[test]
    fn another_emulators_save_is_not_copied_while_a_question_is_open() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        let detail = c.current_game().unwrap();
        *c.client.borrow_mut() = Some(Client::new("http://localhost/".parse().unwrap()));
        super::super::test_ui::signed_in_as_ada(&c, "http://localhost/");
        {
            let store = c.shared.store.lock().unwrap();
            store.set("scopes", "devices.write");
            store.set("device_uuid", "dev");
        }
        let other = saves::OtherSave {
            id: 8,
            emulator: "bsnes".into(),
            at: 0,
            hash: None,
        };
        *c.other_save.borrow_mut() = Some((1, other));
        c.show_conflict(pending_launch(&detail));
        c.use_other_save();
        assert!(!c.syncs.borrow().syncing(1));
        assert_eq!(ui.get_game_status(), "");
        assert!(ui.get_save_conflict());
        c.clear_conflict();
        c.use_other_save();
        assert!(c.syncs.borrow().syncing(1));
    }

    #[test]
    fn nothing_starts_or_syncs_while_it_is_not_known_whose_the_saves_here_are() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        {
            let store = c.shared.store.lock().unwrap();
            store.set("scopes", "devices.write");
            store.set("device_uuid", "dev");
        }
        c.play_game();
        assert_eq!(ui.get_game_status(), unknown_account_text());
        assert_eq!(c.sync_device(), None);
        super::super::test_ui::signed_in_as_ada(&c, "http://localhost/");
        let theirs = paths::server_saves_dir(&paths::data_dir(), "http://localhost/");
        assert!(c.save_dir(1).starts_with(theirs));
        assert_eq!(c.sync_device().as_deref(), Some("dev"));
    }

    #[test]
    fn failed_answers_keep_the_save_target_locked_until_dismissed() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        let detail = c.current_game().unwrap();
        for result in [
            Err(Error::Status(500)),
            Ok(Synced::Sram(SramOutcome::Unreadable)),
        ] {
            c.shared.store.lock().unwrap().set(
                "patch:1",
                r#"{"base":1,"id":2,"name":"Translation","extension":"sfc","revision":1}"#,
            );
            let original = c.game_saves(&detail).unwrap().dir;
            c.preparing.set(true);
            c.answered(pending_launch(&detail), result, None);
            assert!(!c.preparing.get());
            assert!(!ui.get_game_status().is_empty());
            assert!(ui.get_save_conflict());
            let message = ui.get_game_status();
            c.choose_patch(0);
            assert_eq!(c.game_saves(&detail).unwrap().dir, original);
            assert_eq!(ui.get_game_status(), message);
            assert!(ui.get_save_conflict());
            c.clear_conflict();
            c.choose_patch(0);
            assert_ne!(c.game_saves(&detail).unwrap().dir, original);
        }
    }

    #[test]
    fn what_an_emulator_says_about_the_save_stays_on_the_page_after_the_sync() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        let detail = c.current_game().unwrap();
        let server = c.shared.rt.block_on(wiremock::MockServer::start());
        *c.client.borrow_mut() = Some(Client::new(server.uri().parse().unwrap()));
        {
            let store = c.shared.store.lock().unwrap();
            store.set("scopes", "devices.write");
            store.set("device_uuid", "dev");
        }
        super::super::test_ui::signed_in_as_ada(&c, &server.uri());
        let game = c.game_saves(&detail);
        for offline in [false, true] {
            c.offline.set(offline);
            c.game_status(1, String::new());
            *c.play_note.borrow_mut() = Some("The save couldn't be read.".into());
            c.after_play(detail.clone(), game.clone(), None, false, false);
            super::super::test_ui::drive(&c, |c| !c.syncs.borrow().syncing(1));
            let status = ui.get_game_status();
            assert!(
                status.starts_with("The save couldn't be read. "),
                "{status}"
            );
        }
    }

    #[test]
    fn a_sync_of_the_last_sign_in_ends_without_ending_the_next_ones() {
        let mut syncs = Syncs::default();
        let old = syncs.begin(5, "Zelda".into());
        let new = syncs.begin(5, "Metroid".into());
        syncs.end(old);
        assert!(syncs.syncing(5), "the next server's game 5 still syncs");
        syncs.end(new);
        assert!(!syncs.syncing(5));
    }

    #[test]
    fn saves_behind_a_link_are_said_not_to_sync_without_asking_each_time() {
        let link = || Error::Linked("/saves/title".into());
        assert!(!asks_before_playing(&link()));
        assert!(!stays_queued(&Err(link())));
        let status = after_play_status(1, Err(link()));
        assert!(status.contains("/saves/title is a link"), "{status}");
        assert_eq!(status, linked_text(Path::new("/saves/title")));
    }

    #[test]
    fn queued_sync_replaces_the_offline_notice() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        c.game_status(1, after_play_status(1, Err(Error::Unreachable)));
        c.open_game(2);
        c.queued_synced(1, Ok(Synced::Sram(SramOutcome::InSync)), None);
        assert_eq!(ui.get_game_status(), "");
        c.open_game(1);
        assert_eq!(ui.get_game_status(), "In-game save and save states synced.");
    }

    #[test]
    fn launch_errors_end_with_their_play_and_server() {
        let (c, ui, _dir) = super::super::test_ui::controller();
        c.open_game(1);
        *c.playing.borrow_mut() = c.current_game();
        c.external_closed("Runner", Some(1), vec![]);
        let crash = ui.get_game_status();
        assert!(crash.contains("Runner"));
        c.after_play_synced(1, Ok(Synced::Sram(SramOutcome::Uploaded)), None, true);
        assert_eq!(ui.get_game_status(), crash);
        *c.playing.borrow_mut() = c.current_game();
        c.external_closed("Runner", Some(1), vec![]);
        *c.playing.borrow_mut() = c.current_game();
        c.external_closed("Runner", Some(0), vec![]);
        c.after_play_synced(1, Ok(Synced::Sram(SramOutcome::Uploaded)), None, false);
        assert_eq!(ui.get_game_status(), "In-game save and save states synced.");
        c.sign_out();
        c.shared
            .store
            .lock()
            .unwrap()
            .upsert_games(&[crate::romm::types::rom(1, 1, "Other", "")]);
        c.open_game(1);
        assert!(!ui.get_game_status().contains("synced"));
    }

    #[test]
    fn the_quit_dialog_names_the_game_or_counts_them() {
        assert_eq!(syncing_label(&["Super Metroid".into()]), "Super Metroid");
        assert_eq!(
            syncing_label(&["A".into(), "B".into(), "C".into()]),
            "3 games"
        );
    }

    #[test]
    fn offline_plays_without_asking() {
        assert!(!asks_before_playing(&Error::Unreachable));
        for e in [
            Error::Status(500),
            Error::Status(403),
            Error::Decode("x".into()),
            Error::Unauthorized,
        ] {
            assert!(asks_before_playing(&e), "{e:?}");
        }
    }

    #[test]
    fn queued_retries_stop_once_romm_is_out_of_reach() {
        assert!(keeps_retrying(&Ok(Synced::Sram(SramOutcome::Uploaded))));
        assert!(keeps_retrying(&Err(Error::Status(500))));
        assert!(keeps_retrying(&Err(Error::Decode("x".into()))));
        assert!(!keeps_retrying(&Err(Error::Unreachable)));
        assert!(!keeps_retrying(&Err(Error::Cancelled)));
    }

    #[test]
    fn a_retry_waits_while_anything_syncs() {
        let mut syncs = Syncs::default();
        assert!(syncs.is_empty());
        let a = syncs.begin(1, "Super Metroid".into());
        let b = syncs.begin(2, "Doom".into());
        assert_eq!(syncs.titles(), ["Super Metroid", "Doom"]);
        assert!(syncs.syncing(1) && syncs.syncing(2) && !syncs.syncing(3));
        syncs.end(a);
        assert!(!syncs.is_empty());
        assert!(!syncs.syncing(1));
        syncs.end(b);
        syncs.end(b);
        assert!(syncs.is_empty());
    }

    #[test]
    fn only_a_channel_sync_after_a_delete_waits_for_the_games_other_syncs() {
        use DeleteSync::*;
        for (known, device, syncing, expected) in [
            (Some(true), true, false, Guarded),
            (Some(true), true, true, Queued),
            (None, true, false, Guarded),
            (None, true, true, Queued),
            (Some(false), true, false, Free),
            (Some(false), true, true, Free),
            (Some(true), false, true, Free),
            (None, false, true, Free),
        ] {
            assert_eq!(
                delete_sync(known, device, syncing),
                expected,
                "{known:?} {device} {syncing}"
            );
        }
    }

    #[test]
    fn only_failures_a_retry_can_fix_stay_queued() {
        for e in [
            Error::Unreachable,
            Error::Status(500),
            Error::Status(503),
            Error::Status(408),
            Error::Status(429),
            Error::Cancelled,
            Error::Unauthorized,
            Error::Refused("a web page".into()),
        ] {
            assert!(retry_later(&e), "{e:?}");
        }
        for e in [
            Error::Status(400),
            Error::Status(404),
            Error::Status(413),
            Error::Decode("bad zip".into()),
            Error::Conflict,
        ] {
            assert!(!retry_later(&e), "{e:?}");
        }
        let conflict = SramConflict {
            save_id: None,
            server_updated_at: None,
            local_updated_at: None,
            ..Default::default()
        };
        assert!(!stays_queued(&Ok(Synced::Sram(SramOutcome::Uploaded))));
        assert!(!stays_queued(&Ok(Synced::Sram(SramOutcome::Conflict(
            conflict
        )))));
        assert!(!stays_queued(&Ok(Synced::Sram(SramOutcome::Unreadable))));
        assert!(stays_queued(&Err(Error::Status(502))));
        assert!(!stays_queued(&Err(Error::Status(403))));
    }

    #[test]
    fn a_refused_save_says_why_after_playing() {
        let status = after_play_status(1, Err(Error::Refused("a web page came".into())));
        assert!(status.contains("a web page came"), "{status}");
    }

    #[test]
    fn conflict_text_names_both_times() {
        let text = conflict_text(&SramConflict {
            save_id: Some(1),
            server_updated_at: Some("2026-09-26T10:00:00+00:00".into()),
            local_updated_at: None,
            ..Default::default()
        });
        assert!(text.contains("Server: 2026-09-26 10:00:00 UTC"));
        assert!(text.contains("This computer: unknown"));
        let text = conflict_text(&SramConflict {
            save_id: Some(1),
            server_updated_at: Some("2026-09-26T12:00:00.5+02:00".into()),
            local_updated_at: None,
            ..Default::default()
        });
        assert!(text.contains("Server: 2026-09-26 10:00:00 UTC"));
    }

    fn psx_game(states_core: Option<&str>) -> GameSaves {
        GameSaves {
            rom_id: 7,
            dir: "games/7".into(),
            title: "Crash".into(),
            emulator: states_core.unwrap_or("mednafen_psx_hw").into(),
            save_file: saves::SRAM_FILE.into(),
            save_emulator: states_core.unwrap_or("mednafen_psx_hw").into(),
            patched: false,
            playthrough: None,
            variant: None,
            states_core: states_core.map(Into::into),
            state_base: "Zelda".into(),
            channel_file_id: None,
            channel_file_name: None,
            platform_slug: "psx".into(),
            folder: None,
        }
    }

    #[test]
    fn each_emulator_remembers_its_own_version() {
        assert_eq!(version_key(&psx_game(None)), "core_version:7");
        assert_eq!(
            version_key(&psx_game(Some("swanstation"))),
            "core_version:7:swanstation"
        );
    }

    #[test]
    fn playthroughs_keep_their_files_and_sync_records_apart() {
        let store = Store::open_in_memory().unwrap();
        let detail = psx_detail();
        let core = crate::cores::core_for_platform_with("psx", Some("swanstation")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let saves =
            |allowed| selected_saves(&store, &detail, core, dir.path().into(), allowed).unwrap();
        let original = saves(true);
        for id in ["first", "randomizer"] {
            store.set(&super::super::playthroughs::key(detail.id, core.id), id);
            let chosen = saves(true);
            assert_eq!(chosen.playthrough.as_deref(), Some(id));
            assert_ne!(chosen.record_variant(), original.record_variant());
            assert_ne!(chosen.dir, original.dir);
            crate::saves::begin_play(&mut Store::open_in_memory().unwrap(), &chosen).unwrap();
            assert!(!chosen.sram_path().exists());
            std::fs::write(chosen.sram_path(), id).unwrap();
        }
        store.set(
            &super::super::playthroughs::key(detail.id, core.id),
            "first",
        );
        assert_eq!(std::fs::read(saves(true).sram_path()).unwrap(), b"first");
        assert_eq!(saves(false).dir, original.dir);
    }

    fn psx_detail() -> GameDetail {
        GameDetail {
            id: 7,
            title: "Crash".into(),
            platform_id: 1,
            platform_slug: "psx".into(),
            platform: "PlayStation".into(),
            platform_category: None,
            summary: None,
            size_bytes: 0,
            cover_small: None,
            cover_large: None,
            local_path: None,
            meta: Default::default(),
            screenshots: Vec::new(),
            version_file: None,
            server_file: crate::romm::types::ServerFile::Present,
        }
    }

    #[test]
    fn saves_follow_the_emulator_given() {
        let base = std::path::Path::new("games/7");
        let core = |id| {
            crate::cores::choices_for_platform("psx")
                .find(|c| c.id == id)
                .unwrap()
        };
        let beetle = saves_for(
            &psx_detail(),
            core("mednafen_psx_hw"),
            base.into(),
            None,
            None,
        );
        assert_eq!(beetle.emulator, "mednafen_psx_hw");
        assert_eq!(beetle.states_dir(), base);
        assert_eq!(version_key(&beetle), "core_version:7");
        let swan = saves_for(&psx_detail(), core("swanstation"), base.into(), None, None);
        assert_eq!(swan.emulator, "swanstation");
        assert_eq!(swan.states_dir(), base.join("swanstation"));
        assert_eq!(version_key(&swan), "core_version:7:swanstation");
        let disc = saves_for(
            &psx_detail(),
            core("swanstation"),
            base.into(),
            Some("Disc 2".into()),
            None,
        );
        assert_eq!(
            disc.states_dir(),
            base.join(saves::VARIANTS)
                .join("Disc 2")
                .join("swanstation")
        );
    }

    #[test]
    fn the_conflict_text_says_the_other_stays_in_history() {
        let text = channel_conflict_text(&ChannelConflict {
            hardcore: false,
            server_at: Some("2026-09-26T10:00:00+00:00".into()),
            local_at: None,
            ..Default::default()
        });
        assert_eq!(
            text,
            "This computer: unknown. Server: 2026-09-26 10:00:00 UTC. The one you don't choose stays in this game's history."
        );
        let old = conflict_text(&SramConflict {
            save_id: Some(1),
            server_updated_at: None,
            local_updated_at: None,
            ..Default::default()
        });
        assert!(old.ends_with("The one you don't choose is kept as a backup."));
    }

    #[test]
    fn a_hardcore_conflict_says_so() {
        let text = channel_conflict_text(&ChannelConflict {
            hardcore: true,
            server_at: None,
            local_at: Some("2026-09-26T10:00:00+00:00".into()),
            ..Default::default()
        });
        assert_eq!(
            text,
            "The save on the server was made in hardcore mode. This computer: 2026-09-26 10:00:00 UTC. Server: unknown. The one you don't choose stays in this game's history."
        );
    }

    mod with_romm {
        use super::*;
        use crate::channels::Session;
        use crate::romm::client::tests::base_of;
        use crate::saves::{md5_hex, SRAM_FILE};
        use crate::store::ChannelRecord;
        use serde_json::{json, Value};
        use std::collections::BTreeMap;
        use std::path::Path;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const AT: &str = "2026-12-07T10:00:00+00:00";

        fn game(dir: &Path, core: &str, channel_file_id: Option<i64>) -> GameSaves {
            GameSaves {
                rom_id: 5,
                dir: dir.to_path_buf(),
                title: "Zelda".into(),
                emulator: core.into(),
                save_file: SRAM_FILE.into(),
                save_emulator: core.into(),
                patched: false,
                playthrough: None,
                variant: None,
                states_core: None,
                state_base: "Zelda".into(),
                channel_file_id,
                channel_file_name: None,
                platform_slug: "nes".into(),
                folder: None,
            }
        }

        fn client(server: &MockServer) -> Client {
            Client::new(base_of(server, "/")).with_token("t".into())
        }

        fn store() -> SyncStore {
            SyncStore::of(Store::open_in_memory().unwrap())
        }

        fn h(bytes: &[u8]) -> String {
            md5_hex(bytes)
        }

        fn put(dir: &Path, name: &str, bytes: &[u8]) {
            std::fs::write(dir.join(name), bytes).unwrap();
        }

        async fn heartbeat(server: &MockServer, save_sync: bool) {
            let mut body = json!({"SYSTEM": {"VERSION": "5.5.0"}});
            if save_sync {
                body["SAVE_SYNC"] = json!({"SNAPSHOT_RETENTION": 10});
            } else {
                body["SYSTEM"]["VERSION"] = json!("5.4.0");
            }
            Mock::given(method("GET"))
                .and(path("/api/heartbeat"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(server)
                .await;
        }

        fn snap(id: i64, core: &str, save: &[u8], states: &[(&str, &[u8])]) -> Value {
            let bank: serde_json::Map<String, Value> = states
                .iter()
                .enumerate()
                .map(|(i, (slot, bytes))| {
                    (
                        slot.to_string(),
                        json!({"id": 100 + i, "content_hash": h(bytes),
                               "download_path": format!("/api/dl/{}", h(bytes)),
                               "screenshot": null}),
                    )
                })
                .collect();
            json!({
                "id": id, "kind": "channel", "parent_snapshot_id": null,
                "channel_id": "c1", "device": null, "is_hardcore": false, "is_pinned": false,
                "created_at": AT,
                "save": {"id": 50, "content_hash": h(save), "shape": "SINGLE",
                    "format": "native", "emulator": core, "core": core,
                    "download_path": format!("/api/dl/{}", h(save))},
                "states": if bank.is_empty() { json!({}) } else { json!({core: bank}) },
            })
        }

        async fn listed(server: &MockServer, current: Value) {
            Mock::given(method("GET"))
                .and(path("/api/channels"))
                .and(query_param("rom_file_id", "7"))
                .and(query_param("device_id", "dev"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                    "id": "c1", "label": "default", "is_own": true, "is_hardcore": false,
                    "rom_file_id": 7, "created_at": AT, "current": current
                }])))
                .mount(server)
                .await;
        }

        fn held(store: &SyncStore, core: &str, save: &[u8], states: &[(&str, &[u8])]) {
            let record = ChannelRecord {
                channel_id: "c1".into(),
                held_snapshot_id: Some(3),
                held_created_us: None,
                held_save_hash: Some(h(save)),
                local_save_hash: Some(h(save)),
                states: BTreeMap::from([(
                    core.to_string(),
                    states.iter().map(|(s, b)| (s.to_string(), h(b))).collect(),
                )]),
                adopted: true,
            };
            store
                .lock()
                .unwrap()
                .set_channel_record(5, "", core, &record);
        }

        async fn paths(server: &MockServer) -> Vec<String> {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|r| r.url.path().to_string())
                .collect()
        }

        fn rom_detail(channel_file_id: Option<i64>) -> RomDetail {
            serde_json::from_value(json!({
                "id": 5, "platform_slug": "nes", "fs_name": "Zelda", "fs_path": "roms/nes",
                "has_multiple_files": true,
                "files": [
                    {"id": 6, "file_name": "Zelda (Hack).nes", "file_path": "roms/nes/Zelda",
                     "file_size_bytes": 1, "sha1_hash": null},
                    {"id": 7, "file_name": "Zelda.nes", "file_path": "roms/nes/Zelda",
                     "file_size_bytes": 1, "sha1_hash": null}
                ],
                "channel_file_id": channel_file_id
            }))
            .unwrap()
        }

        fn session(core_version: Option<&str>) -> Session<'_> {
            Session {
                hardcore: false,
                core_version,
            }
        }

        #[tokio::test]
        async fn an_older_server_never_sees_a_channel_request() {
            let server = MockServer::start().await;
            heartbeat(&server, false).await;
            Mock::given(method("GET"))
                .and(path("/api/saves"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/states"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .mount(&server)
                .await;
            let client = client(&server);
            let channels = channels_on(&client).await;
            assert_eq!(channels, Some(false));
            let dir = tempfile::tempdir().unwrap();
            let store = store();
            store.lock().unwrap().add_pending(5);
            let game = game(dir.path(), "nestopia", None);
            let result =
                sync_game(&client, &store, "dev", &game, channels, session(Some("1"))).await;
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
            let result = sync_queued(&client, &store, "dev", &game, channels, Some("1")).await;
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
            assert!(store.lock().unwrap().pending().is_empty());
            for known in [None, Some(false)] {
                let (asked, result) =
                    sync_before_play(&client, &store, "dev", &game, known, Some("1")).await;
                assert_eq!(asked, Some(false));
                assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
                let (asked, result) =
                    sync_after_delete(&client, &store, Some("dev"), &game, known, Some("1")).await;
                assert_eq!(asked, Some(false));
                result.unwrap();
            }
            let mut wrong = paths(&server).await.into_iter().filter(|p| {
                p.starts_with("/api/channels")
                    || p.starts_with("/api/snapshots")
                    || p.starts_with("/api/roms")
            });
            assert_eq!(wrong.next(), None);
            assert!(paths(&server).await.contains(&"/api/states".to_string()));
        }

        #[tokio::test]
        async fn a_5_5_server_syncs_by_channel() {
            let server = MockServer::start().await;
            heartbeat(&server, true).await;
            listed(&server, snap(3, "nestopia", b"S", &[("auto", b"A")])).await;
            let client = client(&server);
            let channels = channels_on(&client).await;
            assert_eq!(channels, Some(true));
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S");
            put(dir.path(), "auto.state", b"A");
            let store = store();
            held(&store, "nestopia", b"S", &[("auto", b"A")]);
            let game = game(dir.path(), "nestopia", Some(7));
            let result = sync_game(&client, &store, "dev", &game, channels, session(None)).await;
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
            assert_eq!(paths(&server).await, ["/api/heartbeat", "/api/channels"]);
        }

        #[tokio::test]
        async fn an_unknown_flag_is_asked_for_before_the_sync_before_play() {
            let older = MockServer::start().await;
            heartbeat(&older, false).await;
            Mock::given(method("GET"))
                .and(path("/api/saves"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
                .mount(&older)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let store = store();
            let game = game(dir.path(), "nestopia", Some(7));
            let (asked, result) =
                sync_before_play(&client(&older), &store, "dev", &game, None, None).await;
            assert_eq!(asked, Some(false));
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
            assert_eq!(paths(&older).await, ["/api/heartbeat", "/api/saves"]);

            let newer = MockServer::start().await;
            heartbeat(&newer, true).await;
            listed(&newer, snap(3, "nestopia", b"S", &[])).await;
            put(dir.path(), SRAM_FILE, b"S");
            held(&store, "nestopia", b"S", &[]);
            let (asked, result) =
                sync_before_play(&client(&newer), &store, "dev", &game, None, None).await;
            assert_eq!(asked, Some(true));
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
            assert_eq!(paths(&newer).await, ["/api/heartbeat", "/api/channels"]);
        }

        #[tokio::test]
        async fn a_failed_heartbeat_syncs_nothing_and_keeps_the_game_queued() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/heartbeat"))
                .respond_with(ResponseTemplate::new(503))
                .mount(&server)
                .await;
            let client = client(&server);
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S");
            let store = store();
            store.lock().unwrap().add_pending(5);
            let game = game(dir.path(), "nestopia", Some(7));
            let (asked, result) = sync_before_play(&client, &store, "dev", &game, None, None).await;
            assert_eq!(asked, None);
            assert!(!asks_before_playing(&result.unwrap_err()));
            let (asked, result) =
                sync_after_play(&client, &store, "dev", &game, None, false, None).await;
            assert_eq!(asked, None);
            assert!(stays_queued(&result), "{result:?}");
            let (asked, result) =
                sync_after_delete(&client, &store, Some("dev"), &game, None, Some("1")).await;
            assert_eq!(asked, None);
            assert!(result.is_err());
            assert_eq!(store.lock().unwrap().pending(), [5]);
            assert!(paths(&server).await.iter().all(|p| p == "/api/heartbeat"));
        }

        #[tokio::test]
        async fn an_unknown_server_keeps_the_game_queued() {
            let server = MockServer::start().await;
            let client = client(&server);
            let dir = tempfile::tempdir().unwrap();
            let store = store();
            store.lock().unwrap().add_pending(5);
            let game = game(dir.path(), "nestopia", Some(7));
            let result = sync_queued(&client, &store, "dev", &game, None, Some("1")).await;
            assert!(matches!(result, Err(Error::Unreachable)), "{result:?}");
            assert!(stays_queued(&result));
            assert_eq!(store.lock().unwrap().pending(), [5]);
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_channel_file_of_the_next_server_is_never_used() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"mine");
            let store = store();
            let next = store.clone();
            let detail = rom_detail_json();
            Mock::given(method("GET"))
                .and(path("/api/roms/5"))
                .respond_with(move |_: &wiremock::Request| {
                    let mut store = next.lock().unwrap();
                    store.clear_library();
                    store.set(&channel_file_key(5), r#"{"id":99,"name":null}"#);
                    ResponseTemplate::new(200).set_body_json(&detail)
                })
                .mount(&server)
                .await;
            let game = game(dir.path(), "nestopia", None);
            let result = sync_game(
                &client(&server),
                &store,
                "dev",
                &game,
                Some(true),
                session(None),
            )
            .await;
            assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
            let kept = channel_file(&store.lock().unwrap(), 5).unwrap();
            assert_eq!(kept.id, 99);
            assert_eq!(paths(&server).await, ["/api/roms/5"]);
        }

        #[tokio::test]
        async fn a_game_never_opened_fetches_its_detail_before_syncing() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/roms/5"))
                .respond_with(ResponseTemplate::new(200).set_body_json(rom_detail_json()))
                .expect(1)
                .mount(&server)
                .await;
            listed(&server, snap(3, "nestopia", b"S", &[])).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S");
            let store = store();
            held(&store, "nestopia", b"S", &[]);
            let game = game(dir.path(), "nestopia", None);
            let client = client(&server);
            let result = sync_game(&client, &store, "dev", &game, Some(true), session(None)).await;
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
            assert_eq!(
                channel_file(&store.lock().unwrap(), 5),
                Some(ChannelFile {
                    id: 7,
                    name: Some("Zelda.nes".into())
                })
            );
        }

        async fn unknown_file(server: &MockServer, file: &str) {
            Mock::given(method("GET"))
                .and(path("/api/channels"))
                .and(query_param("rom_file_id", file))
                .respond_with(ResponseTemplate::new(404))
                .mount(server)
                .await;
        }

        fn listed_files(requests: &[wiremock::Request]) -> Vec<String> {
            requests
                .iter()
                .filter(|r| r.url.path() == "/api/channels")
                .filter_map(|r| {
                    r.url
                        .query_pairs()
                        .find(|(k, _)| k == "rom_file_id")
                        .map(|(_, v)| v.to_string())
                })
                .collect()
        }

        #[tokio::test]
        async fn a_file_romm_no_longer_knows_is_read_again_from_the_detail() {
            let server = MockServer::start().await;
            unknown_file(&server, "9").await;
            Mock::given(method("GET"))
                .and(path("/api/roms/5"))
                .respond_with(ResponseTemplate::new(200).set_body_json(rom_detail_json()))
                .expect(1)
                .mount(&server)
                .await;
            listed(&server, snap(3, "nestopia", b"S", &[])).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S");
            let store = store();
            held(&store, "nestopia", b"S", &[]);
            let game = game(dir.path(), "nestopia", Some(9));
            let client = client(&server);
            let result = sync_game(&client, &store, "dev", &game, Some(true), session(None)).await;
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::InSync));
            let requests = server.received_requests().await.unwrap();
            assert_eq!(listed_files(&requests), ["9", "7"]);
            assert_eq!(
                channel_file(&store.lock().unwrap(), 5).map(|f| f.id),
                Some(7)
            );
        }

        #[tokio::test]
        async fn a_file_the_detail_still_names_is_not_tried_again() {
            let server = MockServer::start().await;
            unknown_file(&server, "7").await;
            Mock::given(method("GET"))
                .and(path("/api/roms/5"))
                .respond_with(ResponseTemplate::new(200).set_body_json(rom_detail_json()))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S");
            let store = store();
            held(&store, "nestopia", b"S", &[]);
            let game = game(dir.path(), "nestopia", Some(7));
            let client = client(&server);
            let result = sync_game(&client, &store, "dev", &game, Some(true), session(None)).await;
            assert!(matches!(result, Err(Error::Status(404))), "{result:?}");
            let requests = server.received_requests().await.unwrap();
            assert_eq!(listed_files(&requests), ["7"]);
        }

        #[tokio::test]
        async fn a_refused_push_never_reads_the_detail_again() {
            let server = MockServer::start().await;
            listed(&server, snap(3, "nestopia", b"S", &[])).await;
            Mock::given(method("POST"))
                .and(path("/api/snapshots"))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S2");
            let store = store();
            held(&store, "nestopia", b"S", &[]);
            let game = game(dir.path(), "nestopia", Some(7));
            let client = client(&server);
            let result = sync_game(&client, &store, "dev", &game, Some(true), session(None)).await;
            assert!(matches!(result, Err(Error::Status(404))), "{result:?}");
            let paths = paths(&server).await;
            assert!(
                !paths.iter().any(|p| p.starts_with("/api/roms")),
                "{paths:?}"
            );
            assert_eq!(
                listed_files(&server.received_requests().await.unwrap()),
                ["7"]
            );
        }

        fn rom_detail_json() -> Value {
            json!({
                "id": 5, "platform_slug": "nes", "fs_name": "Zelda", "fs_path": "roms/nes",
                "has_multiple_files": false,
                "files": [{"id": 7, "file_name": "Zelda.nes", "file_path": "roms/nes",
                           "file_size_bytes": 1, "sha1_hash": null}],
                "channel_file_id": 7
            })
        }

        #[tokio::test]
        async fn an_unreadable_save_leaves_the_queue() {
            // A card core outside a card platform takes RomM's save as it is, and a card of
            // the wrong size is one it can't read.
            const CORE: &str = "mednafen_psx_hw";
            let server = MockServer::start().await;
            listed(&server, snap(4, CORE, b"S1", &[])).await;
            Mock::given(method("GET"))
                .and(path(format!("/api/dl/{}", h(b"S1"))))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"S1".to_vec()))
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S0");
            let store = store();
            held(&store, CORE, b"S0", &[]);
            store.lock().unwrap().add_pending(5);
            let game = game(dir.path(), CORE, Some(7));
            let result =
                sync_queued(&client(&server), &store, "dev", &game, Some(true), None).await;
            assert_eq!(
                result.as_ref().unwrap(),
                &Synced::Sram(SramOutcome::Unreadable)
            );
            assert!(store.lock().unwrap().pending().is_empty());
            assert_eq!(
                after_play_status(5, result),
                "This save can't be read by this emulator"
            );
            assert_eq!(std::fs::read(dir.path().join(SRAM_FILE)).unwrap(), b"S0");
        }

        #[tokio::test]
        async fn deleting_a_state_on_5_5_pushes_a_bank_without_it() {
            let server = MockServer::start().await;
            listed(
                &server,
                snap(3, "nestopia", b"S", &[("auto", b"A"), ("slot-1", b"B")]),
            )
            .await;
            Mock::given(method("POST"))
                .and(path("/api/snapshots"))
                .respond_with(ResponseTemplate::new(201).set_body_json(snap(
                    4,
                    "nestopia",
                    b"S",
                    &[("auto", b"A")],
                )))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S");
            put(dir.path(), "auto.state", b"A");
            put(dir.path(), "slot-1.state", b"B");
            let store = store();
            held(
                &store,
                "nestopia",
                b"S",
                &[("auto", b"A"), ("slot-1", b"B")],
            );
            let game = game(dir.path(), "nestopia", Some(7));
            saves::delete_state(&store, &game, "slot-1").unwrap();
            let (_, result) = sync_after_delete(
                &client(&server),
                &store,
                Some("dev"),
                &game,
                Some(true),
                None,
            )
            .await;
            result.unwrap();
            let requests = server.received_requests().await.unwrap();
            let push = requests
                .iter()
                .find(|r| r.method.as_str() == "POST")
                .unwrap();
            let body = String::from_utf8_lossy(&push.body);
            assert!(
                body.contains(&format!("\"auto\":\"{}\"", h(b"A"))),
                "{body}"
            );
            assert!(!body.contains("slot-1"), "{body}");
            assert!(!paths(&server).await.iter().any(|p| p == "/api/states"));
        }

        #[tokio::test]
        async fn a_session_that_ended_in_hardcore_says_so_to_romm() {
            let server = MockServer::start().await;
            listed(&server, snap(3, "nestopia", b"S0", &[("auto", b"A")])).await;
            Mock::given(method("POST"))
                .and(path("/api/snapshots"))
                .respond_with(ResponseTemplate::new(201).set_body_json(snap(
                    4,
                    "nestopia",
                    b"S1",
                    &[],
                )))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S1");
            put(dir.path(), "auto.state", b"A");
            let store = store();
            held(&store, "nestopia", b"S0", &[("auto", b"A")]);
            let game = game(dir.path(), "nestopia", Some(7));
            let session = Session {
                hardcore: true,
                core_version: None,
            };
            let result =
                sync_game(&client(&server), &store, "dev", &game, Some(true), session).await;
            assert_eq!(result.unwrap(), Synced::Sram(SramOutcome::Uploaded));
            let requests = server.received_requests().await.unwrap();
            let push = requests
                .iter()
                .find(|r| r.method.as_str() == "POST")
                .unwrap();
            let body = String::from_utf8_lossy(&push.body);
            assert!(body.contains("\"is_hardcore\":true"), "{body}");
            assert!(!body.contains("\"auto\""), "{body}");
            assert!(!body.contains(&h(b"A")), "{body}");
        }

        #[test]
        fn the_channel_file_is_remembered_from_a_games_detail() {
            let store = store();
            remember_channel_file(&store, &rom_detail(Some(7))).unwrap();
            let file = channel_file(&store.lock().unwrap(), 5);
            assert_eq!(
                file,
                Some(ChannelFile {
                    id: 7,
                    name: Some("Zelda.nes".into())
                })
            );
            let core = crate::cores::choices_for_platform("nes").next().unwrap();
            let saves = saves_for(&psx_detail(), core, "games/5".into(), None, file);
            assert_eq!(saves.channel_file_id, Some(7));
            assert_eq!(saves.channel_file_name.as_deref(), Some("Zelda.nes"));
            remember_channel_file(&store, &rom_detail(None)).unwrap();
            assert_eq!(channel_file(&store.lock().unwrap(), 5), None);
        }
    }
}
