mod upgrade;
use super::*;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};

struct Display(Rc<MinimalSoftwareWindow>);

impl Platform for Display {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn display() -> Rc<MinimalSoftwareWindow> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Display(window.clone()))).unwrap();
    window
}

type OnUi = Box<dyn FnOnce(&Rc<Controller>)>;

thread_local! {
    static ON_UI: RefCell<std::collections::VecDeque<OnUi>> = const { RefCell::new(std::collections::VecDeque::new()) };
}

/// Tasks run on the test's own thread, so what they leave for the window waits here for `drive`.
pub(super) fn on_ui(f: impl FnOnce(&Rc<Controller>) + 'static) {
    ON_UI.with_borrow_mut(|waiting| waiting.push_back(Box::new(f)));
}

/// Runs the controller's background work, and what it does to the window, until `done`.
pub(super) fn drive(c: &Rc<Controller>, done: impl Fn(&Controller) -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !done(c) {
        assert!(
            Instant::now() < until,
            "the background work never got there"
        );
        c.shared
            .rt
            .block_on(async { tokio::time::sleep(Duration::from_millis(5)).await });
        while let Some(f) = ON_UI.with_borrow_mut(std::collections::VecDeque::pop_front) {
            f(c);
        }
    }
}

fn two_games(store: &mut Store) {
    store.upsert_games(&[
        crate::romm::types::rom(1, 1, "First", ""),
        crate::romm::types::rom(2, 1, "Second", ""),
    ]);
}

pub(super) fn controller() -> (Rc<Controller>, AppWindow, tempfile::TempDir) {
    display();
    controller_on_display()
}

fn controller_on_display() -> (Rc<Controller>, AppWindow, tempfile::TempDir) {
    let ui = AppWindow::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    paths::TEST_DATA.set(Some(dir.path().join("data")));
    let sign_ins = SignIns::new(FileSecrets::new(dir.path().join("sign-ins.json")));
    let mut store = Store::open_in_memory().unwrap();
    store.replace_platforms(&[crate::romm::types::Platform {
        id: 1,
        slug: "snes".into(),
        display_name: "SNES".into(),
        rom_count: 2,
        category: None,
        abbreviation: String::new(),
        alternative_names: Vec::new(),
        first_release_year: None,
    }]);
    two_games(&mut store);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let shared = Shared {
        covers: Arc::new(Covers::new(dir.path().join("covers"), rt.handle().clone())),
        rt,
        store: Arc::new(Mutex::new(store)),
        tokens: sign_ins.romm(),
        ra_tokens: sign_ins.retro_achievements(),
        cores: Arc::new(Cores::new(dir.path().join("cores"))),
        http: reqwest::Client::new(),
    };
    (new_controller(&ui, shared, Default::default()), ui, dir)
}

fn render(window: &MinimalSoftwareWindow, width: usize) -> Vec<slint::Rgb8Pixel> {
    render_at(window, width, 760)
}

fn render_at(window: &MinimalSoftwareWindow, width: usize, height: usize) -> Vec<slint::Rgb8Pixel> {
    window.set_size(slint::PhysicalSize::new(width as u32, height as u32));
    slint::platform::update_timers_and_animations();
    window.request_redraw();
    let mut pixels = vec![slint::Rgb8Pixel::default(); width * height];
    assert!(window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, width);
    }));
    pixels
}

#[test]
fn game_actions_wrap_above_the_status() {
    let window = display();
    let ui = AppWindow::new().unwrap();
    ui.set_screen(SCREEN_GAME);
    ui.set_sidebar_width(248.0);
    ui.set_game_title("Sample".into());
    ui.set_game_downloaded(true);
    ui.set_show_collections(true);
    ui.set_show_status(true);
    ui.set_game_status_label("Status…".into());
    ui.show().unwrap();
    let status_y = |width| {
        ui.set_game_status("Synced".into());
        let synced = render(&window, width);
        ui.set_game_status("Offline".into());
        let offline = render(&window, width);
        synced
            .iter()
            .zip(&offline)
            .position(|(a, b)| a != b)
            .expect("status must be visible")
            / width
    };
    let wide = status_y(1400);
    assert!(status_y(1000) > wide);
}

