mod orders;
use super::*;
use crate::saves::{self, GameSaves, SramOutcome};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};
use wiremock::{
    matchers::{method, path, query_param},
    Mock, MockServer, ResponseTemplate,
};

const TITLE: &str = "0100ABCD12345000";
const AZAHAR: &str =
    "Azahar/sdmc/Nintendo 3DS/0000/0000/title/00040000/00055d00/data/00000001/main";
const VITA: &str = "vita3k/ux0/user/00/savedata/PCSE00286/MainData.bin";

fn games(data: &Path, server: &str) -> Vec<(GameSaves, PathBuf)> {
    let root = paths::server_saves_dir(data, server);
    let home = crate::lichii::Home(data.join("lichii"));
    home.ensure_profile(SystemTime::now()).unwrap();
    ["snes9x", "armsx2", "azahar", "vita3k", "lichii"]
        .into_iter()
        .enumerate()
        .map(|(i, core)| {
            let id = i as i64 + 1;
            let dir = root.join(id.to_string());
            let (save_file, save_emulator) = if core == "lichii" {
                ("lichii-saves.zip".into(), core.into())
            } else {
                saves::in_game_save(core, &dir, None)
            };
            let file = match core {
                "azahar" => dir.join(AZAHAR),
                "vita3k" => dir.join(VITA),
                "lichii" => home.saves_dir(TITLE).unwrap().join("save.dat"),
                _ => dir.join(&save_file),
            };
            (
                GameSaves {
                    rom_id: id,
                    dir,
                    title: format!("Game {id}"),
                    emulator: core.into(),
                    save_file,
                    save_emulator,
                    patched: false,
                    playthrough: None,
                    variant: None,
                    states_core: None,
                    state_base: "Game".into(),
                    channel_file_id: None,
                    channel_file_name: None,
                    platform_slug: String::new(),
                    folder: if core == "lichii" {
                        home.save_folder(TITLE)
                    } else {
                        None
                    },
                },
                file,
            )
        })
        .collect()
}

fn write_at(path: &Path, bytes: &[u8], time: SystemTime) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

