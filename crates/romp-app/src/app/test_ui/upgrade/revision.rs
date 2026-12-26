use super::*;
use crate::app::save_sync::{sync_queued, Synced};
use crate::saves::Keep;

pub(super) fn runner_save(c: &Controller, game: &GameSaves, bytes: &[u8]) {
    saves::begin_play(&mut c.shared.store.lock().unwrap(), game).unwrap();
    let path = game.sram_path();
    romp_runner::state::write_atomic(&path, bytes).unwrap();
    saves::end_play(game);
}

pub(super) fn copies(dir: &Path) -> Vec<Vec<u8>> {
    let mut files = Vec::new();
    crate::azahar_saves::files_in(&dir.join("backup"), &mut files).unwrap();
    files
        .into_iter()
        .filter(|p| p.ends_with("game.srm"))
        .map(|p| std::fs::read(p).unwrap())
        .collect()
}

#[test]
fn revision_1_a_second_pairing_keeps_unsent_runner_progress() {
    let (c, _ui, _dir) = controller();
    old_settings(&c);
    let game = first_game(old_saves(SERVER));
    c.start();
    c.signed_in(Err(Error::Unauthorized));
    pair(&c, Some(user(1, "Ann")));
    runner_save(&c, &game, b"Ann first");
    runner_save(&c, &game, b"Ann last");
    assert_eq!(copies(&game.dir), [b"old".to_vec()]);
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    let SramOutcome::Conflict(q) = sync_probe(&c, None) else {
        panic!("no question")
    };
    let client = c.client.borrow().clone().unwrap();
    c.shared
        .rt
        .block_on(saves::answer_save(
            &client,
            &c.sync_store(),
            "dev",
            &game,
            &q,
            Keep::Server,
        ))
        .unwrap();
    runner_save(&c, &game, b"Bo");
    assert!(copies(&game.dir).contains(&b"Ann last".to_vec()));
}

fn remote_save(bytes: &[u8]) -> serde_json::Value {
    json!({"id":4,"rom_id":1,"file_name":"First.srm","slot":"autosave",
        "updated_at":"2020-01-01T00:00:00Z","content_hash":saves::content_hash(bytes),"emulator":"snes9x"})
}

#[test]
fn revision_2_a_pc_clock_after_the_server_clock_does_not_make_a_conflict() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let game = first_game(old_saves(SERVER));
    c.shared.store.lock().unwrap().set_in_game_save_record(
        1,
        "",
        &saves::content_hash(b"server"),
        1_700_000_000,
    );
    c.shared.rt.block_on(async {
        let mock = MockServer::start().await;
        let client = Client::new(mock.uri().parse().unwrap());
        Mock::given(method("GET"))
            .and(path("/api/saves"))
            .respond_with(ResponseTemplate::new(200).set_body_json([remote_save(b"server")]))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/saves"))
            .respond_with(ResponseTemplate::new(200).set_body_json(remote_save(b"old")))
            .expect(1)
            .mount(&mock)
            .await;
        assert_eq!(
            saves::sync_sram(&client, &c.sync_store(), "dev", &game)
                .await
                .unwrap(),
            SramOutcome::Uploaded
        );
    });
}

#[test]
fn revision_3_returning_to_the_same_player_restores_only_that_players_records() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let game = first_game(old_saves(SERVER));
    c.shared
        .store
        .lock()
        .unwrap()
        .set_in_game_save_record(1, "", "Ann", 42);
    runner_save(&c, &game, b"new progress");
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    let record = || {
        c.shared
            .store
            .lock()
            .unwrap()
            .in_game_save_record(1, "")
            .map(|r| r.md5)
    };
    assert_eq!(record(), None);
    c.shared
        .store
        .lock()
        .unwrap()
        .set_in_game_save_record(1, "", "Bo", 53);
    c.sign_out();
    pair(&c, Some(user(1, "Renamed")));
    assert_eq!(c.save_dir(1), game.dir);
    assert_eq!(record().as_deref(), Some("Ann"));
    pair(&c, Some(user(2, "Bo")));
    assert_eq!(record().as_deref(), Some("Bo"));
}

