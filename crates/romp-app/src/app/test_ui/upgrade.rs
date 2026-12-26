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
            assert!(ui.get_recovery_text().is_empty());
            assert!(!ui.get_recovery_choice() && !ui.get_save_conflict() && !ui.get_dialog_open());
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
    let who = c.account().unwrap();
    let other_store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let other_sync = crate::store::SyncStore::new(&other_store);
    let other_root = paths::server_saves_dir(&second_data, &url);
    crate::accounts::enter(&other_root, &who).unwrap();
    crate::accounts::enter(&second_data.join("lichii"), &who).unwrap();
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
                    .expect(1)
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
            assert!(matches!(
                saves::sync_sram(&client, &c.sync_store(), "first", game)
                    .await
                    .unwrap(),
                SramOutcome::Uploaded
            ));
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
fn upgrade_crashed_emulator_does_not_block_claims() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    c.start();
    pair(&c, Some(user(1, "ada")));
    kept_apart(&c, &ui, &old);
    let mut card = games(&paths::data_dir(), SERVER).remove(1).0;
    card.dir = c.save_dir(2);
    saves::begin_play(&mut c.shared.store.lock().unwrap(), &card).unwrap();
    assert!(!c.trusted(&card, crate::session::Ending::CutShort));
    c.change_claim(crate::accounts::recovery::Action::Claim, false);
    assert_eq!(
        std::fs::read(c.save_dir(1).join("game.srm")).unwrap(),
        b"old"
    );
    assert!(ui.get_recovery_claimed());
}

#[test]
fn first_start_cover_arrives_while_older_saves_are_set_aside() {
    let (c, ui, _dir) = controller();
    let server = c.shared.rt.block_on(MockServer::start());
    let url = format!("{}/", server.uri());
    let old = old_saves(&url);
    old_saves("http://other/");
    let cover = crate::romm::types::rom(1, 1, "First", "")
        .path_cover_small
        .unwrap();
    c.shared.rt.block_on(async {
        Mock::given(path("/api/users/me"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id":1,"username":"ada"})),
            )
            .mount(&server)
            .await;
        Mock::given(path(cover))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(include_bytes!("../../../assets/icon.png").as_slice()),
            )
            .mount(&server)
            .await;
    });
    c.shared.tokens.save(&url, "fixture").unwrap();
    c.shared.store.lock().unwrap().set("server", &url);
    c.start();
    c.open_game(1);
    assert!(!ui.get_has_game_cover());
    drive(&c, |_| {
        ui.get_has_game_cover() && !ui.get_recovery_text().is_empty()
    });
    assert!(ui.get_recovery_text().contains(&*old.to_string_lossy()));
    assert_ne!(c.save_dir(1), old);
    assert!(pending(&c).is_empty());
    assert_eq!(std::fs::read(old.join("game.srm")).unwrap(), b"old");
}

#[test]
fn first_start_cover_without_a_server_is_ignored_offline_but_saves_survive() {
    let (c, ui, _dir) = controller();
    let old = old_saves(SERVER);
    old_settings(&c, true, Some("1"));
    let cover = crate::romm::types::rom(1, 1, "First", "")
        .path_cover_small
        .unwrap();
    let hash = paths::fnv1a(cover.as_bytes());
    let dir = paths::covers_dir();
    std::fs::create_dir_all(&dir).unwrap();
    for name in [
        format!("1-{hash:016x}.png"),
        format!("large-1-{hash:016x}.png"),
    ] {
        std::fs::write(dir.join(name), include_bytes!("../../../assets/icon.png")).unwrap();
    }
    c.start();
    c.open_game(1);
    drive(&c, |c| c.offline.get() && ui.get_no_game_cover());
    assert!(!ui.get_has_game_cover());
    assert!(ui.get_recovery_text().is_empty());
    assert_eq!(c.save_dir(1), old);
    assert_eq!(std::fs::read(old.join("game.srm")).unwrap(), b"old");
    c.shared.covers.maintain();
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
}