#[test]
fn upgrade_one_person_one_pc() {
    let (c, ui, dir) = controller();
    let mock = c.shared.rt.block_on(MockServer::start());
    let url = format!("{}/", mock.uri());
    let data = paths::data_dir();
    let first = games(&data, &url);
    let second_data = dir.path().join("second");
    let second = games(&second_data, &url);
    let mut expected = Vec::new();
    for (game, file) in &first {
        let id = game.rom_id;
        let date = UNIX_EPOCH + Duration::from_secs(1_500_000_000 + id as u64 * 31_536_000);
        let bytes = vec![id as u8; 32];
        write_at(file, &bytes, date);
        let packed = saves::read_save(game).unwrap();
        write_at(&game.sram_path(), &packed, date);
        expected.push((bytes, packed, date));
        let mut store = c.shared.store.lock().unwrap();
        store.upsert_games(&[crate::romm::types::rom(id, 1, &game.title, "")]);
        store.set_in_game_save_record(id, "", &saves::content_hash(b"previous"), 1);
    }
    let check = |expected: &[(Vec<u8>, Vec<u8>, SystemTime)]| {
        for ((game, file), (raw, packed, date)) in first.iter().zip(expected) {
            assert_eq!(c.save_dir(game.rom_id), game.dir);
            assert_eq!(&std::fs::read(file).unwrap(), raw);
            assert_eq!(&saves::read_save(game).unwrap(), packed);
            for path in [file, &game.sram_path()] {
                assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), *date);
            }
            c.open_game(game.rom_id);
            assert!(!ui.get_save_conflict() && !ui.get_dialog_open());
        }
    };
    c.shared.tokens.save(&url, "fixture").unwrap();
    c.shared.store.lock().unwrap().set("server", &url);
    c.start();
    c.set_offline(true);
    check(&expected);
    let (retro, file) = &first[0];
    saves::begin_play(&mut c.shared.store.lock().unwrap(), retro).unwrap();
    let date = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    write_at(file, b"new progress", date);
    expected[0] = (b"new progress".to_vec(), b"new progress".to_vec(), date);
    assert!(c.trusted(retro, crate::session::Ending::Done));
    check(&expected);
    let card = &first[1].0;
    saves::begin_play(&mut c.shared.store.lock().unwrap(), card).unwrap();
    assert!(!c.trusted(card, crate::session::Ending::CutShort));
    check(&expected);
    c.start();
    c.signed_in(Ok(user(1, "ada")));
    check(&expected);
    let other_store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let other_sync = crate::store::SyncStore::new(&other_store, None);
    let client = c.client.borrow().clone().unwrap();
    for (((game, _), (other, other_file)), (raw, packed, date)) in
        first.iter().zip(&second).zip(&expected)
    {
        let id = game.rom_id;
        let hash = saves::content_hash(packed);
        let remote = json!({"id":id,"rom_id":id,"file_name":game.remote_sram_name(),"slot":"autosave",
              "updated_at":crate::sync::iso_utc(*date),"content_hash":hash,"emulator":game.save_emulator});
        let old = if id == 1 {
            let mut older = remote.clone();
            older["content_hash"] = json!(saves::content_hash(b"previous"));
            older["updated_at"] = json!("2016-01-01T00:00:00Z");
            vec![older]
        } else {
            Vec::new()
        };
        c.shared.rt.block_on(async {
            for (device, listed) in [("first", old), ("second", vec![remote.clone()])] {
                Mock::given(method("GET"))
                    .and(path("/api/saves"))
                    .and(query_param("rom_id", id.to_string()))
                    .and(query_param("device_id", device))
                    .respond_with(ResponseTemplate::new(200).set_body_json(listed))
                    .expect(if id == 1 && device == "first" { 2 } else { 1 })
                    .mount(&mock)
                    .await;
            }
            Mock::given(method("POST"))
                .and(path("/api/saves"))
                .and(query_param("rom_id", id.to_string()))
                .and(query_param("content_hash", hash))
                .respond_with(ResponseTemplate::new(200).set_body_json(remote))
                .expect(1)
                .mount(&mock)
                .await;
            Mock::given(path(format!("/api/saves/{id}/content")))
                .and(query_param("device_id", "second"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(packed.clone()))
                .expect(1)
                .mount(&mock)
                .await;
            let sync = c.sync_store();
            let mut outcome = saves::sync_sram(&client, &sync, "first", game)
                .await
                .unwrap();
            if id == 1 {
                let SramOutcome::Conflict(question) = outcome else {
                    panic!("unscoped record decided a conflict")
                };
                check(&expected);
                Mock::given(path("/api/saves/1/content"))
                    .and(query_param("device_id", "first"))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(b"previous".to_vec()))
                    .expect(1)
                    .mount(&mock)
                    .await;
                outcome = saves::answer_save(
                    &client,
                    &sync,
                    "first",
                    game,
                    &question,
                    saves::Keep::Local,
                )
                .await
                .unwrap();
            }
            assert!(matches!(outcome, SramOutcome::Uploaded));
            assert!(matches!(
                saves::sync_sram(&client, &other_sync, "second", other)
                    .await
                    .unwrap(),
                SramOutcome::Downloaded { .. }
            ));
        });
        assert_eq!(&std::fs::read(other_file).unwrap(), raw);
        assert_eq!(&saves::read_save(other).unwrap(), packed);
        assert_eq!(
            std::fs::metadata(other.sram_path())
                .unwrap()
                .modified()
                .unwrap(),
            *date
        );
        check(&expected);
    }
    c.shared.rt.block_on(mock.verify());
}

#[test]
fn continuity_repair_keeps_progress_from_before_confirmation() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c);
    c.start();
    c.set_offline(true);
    std::fs::write(c.save_dir(1).join("game.srm"), b"offline progress").unwrap();
    c.signed_in(Err(Error::Unauthorized));
    pair(&c, Some(user(1, "ada")));
    assert_eq!(c.save_dir(1), old);
    assert_eq!(
        std::fs::read(c.save_dir(1).join("game.srm")).unwrap(),
        b"offline progress"
    );
}

