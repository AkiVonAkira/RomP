mod achievements;
mod activity;
mod card_covers;
mod collections;
mod game;
mod history;
mod installs;
mod links;
mod navigation;
mod notifications;
mod outside;
mod patches;
mod play_status;
mod playthroughs;
mod save_sync;
mod screenshots;
mod settings;
mod slots;
mod surprise;
#[cfg(test)]
mod test_ui;
mod updates;
mod whats_new;

use crate::accounts::{Account, SignIn};
use crate::cores::Cores;
use crate::covers::Covers;
use crate::credentials::{FileSecrets, Keychain, SignIns, TokenStore, WithFileFallback};
use crate::details::CARD_COVER;
use crate::grid::{row_count, row_range, CoverSlots, RecentRows, RECENT_ROWS};
use crate::restore::{LastView, Observed, Placement, Sidebar, SIDEBAR_KEY, VIEW_KEY, WINDOW_KEY};
use crate::romm::client::{check_version, server_address, Address, Client, Error, Hello};
use crate::romm::pairing::{PollStep, Poller};
use crate::romm::types::{DeviceAuth, PollOutcome, User};
use crate::store::{GameFilter, GameItem, SortOrder, Store};
use crate::sync::{sync_library, SyncReport, PAGE_SIZE};
use crate::{identity, paths, qr, AppWindow, GameCard, GameRow};
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel,
    Weak,
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::task::AbortHandle;
use tr::tr;

const OFFLINE_RETRY: Duration = Duration::from_secs(60);
const SAVE_RETRY: Duration = Duration::from_secs(5 * 60);
const RESTORE_SCROLL_FOR: Duration = Duration::from_secs(3);
const SORT_KEY: &str = "sort";

const SCREEN_CONNECT: i32 = 0;
const SCREEN_PAIRING: i32 = 1;
const SCREEN_LIBRARY: i32 = 2;
const SCREEN_GAME: i32 = 3;
const SCREEN_SETTINGS: i32 = 4;
const SCREEN_WELCOME: i32 = 5;

struct Shared {
    rt: Runtime,
    store: Arc<Mutex<Store>>,
    tokens: Arc<dyn TokenStore>,
    ra_tokens: Arc<dyn TokenStore>,
    covers: Arc<Covers>,
    cores: Arc<Cores>,
    http: reqwest::Client,
}

struct Library {
    filter: GameFilter,
    columns: usize,
    games: Vec<GameItem>,
    rows: Rc<VecModel<GameRow>>,
    /// How wide a card is, and with it the room for its cover.
    card_width: f32,
    /// How high each row's covers stand on cards of the usual width.
    shelves: Vec<f32>,
    covers: CoverSlots,
    loading: HashSet<i64>,
    recent: RecentRows,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            filter: GameFilter::default(),
            columns: 1,
            games: Vec::new(),
            rows: Rc::new(VecModel::default()),
            card_width: CARD_COVER.0,
            shelves: Vec::new(),
            covers: CoverSlots::default(),
            loading: HashSet::new(),
            recent: RecentRows::new(RECENT_ROWS),
        }
    }
}

impl Library {
    fn enter_server(&mut self, covers: &Covers, server: &str) {
        self.loading.clear();
        covers.grid(server, HashSet::new());
    }

    fn shelf_heights(&self) -> Vec<f32> {
        let grown = self.card_width / CARD_COVER.0;
        self.shelves.iter().map(|s| (s * grown).round()).collect()
    }

    /// The row a game is in, and its place there on screen.
    fn place(&self, index: usize) -> (usize, usize) {
        let columns = self.columns.max(1);
        let row = index / columns;
        let row_len = row_range(row, self.games.len(), columns).len();
        let column = crate::grid::shown_column(index % columns, row_len, crate::i18n::rtl());
        (row, column)
    }
}