#[test]
fn settings_can_install_the_update_it_tells_about() {
    use slint::platform::{PointerEventButton, WindowEvent};
    let window = display();
    let ui = AppWindow::new().unwrap();
    ui.set_screen(SCREEN_SETTINGS);
    let installs = Rc::new(Cell::new(0));
    let pressed = installs.clone();
    ui.on_update_install(move || pressed.set(pressed.get() + 1));
    ui.show().unwrap();
    let (width, height) = (1100, 1600);
    render_at(&window, width, height);
    // Long enough for the page to have faded in.
    std::thread::sleep(Duration::from_millis(500));
    let before = render_at(&window, width, height);
    ui.set_update_version("99.0.0-kayzel.1".into());
    ui.set_update_in_place(true);
    let after = render_at(&window, width, height);
    let changed = before.iter().zip(&after).position(|(a, b)| a != b);
    let top = changed.expect("Settings must show the update") / width;
    let is_primary = |p: &slint::Rgb8Pixel| p.b > p.r.saturating_add(90);
    let (x, y) = (top..height - 20)
        .flat_map(|y| (0..width - 8).map(move |x| (x, y)))
        .find(|(x, y)| (*y..y + 20).all(|y| after[y * width + x..][..8].iter().all(is_primary)))
        .expect("Settings must have a button for the update");
    let position = slint::LogicalPosition::new(x as f32 + 4.0, y as f32 + 10.0);
    let button = PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    // A page that scrolls keeps a press for 100 ms, in case it is the start of a swipe.
    std::thread::sleep(Duration::from_millis(150));
    slint::platform::update_timers_and_animations();
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(installs.get(), 1);
}

#[test]
fn light_theme_hints_have_light_ink_on_the_dark_bar() {
    let window = display();
    let ui = AppWindow::new().unwrap();
    ui.global::<crate::Palette>()
        .set_color_scheme(slint::language::ColorScheme::Light);
    ui.set_screen(SCREEN_GAME);
    ui.set_pad_hints(ModelRc::new(VecModel::from(vec![crate::PadHint {
        keys: ModelRc::new(VecModel::from(vec![
            crate::PadKey {
                text: "A".into(),
                shape: "".into(),
            },
            crate::PadKey {
                text: "".into(),
                shape: "cross".into(),
            },
        ])),
        action: "Play".into(),
    }])));
    ui.show().unwrap();
    let width = 1100;
    let pixels = render(&window, width);
    let at = |x: usize, y: usize| pixels[y * width + x].r;
    let left = (width - 160..width - 16)
        .find(|&x| at(x, 733) < 80)
        .expect("dark hint bar");
    for mut columns in [
        left + 8..left + 28,
        left + 33..left + 53,
        left + 58..width - 24,
    ] {
        assert!(
            columns.any(|x| (726..741).any(|y| at(x, y) > 150)),
            "missing light badge, shape or action"
        );
    }
}

/// The account a test plays as, through the same steps as a real sign-in.
pub(super) fn signed_in_as_ada(c: &Controller, server: &str) {
    if c.client.borrow().is_none() {
        *c.client.borrow_mut() = Some(Client::new(server.parse().unwrap()));
    }
    let who = SignIn::pair(
        &paths::data_dir(),
        server,
        Account::from_user(&user(1, "ada")).unwrap(),
    )
    .unwrap();
    c.shared.store.lock().unwrap().set_account(server, who);
    c.account.set(Some(who));
}

/// Saves as RomP 0.25 left them, which say nowhere whose they are.
fn old_saves(server: &str) -> PathBuf {
    let game = paths::server_saves_dir(&paths::data_dir(), server).join("1");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join(crate::saves::SRAM_FILE), b"old").unwrap();
    game
}

/// Settings as RomP 0.25 left them.
fn old_settings(c: &Controller) {
    c.shared.tokens.save(SERVER, "old token").unwrap();
    c.shared.store.lock().unwrap().set("server", SERVER);
}

fn user(id: i64, name: &str) -> User {
    serde_json::from_value(
        serde_json::json!({"id": id, "username": name,"created_at":"2020-01-01T00:00:00.123456Z"}),
    )
    .unwrap()
}

/// A sign-in to `SERVER`, which gives each one a token of its own.
fn pair(c: &Rc<Controller>, user: Option<User>) {
    static TOKENS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let token = TOKENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    c.pairing.borrow_mut().client = Some(Client::new(SERVER.parse().unwrap()));
    let approved = PollOutcome::Approved {
        token: format!("token {token}"),
        scopes: vec!["devices.write".into()],
    };
    c.pairing_finished(approved, user.ok_or(Error::Unreachable));
}

const SERVER: &str = "http://localhost:9/";

#[test]
fn disk_full_stops_play_before_emulator_or_sync() {
    use crate::swap::fault;
    let (c, ui, dir) = controller();
    signed_in_as_ada(&c, SERVER);
    let rom = dir.path().join("Hack.smc");
    std::fs::write(&rom, b"fixture").unwrap();
    c.shared
        .store
        .lock()
        .unwrap()
        .set_local_path(1, rom.to_str());
    c.open_game(1);
    let choices = ["base.smc", "a/Hack.smc", "b/Hack.smc"].map(String::from);
    {
        let store = c.shared.store.lock().unwrap();
        store.set_file_choices(1, &choices);
        store.choose_file(1, &choices[2]);
    }
    let folder = crate::saves::variant_dir(&c.save_dir(1), "Hack");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("game.srm"), b"save").unwrap();
    fault::at(0, fault::Kind::DiskFull, || c.play_game());
    assert!(
        ui.get_game_status().contains("separate"),
        "{}",
        ui.get_game_status()
    );
    assert!(!c.preparing.get() && c.running.borrow().is_none() && c.syncs.borrow().is_empty());
}