#[test]
fn continuity_failed_record_write_does_not_redirect_play() {
    use crate::swap::fault;
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c);
    fault::at(0, fault::Kind::Once, || c.start());
    let selected = c.save_dir(1);
    std::fs::create_dir_all(&selected).unwrap();
    std::fs::write(selected.join("game.srm"), b"newer").unwrap();
    c.start();
    assert_eq!(selected, old);
    assert_eq!(
        std::fs::read(c.save_dir(1).join("game.srm")).unwrap(),
        b"newer"
    );
}

#[test]
fn continuity_leftover_roms_cannot_reassign_a_save_or_reuse_a_sync_record() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c);
    std::fs::create_dir_all(paths::data_dir().join("roms/server-00000000")).unwrap();
    c.shared.store.lock().unwrap().set_in_game_save_record(
        1,
        "",
        &saves::content_hash(b"remote"),
        1,
    );
    c.start();
    assert_eq!(c.save_dir(1), old);
    assert!(c
        .shared
        .store
        .lock()
        .unwrap()
        .in_game_save_record(1, "")
        .is_none());
}

#[test]
fn continuity_xbox_disk_stays_with_its_player() {
    let (c, _ui, dir) = controller();
    pair(&c, Some(user(1, "ada")));
    let template = dir.path().join("template");
    std::fs::write(&template, b"blank").unwrap();
    let disk = crate::xemu::prepare_hdd(&template, &c.save_dir(1)).unwrap();
    std::fs::write(&disk, b"played").unwrap();
    c.sign_out();
    pair(&c, Some(user(2, "bo")));
    assert_ne!(
        crate::xemu::prepare_hdd(&template, &c.save_dir(1)).unwrap(),
        disk
    );
    c.sign_out();
    pair(&c, Some(user(1, "ada")));
    assert_eq!(
        std::fs::read(crate::xemu::prepare_hdd(&template, &c.save_dir(1)).unwrap()).unwrap(),
        b"played"
    );
}

#[test]
fn continuity_resume_record_stays_with_the_real_save() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "ada")));
    let game = games(&paths::data_dir(), SERVER).remove(0).0;
    saves::begin_play(&mut c.shared.store.lock().unwrap(), &game).unwrap();
    std::fs::write(game.sram_path(), b"real").unwrap();
    std::fs::write(game.states_dir().join(saves::AUTO_STATE), b"resume").unwrap();
    saves::end_play(&game);
    saves::note_left_off(&game);
    c.sign_out();
    pair(&c, Some(user(2, "bo")));
    assert!(!c.save_dir(1).join("game.srm").exists());
    c.sign_out();
    pair(&c, Some(user(1, "ada")));
    assert!(c.save_dir(1).join("auto.resume.json").exists());
    assert_eq!(
        std::fs::read(c.save_dir(1).join("game.srm")).unwrap(),
        b"real"
    );
}

fn manifest(data: &Path) -> std::collections::BTreeMap<PathBuf, String> {
    let mut files = Vec::new();
    for dir in [data.join("saves"), data.join("lichii")] {
        if dir.exists() {
            crate::azahar_saves::files_in(&dir, &mut files).unwrap();
        }
    }
    files
        .into_iter()
        .map(|file| {
            (
                file.strip_prefix(data).unwrap().to_owned(),
                saves::md5_hex(&std::fs::read(file).unwrap()),
            )
        })
        .collect()
}

