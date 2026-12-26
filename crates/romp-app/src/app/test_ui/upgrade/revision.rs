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

pub(super) fn port(c: &Controller) -> (GameSaves, PathBuf) {
    let root = paths::server_roms_dir(SERVER).join("ports/1/game");
    write_at(
        &root.join("romp-port.toml"),
        b"exe='game.exe'\nsaves=['Save','settings.bin']",
        SystemTime::now(),
    );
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
fn revision_port_pack_failure_stops_delete() {
    let (c, ui, _dir) = controller();
    pair(&c, Some(user(1, "Ann")));
    let (game, root) = port(&c);
    offline_play(&c, &game, &root);
    if game.sram_path().is_file() {
        std::fs::remove_file(game.sram_path()).unwrap();
    }
    std::fs::create_dir(game.sram_path()).unwrap();
    c.delete_game();
    assert!(root.join("Save/progress").exists());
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