#[test]
fn revision_4_one_answer_covers_three_local_slots() {
    let (c, _ui, _dir) = controller();
    let game = first_game(old_saves(SERVER));
    pair(&c, Some(user(1, "Ann")));
    for slot in 1..=3 {
        std::fs::write(game.dir.join(format!("slot-{slot}.state")), [slot]).unwrap();
    }
    c.shared.rt.block_on(async {
        let mock = MockServer::start().await;
        let client = Client::new(mock.uri().parse().unwrap());
        Mock::given(method("GET"))
            .and(path("/api/states"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/states"))
            .respond_with(ResponseTemplate::new(200).set_body_json(remote_save(b"state")))
            .expect(3)
            .mount(&mock)
            .await;
        let store = c.sync_store();
        let q = saves::sync_states(&client, &store, &game, Some("dev"))
            .await
            .unwrap()
            .conflict
            .unwrap();
        let answer = saves::answer_save(&client, &store, "dev", &game, &q, Keep::Local)
            .await
            .unwrap();
        assert_eq!(answer, SramOutcome::InSync);
    });
}

#[test]
fn revision_5_confirming_another_game_retries_the_waiting_upload() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    pair(&c, Some(user(1, "Ann")));
    let game = first_game(old);
    runner_save(&c, &game, b"waiting");
    c.shared.rt.block_on(async {
        let mock = MockServer::start().await;
        let client = Client::new(mock.uri().parse().unwrap());
        Mock::given(method("GET"))
            .and(path("/api/saves"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/saves"))
            .respond_with(ResponseTemplate::new(200).set_body_json(remote_save(b"old")))
            .expect(1)
            .mount(&mock)
            .await;
        assert!(matches!(
            sync_queued(&client, &c.sync_store(), "dev", &game, Some(false), None)
                .await
                .unwrap(),
            Synced::Sram(SramOutcome::Conflict(_))
        ));
        c.identify(SERVER, c.account().unwrap().player.unwrap(), Some(2))
            .unwrap();
        assert!(c.shared.store.lock().unwrap().pending().contains(&1));
        assert_eq!(
            sync_queued(&client, &c.sync_store(), "dev", &game, Some(false), None)
                .await
                .unwrap(),
            Synced::Sram(SramOutcome::Uploaded)
        );
    });
}

#[test]
fn revision_6_choose_a_file_without_a_save() {
    let (c, _ui, _dir) = controller();
    old_saves(SERVER);
    signed_in_as_ada(&c, SERVER);
    c.shared
        .store
        .lock()
        .unwrap()
        .set_file_choices(2, &["base.smc".into(), "extra.smc".into()]);
    c.open_game(2);
    c.choose_file(1);
    assert_eq!(
        c.shared.store.lock().unwrap().chosen_file(2).as_deref(),
        Some("extra.smc")
    );
}

#[test]
fn revision_6_deleting_a_download_keeps_the_save() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    signed_in_as_ada(&c, SERVER);
    let file = paths::server_roms_dir(SERVER).join("snes/1/first.smc");
    write_at(&file, b"rom", SystemTime::now());
    c.shared
        .store
        .lock()
        .unwrap()
        .set_local_path(1, file.to_str());
    c.open_game(1);
    c.delete_game();
    assert!(!file.exists());
    assert_eq!(std::fs::read(old.join("game.srm")).unwrap(), b"old");
}

#[test]
fn revision_1_a_download_cannot_rotate_out_another_pairings_progress() {
    let (c, _ui, _dir) = controller();
    let game = first_game(old_saves(SERVER));
    pair(&c, Some(user(1, "Ann")));
    runner_save(&c, &game, b"Ann");
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    let SramOutcome::Conflict(q) = sync_probe(&c, Some((b"Bo", "2020-01-01T00:00:00Z"))) else {
        panic!("no question")
    };
    c.shared.rt.block_on(async {
        let mock = MockServer::start().await;
        let client = Client::new(mock.uri().parse().unwrap());
        Mock::given(path("/api/saves"))
            .respond_with(ResponseTemplate::new(200).set_body_json([remote_save(b"Bo")]))
            .mount(&mock)
            .await;
        Mock::given(path("/api/saves/4/content"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"Bo".to_vec()))
            .mount(&mock)
            .await;
        assert!(matches!(
            saves::answer_save(&client, &c.sync_store(), "dev", &game, &q, Keep::Server)
                .await
                .unwrap(),
            SramOutcome::Downloaded { .. }
        ));
    });
    for _ in 0..=saves::BACKUPS_KEPT {
        saves::backup(&game.dir, "game.srm").unwrap();
    }
    assert_eq!(std::fs::read(game.sram_path()).unwrap(), b"Bo");
    assert!(copies(&game.dir).contains(&b"Ann".to_vec()));
}

#[test]
fn revision_1_an_unchanged_xbox_disk_needs_no_new_copy() {
    let (c, _ui, _dir) = controller();
    let dir = old_saves(SERVER).with_file_name("2");
    let disk = dir.join("xbox_hdd.qcow2");
    write_at(&disk, b"Ann", SystemTime::now());
    let start = || saves::before_change(&c.shared.store.lock().unwrap(), &dir, None).unwrap();
    pair(&c, Some(user(1, "Ann")));
    start();
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    start();
    let second = dir.join("backup/before-pairing-1");
    assert!(!second.exists());
    std::fs::write(dir.join("eeprom.bin"), b"changed").unwrap();
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    start();
    assert_eq!(
        std::fs::read(second.join("eeprom.bin")).unwrap(),
        b"changed"
    );
    assert!(!second.join("xbox_hdd.qcow2").exists());
    c.sign_out();
    pair(&c, Some(user(1, "Ann")));
    start();
    let second = dir.join("backup/before-pairing-2");
    assert!(!second.exists());
    std::fs::write(&disk, b"new").unwrap();
    start();
    assert!(!second.exists());
    c.sign_out();
    pair(&c, Some(user(1, "Ann")));
    start();
    assert_eq!(
        std::fs::read(second.join("xbox_hdd.qcow2")).unwrap(),
        b"new"
    );
    assert_eq!(
        std::fs::read(dir.join("backup/before-pairing/xbox_hdd.qcow2")).unwrap(),
        b"Ann"
    );
}

#[test]
fn revision_4_server_choice_rechecks_each_slot_and_keeps_local_only_states() {
    let (c, _ui, _dir) = controller();
    let game = first_game(old_saves(SERVER));
    pair(&c, Some(user(1, "Ann")));
    let slot = |i| game.dir.join(format!("slot-{i}.state"));
    for i in 1..=3 {
        std::fs::write(slot(i), [i]).unwrap();
    }
    c.shared.rt.block_on(async {
        let mock = MockServer::start().await;
        let client=Client::new(mock.uri().parse().unwrap());
        let states:Vec<_>=(2..=3).map(|id| json!({"id":id,"rom_id":1,"file_name":format!("slot-{id}.snes9x.1-63.state"),"updated_at":"t1","emulator":"snes9x"})).collect();
        Mock::given(path("/api/states")).respond_with(ResponseTemplate::new(200).set_body_json(states)).mount(&mock).await;
        for i in 2..=3 {
            Mock::given(path(format!("/api/states/{i}/content"))).respond_with(ResponseTemplate::new(200).set_body_bytes(vec![i+10])).mount(&mock).await;
        }
        let store=c.sync_store();
        let q=saves::sync_states(&client,&store,&game,Some("dev")).await.unwrap().conflict.unwrap();
        assert!(q.save_id.is_some());
        std::fs::write(slot(3), b"late").unwrap();
        let answer=saves::answer_save(&client,&store,"dev",&game,&q,Keep::Server).await.unwrap();
        let SramOutcome::Conflict(again) = answer else { panic!("slot three changed") };
        assert_eq!(again.slot.as_deref(),Some("slot-3"));
        assert_eq!(std::fs::read(slot(1)).unwrap(),[1]);
        assert_eq!(std::fs::read(slot(2)).unwrap(),[12]);
        assert_eq!(std::fs::read(slot(3)).unwrap(),b"late");
    });
}

fn inherited(c: &Rc<Controller>) -> [GameSaves; 2] {
    old_saves(SERVER);
    pair(c, Some(user(1, "Ann")));
    let games = [1, 2].map(|id| GameSaves {
        rom_id: id,
        ..first_game(c.save_dir(id))
    });
    for game in &games {
        runner_save(c, game, format!("Ann {}", game.rom_id).as_bytes());
    }
    c.sign_out();
    pair(c, Some(user(2, "Bo")));
    games
}

fn claim_first(c: &Controller) -> std::io::Result<()> {
    c.identify(SERVER, c.account().unwrap().player.unwrap(), Some(1))
}

#[test]
fn revision_claim_keeps_both_games_permanently() {
    let (c, _ui, _dir) = controller();
    let games = inherited(&c);
    claim_first(&c).unwrap();
    for game in games {
        runner_save(&c, &game, b"Bo");
        for _ in 0..=saves::BACKUPS_KEPT {
            saves::backup(&game.dir, "game.srm").unwrap();
        }
        assert!(copies(&game.dir).contains(&format!("Ann {}", game.rom_id).into_bytes()));
    }
}

#[test]
fn revision_claim_copy_error_prevents_ownership() {
    let (c, _ui, _dir) = controller();
    let games = inherited(&c);
    let _busy = crate::accounts::lock(&games[1].dir.join("backup")).unwrap();
    assert!(claim_first(&c).is_err());
    assert!(c
        .account()
        .unwrap()
        .copies(&paths::data_dir())
        .iter()
        .all(|p| !p.exists()));
}

fn without_upload(c: &Controller, game: &GameSaves) -> SramOutcome {
    c.shared.rt.block_on(async {
        let mock = MockServer::start().await;
        let client = Client::new(mock.uri().parse().unwrap());
        Mock::given(method("GET"))
            .and(path("/api/saves"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(remote_save(b"wrong")))
            .expect(0)
            .mount(&mock)
            .await;
        saves::sync_sram(&client, &c.sync_store(), "dev", game)
            .await
            .unwrap()
    })
}

#[test]
fn revision_claim_requires_a_separate_answer_for_other_unsent_games() {
    let (c, _ui, _dir) = controller();
    let games = inherited(&c);
    claim_first(&c).unwrap();
    c.sign_out();
    pair(&c, Some(user(2, "Renamed")));
    assert!(matches!(
        without_upload(&c, &games[1]),
        SramOutcome::Conflict(_)
    ));
}

const MANIFEST: &[u8] = b"exe='game.exe'\nsaves=['Save','settings.bin']";

pub(super) fn port(c: &Controller) -> (GameSaves, PathBuf) {
    let root = paths::server_roms_dir(SERVER).join("ports/1/game");
    write_at(&root.join("romp-port.toml"), MANIFEST, SystemTime::now());
    std::fs::write(root.join("game.exe"), b"fixture").unwrap();
    {
        let mut store = c.shared.store.lock().unwrap();
        store.replace_platforms(&[crate::romm::types::Platform {
            id: 1,
            slug: "ports".into(),
            display_name: "Ports".into(),
            rom_count: 1,
            category: None,
            abbreviation: String::new(),
            alternative_names: Vec::new(),
            first_release_year: None,
        }]);
        two_games(&mut store);
        store.set_local_path(1, root.to_str());
    }
    c.open_game(1);
    let game = c.outside_saves(&c.current_game().unwrap()).unwrap();
    (game, root)
}

fn offline_play(c: &Controller, game: &GameSaves, root: &Path) {
    c.set_offline(true);
    saves::begin_play(&mut c.shared.store.lock().unwrap(), game).unwrap();
    write_at(&root.join("Save/progress"), b"Ann", SystemTime::now());
    std::fs::write(root.join("settings.bin"), b"settings").unwrap();
    *c.playing.borrow_mut() = c.current_game();
    *c.outside_saves.borrow_mut() = Some(game.clone());
    c.external_closed("game", Some(0), vec![]);
}

#[test]
fn revision_port_delete_and_download_restores_offline_progress() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    offline_play(&c, &game, &root);
    c.delete_game();
    assert!(!root.exists());
    assert!(game.sram_path().is_file());
    port(&c);
    c.download_finished(1, Ok(root.clone()), vec![], true);
    assert_eq!(std::fs::read(root.join("Save/progress")).unwrap(), b"Ann");
}

#[test]
fn revision_port_pack_failure_keeps_the_download_aside_on_delete() {
    let (c, ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    offline_play(&c, &game, &root);
    if game.sram_path().is_file() {
        std::fs::remove_file(game.sram_path()).unwrap();
    }
    std::fs::create_dir(game.sram_path()).unwrap();
    std::fs::write(root.join("Save/progress"), b"unsent").unwrap();
    c.delete_game();
    assert!(!root.exists());
    recovered_progress();
    assert!(ui.get_game_status().contains("save"));
}

#[test]
fn revision_port_switch_packs_before_sync_and_removes_absent_entries() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (ann, root) = port(&c);
    offline_play(&c, &ann, &root);
    std::fs::write(root.join("Save/progress"), b"later").unwrap();
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    let (bo, _) = port(&c);
    assert_eq!(without_upload(&c, &bo), SramOutcome::InSync);
    assert!(!root.join("Save/progress").exists() && !root.join("settings.bin").exists());
    assert!(saves::read_save(&bo).is_err());
    saves::begin_play(&mut c.shared.store.lock().unwrap(), &bo).unwrap();
    std::fs::write(root.join("settings.bin"), b"Bo").unwrap();
    saves::end_play(&bo);
    c.sign_out();
    pair(&c, Some(user(1, "Ann")));
    saves::begin_play(&mut c.shared.store.lock().unwrap(), &ann).unwrap();
    assert_eq!(std::fs::read(root.join("Save/progress")).unwrap(), b"later");
    assert_eq!(
        std::fs::read(root.join("settings.bin")).unwrap(),
        b"settings"
    );
}

#[test]
fn revision_port_from_main_asks_even_for_a_confirmed_folder() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    write_at(&root.join("Save/progress"), b"old", SystemTime::now());
    assert!(matches!(
        without_upload(&c, &game),
        SramOutcome::Conflict(_)
    ));
}

#[test]
fn neon_1_claim_covers_unopened_numeric_folders() {
    let (c, _ui, _dir) = controller();
    for id in ["1", "2"] {
        write_at(
            &paths::data_dir().join("saves").join(id).join("game.srm"),
            b"Ann",
            SystemTime::now(),
        );
    }
    pair(&c, Some(user(2, "Bo")));
    assert!(c.save_dir(1).join("game.srm").exists());
    claim_first(&c).unwrap();
    let game = GameSaves {
        rom_id: 2,
        ..first_game(c.save_dir(2))
    };
    assert!(copies(&game.dir).contains(&b"Ann".to_vec()));
    assert!(matches!(
        without_upload(&c, &game),
        SramOutcome::Conflict(_)
    ));
}

pub(super) fn redownload(
    c: &Controller,
    root: &Path,
) -> Result<PathBuf, crate::download::DownloadError> {
    install_port(c, root, &[])
}

fn install_port(
    c: &Controller,
    root: &Path,
    defaults: &[(String, Vec<u8>)],
) -> Result<PathBuf, crate::download::DownloadError> {
    std::fs::create_dir_all(root.parent().unwrap()).unwrap();
    let archive = root.with_extension("zip");
    let mut files = vec![
        ("romp-port.toml".into(), MANIFEST.to_vec()),
        ("game.exe".into(), b"new".to_vec()),
    ];
    files.extend_from_slice(defaults);
    let bytes = crate::azahar_saves::zip_files(&files).unwrap().unwrap();
    std::fs::write(&archive, bytes).unwrap();
    let detail = c.shared.store.lock().unwrap().game(1).unwrap();
    crate::app::game::unpack_folder(&archive, &|| false, &c.sync_store(), &detail)
}

fn crashed(c: &Rc<Controller>) -> (GameSaves, PathBuf) {
    pair(c, Some(user(1, "Ann")));
    let (ann, root) = port(c);
    saves::begin_play(&mut c.shared.store.lock().unwrap(), &ann).unwrap();
    write_at(&root.join("Save/progress"), b"Ann", SystemTime::now());
    c.sign_out();
    pair(c, Some(user(2, "Bo")));
    port(c);
    c.shared.store.lock().unwrap().set_local_path(1, None);
    (ann, root)
}

#[test]
fn neon_2_publish_packs_the_last_players_save_without_a_local_path() {
    let (c, _ui, _dir) = controller();
    let (ann, root) = crashed(&c);
    assert_eq!(redownload(&c, &root).unwrap(), root);
    assert_eq!(
        ann.folder
            .as_ref()
            .unwrap()
            .read_zip(&std::fs::read(ann.sram_path()).unwrap())
            .unwrap(),
        [("Save/progress".to_string(), b"Ann".to_vec())]
    );
}

#[test]
fn neon_2_publish_keeps_the_download_aside_on_a_pack_failure() {
    let (c, _ui, _dir) = controller();
    let (ann, root) = crashed(&c);
    std::fs::create_dir(ann.sram_path()).unwrap();
    std::fs::write(root.join("Save/progress"), b"unsent").unwrap();
    assert_eq!(redownload(&c, &root).unwrap(), root);
    assert!(!root.join("Save/progress").exists());
    recovered_progress();
}

#[test]
fn neon_3_unmarked_port_belongs_to_the_original_folder() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (ann, root) = port(&c);
    write_at(&root.join("Save/progress"), b"Ann", SystemTime::now());
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    let (bo, _) = port(&c);
    saves::settle_last_play(&c.sync_store(), &bo).unwrap();
    assert!(ann.sram_path().is_file());
    assert!(!bo.sram_path().exists() && !root.join("Save/progress").exists());
}

