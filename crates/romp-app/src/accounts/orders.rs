use super::*;
use crate::{
    saves,
    swap::fault::{self, Kind},
};
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};

const ANN: Account = Account {
    id: 1,
    created_us: 123,
};
const BO: Account = Account {
    id: 2,
    created_us: 234,
};
const SERVER: &str = "http://fixture/";

#[test]
fn one_bad_copy_is_repaired_and_two_damaged_copies_leave_the_folder_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let first = pair(data, 7, ANN).unwrap();
    for copy in COPIES {
        std::fs::write(data.join(copy), b"{}").unwrap();
        assert_eq!(pair(data, 8, BO).unwrap(), SignIn::Personal(BO));
        assert_eq!(read(&data.join(copy)).unwrap().unwrap().owner, Some(ANN));
    }
    for copy in COPIES {
        std::fs::write(data.join(copy), b"damaged").unwrap();
    }
    let next = pair(data, 7, BO).unwrap();
    assert_eq!(first.saves(data), next.saves(data));
    assert_eq!(next.account(), Some(BO));
}

#[test]
fn one_unreadable_copy_does_not_hide_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    pair(data, 7, ANN).unwrap();
    let bad = data.join(COPIES[0]);
    std::fs::remove_file(&bad).unwrap();
    std::fs::create_dir(&bad).unwrap();
    assert_eq!(pair(data, 7, BO).unwrap(), SignIn::Personal(BO));
    std::fs::remove_dir(&bad).unwrap();
    pair(data, 7, BO).unwrap();
    assert_eq!(read(&bad).unwrap().unwrap().owner, Some(ANN));
}

fn check(data: &Path, who: SignIn, expected: Account) {
    let root = who.saves(data);
    let mut files = Vec::new();
    if root.exists() {
        crate::azahar_saves::files_in(&root, &mut files).unwrap();
    }
    for path in files
        .iter()
        .filter(|p| p.extension().is_some_and(|ext| ext == "srm"))
    {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(
            bytes.first(),
            Some(&(expected.id as u8)),
            "wrong owner at {}",
            path.display()
        );
    }
}

fn play(data: &Path, who: SignIn, bytes: [u8; 2]) -> io::Result<()> {
    let dir = who.saves(data).join("7");
    saves::backup(&dir, "game.srm")?;
    saves::replace_file(&dir.join("game.srm"), &bytes)
}

#[test]
fn second_process() {
    let Some(base) = std::env::var_os("ROMP_TEST_ORDERS") else {
        return;
    };
    for line in std::io::stdin().lock().lines() {
        let n: usize = line.unwrap().parse().unwrap();
        let data = Path::new(&base).join(n.to_string());
        assert!(
            pair(&data, 7, BO).is_err(),
            "competing process acquired the lock"
        );
        println!("\nblocked");
        std::io::stdout().flush().unwrap();
    }
}

