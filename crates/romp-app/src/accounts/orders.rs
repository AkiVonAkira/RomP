use super::*;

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
    let first = SignIn::pair(data, SERVER, ANN).unwrap();
    let copies = first.copies(data);
    for copy in &copies {
        std::fs::write(copy, b"{}").unwrap();
        assert!(SignIn::pair(data, SERVER, BO).unwrap().personal());
        assert_eq!(
            std::fs::read(&copies[0]).unwrap(),
            std::fs::read(&copies[1]).unwrap()
        );
    }
    for copy in copies {
        std::fs::write(copy, b"damaged").unwrap();
    }
    let next = SignIn::pair(data, SERVER, BO).unwrap();
    assert_eq!(first.saves(data), next.saves(data));
    assert!(next.unconfirmed());
}

#[test]
fn one_unreadable_copy_does_not_hide_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let [bad, good] = SignIn::pair(data, SERVER, ANN).unwrap().copies(data);
    std::fs::remove_file(&bad).unwrap();
    std::fs::create_dir(&bad).unwrap();
    assert!(SignIn::pair(data, SERVER, BO).unwrap().personal());
    std::fs::remove_dir(&bad).unwrap();
    SignIn::pair(data, SERVER, BO).unwrap();
    assert_eq!(std::fs::read(bad).unwrap(), std::fs::read(good).unwrap());
}

#[test]
fn restarting_a_personal_sign_in_never_claims_the_original_folder() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let first = SignIn::pair(data, SERVER, ANN).unwrap();
    std::fs::create_dir_all(first.saves(data)).unwrap();
    let bo = SignIn::pair(data, SERVER, BO).unwrap();
    for file in first.copies(data) {
        std::fs::remove_file(file).unwrap();
    }
    bo.identify(data, BO, Intent::Stored).unwrap();
    assert!(SignIn::pair(data, SERVER, ANN).unwrap().unconfirmed());
}

#[test]
#[cfg(unix)]
fn a_child_with_the_same_file_handle_does_not_keep_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let guard = lock(dir.path()).unwrap();
    let _inherited = guard.0.try_clone().unwrap();
    assert!(lock(dir.path()).is_err());
    drop(guard);
    let _next = lock(dir.path()).unwrap();
}