#[test]
fn neon_4_another_window_cannot_switch_or_delete_a_live_port() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (ann, root) = port(&c);
    let _playing = saves::begin_play(&mut c.shared.store.lock().unwrap(), &ann).unwrap();
    write_at(&root.join("Save/progress"), b"Ann", SystemTime::now());
    assert!(saves::settle_last_play(&c.sync_store(), &ann).is_err());
    assert!(ann.dir.join(".romp-playing").exists());
    c.sign_out();
    pair(&c, Some(user(2, "Bo")));
    let (bo, _) = port(&c);
    assert!(saves::settle_last_play(&c.sync_store(), &bo).is_err());
    c.delete_game();
    assert!(root.join("Save/progress").exists());
}

#[test]
fn a_port_romp_lost_track_of_keeps_its_save_locked_until_romp_quits() {
    let (c, ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (ann, root) = port(&c);
    let lock = saves::begin_play(&mut c.shared.store.lock().unwrap(), &ann).unwrap();
    write_at(&root.join("Save/progress"), b"half", SystemTime::now());
    *c.outside_saves.borrow_mut() = Some(ann.clone());
    *c.playing.borrow_mut() = c.current_game();
    c.external_lost("Port", lock);
    assert!(c.playing.borrow().is_none(), "other games can be played");
    assert!(ui.get_game_status().contains("can't tell whether Port"));
    assert!(!ann.sram_path().exists(), "the save was packed");
    assert!(ann.dir.join(".romp-playing").exists());
    let store = c.sync_store();
    assert!(saves::settle_last_play(&store, &ann).is_err());
    c.lost_ports.borrow_mut().clear();
    saves::settle_last_play(&store, &ann).unwrap();
    assert!(!ann.dir.join(".romp-playing").exists());
}

#[test]
fn neon_4_no_sign_out_during_port_play() {
    let (c, ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, _) = port(&c);
    let _playing = saves::begin_play(&mut c.shared.store.lock().unwrap(), &game).unwrap();
    *c.outside_saves.borrow_mut() = Some(game.clone());
    *c.playing.borrow_mut() = c.current_game();
    c.sign_out();
    assert!(c.account().is_some() && ui.get_save_account_note().contains("signing out"));
}

#[test]
#[cfg(unix)]
fn neon_5_a_link_in_a_port_save_parent_stops_packing_and_installing() {
    let (c, _ui, dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (_, root) = port(&c);
    std::fs::write(
        root.join("romp-port.toml"),
        b"exe='game.exe'\nsaves=['data/Save']",
    )
    .unwrap();
    let game = c.outside_saves(&c.current_game().unwrap()).unwrap();
    let other = dir.path().join("outside");
    write_at(&other.join("Save"), b"outside", SystemTime::now());
    std::os::unix::fs::symlink(&other, root.join("data")).unwrap();
    let folder = game.folder.unwrap();
    assert!(folder.save_files().is_err());
    assert!(folder
        .targets(vec![("data/Save".to_string(), vec![1])])
        .is_err());
}

#[test]
fn neon_6_a_port_cannot_list_the_same_save_twice_or_inside_another() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (_, root) = port(&c);
    for list in [
        "'Save','save'",
        "'Save','Save/progress'",
        "'data/Slot','DATA'",
    ] {
        std::fs::write(
            root.join("romp-port.toml"),
            format!("exe='game.exe'\nsaves=[{list}]"),
        )
        .unwrap();
        let choice = crate::runners::port(&root).unwrap().unwrap();
        assert!(
            crate::runners::plan(
                &choice,
                &crate::runners::Vars {
                    rom: &root,
                    save_dir: &c.save_dir(1),
                    rom_id: 1
                }
            )
            .is_err(),
            "{list}"
        );
    }
}

fn defaults_after_delete(first: i64, next: i64) {
    let (c, _ui, _dir) = controller();
    let player = |n| user(n, if n == 1 { "Ann" } else { "Bo" });
    pair(&c, Some(player(1)));
    if first != 1 {
        c.sign_out();
        pair(&c, Some(player(first)));
    }
    let (game, root) = port(&c);
    offline_play(&c, &game, &root);
    c.delete_game();
    let original = std::fs::read(game.sram_path()).unwrap();
    if first != next {
        c.sign_out();
        pair(&c, Some(player(next)));
        port(&c);
    }
    let defaults = [("Save/default.cfg".to_string(), b"default".to_vec())];
    let installed = install_port(&c, &root, &defaults).unwrap();
    c.download_finished(1, Ok(installed), vec![], true);
    assert_eq!(std::fs::read(game.sram_path()).unwrap(), original);
    assert!(root.join(".romp-player").is_file());
    if first != next {
        let other = c.outside_saves(&c.current_game().unwrap()).unwrap();
        assert!(!other.sram_path().exists());
        assert_eq!(
            std::fs::read(root.join("Save/default.cfg")).unwrap(),
            b"default"
        );
        assert!(!root.join("Save/progress").exists());
        c.sign_out();
        pair(&c, Some(player(first)));
        saves::begin_play(&mut c.shared.store.lock().unwrap(), &game).unwrap();
    }
    assert_eq!(std::fs::read(root.join("Save/progress")).unwrap(), b"Ann");
    assert!(!root.join("Save/default.cfg").exists());
}

#[test]
fn port_download_owner_then_guest() {
    defaults_after_delete(1, 2);
}

#[test]
fn port_download_guest_then_owner() {
    defaults_after_delete(2, 1);
}

#[test]
fn port_download_same_player() {
    defaults_after_delete(1, 1);
}

fn recovered_progress() {
    let mut files = vec![];
    crate::azahar_saves::files_in(&paths::roms_dir().join("recovered-ports"), &mut files).unwrap();
    assert!(files
        .iter()
        .any(|f| f.ends_with("Save/progress") && std::fs::read(f).unwrap() == b"unsent"));
}

fn broken_install(replace: bool, overlap: bool) {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    offline_play(&c, &game, &root);
    std::fs::write(root.join("Save/progress"), b"unsent").unwrap();
    if overlap {
        std::fs::write(
            root.join("romp-port.toml"),
            b"exe='game.exe'\nsaves=['Save','Save/progress']",
        )
        .unwrap();
    } else {
        std::fs::remove_file(root.join("game.exe")).unwrap();
    }
    if replace {
        assert_eq!(redownload(&c, &root).unwrap(), root);
        assert_eq!(std::fs::read(root.join("game.exe")).unwrap(), b"new");
    } else {
        c.delete_game();
        assert!(!root.exists());
    }
    if overlap {
        recovered_progress();
    } else {
        let files = game
            .folder
            .as_ref()
            .unwrap()
            .read_zip(&std::fs::read(game.sram_path()).unwrap())
            .unwrap();
        assert!(files.contains(&("Save/progress".to_string(), b"unsent".to_vec())));
    }
}

#[test]
fn port_download_missing_exe_delete() {
    broken_install(false, false);
}

#[test]
fn port_download_missing_exe_replace() {
    broken_install(true, false);
}

#[test]
fn port_download_overlapping_saves_delete() {
    broken_install(false, true);
}

#[test]
fn port_download_overlapping_saves_replace() {
    broken_install(true, true);
}

#[test]
fn port_download_other_os_still_packs_the_save() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    offline_play(&c, &game, &root);
    std::fs::write(root.join("Save/progress"), b"unsent").unwrap();
    std::fs::write(
        root.join("romp-port.toml"),
        b"name='game'\nexe={}\nsaves=['Save','settings.bin']",
    )
    .unwrap();
    c.delete_game();
    assert!(!root.exists());
    let files = game
        .folder
        .as_ref()
        .unwrap()
        .read_zip(&std::fs::read(game.sram_path()).unwrap())
        .unwrap();
    assert!(files.contains(&("Save/progress".to_string(), b"unsent".to_vec())));
}

