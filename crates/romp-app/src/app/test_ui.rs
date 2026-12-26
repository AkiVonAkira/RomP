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
    c.use_account(server, Some(ada), Past::Same);
}

/// Saves as RomP 0.25 left them, which say nowhere whose they are.
fn old_saves(server: &str) -> PathBuf {
    let game = paths::server_saves_dir(&paths::data_dir(), server).join("1");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join(crate::saves::SRAM_FILE), b"ada's").unwrap();
    game
}

fn pair(c: &Rc<Controller>, server: &str, user: Option<serde_json::Value>) {
    let client = Client::new(server.parse().unwrap());
    c.pairing.borrow_mut().client = Some(client);
    let approved = PollOutcome::Approved {
        token: "token".into(),
        scopes: vec!["devices.write".into()],
    };
    c.pairing_finished(approved, user.map(|u| serde_json::from_value(u).unwrap()));
}

const SERVER: &str = "http://localhost:9/";

#[test]
fn pairing_as_someone_else_after_an_update_never_sends_the_old_saves() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    c.shared.store.lock().unwrap().set("romm_user_id", "1");
    pair(
        &c,
        SERVER,
        Some(serde_json::json!({"id": 2, "username": "bo"})),
    );
    assert_ne!(c.save_dir(1), old);
    assert_eq!(c.shared.store.lock().unwrap().pending(), Vec::<i64>::new());
    c.sign_out();
    pair(
        &c,
        SERVER,
        Some(serde_json::json!({"id": 1, "username": "ada"})),
    );
    assert_eq!(c.save_dir(1), old);
    assert_eq!(c.shared.store.lock().unwrap().pending(), [1]);
}

#[test]
fn old_saves_no_one_can_be_named_for_stay_and_the_games_page_says_so() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    pair(&c, SERVER, None);
    assert!(!c.knows_saves(), "RomM hasn't said who this is");
    assert_eq!(c.shared.store.lock().unwrap().pending(), Vec::<i64>::new());
    let me = serde_json::json!({"id": 2, "username": "bo"});
    c.signed_in(Ok(serde_json::from_value(me).unwrap()));
    assert!(c.knows_saves());
    assert_ne!(c.save_dir(1), old);
    assert_eq!(c.shared.store.lock().unwrap().pending(), Vec::<i64>::new());
    two_games(&mut c.shared.store.lock().unwrap());
    c.open_game(1);
    let status = ui.get_game_status();
    assert!(status.contains(&*old.to_string_lossy()), "{status}");
    assert_eq!(
        std::fs::read(old.join(crate::saves::SRAM_FILE)).unwrap(),
        b"ada's"
    );
}

#[test]
fn an_update_keeps_the_saves_of_whoever_stays_signed_in_also_offline() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    c.shared.tokens.save(SERVER, "token").unwrap();
    {
        let store = c.shared.store.lock().unwrap();
        store.set("server", SERVER);
        store.set("romm_user_id", "1");
    }
    c.start();
    assert_eq!(c.save_dir(1), old);
    c.sign_out();
    pair(
        &c,
        SERVER,
        Some(serde_json::json!({"id": 2, "username": "bo"})),
    );
    assert_ne!(c.save_dir(1), old);
}

#[test]
fn an_id_kept_without_its_server_names_no_one_where_two_servers_saves_are() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_saves("http://other/");
    c.shared.store.lock().unwrap().set("romm_user_id", "1");
    let me = serde_json::json!({"id": 1, "username": "bo"});
    pair(&c, SERVER, Some(me));
    assert_ne!(c.save_dir(1), old);
    assert_eq!(c.shared.store.lock().unwrap().pending(), Vec::<i64>::new());
}
