use super::*;
use crate::swap::fault::{self, Kind};
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use wiremock::Request;

#[test]
fn second_process() {
    let Some(base) = std::env::var_os("ROMP_TEST_ORDERS") else {
        return;
    };
    let db = Store::open_in_memory().unwrap();
    let bo = Account::from_user(&user(2, "Bo")).unwrap();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        if let Some(n) = line.strip_prefix("port ") {
            let data = Path::new(&base).join(n);
            paths::TEST_DATA.set(Some(data.clone()));
            let who = SignIn::pair(&data, SERVER, bo).unwrap();
            db.set_account(SERVER, who);
            let root = paths::server_roms_dir(SERVER).join("ports/1/game");
            let mut game = first_game(who.saves(&data).join("1"));
            game.folder =
                crate::title_saves::Folder::port(&root, vec![("Save".into(), root.join("Save"))]);
            let result = saves::prepare_port(&db, &game, saves::PortAction::Use);
            assert!(result.is_err_and(|e| e.to_string().contains("other windows")));
        } else {
            assert!(SignIn::pair(&Path::new(&base).join(line), SERVER, bo).is_err());
        }
        println!("\nblocked");
        std::io::stdout().flush().unwrap();
    }
}

#[derive(Default)]
struct Remote {
    restored: bool,
    uploads: Vec<Request>,
}

async fn mock_romm(state: Arc<Mutex<Remote>>) -> MockServer {
    let server = MockServer::builder()
        .disable_request_recording()
        .start()
        .await;
    Mock::given(wiremock::matchers::any()).respond_with(move |req: &Request| {
        let mut state = state.lock().unwrap();
        let save = json!({"id":4,"rom_id":1,"file_name":"First.srm","slot":"autosave",
            "updated_at":"2020-01-01T00:00:00Z","content_hash":saves::content_hash(b"older"),"emulator":"snes9x"});
        if req.method.as_str() == "POST" {
            state.uploads.push(req.clone());
            ResponseTemplate::new(200).set_body_json(save)
        } else if req.url.path().ends_with("/content") {
            ResponseTemplate::new(200).set_body_bytes(b"older".to_vec())
        } else {
            let listed: Vec<_> = state.restored.then_some(save).into_iter().collect();
            ResponseTemplate::new(200).set_body_json(listed)
        }
    }).mount(&server).await;
    server
}

fn approve(c: &Controller, client: &Client, id: i64, name: &str) {
    c.pairing.borrow_mut().client = Some(client.clone());
    c.pairing_finished(
        PollOutcome::Approved {
            token: format!("fixture-{id}"),
            scopes: vec!["devices.write".into()],
        },
        Ok(user(id, name)),
    );
}

#[derive(Default)]
struct File {
    dir: PathBuf,
    bytes: Vec<u8>,
    replaced: Vec<Vec<u8>>,
}

impl File {
    fn check(&self) {
        if self.bytes.is_empty() {
            return;
        }
        assert_eq!(
            std::fs::read(self.dir.join("game.srm")).unwrap(),
            self.bytes
        );
        for old in &self.replaced {
            assert!(
                std::fs::read_dir(self.dir.join("backup"))
                    .unwrap()
                    .flatten()
                    .any(|e| std::fs::read(e.path().join("game.srm")).as_ref().ok() == Some(old)),
                "lost {old:?} in {}",
                self.dir.display()
            );
        }
    }

    fn play(&mut self, bytes: Vec<u8>, cut: usize, fault: Kind) -> bool {
        let (result, interrupted) = fault::at(cut, fault, || {
            saves::backup(&self.dir, "game.srm")?;
            saves::replace_file(&self.dir.join("game.srm"), &bytes)
        });
        if result.is_ok() {
            if !self.bytes.is_empty() {
                self.replaced.push(std::mem::take(&mut self.bytes));
            }
            self.bytes = bytes;
        } else {
            assert!(interrupted);
        }
        interrupted
    }
}

fn released(data: &Path, address: &str) -> PathBuf {
    let hash = paths::fnv1a(address.trim_end_matches('/').as_bytes()) as u32;
    data.join(format!("saves/server-{hash:08x}/1"))
}