fn unchanged(layout: &str) {
    let (c, _ui, dir) = controller();
    let data = paths::data_dir();
    let game = paths::server_saves_dir(&data, SERVER).join("1");
    let date = UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    let write = |name: &str| write_at(&game.join(name), name.as_bytes(), date);
    match layout {
        "retroarch" => {
            write("game.srm");
            write("auto.state");
            write("auto.resume.json");
            write("backup/001500000000000/game.srm");
        }
        "pcsx2" => {
            write("pcsx2/memcards/Mcd001.ps2");
            write("First.ps2");
        }
        "dolphin" => write("User/GC/MemoryCardA.USA.raw"),
        "azahar" => {
            write(AZAHAR);
            crate::azahar_saves::pack_into(&game.join("Azahar"), &game.join("azahar-saves.zip"))
                .unwrap();
        }
        "vita" => {
            write(VITA);
            crate::title_saves::VITA
                .pack_into(&game.join("vita3k"), &game.join("vita3k-saves.zip"))
                .unwrap();
        }
        "switch" => {
            let home = crate::lichii::Home(data.join("lichii"));
            home.ensure_profile(date).unwrap();
            write_at(
                &home.saves_dir(TITLE).unwrap().join("save.dat"),
                b"played",
                date,
            );
            home.save_folder(TITLE)
                .unwrap()
                .pack_into(&game.join("lichii-saves.zip"))
                .unwrap();
        }
        "xbox" => {
            let template = dir.path().join("template");
            std::fs::write(&template, b"blank").unwrap();
            write_at(
                &crate::xemu::prepare_hdd(&template, &game).unwrap(),
                b"played",
                date,
            );
        }
        "packed" => {
            write("Cemu/mlc01/usr/save/00050000/1234abcd/user/80000001/main");
            crate::title_saves::CEMU
                .pack_into(&game.join("Cemu"), &game.join("cemu-saves.zip"))
                .unwrap();
        }
        _ => unreachable!(),
    }
    let before = manifest(&data);
    assert!(!before.is_empty());
    old_settings(&c);
    c.start();
    assert_eq!(c.save_dir(1), game);
    assert_eq!(manifest(&data), before);
    c.signed_in(Ok(user(1, "ada")));
    assert_eq!(manifest(&data), before);
    c.sign_out();
    pair(&c, Some(user(2, "ada")));
    assert!(!c.save_dir(1).exists());
    assert!(!c.lichii_home().unwrap().0.exists());
    assert_eq!(manifest(&data), before);
    c.start();
    assert_eq!(c.account().unwrap().player.unwrap().id, 2);
    assert!(!c.save_dir(1).exists());
    pair(&c, Some(user(1, "renamed")));
    assert_eq!(c.save_dir(1), game);
    assert_eq!(manifest(&data), before);
}

#[test]
fn upgrade_retroarch() {
    unchanged("retroarch");
}
#[test]
fn upgrade_pcsx2() {
    unchanged("pcsx2");
}
#[test]
fn upgrade_dolphin() {
    unchanged("dolphin");
}
#[test]
fn upgrade_3ds() {
    unchanged("azahar");
}
#[test]
fn upgrade_vita() {
    unchanged("vita");
}
#[test]
fn upgrade_switch() {
    unchanged("switch");
}
#[test]
fn upgrade_xbox() {
    unchanged("xbox");
}
#[test]
fn upgrade_packed() {
    unchanged("packed");
}

#[test]
fn pairing_failures_leave_the_previous_session_active() {
    let (c, ui, _dir) = controller();
    pair(&c, Some(user(1, "ann")));
    let active = c.account().unwrap();
    let key = active.player.unwrap().token_key(SERVER);
    let token = c.shared.tokens.load(&key);
    assert!(token.is_some());
    let mut missing = user(2, "bo");
    missing.id = None;
    for (result, reason) in [
        (Err(Error::Status(403)), "me.read"),
        (Err(Error::Unreachable), "try again"),
        (Err(Error::Status(500)), "try again"),
        (Ok(missing), "try again"),
    ] {
        c.pairing.borrow_mut().client = Some(Client::new(SERVER.parse().unwrap()));
        c.pairing_finished(
            PollOutcome::Approved {
                token: "replacement".into(),
                scopes: vec![],
            },
            result,
        );
        assert!(ui.get_pair_failed() && ui.get_pair_status().contains(reason));
        assert_eq!(c.account(), Some(active));
        assert_eq!(c.shared.tokens.load(&key), token);
        assert_eq!(c.shared.store.lock().unwrap().account(), Some(active));
    }
}

#[test]
fn locked_records_never_block_stored_play_or_activate_a_replacement() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c);
    let data = paths::data_dir();
    for copy in SignIn::stored(SERVER).copies(&data) {
        std::fs::create_dir(data.join(copy)).unwrap();
    }
    c.start();
    assert_eq!(c.save_dir(1), old);
    pair(&c, Some(user(2, "bo")));
    assert!(ui.get_pair_failed() && ui.get_pair_status().contains("save-owner.json"));
    assert_eq!(c.shared.tokens.load(SERVER).as_deref(), Some("old token"));
    assert_eq!(c.save_dir(1), old);
    assert!(c.account().unwrap().player.is_none());
    for copy in SignIn::stored(SERVER).copies(&data) {
        std::fs::remove_dir(data.join(copy)).unwrap();
    }
    c.signed_in(Ok(user(1, "ann")));
    pair(&c, Some(user(2, "bo")));
    assert_ne!(c.save_dir(1), old);
}