#[derive(Default)]
struct Pairing {
    client: Option<Client>,
    task: Option<AbortHandle>,
    countdown: Option<Timer>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct LibrarySession(u64);

impl LibrarySession {
    fn on_ui(self, f: impl FnOnce(&Rc<Controller>) + Send + 'static) {
        on_ui(move |c| {
            if c.library_session.get() == self {
                f(c);
            }
        });
    }
}

struct Controller {
    library_session: Cell<LibrarySession>,
    account: Cell<Option<SignIn>>,
    /// The sync begun for the game whose emulator is still finishing after its window closed.
    closing: Cell<Option<u64>>,
    shared: Shared,
    ui: Weak<AppWindow>,
    pairing: RefCell<Pairing>,
    client: RefCell<Option<Client>>,
    library: RefCell<Library>,
    sync_generation: Cell<u64>,
    sync_cancel: RefCell<Arc<AtomicBool>>,
    game: RefCell<Option<game::GameState>>,
    downloading: RefCell<Option<(i64, Arc<AtomicBool>, game::Origin)>>,
    device_socket: RefCell<Option<crate::romm::device_socket::DeviceSocket>>,
    installs: RefCell<crate::installs::Queue>,
    install_awaiting_sync: RefCell<Option<String>>,
    install_card_rom: Cell<Option<i64>>,
    install_card_timer: RefCell<Option<Timer>>,
    game_statuses: RefCell<HashMap<i64, String>>,
    preparing: Cell<bool>,
    download_fraction: Cell<f32>,
    pending_launch: RefCell<Option<save_sync::PendingLaunch>>,
    /// The saves of the game running outside RomP, synced when it closes.
    outside_saves: RefCell<Option<crate::saves::GameSaves>>,
    /// The locks of ports that may still run although RomP lost track of them.
    lost_ports: RefCell<Vec<crate::accounts::Lock>>,
    /// The game and another emulator's save its page offers to use.
    other_save: RefCell<Option<(i64, crate::saves::OtherSave)>>,
    /// The game whose history its page shows, with the rows.
    history: RefCell<Option<(i64, Vec<crate::channels::HistoryRow>, String)>>,
    history_generation: Cell<u64>,
    playing: RefCell<Option<crate::store::GameDetail>>,
    syncs: RefCell<save_sync::Syncs>,
    /// Quit was asked for while saves were syncing: RomP quits once they're done.
    quitting: Cell<bool>,
    save_retry: Timer,
    /// The game to play again once it has closed, and the emulator when OpenGL
    /// is only being tried.
    game_retry: Cell<Option<(i64, Option<&'static str>)>>,
    /// Shown over the game once it draws.
    start_notice: RefCell<Option<String>>,
    /// Said on the game's page once it has closed, with what its sync came to.
    play_note: RefCell<Option<String>>,
    /// The save slot the running game was started from, for starting it the same way again.
    played_slot: Cell<Option<u8>>,
    /// The emulator whose next launch tries OpenGL without the choice being saved.
    opengl_trial: Cell<Option<&'static str>>,
    /// The emulator running on such a trial, kept on OpenGL once it shows a frame.
    opengl_trying: Cell<Option<&'static str>>,
    /// What to tell the player once the game is back on OpenGL.
    graphics_notice: RefCell<Option<String>>,
    /// Whether the folder last offered as RomM's library was turned down, to say so once.
    library_folder_refused: Cell<bool>,
    /// Whether the run being started may install a system, asked for from the Play menu.
    install_run: Cell<bool>,
    /// The same, for the run being prepared now.
    install_starting: Cell<bool>,
    dosbox_firmware_checked: Cell<bool>,
    choosing_library_folder: Cell<bool>,
    choosing_pico8: Cell<bool>,
    downloaded_choice: Cell<bool>,
    icon_requests: RefCell<HashSet<String>>,
    badges: RefCell<HashMap<String, card_covers::Badge>>,
    sharpen_timer: Timer,
    running: RefCell<Option<crate::play::RunningGame>>,
    session: RefCell<Option<activity::Session>>,
    notifications: RefCell<Vec<crate::romm::types::RemoteNotification>>,
    notifications_timer: RefCell<Option<Timer>>,
    ra_hash: RefCell<Option<(i64, String)>>,
    requested_slot: Cell<Option<u8>>,
    offline: Cell<bool>,
    offline_retry: RefCell<Option<Timer>>,
    /// Whether the server syncs saves by channel (RomM 5.5), once its heartbeat has said.
    channels: Cell<Option<bool>>,
    asking_channels: Cell<bool>,
    selected: RefCell<String>,
    surprise_last: Cell<Option<i64>>,
    expanded: RefCell<HashSet<String>>,
    platform_filter: RefCell<String>,
    sidebar_names: RefCell<Vec<(String, String)>>,
    gamepads: Rc<RefCell<crate::gamepads::Gamepads>>,
    players: Rc<RefCell<crate::players::Assignments>>,
    settings_timer: RefCell<Option<Timer>>,
    dialog: RefCell<Option<collections::DialogAction>>,
    prefs: Cell<crate::prefs::Preferences>,
    mappings: Rc<RefCell<crate::mapping::Mappings>>,
    /// The running game's console and the layout it reads, kept so Settings
    /// changes reach it while it plays.
    game_mappings: RefCell<Option<(String, Rc<RefCell<crate::mapping::Mappings>>)>>,
    remap_device: RefCell<Option<String>>,
    remap_waiting: Cell<Option<u32>>,
    menu_combo_capture: RefCell<settings::MenuComboCapture>,
    remap_console: RefCell<Option<String>>,
    remap_consoles: RefCell<Vec<(String, String)>>,
    remap_console_query: RefCell<String>,
    nav_card: Cell<Option<usize>>,
    nav_repeat: RefCell<crate::navigation::Repeater>,
    pad_hints: RefCell<Vec<navigation::Hint>>,
    nav_timer: RefCell<Option<Timer>>,
    restore_view: RefCell<Option<LastView>>,
    linked_game: Cell<Option<links::LinkedGame>>,
    pending_top: Cell<Option<(i64, Instant)>>,
    update_dismissed: Cell<bool>,
    /// Whether someone pressed Check now, which shows an update even with the daily check off.
    update_asked: Cell<bool>,
    update_checking: Cell<bool>,
    update_install: Option<crate::self_update::Install>,
    update_working: Cell<bool>,
    update_failed: RefCell<Option<String>>,
    restart_into: RefCell<Option<crate::self_update::Ready>>,
}

thread_local! {
    static CONTROLLER: RefCell<Option<Rc<Controller>>> = const { RefCell::new(None) };
}

fn with_controller(f: impl FnOnce(&Rc<Controller>)) {
    let controller = CONTROLLER.with(|c| c.borrow().clone());
    if let Some(c) = controller {
        f(&c);
    }
}

#[cfg(test)]
fn on_ui(f: impl FnOnce(&Rc<Controller>) + Send + 'static) {
    test_ui::on_ui(f);
}

#[cfg(not(test))]
fn on_ui(f: impl FnOnce(&Rc<Controller>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_controller(f));
}

fn open_store() -> rusqlite::Result<Store> {
    let store = Store::open(&paths::db_path())?;
    let data = paths::data_dir();
    let prefix = |dir: &Path| format!("{}/", dir.to_string_lossy());
    store.rebase_local_paths(&prefix(&paths::legacy_data_dir(&data)), &prefix(&data));
    Ok(store)
}

/// How long the window has to stay open before the version this RomP replaced is let go of.
const OPEN_FOR: Duration = Duration::from_secs(2);

/// Runs RomP until it quits, returning the updated RomP to start when it quit to update.
/// `game` comes from the `romm://` link RomP was started with, if any. `update_failed` is the newer
/// version whose update was just undone.
pub fn run(
    game: Option<i64>,
    update_failed: Option<String>,
    instance: Option<&mut crate::instance::Instance>,
) -> anyhow::Result<Option<crate::self_update::Ready>> {
    crate::vulkan::start_probe();
    let sign_ins = SignIns::new(WithFileFallback::new(
        Keychain,
        FileSecrets::new(paths::data_dir().join("sign-ins.json")),
    ));
    let rt = Runtime::new()?;
    let covers = Arc::new(Covers::new(paths::covers_dir(), rt.handle().clone()));
    let shared = Shared {
        rt,
        store: Arc::new(Mutex::new(open_store()?)),
        tokens: sign_ins.romm(),
        ra_tokens: sign_ins.retro_achievements(),
        covers,
        cores: Arc::new(Cores::new(paths::cores_dir())),
        http: reqwest::Client::builder()
            .user_agent(concat!("Romp/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()?,
    };
    let covers = shared.covers.clone();
    shared.rt.spawn_blocking(move || covers.maintain());
    let ui = AppWindow::new()?;
    let prefs =
        crate::prefs::Preferences::from_json(shared.store.lock().unwrap().get("prefs").as_deref());
    crate::i18n::apply(crate::i18n::pick(prefs.language));
    ui.global::<crate::Locale>().set_rtl(crate::i18n::rtl());
    ui.global::<crate::Palette>()
        .set_color_scheme(prefs.color_scheme());
    let placement = Placement::from_json(shared.store.lock().unwrap().get(WINDOW_KEY).as_deref());
    let sidebar = Sidebar::from_json(shared.store.lock().unwrap().get(SIDEBAR_KEY).as_deref());
    ui.set_sidebar_width(sidebar.width);
    ui.set_sidebar_collapsed(sidebar.collapsed);
    let controller = new_controller(&ui, shared, prefs);
    run_window(ui, controller, placement, game, update_failed, instance)
}

fn new_controller(
    ui: &AppWindow,
    shared: Shared,
    prefs: crate::prefs::Preferences,
) -> Rc<Controller> {
    let players = crate::players::Assignments::from_json(
        shared.store.lock().unwrap().get("players").as_deref(),
    );
    let last_view = LastView::from_json(shared.store.lock().unwrap().get(VIEW_KEY).as_deref());
    let mappings = crate::mapping::Mappings::from_json(
        shared.store.lock().unwrap().get("mappings").as_deref(),
    );
    Rc::new(Controller {
        library_session: Cell::default(),
        account: Cell::default(),
        closing: Cell::default(),
        shared,
        ui: ui.as_weak(),
        pairing: RefCell::default(),
        client: RefCell::new(None),
        library: RefCell::default(),
        sync_generation: Cell::new(0),
        sync_cancel: RefCell::default(),
        game: RefCell::new(None),
        downloading: RefCell::new(None),
        device_socket: RefCell::new(None),
        installs: RefCell::default(),
        install_awaiting_sync: RefCell::new(None),
        install_card_rom: Cell::new(None),
        install_card_timer: RefCell::new(None),
        game_statuses: RefCell::new(HashMap::new()),
        preparing: Cell::new(false),
        download_fraction: Cell::new(0.0),
        pending_launch: RefCell::new(None),
        outside_saves: RefCell::new(None),
        lost_ports: RefCell::default(),
        other_save: RefCell::new(None),
        history: RefCell::new(None),
        history_generation: Cell::new(0),
        playing: RefCell::new(None),
        syncs: RefCell::default(),
        quitting: Cell::new(false),
        save_retry: Timer::default(),
        game_retry: Cell::new(None),
        start_notice: RefCell::default(),
        play_note: RefCell::default(),
        played_slot: Cell::new(None),
        opengl_trial: Cell::new(None),
        opengl_trying: Cell::new(None),
        graphics_notice: RefCell::new(None),
        library_folder_refused: Cell::new(false),
        install_run: Cell::new(false),
        install_starting: Cell::new(false),
        dosbox_firmware_checked: Cell::new(false),
        choosing_library_folder: Cell::new(false),
        choosing_pico8: Cell::new(false),
        downloaded_choice: Cell::new(false),
        icon_requests: RefCell::default(),
        badges: RefCell::default(),
        sharpen_timer: Timer::default(),
        running: RefCell::new(None),
        session: RefCell::new(None),
        notifications: RefCell::default(),
        notifications_timer: RefCell::new(None),
        ra_hash: RefCell::new(None),
        requested_slot: Cell::new(None),
        offline: Cell::new(false),
        offline_retry: RefCell::new(None),
        channels: Cell::new(None),
        asking_channels: Cell::new(false),
        selected: RefCell::new("all".into()),
        surprise_last: Cell::new(None),
        platform_filter: RefCell::default(),
        sidebar_names: RefCell::default(),
        expanded: RefCell::new(
            ["platforms", "collections"]
                .into_iter()
                .map(String::from)
                .collect(),
        ),
        dialog: RefCell::new(None),
        gamepads: Rc::new(RefCell::new(crate::gamepads::Gamepads::new())),
        players: Rc::new(RefCell::new(players)),
        settings_timer: RefCell::new(None),
        prefs: Cell::new(prefs),
        mappings: Rc::new(RefCell::new(mappings)),
        game_mappings: RefCell::new(None),
        remap_device: RefCell::new(None),
        remap_waiting: Cell::new(None),
        menu_combo_capture: RefCell::default(),
        remap_console: RefCell::new(None),
        remap_consoles: RefCell::new(Vec::new()),
        remap_console_query: RefCell::new(String::new()),
        nav_card: Cell::new(None),
        nav_repeat: RefCell::default(),
        pad_hints: RefCell::default(),
        nav_timer: RefCell::new(None),
        restore_view: RefCell::new(last_view),
        linked_game: Cell::new(None),
        pending_top: Cell::new(None),
        update_dismissed: Cell::new(false),
        update_asked: Cell::new(false),
        update_checking: Cell::new(false),
        update_install: crate::self_update::here(),
        update_working: Cell::new(false),
        update_failed: RefCell::new(None),
        restart_into: RefCell::new(None),
    })
}

fn run_window(
    ui: AppWindow,
    controller: Rc<Controller>,
    placement: Option<Placement>,
    game: Option<i64>,
    update_failed: Option<String>,
    instance: Option<&mut crate::instance::Instance>,
) -> anyhow::Result<Option<crate::self_update::Ready>> {
    ui.set_rows(ModelRc::from(controller.library.borrow().rows.clone()));
    CONTROLLER.with(|c| *c.borrow_mut() = Some(controller.clone()));
    controller.wire(&ui);
    #[cfg(windows)]
    links::configure_link_app(
        &ui,
        controller.shared.store.clone(),
        crate::url_scheme::windows::register(),
        crate::url_scheme::windows::choose,
    );
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_about_licenses(ModelRc::new(VecModel::from(
        crate::licenses::notices()
            .into_iter()
            .map(|n| crate::LicenseRow {
                name: n.name.into(),
                license: n.license.into(),
                url: n.url.into(),
            })
            .collect::<Vec<_>>(),
    )));
    crate::dock::route_links(|link| {
        if let Some(id) = crate::url_scheme::game_in(&link) {
            on_ui(move |c| c.reopen(Some(id)));
        }
    });
    if let Some(instance) = instance {
        instance.on_visit(|visit| on_ui(move |c| c.take_visit(visit)));
    }
    controller.start_navigation();
    controller.say_update_undone(update_failed);
    if let Some(id) = game {
        controller.reopen(Some(id));
    }
    controller.start();
    crate::scale::set_factor(controller.prefs.get().scale_factor());
    if let Some(p) = placement {
        p.apply(ui.window());
    }
    ui.window().on_close_requested(|| {
        let mut may_quit = true;
        with_controller(|c| may_quit = c.may_quit());
        if !may_quit {
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        with_controller(|c| c.save_session());
        slint::CloseRequestResponse::HideWindow
    });
    fn quit_asked() -> bool {
        let mut quits = true;
        with_controller(|c| {
            quits = c.may_quit();
            if quits {
                c.save_session();
            }
        });
        quits
    }
    ui.on_quit_now(|| {
        let _ = slint::quit_event_loop();
    });
    let weak = ui.as_weak();
    let shown = Rc::new(Cell::new(false));
    let window_shown = shown.clone();
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(ui) = weak.upgrade() else { return };
        crate::dock::set_icon();
        crate::dock::route_quit(quit_asked);
        match ui.show() {
            Ok(()) => {
                crate::scale::track(&ui);
                window_shown.set(true);
                slint::Timer::single_shot(OPEN_FOR, || with_controller(|c| c.update_started()));
            }
            Err(e) => {
                tracing::error!("could not open the window: {e}");
                let _ = slint::quit_event_loop();
            }
        }
    });
    slint::run_event_loop()?;
    controller.save_session();
    ui.hide()?;
    let wait = controller.stop_running();
    CONTROLLER.with(|c| c.borrow_mut().take());
    let restart = controller.restart_into.take();
    if let (true, Some(install)) = (shown.get(), &controller.update_install) {
        crate::self_update::started(install);
    }
    drop(controller);
    drop(ui);
    if let Some(wait) = wait {
        wait.wait();
    }
    Ok(restart)
}

impl Controller {
    fn ui(&self) -> Option<AppWindow> {
        self.ui.upgrade()
    }

    fn wire(&self, ui: &AppWindow) {
        ui.on_connect(|| with_controller(|c| c.connect()));
        ui.on_copy_link(|| with_controller(|c| c.copy_link()));
        ui.on_open_link(|| with_controller(|c| c.open_link()));
        ui.on_open_url(|url| {
            if let Err(e) = open::that(url.as_str()) {
                tracing::warn!("opening {url}: {e}");
            }
        });
        ui.on_cancel_pairing(|| with_controller(|c| c.cancel_pairing()));
        ui.on_retry_pairing(|| with_controller(|c| c.connect()));
        ui.on_sign_out(|| with_controller(|c| c.sign_out()));
        ui.on_update_download(|| with_controller(|c| c.download_update()));
        ui.on_update_install(|| with_controller(|c| c.install_update()));
        ui.on_update_notes(|| with_controller(|c| c.show_update_notes()));
        ui.on_update_check(|| with_controller(|c| c.check_updates_now()));
        ui.on_update_skip(|| with_controller(|c| c.skip_update()));
        ui.on_update_dismiss(|| with_controller(|c| c.dismiss_update()));
        ui.on_open_settings(|| with_controller(|c| c.open_settings()));
        ui.on_settings_section_changed(|i| with_controller(|c| c.settings_section_changed(i)));
        ui.on_console_option_changed(|key, index| {
            with_controller(|c| c.console_option_changed(key.to_string(), index));
        });
        ui.on_look_setting_changed(|platform, row, index| {
            with_controller(|c| c.look_setting_changed(platform.to_string(), row, index));
        });
        ui.on_assign_player(|key, player| {
            with_controller(|c| c.assign_player(key.to_string(), player));
        });
        ui.on_clear_images(|| with_controller(|c| c.clear_images()));
        ui.on_set_library_folder(|folder| {
            let folder = folder.trim().to_string();
            with_controller(move |c| {
                c.set_library_folder((!folder.is_empty()).then(|| Path::new(&folder)));
            });
        });
        ui.on_choose_library_folder(|| with_controller(|c| c.choose_library_folder()));
        ui.on_clear_library_folder(|| with_controller(|c| c.set_library_folder(None)));
        ui.on_set_pico8_program(|program| {
            let program = program.trim().to_string();
            with_controller(move |c| {
                c.set_pico8_program((!program.is_empty()).then(|| Path::new(&program)));
            });
        });
        ui.on_choose_pico8_program(|| with_controller(|c| c.choose_pico8_program()));
        ui.on_clear_pico8_program(|| with_controller(|c| c.set_pico8_program(None)));
        ui.on_pico8_emulator_changed(|index| with_controller(|c| c.set_plays_in_pico8(index == 1)));
        ui.on_prefs_changed(|| with_controller(|c| c.prefs_changed()));
        ui.on_controller_options_changed(|| with_controller(|c| c.controller_options_changed()));
        ui.on_customize(|device| with_controller(|c| c.customize(device.to_string())));
        ui.on_remap_pick(|i| with_controller(|c| c.remap_pick(i)));
        ui.on_remap_key(|text, m| {
            let mods = crate::mapping::Mods {
                ctrl: m.control,
                alt: m.alt,
                shift: m.shift,
                meta: m.meta,
            };
            with_controller(|c| c.remap_key(text.to_string(), mods));
        });
        ui.on_remap_reset(|| with_controller(|c| c.remap_reset()));
        ui.on_remap_labels_chosen(|i| with_controller(|c| c.remap_labels_chosen(i)));
        ui.on_remap_console_chosen(|i| with_controller(|c| c.remap_console_chosen(i)));
        ui.on_remap_console_search(|q| with_controller(|c| c.remap_console_search(q.to_string())));
        ui.on_remap_close(|| with_controller(|c| c.remap_close()));
        ui.on_show_folder(|| with_controller(|c| c.show_folder()));
        ui.on_show_log(|| with_controller(|c| c.show_log()));
        ui.on_open_whats_new(|| with_controller(|c| c.show_whats_new()));
        ui.on_open_changelog(|| with_controller(|c| c.show_changelog()));
        ui.on_whats_new_after_updates_toggled(|on| {
            with_controller(|c| c.set_whats_new_after_updates(on));
        });
        ui.on_copy_log(|| with_controller(|c| c.copy_log()));
        ui.on_select(|key| {
            with_controller(|c| {
                c.select(key.to_string());
                c.leave_page();
            });
        });
        ui.on_toggle_section(|key| with_controller(|c| c.toggle_section(key.to_string())));
        ui.on_new_collection(|| with_controller(|c| c.new_collection(None)));
        ui.on_rename_collection(|key| with_controller(|c| c.rename_collection(key.to_string())));
        ui.on_delete_collection(|key| with_controller(|c| c.delete_collection(key.to_string())));
        ui.on_toggle_favorite(|| with_controller(|c| c.toggle_favorite()));
        ui.on_toggle_membership(|key, on| {
            with_controller(|c| c.toggle_membership(key.to_string(), on));
        });
        ui.on_new_collection_with_game(|| {
            with_controller(|c| c.new_collection(c.current_game_id()));
        });
        ui.on_toggle_status(|index, on| {
            if let Ok(index) = usize::try_from(index) {
                with_controller(|c| c.toggle_status(index, on));
            }
        });
        ui.on_choose_game_version(|index| {
            if let Ok(index) = usize::try_from(index) {
                with_controller(|c| c.choose_version(index));
            }
        });
        ui.on_choose_game_file(|index| {
            if let Ok(index) = usize::try_from(index) {
                with_controller(|c| c.choose_file(index));
            }
        });
        ui.on_dialog_accepted(|value| with_controller(|c| c.dialog_accepted(value.to_string())));
        ui.on_dialog_cancelled(|| with_controller(|c| c.close_dialog()));
        ui.on_search_edited(|text| with_controller(|c| c.set_search(text.to_string())));
        ui.on_platform_filter_edited(|text| {
            with_controller(|c| c.set_platform_filter(text.to_string()));
        });
        ui.on_sort_changed(|index| with_controller(|c| c.set_sort(SortOrder::from_index(index))));
        ui.on_players_changed(|index| {
            with_controller(|c| {
                c.library.borrow_mut().filter.min_players = match index {
                    1 => 2,
                    2 => 4,
                    _ => 0,
                };
                c.reload_games();
                if let Some(ui) = c.ui() {
                    ui.set_grid_scroll(0.0);
                }
            });
        });
        ui.on_grid_changed(|n, width| with_controller(|c| c.set_grid(n, width)));
        ui.on_scale_changed(|| with_controller(|c| c.scale_changed()));
        ui.on_row_shown(|i| with_controller(|c| c.row_shown(i.max(0) as usize)));
        ui.on_refresh(|| with_controller(|c| c.sync()));
        ui.on_surprise_me(|| with_controller(|c| c.surprise()));
        ui.on_open_game(|id| with_controller(|c| c.open_game(i64::from(id))));
        ui.on_back_to_library(|| with_controller(|c| c.back_to_library()));
        crate::mouse::on_back_button(|id| with_controller(|c| c.mouse_back(id)));
        crate::mouse::on_exit(|| with_controller(|c| c.save_session()));
        ui.on_download_game(|| with_controller(|c| c.download_game()));
        ui.on_cancel_download(|| with_controller(|c| c.cancel_download()));
        ui.on_play_game(|| with_controller(|c| c.play_game()));
        ui.on_play_game_installing(|| with_controller(|c| c.play_game_installing()));
        ui.on_delete_game(|| with_controller(|c| c.delete_game()));
        ui.on_keep_local_save(|| with_controller(|c| c.keep_save(crate::saves::Keep::Local)));
        ui.on_keep_server_save(|| with_controller(|c| c.keep_save(crate::saves::Keep::Server)));
        ui.on_pair_again(|| with_controller(|c| c.pair_again()));
        ui.on_ra_sign_in(|user, password| {
            with_controller(|c| c.ra_sign_in(user.to_string(), password.to_string()));
        });
        ui.on_ra_sign_out(|| with_controller(|c| c.ra_sign_out()));
        ui.on_ra_hardcore_changed(|| with_controller(|c| c.ra_hardcore_changed()));
        ui.on_show_all_achievements(|| with_controller(|c| c.show_all_achievements()));
        ui.on_play_slot(|slot| with_controller(|c| c.play_slot(slot)));
        ui.on_delete_slot(|slot| with_controller(|c| c.delete_slot(slot)));
        ui.on_use_other_save(|| with_controller(|c| c.use_other_save()));
        ui.on_choose_playthrough(|index| with_controller(|c| c.choose_playthrough(index)));
        ui.on_create_playthrough(|name| with_controller(|c| c.create_playthrough(name.trim())));
        ui.on_choose_patch(|index| with_controller(|c| c.choose_patch(index)));
        ui.on_restore_snapshot(|id| with_controller(|c| c.ask_restore_snapshot(id)));
        ui.on_pin_snapshot(|id, pinned| with_controller(|c| c.pin_snapshot(id, pinned)));
        ui.on_downloaded_only_toggled(|on| with_controller(|c| c.set_downloaded_only(on)));
        ui.on_open_notifications(|| with_controller(|c| c.open_notifications()));
        ui.on_dismiss_notification(|id| {
            with_controller(|c| c.dismiss_notification(i64::from(id)));
        });
        ui.on_dismiss_all_notifications(|| with_controller(|c| c.dismiss_all_notifications()));
        ui.on_clear_filters(|| {
            with_controller(|c| {
                c.clear_filters();
                c.leave_page();
            });
        });
        ui.on_install_card_open(|| with_controller(|c| c.install_card_open()));
        ui.on_install_card_play(|| with_controller(|c| c.install_card_play()));
        ui.on_install_card_cancel(|| with_controller(|c| c.cancel_install_card()));
        ui.on_install_card_dismiss(|| with_controller(|c| c.hide_install_card()));
    }

    fn start(&self) {
        self.start_with(Client::new);
    }

    fn start_with(&self, connect: impl FnOnce(url::Url) -> Client) {
        let (server, stored, key) = {
            let store = self.shared.store.lock().unwrap();
            let server = store.server();
            let key = server.as_deref().map(|s| store.token_key(s));
            (server, store.account(), key)
        };
        let token = key.and_then(|key| self.shared.tokens.load(&key));
        self.save_retry.start(TimerMode::Repeated, SAVE_RETRY, || {
            with_controller(|c| {
                if !c.offline.get() {
                    c.sync_pending();
                }
            });
        });
        self.send_pending_unlocks();
        self.check_for_updates();
        self.start_notifications();
        match (server.as_deref().map(url::Url::parse), token) {
            (Some(Ok(base)), Some(token)) => {
                let who = stored.unwrap_or_else(|| {
                    let store = self.shared.store.lock().unwrap();
                    let who = SignIn::stored(base.as_str());
                    store.set_account(base.as_str(), who);
                    who
                });
                self.account.set(Some(who));
                if let Some(player) = who.player {
                    self.confirm_account(base.as_str(), player);
                }
                self.enter_library(connect(base).with_token(token));
            }
            _ => {
                if let Some(ui) = self.ui() {
                    ui.set_first_run(server.is_none());
                    ui.set_screen(if server.is_none() {
                        SCREEN_WELCOME
                    } else {
                        SCREEN_CONNECT
                    });
                    let shown = server.unwrap_or_default();
                    ui.set_server_url(shown.trim_end_matches('/').into());
                    self.check_keychain();
                }
            }
        }
    }

    /// Asked off the UI thread: with no keychain service running, the answer can take a while.
    fn check_keychain(&self) {
        let tokens = self.shared.tokens.clone();
        self.shared.rt.spawn(async move {
            let available = tokio::task::spawn_blocking(move || tokens.keychain_available())
                .await
                .unwrap_or(true);
            on_ui(move |c| {
                if let Some(ui) = c.ui() {
                    ui.set_keychain_missing(!available);
                }
            });
        });
    }

    fn connect(&self) {
        let Some(ui) = self.ui() else { return };
        let address = match server_address(&ui.get_server_url()) {
            Ok(address) => address,
            Err(e) => return ui.set_connect_error(e.into()),
        };
        ui.set_connect_error("".into());
        ui.set_busy(true);
        let store = self.shared.store.clone();
        self.shared.rt.spawn(async move {
            let result = begin_pairing(address, &store).await;
            on_ui(move |c| c.pairing_started(result));
        });
    }

    fn pairing_started(&self, result: Result<(Client, DeviceAuth), String>) {
        let Some(ui) = self.ui() else { return };
        ui.set_busy(false);
        let (client, auth) = match result {
            Ok(ok) => ok,
            Err(e) => {
                ui.set_connect_error(e.into());
                ui.set_screen(SCREEN_CONNECT);
                return;
            }
        };
        let link = client.url(&auth.verification_path_complete).to_string();
        if let Ok((pixels, side)) = qr::qr_pixels(&link, 8) {
            ui.set_qr(Image::from_rgba8(
                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&pixels, side, side),
            ));
        }
        ui.set_pair_link(link.into());
        ui.set_user_code(auth.user_code.clone().into());
        ui.set_seconds_left(auth.expires_in as i32);
        ui.set_pair_status("".into());
        ui.set_pair_failed(false);
        ui.set_screen(SCREEN_PAIRING);

        let countdown = Timer::default();
        let weak = self.ui.clone();
        countdown.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_seconds_left((ui.get_seconds_left() - 1).max(0));
            }
        });