#[test]
fn random_save_orders() {
    let count = std::env::var("ROMP_SAVE_ORDERS")
        .ok()
        .map_or(300, |s| s.parse::<usize>().unwrap());
    let mut total = [0; 7];
    let workers = if count > 1000 { 5 } else { 1 };
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..workers)
            .map(|i| {
                scope.spawn(move || run_orders(count * i / workers, count * (i + 1) / workers))
            })
            .collect();
        for job in jobs {
            for (sum, n) in total.iter_mut().zip(job.join().unwrap()) {
                *sum += n;
            }
        }
    });
    println!("{count} orders, {count} claims with numeric saves, {count} second-window checks, {count} downloads after a crash, {count} port deletions and downloads, {} original steps, {} crashes, {} full disks, {count} failed record writes, {} conflicts, {} uploads, {} double damage, {} refused tokens, {} offline uploads, {} unconfirmed runner writes",count*14,total[0],total[1],total[2],total[3],total[4],total[5],total[6],count*2);
}

fn run_orders(start: usize, count: usize) -> [usize; 7] {
    let base = tempfile::tempdir().unwrap();
    let mut second = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "app::test_ui::upgrade::orders::second_process",
            "--nocapture",
        ])
        .env("ROMP_TEST_ORDERS", base.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = std::io::BufReader::new(second.stdout.take().unwrap()).lines();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let remote = Arc::new(Mutex::new(Remote::default()));
    let a = rt.block_on(mock_romm(remote.clone()));
    let b = rt.block_on(mock_romm(remote.clone()));
    let addresses = [
        format!("{}/", a.uri()),
        format!("{}/", b.uri()),
        format!("{}/alias/", a.uri()),
    ];
    let fixture = Client::new(SERVER.parse().unwrap());
    let clients = addresses
        .each_ref()
        .map(|s| Client::new(s.parse().unwrap()));
    let connect = |url: url::Url| clients.iter().find(|c| *c.base() == url).unwrap().clone();
    let mut total = [0usize; 7];
    display();
    for batch in (start..count).step_by(50) {
        let (c, ui, _dir) = controller_on_display();
        for n in batch..count.min(batch + 50) {
            let mut seed = n as u64 + 118;
            let mut next = |limit: usize| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 32) as usize % limit
            };
            let data = base.path().join(n.to_string());
            paths::TEST_DATA.set(Some(data.clone()));
            let mut files: [File; 6] = Default::default();
            let mut owners = [None, None, None];
            for i in 0..3 {
                files[i].dir = released(&data, &addresses[i]);
                if i < 2 {
                    files[i].bytes = format!("player-{}-old-{n}", i + 1).into_bytes();
                    write_at(
                        &files[i].dir.join("game.srm"),
                        &files[i].bytes,
                        SystemTime::now(),
                    );
                }
            }
            {
                let mut store = c.shared.store.lock().unwrap();
                *store = Store::open_in_memory().unwrap();
                store.set("server", &addresses[0]);
                store.set_in_game_save_record(1, "", &saves::content_hash(b"older"), 1_700_000_000);
            }
            c.shared.tokens.save(&addresses[0], "fixture-1").unwrap();
            c.start_with(connect);
            c.set_offline(true);
            assert_eq!(c.save_dir(1), files[0].dir);
            if next(2) == 0 {
                c.signed_in(Ok(user(1, "Ann")));
                owners[0] = Some(1);
                remote.lock().unwrap().restored = true;
                let game = first_game(c.save_dir(1));
                let client = c.client.borrow().clone().unwrap();
                assert_eq!(
                    rt.block_on(saves::sync_sram(&client, &c.sync_store(), "dev", &game))
                        .unwrap(),
                    SramOutcome::Uploaded
                );
                let mut state = remote.lock().unwrap();
                let req = state.uploads.pop().unwrap();
                assert_eq!(req.headers["authorization"], "Bearer fixture-1");
                assert!(req
                    .body
                    .windows(files[0].bytes.len())
                    .any(|w| w == files[0].bytes));
                total[6] += 1;
            } else {
                total[5] += 1;
                c.signed_in(Err(Error::Unauthorized));
            }
            let (_, failed) = fault::at(0, Kind::DiskFull, || approve(&c, &clients[2], 1, "Ann"));
            assert!(failed && ui.get_pair_failed());
            assert_eq!(c.save_dir(1), files[0].dir);
            let mut steps = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];
            for j in (1..steps.len()).rev() {
                steps.swap(j, next(j + 1));
            }
            for step in steps {
                let address = match step {
                    0..=2 => step,
                    3..=7 => 2,
                    12 | 13 => 1,
                    _ => next(3),
                };
                let player = match step {
                    0 | 4 | 12 => 2,
                    1 | 3 | 13 => 1,
                    _ => 1 + next(2) as i64,
                };
                match step {
                    5 => {
                        let guard = crate::accounts::lock(&data).unwrap();
                        writeln!(second.stdin.as_mut().unwrap(), "{n}").unwrap();
                        assert!(output.by_ref().any(|line| line.unwrap() == "blocked"));
                        drop(guard);
                    }
                    8 => c.sign_out(),
                    9 | 10 if owners[address].is_some() => {
                        let copies = SignIn::stored(&addresses[address]).copies(&data);
                        std::fs::write(&copies[0], b"{").unwrap();
                        if step == 10 {
                            std::fs::write(&copies[1], b"{").unwrap();
                            owners[address] = None;
                            total[4] += 1;
                        }
                    }
                    11 => c.signed_in(Err(Error::Unauthorized)),
                    _ => {}
                }
                if address == 2 && files[2].bytes.is_empty() && owners[2].is_none() {
                    owners[2] = Some(player);
                }
                approve(
                    &c,
                    &clients[address],
                    player,
                    if step == 3 { "Renamed" } else { "Ann" },
                );
                assert_eq!(c.server(), addresses[address]);
                assert_eq!(c.account().unwrap().player.unwrap().id, player);
                let unconfirmed = owners[address].is_none();
                assert_eq!(
                    c.sync_store().unconfirmed(),
                    unconfirmed,
                    "{n} {steps:?} {step}"
                );
                let personal = owners[address].is_some_and(|id| id != player);
                let i = if personal { address + 3 } else { address };
                let file = &mut files[i];
                if personal {
                    let root = released(&data, &addresses[address]);
                    let name = root
                        .parent()
                        .unwrap()
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap();
                    let expected =
                        data.join(format!("saves/{name}-user-{player}-1577836800123456/1"));
                    if file.dir.as_os_str().is_empty() {
                        file.dir = expected.clone();
                    }
                    assert_eq!(file.dir, expected);
                }
                assert_eq!(c.save_dir(1), file.dir);
                if step == 8 {
                    c.start_with(connect);
                    c.set_offline(true);
                    assert_eq!(c.save_dir(1), file.dir);
                    assert_eq!(c.sync_store().unconfirmed(), unconfirmed);
                }
                if matches!(step, 12 | 13) {
                    assert!(unconfirmed);
                    let game = first_game(file.dir.clone());
                    let bytes = format!("player-{player}-{n}-{step}").into_bytes();
                    revision::runner_save(&c, &game, &bytes);
                    file.replaced
                        .push(std::mem::replace(&mut file.bytes, bytes));
                } else if file.bytes.is_empty() || matches!(step, 3 | 4 | 6 | 7) {
                    let game = first_game(file.dir.clone());
                    saves::begin_play(&mut c.shared.store.lock().unwrap(), &game).unwrap();
                    let cut = if matches!(step, 6 | 7) && !file.bytes.is_empty() {
                        next(3)
                    } else {
                        20
                    };
                    let kind = if step == 6 {
                        Kind::Crash
                    } else {
                        Kind::DiskFull
                    };
                    let bytes = format!("player-{player}-{n}-{step}").into_bytes();
                    let failed = file.play(bytes, cut, kind);
                    total[usize::from(step == 7)] += usize::from(failed);
                    saves::end_play(&game);
                }
                if matches!(step, 0..=4 | 10 | 11) {
                    let restored = step == 3;
                    remote.lock().unwrap().restored = restored;
                    if restored {
                        c.shared.store.lock().unwrap().set_in_game_save_record(
                            1,
                            "",
                            &saves::content_hash(&file.bytes),
                            1_700_000_000,
                        );
                    }
                    let game = first_game(c.save_dir(1));
                    let client = c.client.borrow().clone().unwrap();
                    let outcome = rt
                        .block_on(saves::sync_sram(&client, &c.sync_store(), "dev", &game))
                        .unwrap();
                    let mut remote = remote.lock().unwrap();
                    if unconfirmed || restored {
                        assert!(matches!(outcome, SramOutcome::Conflict(_)));
                        assert!(remote.uploads.is_empty());
                        total[2] += 1;
                    } else {
                        assert_eq!(outcome, SramOutcome::Uploaded);
                        assert_eq!(remote.uploads.len(), 1);
                        let req = remote.uploads.pop().unwrap();
                        assert_eq!(
                            req.headers["authorization"],
                            format!("Bearer fixture-{player}")
                        );
                        assert!(file
                            .bytes
                            .starts_with(format!("player-{player}-").as_bytes()));
                        assert!(req.body.windows(file.bytes.len()).any(|w| w == file.bytes));
                        total[3] += 1;
                    }
                }
                for file in &files {
                    file.check();
                }
            }
            c.sign_out();
            claim_and_switch(&c, &fixture, &mut next, || {
                writeln!(second.stdin.as_mut().unwrap(), "port {n}").unwrap();
                assert!(output.by_ref().any(|line| line.unwrap() == "blocked"));
            });
            c.sign_out();
            std::fs::remove_dir_all(data).unwrap();
            if count - start >= 500 && (n + 1 - start).is_multiple_of(500) {
                println!("Orders {start}..{} passed", n + 1);
            }
        }
    }
    drop(second.stdin.take());
    assert!(second.wait().unwrap().success());
    total
}