#[test]
fn port_download_failed_move_preserves_the_original() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    offline_play(&c, &game, &root);
    std::fs::write(
        root.join("romp-port.toml"),
        b"exe='game.exe'\nsaves=['Save','Save/progress']",
    )
    .unwrap();
    std::fs::write(paths::roms_dir().join("recovered-ports"), b"blocked").unwrap();
    assert!(redownload(&c, &root).is_err());
    c.delete_game();
    assert_eq!(std::fs::read(root.join("Save/progress")).unwrap(), b"Ann");
}

#[cfg(target_os = "linux")]
#[test]
fn port_outlives_romp_helper() {
    let Some(data) = std::env::var_os("ROMP_TEST_PORT_QUIT_DATA") else {
        return;
    };
    let dir = PathBuf::from(&data).parent().unwrap().to_path_buf();
    let (pid_file, allow, quitting) = (
        dir.join("game.pid"),
        dir.join("allow"),
        dir.join("quitting"),
    );
    let (c, ui, _dir) = controller();
    paths::TEST_DATA.set(Some(PathBuf::from(&data)));
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    let mut spawn = crate::external::Spawn::new(Path::new("sh"));
    spawn.args = vec![
        "-c".into(),
        format!(
            "echo $$ > '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; printf after > '{}/Save/progress'",
            pid_file.display(),
            allow.display(),
            root.display(),
        )
        .into(),
    ];
    let detail = c.current_game().unwrap();
    c.start_outside(
        detail,
        crate::app::outside::OutsideStart {
            name: "port".into(),
            spawn,
            saves: Some(game),
        },
        None,
    );
    let until = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&pid_file)
        .ok()
        .is_none_or(|s| s.trim().is_empty())
    {
        assert!(Instant::now() < until, "game never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(c.may_quit(), "quitting while a port runs must not prompt");
    std::fs::write(&quitting, b"quitting").unwrap();
    let wait = c.stop_running();
    drop(c);
    drop(ui);
    if let Some(wait) = wait {
        wait.wait();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn port_outlives_romp_keeps_lock_and_recovers_save() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let (pid_file, allow, quitting) = (
        temp.path().join("game.pid"),
        temp.path().join("allow"),
        temp.path().join("quitting"),
    );
    let (c, _ui, _dir) = controller();
    paths::TEST_DATA.set(Some(data.clone()));
    pair(&c, Some(user(1, "Ann")));
    let (ann, root) = port(&c);
    offline_play(&c, &ann, &root);

    let mut romp = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "app::test_ui::upgrade::revision::port_outlives_romp_helper",
        ])
        .env("ROMP_TEST_PORT_QUIT_DATA", &data)
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !quitting.is_file() {
        assert!(Instant::now() < until, "romp helper never reached quit");
        std::thread::sleep(Duration::from_millis(10));
    }
    let game_pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));

    let alive = unsafe { libc::kill(game_pid, 0) } == 0;
    let lock_blocked = saves::prepare_port(
        &c.shared.store.lock().unwrap(),
        &ann,
        saves::PortAction::Use,
    )
    .is_err();
    std::fs::write(&allow, b"go").unwrap();
    let status = romp.wait().unwrap();
    if unsafe { libc::kill(game_pid, 0) } == 0 {
        unsafe { libc::kill(game_pid, libc::SIGKILL) };
    }

    assert!(alive, "quitting RomP must not end the running port");
    assert!(
        lock_blocked,
        "quitting RomP dropped the port lock while the game still ran"
    );
    assert!(status.success());
    assert!(ann.dir.join(".romp-playing").is_file());
    saves::settle_last_play(&c.sync_store(), &ann).unwrap();
    assert!(!ann.dir.join(".romp-playing").exists());
    let packed = ann
        .folder
        .as_ref()
        .unwrap()
        .read_zip(&std::fs::read(ann.sram_path()).unwrap())
        .unwrap();
    assert!(
        packed.contains(&("Save/progress".into(), b"after".to_vec())),
        "{packed:?}"
    );
    assert!(std::fs::read_dir(ann.dir.join("backup"))
        .unwrap()
        .flatten()
        .any(|e| e.path().join(&ann.save_file).is_file()));
}