#[test]
fn upgrade_offline_play_and_reconnect() {
    use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
    let (c, ui, _dir) = controller();
    let server = c.shared.rt.block_on(MockServer::start());
    let url = format!("{}/", server.uri());
    let old = old_saves(&url);
    c.shared.tokens.save(&url, "fixture").unwrap();
    c.shared.store.lock().unwrap().set("server", &url);
    c.start();
    assert!(c.knows_saves());
    assert_eq!(c.save_dir(1), old);
    c.shared
        .rt
        .block_on(async { tokio::time::sleep(Duration::from_millis(100)).await });
    c.shared.rt.block_on(
        Mock::given(path("/api/users/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":1,"username":"ada","created_at":"2020-01-01T00:00:00Z"}),
            ))
            .mount(&server),
    );
    c.sync_finished(c.sync_generation.get(), Ok(SyncReport::default()));
    drive(&c, |c| c.account().unwrap().player.is_some());
    c.open_game(1);
    assert!(!ui.get_save_conflict());
}

#[test]
fn upgrade_reconnect_asks_romm_for_identity() {
    use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};
    let (c, _ui, _dir) = controller();
    let server = c.shared.rt.block_on(MockServer::start());
    let url = format!("{}/", server.uri());
    c.shared.tokens.save(&url, "fixture").unwrap();
    let who = SignIn::stored(&url);
    c.shared.store.lock().unwrap().set_account(&url, who);
    c.account.set(Some(who));
    *c.client.borrow_mut() = Some(Client::new(url.parse().unwrap()).with_token("fixture".into()));
    c.shared.rt.block_on(
        Mock::given(path("/api/users/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":1,"username":"ada","created_at":"2020-01-01T00:00:00Z"}),
            ))
            .expect(1)
            .mount(&server),
    );
    c.set_offline(true);
    c.sync_finished(c.sync_generation.get(), Ok(SyncReport::default()));
    drive(&c, |c| c.account().unwrap().player.is_some());
    assert_eq!(c.account().unwrap().player.unwrap().id, 1);
}

#[cfg(unix)]
#[test]
fn upgrade_one_link_does_not_stop_a_stored_sign_in() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    let linked = old.with_file_name("2");
    std::fs::create_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(old.join("game.srm"), linked.join("game.srm")).unwrap();
    old_settings(&c);
    c.start();
    assert_eq!(c.save_dir(1), old);
    c.open_game(1);
    c.open_game(2);
    c.play_game();
    assert!(
        ui.get_game_status().contains("link"),
        "{}",
        ui.get_game_status()
    );
}

#[test]
fn pairing_switches_saves_and_releases_the_previous_players_cover_requests() {
    let (c, ui, _dir) = controller();
    let server = c.shared.rt.block_on(wiremock::MockServer::start());
    let url = format!("{}/", server.uri());
    signed_in_as_ada(&c, &url);
    let original = old_saves(&url);
    let switch = |id| {
        c.pairing.borrow_mut().client = Some(Client::new(url.parse().unwrap()));
        c.pairing_finished(
            PollOutcome::Approved {
                token: format!("fixture-{id}"),
                scopes: vec![],
            },
            Ok(user(id, "Player")),
        );
    };
    let cleared = || {
        assert!(!c.shared.covers.wanted(&url, 1));
        assert!(c.library.borrow().loading.is_empty());
        assert!(c.icon_requests.borrow().is_empty());
        assert!(c.badges.borrow().is_empty());
    };
    c.reload_games();
    c.library.borrow_mut().games.truncate(1);
    c.row_shown(0);
    assert!(c.shared.covers.wanted(&url, 1));
    assert!(c.library.borrow().loading.contains(&1));
    c.shared.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while ON_UI.with_borrow(std::collections::VecDeque::is_empty) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    });
    c.icon_requests.borrow_mut().insert("snes".into());
    c.badges
        .borrow_mut()
        .insert("snes".into(), Default::default());
    pair(&c, None);
    assert!(c.shared.covers.wanted(&url, 1));
    assert_eq!(c.save_dir(1), original);
    switch(2);
    cleared();
    assert_ne!(c.save_dir(1), original);
    assert!(!ui.get_save_account_note().is_empty());

    // A reply already waiting for the UI must not finish the new player's request.
    c.library.borrow_mut().loading.insert(1);
    c.shared.covers.grid(&url, HashSet::from([1]));
    while let Some(reply) = ON_UI.with_borrow_mut(std::collections::VecDeque::pop_front) {
        reply(&c);
    }
    assert!(c.library.borrow().loading.contains(&1));
    c.sign_out();
    cleared();
    assert!(c.account().is_none());
    assert!(ui.get_save_account_note().is_empty());
    switch(1);
    assert_eq!(c.save_dir(1), original);
    assert_eq!(std::fs::read(original.join("game.srm")).unwrap(), b"old");
}