#[test]
fn address_changes_reset_sync_and_a_new_user_row_has_its_own_saves() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "ann")));
    let old = old_saves(SERVER);
    c.shared
        .store
        .lock()
        .unwrap()
        .set_in_game_save_record(1, "", "abc", 1);
    let address = "http://127.0.0.1:9/";
    let mut renamed = user(1, "new");
    renamed.created_at = Some("2020-01-01T01:00:00.123456+01:00".into());
    c.finish_sign_in(
        Client::new(address.parse().unwrap()),
        "next".into(),
        vec![],
        Ok(renamed),
    )
    .unwrap();
    c.start();
    assert_eq!(c.server(), address);
    assert_ne!(c.save_dir(1), old);
    assert!(c
        .shared
        .store
        .lock()
        .unwrap()
        .in_game_save_record(1, "")
        .is_none());
    let mut another = user(1, "new");
    another.created_at = Some("2020-01-01T00:00:00.123457Z".into());
    pair(&c, Some(another));
    assert_ne!(c.save_dir(1), old);
    assert!(c
        .shared
        .store
        .lock()
        .unwrap()
        .in_game_save_record(1, "")
        .is_none());
}

#[test]
fn failed_pairing_write_keeps_the_stored_sign_in_until_retry() {
    use crate::swap::fault;
    let (c, ui, _dir) = controller();
    old_settings(&c);
    c.start();
    let before = c.account();
    let (_, failed) = fault::at(0, fault::Kind::DiskFull, || pair(&c, Some(user(2, "bo"))));
    assert!(failed && ui.get_pair_failed());
    assert_eq!(c.account(), before);
    assert_eq!(c.shared.tokens.load(SERVER).as_deref(), Some("old token"));
    old_saves(SERVER);
    pair(&c, Some(user(2, "bo")));
    assert!(c.account().unwrap().unconfirmed());
    assert!(matches!(sync_probe(&c, None), SramOutcome::Conflict(_)));
    assert_eq!(c.account().unwrap().player.unwrap().id, 2);
    assert_eq!(
        c.save_dir(1),
        before.unwrap().saves(&paths::data_dir()).join("1")
    );
}

#[test]
fn a_second_process_changing_account_invalidates_an_in_flight_sync() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let mut store = Store::open(&path).unwrap();
    let first = SignIn::pair(
        dir.path(),
        SERVER,
        Account::from_user(&user(1, "ann")).unwrap(),
    )
    .unwrap();
    let second = SignIn::pair(
        dir.path(),
        SERVER,
        Account::from_user(&user(2, "bo")).unwrap(),
    )
    .unwrap();
    store.sign_in(SERVER, first);
    let sync = crate::store::SyncStore::of(store);
    sync.with(|s| s.set_in_game_save_record(1, "", "before", 1))
        .unwrap();
    let mut other = Store::open(&path).unwrap();
    other.sign_in(SERVER, second);
    assert!(matches!(
        sync.with(|s| s.set_in_game_save_record(1, "", "after", 2)),
        Err(Error::Cancelled)
    ));
    assert!(other.in_game_save_record(1, "").is_none());
}

const SECOND: &str = "http://127.0.0.1:9/";

fn at_address(c: &Controller, address: &str, who: User) {
    c.finish_sign_in(
        Client::new(address.parse().unwrap()),
        format!("fixture-{}", who.id.unwrap()),
        vec!["devices.write".into()],
        Ok(who),
    )
    .unwrap();
}

fn first_game(root: PathBuf) -> GameSaves {
    GameSaves {
        rom_id: 1,
        dir: root,
        title: "First".into(),
        emulator: "snes9x".into(),
        save_file: "game.srm".into(),
        save_emulator: "snes9x".into(),
        patched: false,
        playthrough: None,
        variant: None,
        states_core: None,
        state_base: "First".into(),
        channel_file_id: None,
        channel_file_name: None,
        platform_slug: "snes".into(),
        folder: None,
    }
}

