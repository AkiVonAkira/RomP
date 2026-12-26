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
    let shared = Shared {
        rt: tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
        store: Arc::new(Mutex::new(store)),
        tokens: sign_ins.romm(),
        ra_tokens: sign_ins.retro_achievements(),
        covers: Arc::new(Covers::new(dir.path().join("covers"))),
        downloads: Arc::new(Semaphore::new(1)),
        cores: Arc::new(Cores::new(dir.path().join("cores"))),
        http: reqwest::Client::new(),
    };
    (new_controller(&ui, shared, Default::default()), ui, dir)
}

fn render(window: &MinimalSoftwareWindow, width: usize) -> Vec<slint::Rgb8Pixel> {
    window.set_size(slint::PhysicalSize::new(width as u32, 760));
    slint::platform::update_timers_and_animations();
    window.request_redraw();
    let mut pixels = vec![slint::Rgb8Pixel::default(); width * 760];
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
    let ada = Account {
        server: paths::server_key(server),
        id: 1,
        name: "ada".into(),
    };
    c.use_account(server, "token", Some(ada));
}

/// Saves as RomP 0.25 left them, which say nowhere whose they are.
fn old_saves(server: &str) -> PathBuf {
    let game = paths::server_saves_dir(&paths::data_dir(), server).join("1");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join(crate::saves::SRAM_FILE), b"old").unwrap();
    game
}

/// Settings as RomP 0.25 left them.
fn old_settings(c: &Controller, signed_in: bool, id: Option<&str>) {
    if signed_in {
        c.shared.tokens.save(SERVER, "old token").unwrap();
        c.shared.store.lock().unwrap().set("server", SERVER);
    }
    if let Some(id) = id {
        c.shared.store.lock().unwrap().set("romm_user_id", id);
    }
}

fn user(id: i64, name: &str) -> User {
    serde_json::from_value(serde_json::json!({"id": id, "username": name})).unwrap()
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
    c.pairing_finished(approved, user);
}

const SERVER: &str = "http://localhost:9/";

fn pending(c: &Controller) -> Vec<i64> {
    c.shared.store.lock().unwrap().pending()
}

/// The saves are where they were, none of them waits to be sent, and the game's page says so.
fn kept_apart(c: &Controller, ui: &AppWindow, old: &Path) {
    assert_ne!(c.save_dir(1), old);
    assert_eq!(pending(c), Vec::<i64>::new());
    assert_eq!(
        std::fs::read(old.join(crate::saves::SRAM_FILE)).unwrap(),
        b"old"
    );
    two_games(&mut c.shared.store.lock().unwrap());
    c.game_status(1, String::new());
    c.open_game(1);
    let status = ui.get_game_status();
    assert!(status.contains(&*old.to_string_lossy()), "{status}");
}

#[test]
fn an_ordinary_update_keeps_every_save_and_sends_none_again() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c, true, Some("1"));
    for _ in 0..2 {
        c.start();
        assert_eq!(c.save_dir(1), old);
        c.signed_in(Ok(user(1, "ada")));
        assert_eq!(c.save_dir(1), old);
        assert_eq!(pending(&c), Vec::<i64>::new());
    }
    c.sign_out();
    pair(&c, Some(user(2, "bo")));
    assert_ne!(c.save_dir(1), old);
    c.sign_out();
    pair(&c, Some(user(1, "ada")));
    assert_eq!(c.save_dir(1), old);
    assert_eq!(pending(&c), [1]);
}

#[test]
fn after_an_update_while_signed_out_only_the_last_account_gets_the_saves() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c, false, Some("1"));
    c.start();
    pair(&c, Some(user(2, "bo")));
    assert_ne!(c.save_dir(1), old);
    assert_eq!(pending(&c), Vec::<i64>::new());
    c.sign_out();
    pair(&c, Some(user(1, "ada")));
    assert_eq!(c.save_dir(1), old);
    assert_eq!(pending(&c), [1]);
}

#[test]
fn a_sign_in_romm_said_nothing_about_gets_no_old_saves_for_an_id_kept_from_another() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_saves("http://other/");
    old_settings(&c, false, Some("1"));
    c.start();
    pair(&c, None);
    assert!(!c.knows_saves());
    c.signed_in(Ok(user(1, "bo")));
    kept_apart(&c, &ui, &old);
}

#[test]
fn a_restart_before_romm_said_who_signed_in_gives_no_old_saves_away() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    c.start();
    pair(&c, None);
    c.start();
    assert!(!c.knows_saves());
    c.signed_in(Ok(user(2, "bo")));
    kept_apart(&c, &ui, &old);
}

#[test]
fn old_saves_no_one_can_be_named_for_stay_so_however_often_someone_signs_in() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    c.start();
    for (id, name) in [(2, "bo"), (2, "bo"), (1, "ada")] {
        pair(&c, Some(user(id, name)));
        c.signed_in(Ok(user(id, name)));
        kept_apart(&c, &ui, &old);
        c.sign_out();
    }
}

#[test]
fn switch_saves_go_to_no_one_where_two_servers_saves_are() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_saves("http://other/");
    let switch = paths::data_dir().join("lichii");
    std::fs::create_dir_all(switch.join("user")).unwrap();
    old_settings(&c, true, Some("1"));
    c.start();
    c.signed_in(Ok(user(1, "ada")));
    assert_eq!(c.save_dir(1), old);
    let home = outside::lichii_home(c.account().as_ref()).unwrap();
    assert_ne!(home.0, switch);
}

#[test]
fn old_saves_stay_apart_after_a_sign_out_before_romm_said_whose_they_are() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c, true, Some("1"));
    for _ in 0..2 {
        c.start();
        assert_eq!(c.save_dir(1), old, "offline");
    }
    c.sign_out();
    for (id, name) in [(2, "bo"), (1, "ada")] {
        pair(&c, Some(user(id, name)));
        kept_apart(&c, &ui, &old);
        c.sign_out();
    }
}