#[test]
fn random_save_orders() {
    let count = std::env::var("ROMP_SAVE_ORDERS")
        .ok()
        .map_or(300, |s| s.parse::<usize>().unwrap());
    let base = tempfile::tempdir().unwrap();
    let mut second = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "accounts::orders::second_process", "--nocapture"])
        .env("ROMP_TEST_ORDERS", base.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = io::BufReader::new(second.stdout.take().unwrap()).lines();
    let mut interrupted = [0usize; 3];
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
        let mut folder = paths::server_hash(SERVER);
        let old = SignIn::stored(SERVER);
        let mut written = vec![[1, 255]];
        play(&data, old, written[0]).unwrap();
        let (attempt, failed) =
            fault::at(next(4) as usize, Kind::Once, || old.confirm(&data, None));
        assert!(failed && attempt.is_err());
        interrupted[2] += 1;
        check(&data, old, ANN);
        let mut who = Some(pair(&data, folder, ANN).unwrap());
        let mut user = ANN;
        let mut steps = [0, 1, 2, 3, 4, 5, 6, 6, 7, 8, 9, 10, 11, 6, 0];
        for i in (1..steps.len()).rev() {
            steps.swap(i, next(i as u64 + 1) as usize);
        }
        for (index, step) in steps.into_iter().enumerate() {
            let bytes = [user.id as u8, index as u8];
            match step {
                0 | 8 => {
                    if let Some(active) = who {
                        let online = step == 0;
                        assert_eq!(
                            active.confirm(&data, online.then_some(user)).unwrap(),
                            active
                        );
                        if !online {
                            play(&data, active, bytes).unwrap();
                            written.push(bytes);
                        }
                    }
                }
                1 | 7 => {
                    let kind = if step == 1 {
                        Kind::Crash
                    } else {
                        Kind::DiskFull
                    };
                    let active = who.unwrap_or_else(|| pair(&data, folder, user).unwrap());
                    let (result, failed) =
                        fault::at(next(3) as usize, kind, || play(&data, active, bytes));
                    if result.is_ok() {
                        written.push(bytes);
                    }
                    interrupted[usize::from(step == 7)] += usize::from(failed);
                    who = Some(pair(&data, folder, user).unwrap());
                }
                2 | 4 | 9 | 10 => {
                    if step == 2 {
                        user = if user == ANN { BO } else { ANN };
                    }
                    if step == 4 {
                        let renamed:User=serde_json::from_value(serde_json::json!({"id":user.id,"username":"Ann","created_at":format!("1970-01-01T00:00:00.{:06}Z",user.created_us)})).unwrap();
                        assert_eq!(Account::from_user(&renamed), Some(user));
                    }
                    if step == 9 {
                        folder = paths::server_hash("http://new/");
                    }
                    who = Some(pair(&data, folder, user).unwrap());
                }
                3 => who = None,
                5 => {
                    let guard = lock(&data).unwrap();
                    writeln!(second.stdin.as_mut().unwrap(), "{n}").unwrap();
                    assert!(output.by_ref().any(|line| line.unwrap() == "blocked"));
                    drop(guard);
                    check(&data, pair(&data, folder, BO).unwrap(), BO);
                }
                6 => {
                    if let Some(active) = who {
                        play(&data, active, bytes).unwrap();
                        written.push(bytes);
                    }
                }
                11 => {
                    let copy = data.join(COPIES[next(2) as usize]);
                    std::fs::write(copy, b"damaged").unwrap();
                    let (result, failed) =
                        fault::at(next(2) as usize, Kind::Crash, || pair(&data, folder, user));
                    assert!(failed);
                    interrupted[0] += 1;
                    check(&data, result.unwrap(), user);
                    who = Some(pair(&data, folder, user).unwrap());
                }
                _ => unreachable!(),
            }
            if let Some(active) = who {
                check(&data, active, user);
            }
        }
        let mut found = Vec::new();
        for player in [ANN, BO] {
            let active = pair(&data, folder, player).unwrap();
            check(&data, active, player);
            if player == ANN {
                assert_eq!(active.saves(&data), old.saves(&data));
            }
            let root = active.saves(&data);
            if root.exists() {
                crate::azahar_saves::files_in(&root, &mut found).unwrap();
            }
        }
        let saved: Vec<_> = found
            .iter()
            .filter(|p| p.extension().is_some_and(|ext| ext == "srm"))
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        for bytes in &written {
            assert!(
                saved.iter().any(|b| b == bytes),
                "order {n} lost {bytes:?}: {steps:?}"
            );
        }
        writes += written.len();
        std::fs::remove_dir_all(data).unwrap();
    }
    drop(second.stdin.take());
    assert!(second.wait().unwrap().success());
    println!(
        "{count} orders, {writes} saves, {} interrupted, {} disk full, {} failed ownership writes",
        interrupted[0], interrupted[1], interrupted[2]
    );
}