fn sync_probe(c: &Controller, remote: Option<(&[u8], &str)>) -> SramOutcome {
    let game = first_game(c.save_dir(1));
    let sync = c.sync_store();
    c.shared.rt.block_on(async {
        let mock = MockServer::start().await;
        let client = Client::new(mock.uri().parse().unwrap()).with_token("fixture".into());
        let listed = remote.map(|(bytes, at)| {
            json!({"id":4,"rom_id":1,"file_name":"First.srm","slot":"autosave","updated_at":at,
                "content_hash":saves::content_hash(bytes),"emulator":"snes9x"})
        });
        Mock::given(method("GET"))
            .and(path("/api/saves"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(listed.into_iter().collect::<Vec<_>>()),
            )
            .mount(&mock)
            .await;
        if let Some((bytes, _)) = remote {
            Mock::given(path("/api/saves/4/content"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
                .mount(&mock)
                .await;
        }
        let outcome = saves::sync_sram(&client, &sync, "dev", &game).await;
        assert!(
            !mock
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|r| r.method.as_str() == "POST" && r.url.path() == "/api/saves"),
            "unanswered upload"
        );
        outcome.unwrap()
    })
}

#[test]
fn probe_refused_token_does_not_send_anns_save_to_bo() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c);
    c.shared.store.lock().unwrap().set("romm_user_id", "1");
    c.start();
    c.signed_in(Err(Error::Unauthorized));
    pair(&c, Some(user(2, "bo")));
    assert_eq!(c.save_dir(1), old);
    assert!(matches!(sync_probe(&c, None), SramOutcome::Conflict(_)));
    assert_eq!(std::fs::read(old.join("game.srm")).unwrap(), b"old");
}

#[test]
fn probe_switch_server_before_confirmation() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c);
    c.start();
    c.set_offline(true);
    c.sign_out();
    at_address(&c, SECOND, user(2, "bo"));
    assert_ne!(c.save_dir(1), old);
    assert!(c.shared.store.lock().unwrap().pending().is_empty());
}

#[test]
fn probe_two_servers_find_their_own_old_saves() {
    let (c, _ui, _dir) = controller();
    let a = old_saves(SERVER);
    let b = old_saves(SECOND);
    old_settings(&c);
    c.start();
    c.signed_in(Ok(user(1, "ann")));
    at_address(&c, SECOND, user(2, "bo"));
    assert_eq!(c.save_dir(1), b);
    pair(&c, Some(user(1, "ann")));
    assert_eq!(c.save_dir(1), a);
}

#[test]
fn probe_same_account_two_addresses() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "ann")));
    old_saves(SERVER);
    let b = old_saves(SECOND);
    std::fs::write(b.join("game.srm"), b"newer").unwrap();
    at_address(&c, SECOND, user(1, "ann"));
    assert_eq!(
        std::fs::read(c.save_dir(1).join("game.srm")).unwrap(),
        b"newer"
    );
}

#[test]
fn probe_flat_folder_moves_when_the_game_opens() {
    let (c, _ui, _dir) = controller();
    let flat = paths::data_dir().join("saves/1");
    std::fs::create_dir_all(&flat).unwrap();
    std::fs::write(flat.join("game.srm"), b"original").unwrap();
    old_settings(&c);
    c.start();
    let game = c.save_dir(1);
    assert_eq!(std::fs::read(game.join("game.srm")).unwrap(), b"original");
    assert!(!flat.exists());
}

#[test]
fn probe_restored_server_asks_before_replacing() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "ann")));
    let dir = old_saves(SERVER);
    c.shared.store.lock().unwrap().set_in_game_save_record(
        1,
        "",
        &saves::content_hash(b"old"),
        1_700_000_000,
    );
    assert!(matches!(
        sync_probe(&c, Some((b"older", "2020-01-01T00:00:00Z"))),
        SramOutcome::Conflict(_)
    ));
    assert_eq!(std::fs::read(dir.join("game.srm")).unwrap(), b"old");
    assert!(matches!(
        sync_probe(&c, Some((b"newer", "2026-01-01T00:00:00Z"))),
        SramOutcome::Downloaded { .. }
    ));
}