        let task = self.shared.rt.spawn(poll_until_done(client.clone(), auth));
        let mut pairing = self.pairing.borrow_mut();
        if let Some(old) = pairing.task.take() {
            old.abort();
        }
        *pairing = Pairing {
            client: Some(client),
            task: Some(task.abort_handle()),
            countdown: Some(countdown),
        };
    }

    fn confirm_account(&self, server: &str, player: Account) {
        if let Err(e) = self.identify(server, player, None) {
            tracing::warn!("recording save ownership: {e}");
        }
    }

    fn identify(&self, server: &str, player: Account, answer: Option<i64>) -> std::io::Result<()> {
        let Some(who) = self.account() else {
            return Ok(());
        };
        let sync = self.sync_store();
        let confirmed = who.claim(&paths::data_dir(), server, player, answer, &sync)?;
        if confirmed != who {
            self.account.set(Some(confirmed));
        }
        Ok(())
    }

    pub(crate) fn account(&self) -> Option<SignIn> {
        self.account.get()
    }

    pub(crate) fn save_dir(&self, rom_id: i64) -> PathBuf {
        let data = paths::data_dir();
        match self.account().filter(|who| who.personal()) {
            Some(who) => who.saves(&data).join(rom_id.to_string()),
            None => paths::game_save_dir(&data, &self.server(), rom_id),
        }
    }

    pub(crate) fn knows_saves(&self) -> bool {
        self.account().is_some()
    }

    fn finish_sign_in(
        &self,
        client: Client,
        token: String,
        scopes: Vec<String>,
        user: Result<User, Error>,
    ) -> Result<(), String> {
        let account = match user {
            Err(Error::Status(403)) => return Err(tr!("Allow the me.read permission on RomM and pair again.")),
            result => result.ok().as_ref().and_then(Account::from_user)
                .ok_or_else(|| tr!("RomP couldn't confirm your account. Check the connection to RomM and try again."))?,
        };
        let server = client.base().to_string();
        let who = SignIn::pair(&paths::data_dir(), &server, account)
            .map_err(|e| tr!("RomP couldn't open the save ownership file. {e}", e))?;
        let key = account.token_key(&server);
        self.shared.tokens.save(&key, &token)?;
        self.stop_sync();
        let old_key = self
            .account()
            .map(|_| self.shared.store.lock().unwrap().token_key(&self.server()));
        {
            let mut store = self.shared.store.lock().unwrap();
            store.sign_in(&server, who);
            self.dosbox_firmware_checked.set(false);
            store.set("scopes", &scopes.join(" "));
            crate::saves::queue_saves(&mut store, &who.saves(&paths::data_dir()));
        }
        if let Some(old) = old_key.filter(|old| *old != key) {
            self.shared.tokens.delete(&old);
        }
        self.account.set(Some(who));
        self.enter_library(client.with_token(token));
        Ok(())
    }

    fn pairing_finished(&self, outcome: PollOutcome, user: Result<User, Error>) {
        let Some(ui) = self.ui() else { return };
        let client = {
            let mut pairing = self.pairing.borrow_mut();
            pairing.countdown = None;
            pairing.task = None;
            pairing.client.take()
        };
        let message = match (outcome, client) {
            (PollOutcome::Approved { token, scopes }, Some(client)) => {
                match self.finish_sign_in(client, token, scopes, user) {
                    Ok(()) => return,
                    Err(message) => message,
                }
            }
            (PollOutcome::Denied, _) => tr!("The request was declined."),
            _ => tr!("The code expired."),
        };
        ui.set_pair_failed(true);
        ui.set_pair_status(message.into());
    }

    fn copy_link(&self) {
        if let Some(ui) = self.ui() {
            if let Ok(mut clipboard) = arboard::Clipboard::new() {
                let _ = clipboard.set_text(ui.get_pair_link().to_string());
            }
        }
    }

    fn open_link(&self) {
        if let Some(ui) = self.ui() {
            let _ = open::that_detached(ui.get_pair_link().as_str());
        }
    }

    fn cancel_pairing(&self) {
        let mut pairing = self.pairing.borrow_mut();
        if let Some(task) = pairing.task.take() {
            task.abort();
        }
        *pairing = Pairing::default();
        if let Some(ui) = self.ui() {
            ui.set_screen(SCREEN_CONNECT);
        }
    }

    fn forget_game_page(&self) {
        self.library_session
            .set(LibrarySession(self.library_session.get().0 + 1));
        self.cancel_download();
        self.downloading.borrow_mut().take();
        self.installs.borrow_mut().abandon();
        self.hide_install_card();
        self.preparing.set(false);
        self.clear_conflict();
        self.game.borrow_mut().take();
        self.shared.covers.showing_page(HashSet::new());
        self.badges.borrow_mut().clear();
        self.icon_requests.borrow_mut().clear();
        self.playing.borrow_mut().take();
        self.close_dialog();
        self.game_retry.take();
        self.start_notice.take();
        self.play_note.take();
        self.game_statuses.borrow_mut().clear();
    }

    fn enter_library(&self, client: Client) {
        self.forget_game_page();
        // A socket opened with the previous token would be refused once that token is revoked.
        self.close_installs();
        if let Some(ui) = self.ui() {
            ui.set_server_label(client.base().host_str().unwrap_or_default().into());
            ui.set_save_account_note(self.account_note(client.base().as_str()).into());
        }
        self.library
            .borrow_mut()
            .enter_server(&self.shared.covers, client.base().as_str());
        *self.client.borrow_mut() = Some(client.clone());
        self.channels.set(None);
        self.forget_history();
        self.set_offline(false);
        let restore = self.restore_view.borrow_mut().take();
        let selected = restore
            .as_ref()
            .map_or_else(|| "all".to_string(), |v| v.selected.clone());
        let sort = self
            .shared
            .store
            .lock()
            .unwrap()
            .get(SORT_KEY)
            .and_then(|s| s.parse().ok())
            .map_or_else(SortOrder::default, SortOrder::from_index);
        self.library.borrow_mut().filter = GameFilter {
            scope: collections::scope_for(&selected),
            sort,
            ..GameFilter::default()
        };
        if let Some(ui) = self.ui() {
            ui.set_sort_index(sort.index());
            ui.set_players_index(0);
        }
        *self.selected.borrow_mut() = selected.clone();
        self.apply_download_filter();
        if let Some(ui) = self.ui() {
            ui.set_selected_key(selected.into());
            ui.set_search("".into());
            ui.set_screen(SCREEN_LIBRARY);
        }
        self.reload_sidebar();
        self.reload_games();
        if let Some(top) = restore.as_ref().and_then(|v| v.top_game) {
            self.pending_top
                .set(Some((top, Instant::now() + RESTORE_SCROLL_FOR)));
            self.scroll_to_game(top);
        }
        if self.linked_game.get().is_none() {
            if let Some(id) = restore.and_then(|v| v.game) {
                self.open_game(id);
            }
            self.show_whats_new_if_due();
        }
        self.sync();
        self.show_linked_game(links::Refresh::Pending);
        self.ask_identity(client);
    }

    fn ask_identity(&self, client: Client) {
        let library_session = self.library_session.get();
        self.shared.rt.spawn(async move {
            let me = client.me().await;
            library_session.on_ui(move |c| c.signed_in(me));
        });
    }

    fn save_session(&self) {
        let Some(ui) = self.ui() else { return };
        if let Some(game) = self.running.borrow().as_ref() {
            game.save_placements();
        }
        let observed = Observed::of(ui.window());
        let store = self.shared.store.lock().unwrap();
        let previous = Placement::from_json(store.get(WINDOW_KEY).as_deref());
        if let Some(placement) = Placement::update(previous, &observed) {
            store.set(WINDOW_KEY, &placement.to_json());
        }
        let sidebar = Sidebar {
            width: ui.get_sidebar_width(),
            collapsed: ui.get_sidebar_collapsed(),
        };
        store.set(SIDEBAR_KEY, &sidebar.to_json());
        if self.client.borrow().is_some() {
            let view = LastView {
                selected: self.selected.borrow().clone(),
                game: (ui.get_screen() == SCREEN_GAME)
                    .then(|| self.current_game_id())
                    .flatten(),
                top_game: self.top_visible_game(),
            };
            store.set(VIEW_KEY, &view.to_json());
        }
    }

    fn signed_in(&self, me: Result<User, Error>) {
        let Some(ui) = self.ui() else { return };
        match me {
            Ok(user) => {
                if let Some(user_id) = user.id {
                    if let Some(player) = Account::from_user(&user) {
                        self.confirm_account(&self.server(), player);
                    }
                    self.shared
                        .store
                        .lock()
                        .unwrap()
                        .set("romm_user_id", &user_id.to_string());
                }
                if let Some(ra) = user.ra_username.as_deref().filter(|n| !n.is_empty()) {
                    self.shared
                        .store
                        .lock()
                        .unwrap()
                        .set("romm_ra_username", ra);
                }
                let initial = user
                    .username
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_default();
                ui.set_user_initial(initial.into());
                self.load_avatar(&user);
                ui.set_user_label(user.username.into());
                if let Some(device) = user.current_device_id {
                    self.shared
                        .store
                        .lock()
                        .unwrap()
                        .set("device_uuid", &device);
                    self.sync_pending();
                }
            }
            Err(Error::Unauthorized) => self.needs_repair(),
            Err(_) => {}
        }
        self.update_pairing_prompt();
    }

    fn load_avatar(&self, user: &User) {
        let path = crate::avatar::cache_path(&paths::data_dir(), &self.server());
        if !user.has_avatar() {
            let _ = std::fs::remove_file(&path);
            if let Some(ui) = self.ui() {
                ui.set_has_user_avatar(false);
            }
            return;
        }
        let client = self.client.borrow().clone();
        let id = user.id;
        let offline = self.offline.get();
        self.shared.rt.spawn(async move {
            if let Some(picture) = std::fs::read(&path)
                .ok()
                .and_then(|b| crate::avatar::decode(&b))
            {
                on_ui(move |c| c.show_avatar(picture));
            }
            let (Some(client), Some(id)) = (client.filter(|_| !offline), id) else {
                return;
            };
            match client.avatar(id).await {
                Ok(bytes) => {
                    if let Some(picture) = crate::avatar::decode(&bytes) {
                        let _ = std::fs::write(&path, &bytes);
                        on_ui(move |c| c.show_avatar(picture));
                    }
                }
                Err(e) => tracing::warn!("fetching the profile picture: {e}"),
            }
        });
    }

    fn show_avatar(&self, picture: slint::SharedPixelBuffer<slint::Rgba8Pixel>) {
        if let Some(ui) = self.ui() {
            ui.set_user_avatar(Image::from_rgba8(picture));
            ui.set_has_user_avatar(true);
        }
    }

    fn needs_repair(&self) {
        let Some(ui) = self.ui() else { return };
        ui.set_connect_error(
            tr!("This device was signed out by the server. Pair it again to continue.").into(),
        );
        ui.set_screen(SCREEN_CONNECT);
    }

    fn stop_sync(&self) {
        self.sync_cancel.borrow().store(true, Ordering::SeqCst);
        self.sync_generation.set(self.sync_generation.get() + 1);
        if let Some(ui) = self.ui() {
            ui.set_syncing(false);
            ui.set_sync_status("".into());
        }
    }

    fn set_downloaded_only(&self, on: bool) {
        self.downloaded_choice.set(on);
        self.apply_download_filter();
        self.reload_sidebar();
        self.reload_games();
    }

    fn apply_download_filter(&self) {
        let offline = self.offline.get();
        let only = offline || self.downloaded_choice.get();
        self.library.borrow_mut().filter.downloaded_only = only;
        if let Some(ui) = self.ui() {
            ui.set_downloaded_only(only);
            ui.set_offline(offline);
        }
    }

    fn set_offline(&self, offline: bool) {
        let changed = self.offline.replace(offline) != offline;
        self.apply_download_filter();
        if !changed {
            return;
        }
        if offline {
            self.close_installs();
        }
        *self.offline_retry.borrow_mut() = offline.then(|| {
            let timer = Timer::default();
            timer.start(TimerMode::Repeated, OFFLINE_RETRY, || {
                with_controller(|c| c.sync());
            });
            timer
        });
        if self.game.borrow().is_some() {
            self.refresh_game_page(false);
        }
    }

    fn account_note(&self, server: &str) -> String {
        self.account()
            .filter(|who| who.personal())
            .and_then(|who| who.owner)
            .map(|owner| {
                tr!(
                    "You have a new save folder. Player {}’s saves are in saves/{}.",
                    owner.id,
                    paths::server_key(server)
                )
            })
            .unwrap_or_default()
    }

    fn sign_out(&self) {
        if self.outside_saves.borrow().as_ref().is_some_and(|game| {
            game.folder
                .as_ref()
                .is_some_and(|folder| folder.port.is_some())
        }) {
            if let Some(ui) = self.ui() {
                ui.set_save_account_note(tr!("Close the game before signing out.").into());
            }
            return;
        }
        self.close_installs();
        self.forget_game_page();
        // Its id means another game on another server.
        self.linked_game.set(None);
        self.stop_sync();
        self.set_offline(false);
        self.channels.set(None);
        self.forget_history();
        if let Some(client) = self.client.borrow_mut().take() {
            let key = self
                .shared
                .store
                .lock()
                .unwrap()
                .token_key(client.base().as_str());
            self.shared.tokens.delete(&key);
        }
        {
            let mut store = self.shared.store.lock().unwrap();
            store.clear_library();
            store.forget_account();
        }
        self.account.take();
        self.library.borrow_mut().loading.clear();
        self.library.borrow_mut().games.clear();
        self.rebuild_rows();
        self.reload_sidebar();
        if let Some(ui) = self.ui() {
            ui.set_link_notice("".into());
            ui.set_user_label("".into());
            ui.set_save_account_note("".into());
            ui.set_user_initial("".into());
            ui.set_has_user_avatar(false);
            ui.set_connect_error("".into());
            ui.set_sync_status("".into());
            ui.set_screen(SCREEN_CONNECT);
        }
    }

    fn set_sort(&self, sort: SortOrder) {
        self.library.borrow_mut().filter.sort = sort;
        self.shared
            .store
            .lock()
            .unwrap()
            .set(SORT_KEY, &sort.index().to_string());
        self.reload_games();
        if let Some(ui) = self.ui() {
            ui.set_grid_scroll(0.0);
        }
    }

    pub(super) fn record_play(&self, id: i64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        self.shared.store.lock().unwrap().mark_played(id, now);
        self.start_session(id);
        self.reload_sidebar();
        self.reload_games();
        let client = self.client.borrow().clone();
        if let Some(client) =
            client.filter(|_| !self.offline.get() && self.has_scope("roms.user.write"))
        {
            self.shared.rt.spawn(async move {
                if let Err(e) = client.mark_played(id).await {
                    tracing::warn!("marking {id} as played on the server: {e}");
                }
            });
        }
    }

    fn set_search(&self, text: String) {
        self.library.borrow_mut().filter.search = text;
        self.reload_games();
    }

    fn set_grid(&self, columns: i32, card_width: f32) {
        let columns = columns.max(1) as usize;
        if self.library.borrow().columns == columns {
            return self.set_card_width(card_width);
        }
        let pending = self
            .pending_top
            .get()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(id, _)| id);
        let anchor = pending.or_else(|| self.top_visible_game());
        {
            let mut lib = self.library.borrow_mut();
            lib.columns = columns;
            lib.card_width = card_width;
        }
        self.rebuild_rows();
        if let Some(id) = anchor {
            self.scroll_to_game(id);
        }
    }

    /// The cards grew or shrank with the window: the rows stay, and so does the place in them.
    fn set_card_width(&self, card_width: f32) {
        let Some(ui) = self.ui() else { return };
        let before = self.library.borrow().shelf_heights();
        if self.library.borrow().card_width == card_width {
            return;
        }
        self.library.borrow_mut().card_width = card_width;
        let offset = -ui.get_grid_scroll();
        let after = self.library.borrow().shelf_heights();
        let row = crate::grid::row_at(&before, offset);
        let spans = |row| {
            let was = crate::grid::row_span(&before, row)?;
            Some((was, crate::grid::row_span(&after, row)?))
        };
        if let Some(((was, was_end), (now, now_end))) = row.and_then(spans) {
            let part = (offset - was) / (was_end - was);
            ui.set_grid_scroll(-(now + part * (now_end - now)));
        }
        self.sharpen_soon();
    }

    fn top_visible_game(&self) -> Option<i64> {
        let ui = self.ui()?;
        let lib = self.library.borrow();
        let row = crate::grid::row_at(&lib.shelf_heights(), -ui.get_grid_scroll())?;
        lib.games.get(row * lib.columns.max(1)).map(|g| g.id)
    }

    fn scroll_to_game(&self, id: i64) {
        let Some(ui) = self.ui() else { return };
        let lib = self.library.borrow();
        let Some(index) = lib.games.iter().position(|g| g.id == id) else {
            return;
        };
        let row = index / lib.columns.max(1);
        if let Some((top, _)) = crate::grid::row_span(&lib.shelf_heights(), row) {
            ui.set_grid_scroll(-top);
        }
    }

    fn fetch_icons(&self, slugs: Vec<String>) {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        if slugs.is_empty() || self.offline.get() {
            return;
        }
        let covers = self.shared.covers.clone();
        let session = self.library_session.get();
        self.shared.rt.spawn(async move {
            let mut fetched = false;
            for slug in slugs {
                fetched |= covers.ensure_icon(&client, &slug).await.is_ok();
            }
            if fetched {
                session.on_ui(|c| {
                    c.reload_sidebar();
                    c.refresh_badges();
                });
            }
        });
    }

    fn reload_games(&self) {
        let filter = self.library.borrow().filter.clone();
        let games = self.shared.store.lock().unwrap().games(&filter);
        if self.library.borrow().games == games {
            self.update_heading();
            return;
        }
        if let Some(i) = self.nav_card.get() {
            self.nav_card
                .set((!games.is_empty()).then(|| i.min(games.len() - 1)));
        }
        self.library.borrow_mut().games = games;
        self.rebuild_rows();
        self.update_heading();
        if let Some((id, until)) = self.pending_top.get() {
            if Instant::now() < until {
                self.scroll_to_game(id);
            }
        }
    }

    pub(super) fn rebuild_rows(&self) {
        let focus = self.nav_card.get();
        let mut lib = self.library.borrow_mut();
        lib.covers.clear();
        lib.recent.clear();
        let server = self.server();
        self.shared.covers.grid(&server, HashSet::new());
        let total = lib.games.len();
        // A game in a library folder that can't be opened now is, for now, only on the server.
        let set = self.library_folder_set();
        let open = set.as_deref().is_some_and(Path::is_dir);
        let inside = |path: Option<&str>| match (&set, path) {
            (Some(folder), Some(path)) => crate::library::contains(folder, Path::new(path)),
            _ => false,
        };
        let shapes = self.prefs.get().cover_shapes();
        let rows: Vec<GameRow> = (0..row_count(total, lib.columns))
            .map(|r| {
                let range = row_range(r, total, lib.columns);
                let start = range.start;
                let mut cards: Vec<GameCard> = lib.games[range]
                    .iter()
                    .enumerate()
                    .map(|(j, g)| {
                        let mut card = GameCard {
                            id: g.id as i32,
                            title: g.title.clone().into(),
                            platform: g.platform.clone().into(),
                            downloaded: g.downloaded && (open || !inside(g.local_path.as_deref())),
                            in_library: open && inside(g.local_path.as_deref()),
                            focused: focus == Some(start + j),
                            favorite: g.favorite,
                            versions: g.versions as i32,
                            aspect: shapes.aspect(self.shared.covers.aspect(&server, g.id)),
                            ..GameCard::default()
                        };
                        if card_covers::item_source(g).is_none() {
                            self.badge(&g.platform_slug).stand_in(&mut card);
                        }
                        card
                    })
                    .collect();
                if crate::i18n::rtl() {
                    cards.reverse();
                }
                GameRow {
                    shelf: crate::details::shelf_height(cards.iter().map(|c| c.aspect)),
                    cards: ModelRc::new(VecModel::from(cards)),
                }
            })
            .collect();
        lib.shelves = rows.iter().map(|r| r.shelf).collect();
        lib.rows.set_vec(rows);
    }

    fn position_of(&self, id: i64) -> Option<(usize, usize)> {
        let lib = self.library.borrow();
        let index = lib.games.iter().position(|g| g.id == id)?;
        Some(lib.place(index))
    }

    fn set_card_focused(&self, id: i64, focused: bool) {
        self.change_game_card(id, |card| card.focused = focused);
    }

    fn sync(&self) {
        let Some(client) = self.client.borrow().clone() else {
            return;
        };
        let Some(ui) = self.ui() else { return };
        if ui.get_syncing() {
            return;
        }
        ui.set_syncing(true);
        ui.set_sync_status(tr!("Syncing…").into());
        let generation = self.sync_generation.get() + 1;
        self.sync_generation.set(generation);
        let cancel = Arc::new(AtomicBool::new(false));
        *self.sync_cancel.borrow_mut() = cancel.clone();
        let store = self.shared.store.clone();
        let collections = self.has_scope("collections.read");
        let statuses = self.has_scope("roms.user.read");
        self.shared.rt.spawn(async move {
            let result = sync_library(&client, &store, PAGE_SIZE, &cancel).await;
            if result.is_ok() && collections && !cancel.load(Ordering::SeqCst) {
                if let Err(e) = crate::collections::sync_collections(&client, &store).await {
                    tracing::warn!("syncing collections: {e}");
                }
            }
            if result.is_ok() && !cancel.load(Ordering::SeqCst) {
                if let Err(e) = crate::sync::sync_played(&client, &store, PAGE_SIZE, &cancel).await
                {
                    tracing::warn!("syncing recently played games: {e}");
                }
            }
            if result.is_ok() && statuses && !cancel.load(Ordering::SeqCst) {
                if let Err(e) =
                    crate::sync::sync_statuses(&client, &store, PAGE_SIZE, &cancel).await
                {
                    tracing::warn!("syncing play statuses: {e}");
                }
            }
            on_ui(move |c| c.sync_finished(generation, result));
        });
    }

    fn sync_finished(&self, generation: u64, result: Result<SyncReport, Error>) {
        if generation != self.sync_generation.get() {
            return;
        }
        let Some(ui) = self.ui() else { return };
        ui.set_syncing(false);
        let synced = result.is_ok();
        match result {
            Ok(_) => {
                if self.offline.get() || self.account().is_some_and(|who| who.player.is_none()) {
                    if let Some(client) = self.client.borrow().clone() {
                        self.ask_identity(client);
                    }
                }
                self.set_offline(false);
                ui.set_sync_status("".into());
                self.prune_covers();
                self.sync_pending();
                self.upload_play_sessions();
                self.upload_screenshots();
                self.send_pending_unlocks();
                self.refresh_recommendations();
                self.refresh_notifications();
                self.refresh_installs();
                self.pump_installs();
            }
            Err(Error::Cancelled) => return,
            Err(Error::Unauthorized) => return self.needs_repair(),
            Err(Error::Unreachable) => {
                self.set_offline(true);
                ui.set_sync_status(tr!("Offline: showing downloaded games").into());
            }
            Err(e) => ui.set_sync_status(tr!("Sync failed: {e}", e).into()),
        }
        self.reload_sidebar();
        self.reload_games();
        if let Some(id) = self.current_game_id() {
            self.refresh_status_controls(id);
        }
        self.show_linked_game(if synced {
            links::Refresh::Finished(generation)
        } else {
            links::Refresh::Failed
        });
    }
}

