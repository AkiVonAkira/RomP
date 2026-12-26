use super::*;
use crate::swap::fault::{self, Kind};
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};

fn player(id: i64, name: &str) -> SignIn {
    SignIn::new(
        "http://fixture/",
        &format!("fixture-{id}"),
        Some(Account {
            server: paths::server_key("http://fixture/"),
            id,
            name: name.into(),
        }),
    )
}

fn open(first: &Path, who: &SignIn) -> io::Result<PathBuf> {
    let dir = enter(first, who)?;
    let mut files = Vec::new();
    crate::azahar_saves::files_in(&dir, &mut files)?;
    for path in files
        .iter()
        .filter(|p| p.extension().is_some_and(|ext| ext == "srm"))
    {
        let bytes = std::fs::read(path)?;
        assert_eq!(
            bytes.first(),
            Some(&(who.account.as_ref().unwrap().id as u8)),
            "wrong owner at {}",
            path.display()
        );
    }
    Ok(dir)
}

#[test]
fn second_process() {
    let Some(base) = std::env::var_os("ROMP_TEST_ORDERS") else {
        return;
    };
    for line in std::io::stdin().lock().lines() {
        let n: usize = line.unwrap().parse().unwrap();
        let dir = open(
            &Path::new(&base)
                .join(n.to_string())
                .join("saves")
                .join(paths::server_key("http://fixture/")),
            &player(2, "Ann"),
        )
        .unwrap();
        println!("\nfolder {}", dir.file_name().unwrap().to_str().unwrap());
        std::io::stdout().flush().unwrap();
    }
}

#[test]
fn random_save_orders() {
    let count = std::env::var("ROMP_SAVE_ORDERS")
        .ok()
        .map_or(300, |s| s.parse::<usize>().unwrap());
    let base = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let mut second = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "accounts::orders::second_process", "--nocapture"])
        .env("ROMP_TEST_ORDERS", base.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = io::BufReader::new(second.stdout.take().unwrap()).lines();
    let mut events = [0usize; 9];
    let mut interrupted = [0usize; 2];
    let mut writes = 0;
    for n in 0..count {
        let mut seed = n as u64 + 1;
        let mut next = |bound: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 32) % bound
        };
        let data = base.path().join(n.to_string());
        let parent = data.join("saves");
        store.remove(JUDGED);
        store.remove(FIRST_OWNER);
        let first = parent.join(paths::server_key("http://fixture/"));
        let mut written = Vec::new();
        if n % 3 == 0 {
            std::fs::create_dir_all(first.join("7")).unwrap();
            std::fs::write(first.join("7/game.srm"), [1, 255]).unwrap();
            written.push([1, 255]);
        }
        let mut who = Some(player(1, "Ann"));
        let stored = if n % 2 == 0 { who.clone() } else { None };
        let mut online = true;
        let mut steps = [0, 1, 2, 3, 4, 5, 6, 6, 7, 8, 6, 0];
        for i in (1..steps.len()).rev() {
            steps.swap(i, next(i as u64 + 1) as usize);
        }
        for (index, step) in steps.into_iter().enumerate() {
            events[step] += 1;
            let user = who.clone().unwrap_or_else(|| player(1, "Ann"));
            match step {
                0 => {
                    judge_once(&store, &data, stored.as_ref());
                    if let Some(sign_in) = &who {
                        open(&first, sign_in).unwrap();
                    }
                }
                1 | 7 => {
                    let kind = if step == 1 {
                        Kind::Crash
                    } else {
                        Kind::DiskFull
                    };
                    let after = next(13) as usize;
                    let result = fault::at(after, kind, || {
                        judge_once(&store, &data, stored.as_ref());
                        let dir = open(&first, &user)?.join("7");
                        remember(&dir, true)?;
                        let save = dir.join("game.srm");
                        let bytes = [user.account.as_ref().unwrap().id as u8, index as u8];
                        crate::saves::backup(&dir, "game.srm")?;
                        crate::saves::replace_file(&save, &bytes)?;
                        written.push(bytes);
                        remember(&dir, false)
                    })
                    .0;
                    if result.is_err() {
                        LIVE.lock().unwrap().retain(|p, _| !p.starts_with(&data));
                    }
                    interrupted[usize::from(step == 7)] += usize::from(result.is_err());
                }
                2 => {
                    online = true;
                    who = Some(player(1 + next(2) as i64, "Ann"));
                }
                3 => who = None,
                4 => {
                    if let Some(account) = who.as_mut().and_then(|w| w.account.as_mut()) {
                        account.name = "renamed".into();
                    }
                }
                5 => {
                    writeln!(second.stdin.as_mut().unwrap(), "{n}").unwrap();
                    let a = open(&first, &player(1, "Ann")).unwrap();
                    let b = output
                        .by_ref()
                        .find_map(|line| line.unwrap().strip_prefix("folder ").map(str::to_owned))
                        .unwrap();
                    assert_ne!(a, parent.join(b), "order {n}");
                }
                6 => {
                    let Some(who) = &who else { continue };
                    let dir = open(&first, who).unwrap().join("7");
                    remember(&dir, true).unwrap();
                    let bytes = [who.account.as_ref().unwrap().id as u8, index as u8];
                    crate::saves::backup(&dir, "game.srm").unwrap();
                    crate::saves::replace_file(&dir.join("game.srm"), &bytes).unwrap();
                    written.push(bytes);
                    remember(&dir, false).unwrap();
                }
                8 => {
                    online = false;
                    let mut offline = user.clone();
                    offline.account = None;
                    let dir = enter(&first, &offline).unwrap();
                    if let Ok(bytes) = std::fs::read(dir.join("7/game.srm")) {
                        assert_eq!(
                            bytes.first(),
                            Some(&(user.account.as_ref().unwrap().id as u8))
                        );
                    }
                }
                _ => unreachable!(),
            }
            if !online && who.is_none() {
                assert!(
                    enter(&first, &SignIn::new("http://fixture/", "offline", None))
                        .unwrap()
                        .join("7/game.srm")
                        .try_exists()
                        .is_ok_and(|exists| !exists)
                );
            }
        }
        for id in [1, 2] {
            open(&first, &player(id, "Ann")).unwrap();
        }
        let mut files = Vec::new();
        crate::azahar_saves::files_in(&parent, &mut files).unwrap();
        let found: Vec<_> = files
            .iter()
            .filter(|p| p.extension().is_some_and(|s| s == "srm"))
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        for bytes in &written {
            assert!(
                found.iter().any(|b| b == bytes),
                "order {n} lost {bytes:?}: {steps:?}"
            );
        }
        writes += written.len();
        std::fs::remove_dir_all(data).unwrap();
    }
    drop(second.stdin.take());
    assert!(second.wait().unwrap().success());
    println!(
        "{count} orders, {writes} saves, {} interrupted, {} disk full, events {events:?}",
        interrupted[0], interrupted[1]
    );
}