fn claim_and_switch(
    c: &Rc<Controller>,
    client: &Client,
    next: &mut impl FnMut(usize) -> usize,
    mut second_window: impl FnMut(),
) {
    old_saves(SERVER);
    approve(c, client, 1, "Ann");
    let games = [1, 2].map(|id| GameSaves {
        rom_id: id,
        ..first_game(c.save_dir(id))
    });
    for game in &games {
        revision::runner_save(c, game, &[1, game.rom_id as u8]);
    }
    c.sign_out();
    approve(c, client, 2, "Bo");
    let numeric = [3, next(256) as u8];
    write_at(
        &paths::data_dir().join("saves/3/game.srm"),
        &numeric,
        SystemTime::now(),
    );
    let chosen = next(2);
    let claim = || {
        c.identify(
            SERVER,
            c.account().unwrap().player.unwrap(),
            Some(games[chosen].rom_id),
        )
    };
    let fault = if next(2) == 0 {
        Kind::Crash
    } else {
        Kind::DiskFull
    };
    let (result, _) = fault::at(next(15), fault, claim);
    if result.is_err() {
        claim().unwrap();
    }
    let sync = c.sync_store();
    let old = c.save_dir(3);
    assert!(saves::awaiting_answer(&old));
    assert!(revision::copies(&old).contains(&numeric.to_vec()));
    for (i, game) in games.iter().enumerate() {
        assert_eq!(sync.needs_answer(game), i != chosen);
        revision::runner_save(c, game, &[2, game.rom_id as u8]);
        assert!(revision::copies(&game.dir).contains(&vec![1, game.rom_id as u8]));
    }
    let first = next(2);
    let delete = next(3);
    let crash = (delete + 1 + next(3)) % 4;
    let busy = next(4);
    let mut expected: [Option<Vec<u8>>; 2] = [None, None];
    let mut archives = [PathBuf::new(), PathBuf::new()];
    for step in 0..4 {
        let player = (step + first) % 2;
        approve(c, client, player as i64 + 1, "Renamed");
        c.set_offline(true);
        let (game, root) = revision::port(c);
        archives[player] = game.sram_path();
        let file = root.join("Save/progress");
        let start = || saves::begin_play(&mut c.shared.store.lock().unwrap(), &game);
        let (result, _) = fault::at(next(16), fault, start);
        let playing = result.unwrap_or_else(|_| start().unwrap());
        assert_eq!(std::fs::read(&file).ok(), expected[player]);
        let bytes = vec![player as u8, step as u8, next(256) as u8];
        write_at(&file, &bytes, SystemTime::now());
        expected[player] = Some(bytes);
        if step == busy {
            second_window();
        }
        drop(playing);
        if step == crash {
            c.shared.store.lock().unwrap().set_local_path(1, None);
            let downloaded = revision::redownload(c, &root).unwrap();
            c.download_finished(1, Ok(downloaded), vec![], true);
            assert_eq!(std::fs::read(&file).ok(), expected[player]);
        } else {
            saves::end_play(&game);
        }
        if step == delete {
            c.delete_game();
            assert!(!root.exists());
            revision::port(c);
            c.download_finished(1, Ok(root), vec![], true);
            assert_eq!(std::fs::read(file).ok(), expected[player]);
        }
        if step == 3 {
            saves::settle_last_play(&c.sync_store(), &game).unwrap();
            for (who, expected) in expected.iter().enumerate() {
                let zip = std::fs::read(&archives[who]).unwrap();
                let files = game.folder.as_ref().unwrap().read_zip(&zip).unwrap();
                assert_eq!(
                    files,
                    vec![("Save/progress".to_string(), expected.clone().unwrap())]
                );
            }
        }
    }
}
