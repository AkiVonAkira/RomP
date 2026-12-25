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

pub(super) fn controller() -> (Rc<Controller>, AppWindow, tempfile::TempDir) {
    display();
    let ui = AppWindow::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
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
    store.upsert_games(&[
        crate::romm::types::rom(1, 1, "First", ""),
        crate::romm::types::rom(2, 1, "Second", ""),
    ]);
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