#[test]
fn probe_recreated_account_explains_the_new_folder() {
    let window = display();
    let (c, ui, _dir) = controller_on_display();
    pair(&c, Some(user(1, "ann")));
    let old = old_saves(SERVER);
    let mut again = user(1, "ann");
    again.created_at = Some("2026-01-01T00:00:00Z".into());
    pair(&c, Some(again));
    assert_ne!(c.save_dir(1), old);
    assert!(ui
        .get_save_account_note()
        .contains(&paths::server_key(SERVER)));
    ui.set_whats_new_open(false);
    ui.set_screen(SCREEN_SETTINGS);
    ui.set_settings_section(1);
    ui.set_user_label("Ann".into());
    ui.set_settings_server("romm.example".into());
    ui.show().unwrap();
    let after = render(&window, 900);
    ui.set_save_account_note("".into());
    let before = render(&window, 900);
    assert!(before != after);
    if let Some(dir) = std::env::var_os("ROMP_ACCOUNT_CAPTURE") {
        for (name, pixels) in [
            ("account-secondary-visible.png", after),
            ("account-original-visible.png", before),
        ] {
            let bytes: Vec<_> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
            image::save_buffer(
                Path::new(&dir).join(name),
                &bytes,
                900,
                760,
                image::ColorType::Rgb8,
            )
            .unwrap();
        }
    }
}

#[test]
fn probe_two_damaged_records_never_authorize_an_upload() {
    let (c, _ui, _dir) = controller();
    pair(&c, Some(user(1, "ann")));
    let old = old_saves(SERVER);
    c.sign_out();
    for file in SignIn::stored(SERVER).copies(&paths::data_dir()) {
        std::fs::write(paths::data_dir().join(file), b"{").unwrap();
    }
    pair(&c, Some(user(2, "bo")));
    assert_eq!(c.save_dir(1), old);
    assert!(matches!(sync_probe(&c, None), SramOutcome::Conflict(_)));
}

#[test]
fn an_unconfirmed_restart_preserves_the_original_beyond_ten_backups() {
    let (c, _ui, _dir) = controller();
    let dir = old_saves(SERVER);
    pair(&c, Some(user(2, "Bo")));
    c.start();
    c.signed_in(Ok(user(2, "Bo")));
    assert!(c.sync_store().unconfirmed());
    assert!(matches!(
        sync_probe(&c, Some((b"old", "2026-01-01T00:00:00Z"))),
        SramOutcome::InSync
    ));
    let game = first_game(dir.clone());
    for i in 0..12 {
        saves::begin_play(&mut c.shared.store.lock().unwrap(), &game).unwrap();
        saves::backup(&dir, "game.srm").unwrap();
        saves::replace_file(&game.sram_path(), &[i]).unwrap();
        saves::end_play(&game);
    }
    assert_eq!(
        std::fs::read(dir.join("backup/before-pairing/game.srm")).unwrap(),
        b"old"
    );
    assert_eq!(romp_proto::save_file::stamped_backups(&dir).len(), 10);
    assert!(!c.can_modify_saves(1));
}

#[test]
fn a_confirmed_sign_in_before_a_refused_token_keeps_anns_folder() {
    let (c, _ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c);
    c.start();
    c.signed_in(Ok(user(1, "Ann")));
    c.signed_in(Err(Error::Unauthorized));
    pair(&c, Some(user(2, "Ann")));
    assert_ne!(c.save_dir(1), old);
    assert!(!c.save_dir(1).join("game.srm").exists());
    c.sign_out();
    pair(&c, Some(user(1, "Renamed")));
    assert_eq!(c.save_dir(1), old);
}

#[test]
fn interrupted_pairing_does_not_replace_the_active_token() {
    let (c, _ui, _dir) = controller();
    old_settings(&c);
    old_saves(SERVER);
    c.start();
    let bo = Account::from_user(&user(2, "Bo")).unwrap();
    let next = SignIn::pair(&paths::data_dir(), SERVER, bo).unwrap();
    assert!(next.unconfirmed());
    c.shared
        .tokens
        .save(&bo.token_key(SERVER), "Bo fixture")
        .unwrap();
    c.start();
    assert_eq!(
        c.client.borrow().as_ref().unwrap().token(),
        Some("old token")
    );
    c.signed_in(Ok(user(1, "Ann")));
    assert_eq!(c.account().unwrap().owner.unwrap().id, 1);
}