async fn begin_pairing(
    address: Address,
    store: &Mutex<Store>,
) -> Result<(Client, DeviceAuth), String> {
    let (device_id, name) = {
        let store = store.lock().unwrap();
        (identity::device_id(&store), identity::device_name())
    };
    let client = Client::new(address.base);
    let hb = client.hello().await.map_err(|e| {
        let error = match e {
            Hello::Untrusted => {
                return tr!(
                    "This computer doesn't trust the server's certificate. If the server signed it itself, add it to this computer's trusted certificates."
                )
            }
            Hello::Other(Error::Unreachable) => {
                tr!("Could not reach the server. Check the address and that RomM is running.")
            }
            Hello::Other(e) => tr!("That doesn't look like a RomM server ({e}).", e),
        };
        if address.https_assumed {
            let hint = tr!("RomP tried https. If your server has no https, type http:// in front of the address.");
            return format!("{error} {hint}");
        }
        error
    })?;
    check_version(&hb.system.version)?;
    match client.device_init(&device_id, &name).await {
        Ok(auth) => Ok((client, auth)),
        Err(Error::Status(404)) => Err(tr!(
            "This server does not support device sign-in. Update RomM to 5.0 or newer."
        )),
        Err(e) => Err(tr!("Could not start sign-in: {e}.", e)),
    }
}

async fn poll_until_done(client: Client, auth: DeviceAuth) {
    let mut poller = Poller::new(auth.interval, auth.expires_in, Instant::now());
    let mut wait = Duration::from_secs(auth.interval.max(1));
    loop {
        tokio::time::sleep(wait).await;
        let outcome = client
            .device_token(&auth.device_code)
            .await
            .unwrap_or(PollOutcome::Pending);
        match poller.next(&outcome, Instant::now()) {
            PollStep::Wait(next) => wait = next,
            PollStep::Done => {
                let outcome = match outcome {
                    PollOutcome::Pending | PollOutcome::SlowDown => PollOutcome::Expired,
                    o => o,
                };
                let user = match &outcome {
                    PollOutcome::Approved { token, .. } => {
                        let me = client.with_token(token.clone());
                        me.me().await
                    }
                    _ => Err(Error::Cancelled),
                };
                on_ui(move |c| c.pairing_finished(outcome, user));
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn review_pairing_again_allows_the_same_game_to_load() {
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        let mut library = Library::default();
        library.enter_server(&covers, "https://first.example/");
        covers.grid("https://first.example/", HashSet::from([7]));
        assert!(library.loading.insert(7));
        library.enter_server(&covers, "https://second.example/");
        assert!(!covers.wanted("https://first.example/", 7));
        assert!(
            library.loading.insert(7),
            "the first server still owns the request"
        );
    }

    #[tokio::test]
    async fn a_server_without_https_is_reached_only_with_http_in_front() {
        let server = MockServer::start().await;
        for (path, answer) in [
            (
                "/api/heartbeat",
                serde_json::json!({"SYSTEM": {"VERSION": "5.3.1"}}),
            ),
            (
                "/api/auth/device/init",
                serde_json::json!({
                    "device_code": "d", "user_code": "ABCD", "expires_in": 60, "interval": 5,
                    "verification_path": "/pair", "verification_path_complete": "/pair?c=ABCD"
                }),
            ),
        ] {
            Mock::given(matchers::path(path))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .mount(&server)
                .await;
        }
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let sign_in = |typed: String| begin_pairing(server_address(&typed).unwrap(), &store);
        let host = server.address().to_string();
        let error = sign_in(host.clone()).await.err().unwrap();
        assert!(error.contains("type http:// in front"), "{error}");
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "asked in clear text"
        );
        let (client, _) = sign_in(format!("http://{host}")).await.unwrap();
        assert_eq!(client.base().scheme(), "http");

        // With http typed there is nothing more to say than that it isn't there.
        let error = sign_in("http://127.0.0.1:9".into()).await.err().unwrap();
        assert!(!error.contains("https"), "{error}");
    }
}
