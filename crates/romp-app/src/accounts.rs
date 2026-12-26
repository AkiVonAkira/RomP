//! Whose saves a folder holds. A game has the same id for every user of a RomM server, so what one
//! of them played must never pass for the next one's. No folder is moved or renamed for this: the
//! first account to use one keeps it, under the name every version of RomP knows, and each other
//! account gets its own beside it.
//!
//! A file in each folder says whose it is, and nothing else does. Folders of an older RomP, which
//! wrote no such file, get theirs once, at the first start after the update (`judge_once`).
use crate::paths;
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

const CLAIM: &str = ".romp-account";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// The server's `paths::server_key`.
    pub server: String,
    pub id: i64,
    pub name: String,
}

impl Account {
    /// How sure it is that both are one account, 0 when they are not. RomM lets a user be renamed,
    /// and gives users new ids when it is installed again.
    fn likeness(&self, other: &Account) -> u8 {
        if self.server != other.server {
            return 0;
        }
        let name = !self.name.is_empty() && self.name.eq_ignore_ascii_case(&other.name);
        u8::from(self.id == other.id) * 2 + u8::from(name)
    }

    pub fn is(&self, other: &Account) -> bool {
        self.likeness(other) > 0
    }
}

/// A sign-in to a server, and whose it is once RomM has said so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    server: String,
    mark: u32,
    pub account: Option<Account>,
}

impl SignIn {
    pub fn new(server: &str, token: &str, account: Option<Account>) -> Self {
        Self {
            server: paths::server_key(server),
            mark: crate::store::token_mark(token),
            account,
        }
    }
}

/// Whose a folder is, as the file in it says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Owner {
    Account(Account),
    /// Whoever this sign-in turns out to be. No other sign-in can take the folder.
    SignIn {
        server: String,
        sign_in: u32,
    },
    /// Saves an older version of RomP left without a way to tell whose they are.
    Unknown {
        unknown: bool,
    },
}

const UNKNOWN: Owner = Owner::Unknown { unknown: true };

impl Owner {
    fn of(who: &SignIn) -> Self {
        match &who.account {
            Some(account) => Self::Account(account.clone()),
            None => Self::SignIn {
                server: who.server.clone(),
                sign_in: who.mark,
            },
        }
    }

    /// How sure it is that the folder is this sign-in's, 0 when it is not.
    fn likeness(&self, who: &SignIn) -> u8 {
        match self {
            Self::Account(account) => who.account.as_ref().map_or(0, |a| account.likeness(a)),
            Self::SignIn { server, sign_in } if (server, sign_in) == (&who.server, &who.mark) => 4,
            _ => 0,
        }
    }
}

fn owner(folder: &Path) -> io::Result<Option<Owner>> {
    match std::fs::read(folder.join(CLAIM)) {
        Ok(json) => Ok(Some(serde_json::from_slice(&json)?)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn names(dir: &Path) -> io::Result<Vec<String>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Whether anything but the file that says whose it is is in a folder.
fn used(folder: &Path) -> io::Result<bool> {
    Ok(names(folder)?.iter().any(|name| !name.starts_with(CLAIM)))
}

/// Whether a folder has saves of which RomP can't tell whose they are.
pub fn apart(folder: &Path, who: &SignIn) -> bool {
    used(folder).unwrap_or(true)
        && owner(folder).map_or(true, |owner| {
            owner.is_none_or(|o| !matches!(o, Owner::Account(_)) && o.likeness(who) == 0)
        })
}

const JUDGED: &str = "old_saves_judged";

/// Writes down whose the saves of an older RomP are, once, before anything changes the settings
/// it left. The mark that it is done comes last: until then the settings are the same and give
/// the same answer. A folder that got none, as on a full disk, stays no one's.
pub fn judge_once(store: &Store, data: &Path, server: Option<&str>, token: Option<&str>) {
    if store.get(JUDGED).is_some() {
        return;
    }
    // Only this version says whose a sign-in is, or that it is another account's.
    let newer = store.get("account").is_some() || server != store.get("server").as_deref();
    let id = store.get("romm_user_id").and_then(|id| id.parse().ok());
    let judged = servers(data).and_then(|here| {
        let sole = here.first().filter(|_| here.len() == 1);
        let maker = match (server, token, id, sole) {
            _ if newer => None,
            (Some(server), Some(token), _, _) => Some(Owner::of(&SignIn::new(server, token, None))),
            (server, None, Some(id), Some(sole))
                if server.is_none_or(|server| paths::server_key(server) == *sole) =>
            {
                Some(Owner::Account(Account {
                    server: sole.clone(),
                    id,
                    name: String::new(),
                }))
            }
            _ => None,
        };
        judge(data, &here, maker.as_ref())
    });
    if let Err(e) = judged {
        tracing::warn!("telling whose the saves here are: {e}");
    }
    store.set(JUDGED, "1");
}

/// The servers that saves or games here are from.
fn servers(data: &Path) -> io::Result<Vec<String>> {
    let mut here = names(&data.join("saves"))?;
    here.extend(names(&data.join("roms"))?);
    here.retain(|name| name.starts_with("server-"));
    let key = paths::server_key("").len();
    let mut here: Vec<String> = here
        .into_iter()
        .map(|name| name.chars().take(key).collect())
        .collect();
    here.sort();
    here.dedup();
    Ok(here)
}

/// `maker` made the saves of its server, and those of no server in particular when it is the
/// only one.
fn judge(data: &Path, here: &[String], maker: Option<&Owner>) -> io::Result<()> {
    let saves = data.join("saves");
    let at = |maker: &Owner| match maker {
        Owner::Account(Account { server, .. }) | Owner::SignIn { server, .. } => server.clone(),
        Owner::Unknown { .. } => String::new(),
    };
    let name = |folder: &Path, maker: Option<&Owner>| -> io::Result<()> {
        if owner(folder)?.is_none() && used(folder)? {
            write(folder, maker.unwrap_or(&UNKNOWN))?;
        }
        Ok(())
    };
    for server in here {
        name(&saves.join(server), maker.filter(|m| at(m) == *server))?;
    }
    let sole = maker.filter(|maker| here.iter().all(|server| *server == at(maker)));
    let lichii = data.join("lichii");
    if lichii.is_dir() {
        name(&lichii, sole)?;
    }
    let Some(maker) = sole else {
        return Ok(());
    };
    // From before RomP told servers apart. Left where they are, they are no one's.
    let first = saves.join(at(maker));
    for game in names(&saves)?.iter().filter(|n| n.parse::<i64>().is_ok()) {
        if owner(&first)?.is_none() {
            write(&first, maker)?;
        }
        let to = first.join(game);
        if owner(&first)?.as_ref() == Some(maker) && !to.exists() {
            std::fs::rename(saves.join(game), to)?;
        }
    }
    Ok(())
}

fn beside(first: &Path, ending: &str) -> PathBuf {
    let mut name = first.file_name().unwrap_or_default().to_os_string();
    name.push(format!("-{ending}"));
    first.with_file_name(name)
}

/// The folder a sign-in has where `first` is the one RomP used before it told accounts apart, and
/// which is that sign-in's from now on. None when the ones here are or may be someone else's and
/// RomM hasn't said who is signed in.
pub fn enter(first: &Path, who: &SignIn) -> io::Result<Option<PathBuf>> {
    let folder = folder(first, who)?;
    if let Some(folder) = &folder {
        let new = Owner::of(who);
        if owner(folder)?.as_ref() != Some(&new) {
            write(folder, &new)?;
        }
    }
    Ok(folder)
}

fn folder(first: &Path, who: &SignIn) -> io::Result<Option<PathBuf>> {
    let start = format!(
        "{}-",
        first.file_name().unwrap_or_default().to_string_lossy()
    );
    let taken = owner(first)?;
    let mut best = taken.as_ref().map_or(0, |owner| owner.likeness(who));
    let mut found = first.to_path_buf();
    let mut others = false;
    let around = first.parent().unwrap_or(Path::new("."));
    for name in names(around)?.iter().filter(|n| n.starts_with(&start)) {
        let path = around.join(name);
        let Some(theirs) = path.is_dir().then(|| owner(&path)).transpose()?.flatten() else {
            continue;
        };
        others = true;
        if theirs.likeness(who) > best {
            best = theirs.likeness(who);
            found = path;
        }
    }
    if best > 0 {
        return Ok(Some(found));
    }
    let free = !matches!(taken, Some(Owner::Account(_))) && !used(first)?;
    let Some(account) = &who.account else {
        return Ok((free && !others).then(|| first.to_path_buf()));
    };
    if free {
        return Ok(Some(first.to_path_buf()));
    }
    let own = format!("{}-{}", account.server, account.id);
    let mut path = beside(first, &own);
    let mut n = 2;
    while path.exists() {
        path = beside(first, &format!("{own}-{n}"));
        n += 1;
    }
    Ok(Some(path))
}

fn write(folder: &Path, owner: &Owner) -> io::Result<()> {
    crate::saves::replace_file(&folder.join(CLAIM), &serde_json::to_vec(owner)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(server: &str, id: i64, name: &str) -> Account {
        Account {
            server: server.into(),
            id,
            name: name.into(),
        }
    }

    fn sign_in(token: &str, account: Option<&Account>) -> SignIn {
        SignIn {
            server: "server-1".into(),
            mark: crate::store::token_mark(token),
            account: account.cloned(),
        }
    }

    fn enter(first: &Path, who: &Account) -> PathBuf {
        super::enter(first, &sign_in("t", Some(who)))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_plain_file_beside_the_saves_is_no_ones_folder() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        std::fs::write(data.path().join("server-1-backup.zip"), b"zip").unwrap();
        std::fs::write(data.path().join("server-1-server-1-2"), b"file").unwrap();
        assert_eq!(enter(&first, &who("server-1", 1, "ada")), first);
        let bos = enter(&first, &who("server-1", 2, "bo"));
        assert!(bos.is_dir() && bos != first);
    }

    #[test]
    fn the_second_account_on_a_server_never_gets_the_first_ones_folder() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        let (ada, bo) = (who("server-1", 1, "ada"), who("server-1", 2, "bo"));
        enter(&first, &ada);
        std::fs::create_dir_all(first.join("7")).unwrap();
        std::fs::write(first.join("7/game.srm"), b"ada's").unwrap();
        for _ in 0..2 {
            assert_eq!(enter(&first, &ada), first, "where older versions look");
            let other = enter(&first, &bo);
            assert_ne!(other, first);
            assert!(!other.join("7").exists());
        }
        assert_eq!(std::fs::read(first.join("7/game.srm")).unwrap(), b"ada's");
        let none = super::enter(&first, &sign_in("t2", None)).unwrap();
        assert_eq!(none, None, "anyone's");
    }

    #[test]
    fn a_new_folder_stays_with_its_sign_in_until_romm_says_whose_that_is() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        let ada = who("server-1", 1, "ada");
        let unsaid = sign_in("t", None);
        assert_eq!(super::enter(&first, &unsaid).unwrap(), Some(first.clone()));
        std::fs::create_dir_all(first.join("7")).unwrap();
        assert_eq!(super::enter(&first, &unsaid).unwrap(), Some(first.clone()));
        let other = sign_in("t2", None);
        assert_eq!(super::enter(&first, &other).unwrap(), None);
        assert!(apart(&first, &other) && !apart(&first, &unsaid));
        let elsewhere = super::enter(&first, &sign_in("t2", Some(&ada))).unwrap();
        assert_ne!(elsewhere, Some(first.clone()));
        assert_eq!(enter(&first, &ada), first);
        assert!(!apart(&first, &sign_in("t2", None)), "known by now");
    }

    #[test]
    fn a_folder_with_saves_and_no_owner_is_free_for_no_one() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        std::fs::create_dir_all(first.join("7")).unwrap();
        for named in [false, true] {
            if named {
                write(&first, &UNKNOWN).unwrap();
            }
            for account in [None, Some(&who("server-1", 1, "ada"))] {
                let who = sign_in("t", account);
                assert_ne!(super::enter(&first, &who).unwrap(), Some(first.clone()));
                assert!(apart(&first, &who));
            }
        }
        std::fs::remove_dir(first.join("7")).unwrap();
        assert_eq!(enter(&first, &who("server-1", 2, "bo")), first);
    }

    #[test]
    fn accounts_without_a_name_are_told_apart() {
        assert!(!who("server-1", 1, "").is(&who("server-1", 2, "")));
        assert!(who("server-1", 1, "").is(&who("server-1", 1, "ada")));
    }

    #[test]
    fn a_renamed_user_and_a_server_installed_again_keep_their_folder() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        enter(&first, &who("server-1", 1, "ada"));
        let bos = enter(&first, &who("server-1", 2, "bo"));
        assert_eq!(enter(&first, &who("server-1", 1, "ada-l")), first);
        assert_eq!(enter(&first, &who("server-1", 9, "Bo")), bos);
    }

    #[test]
    fn a_switch_profile_stays_with_the_server_it_was_played_on() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("lichii");
        let (here, there) = (who("server-1", 1, "ada"), who("server-2", 1, "ada"));
        assert_eq!(enter(&first, &here), first);
        let other = enter(&first, &there);
        assert_ne!(other, first);
        assert_eq!(enter(&first, &here), first);
        assert_eq!(enter(&first, &there), other);
    }

    #[test]
    fn a_claim_that_cannot_be_read_gives_no_ones_folder() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join(CLAIM), b"{").unwrap();
        let ada = who("server-1", 1, "ada");
        assert!(super::enter(&first, &sign_in("t", Some(&ada))).is_err());
        assert!(super::enter(&first, &sign_in("t", None)).is_err());
    }

    const A: &str = "http://a/";
    const B: &str = "http://b/";

    struct Old {
        _dir: tempfile::TempDir,
        data: PathBuf,
        store: Store,
        token: Option<&'static str>,
    }

    impl Old {
        fn new(server: Option<&str>, token: Option<&'static str>, id: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open_in_memory().unwrap();
            for (key, value) in [("server", server), ("romm_user_id", id)] {
                if let Some(value) = value {
                    store.set(key, value);
                }
            }
            let data = dir.path().to_path_buf();
            Self {
                _dir: dir,
                data,
                store,
                token,
            }
        }

        fn save(&self, server: &str) -> PathBuf {
            let first = paths::server_saves_dir(&self.data, server);
            self.put(&first.join("7"));
            first
        }

        fn put(&self, folder: &Path) {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("game.srm"), b"old").unwrap();
        }

        fn judge(&self) {
            let server = self.store.server();
            judge_once(&self.store, &self.data, server.as_deref(), self.token);
        }
    }

    fn named(server: &str, id: i64) -> Option<Owner> {
        Some(Owner::Account(who(&paths::server_key(server), id, "")))
    }

    #[test]
    fn old_saves_are_the_old_sign_ins_only_where_that_is_certain() {
        let signed_in = Some(Owner::of(&SignIn::new(A, "t", None)));
        let unknown = Some(UNKNOWN);
        for (server, token, id, two, here, lichii) in [
            (Some(A), Some("t"), Some("1"), false, &signed_in, &signed_in),
            (Some(A), Some("t"), None, true, &signed_in, &unknown),
            (None, None, Some("1"), false, &named(A, 1), &named(A, 1)),
            (Some(A), None, Some("1"), false, &named(A, 1), &named(A, 1)),
            (Some(B), None, Some("1"), false, &unknown, &unknown),
            (None, None, Some("1"), true, &unknown, &unknown),
            (None, None, None, false, &unknown, &unknown),
            (Some(B), Some("t"), Some("1"), false, &unknown, &unknown),
        ] {
            let old = Old::new(server, token, id);
            let first = old.save(A);
            old.put(&old.data.join("lichii/user"));
            if two {
                let theirs = old.save(B);
                old.judge();
                assert_eq!(owner(&theirs).unwrap(), unknown);
            }
            old.judge();
            let case = format!("{server:?} {token:?} {id:?} {two}");
            assert_eq!(owner(&first).unwrap(), *here, "{case}");
            assert_eq!(owner(&old.data.join("lichii")).unwrap(), *lichii, "{case}");
        }
    }

    #[test]
    fn games_of_two_servers_leave_it_open_whose_the_switch_saves_are() {
        let old = Old::new(Some(A), Some("t"), None);
        old.put(&old.data.join("lichii/user"));
        for server in [A, B] {
            let games = old.data.join("roms").join(paths::server_key(server));
            std::fs::create_dir_all(games).unwrap();
        }
        old.judge();
        let lichii = old.data.join("lichii");
        assert_eq!(owner(&lichii).unwrap(), Some(UNKNOWN));
    }

    #[test]
    fn a_kill_before_the_judging_is_marked_done_changes_nothing() {
        let old = Old::new(None, None, Some("1"));
        let first = old.save(A);
        old.put(&old.data.join("saves/8"));
        old.judge();
        assert!(first.join("8/game.srm").is_file());
        old.store.remove(JUDGED);
        std::fs::rename(first.join("8"), old.data.join("saves/8")).unwrap();
        old.judge();
        assert_eq!(owner(&first).unwrap(), named(A, 1));
        assert!(first.join("8/game.srm").is_file());
    }

    #[test]
    fn what_an_older_romp_writes_after_the_judging_is_no_ones() {
        let old = Old::new(Some(A), Some("t"), Some("1"));
        old.judge();
        let first = old.save(A);
        old.judge();
        let who = SignIn::new(A, "t", None);
        assert_eq!(super::enter(&first, &who).unwrap(), None);
        assert!(apart(&first, &who));
    }

    #[test]
    fn saves_from_before_servers_were_told_apart_go_only_to_the_only_server() {
        for two in [false, true] {
            let old = Old::new(Some(A), Some("t"), None);
            let legacy = old.data.join("saves/7");
            old.put(&legacy);
            if two {
                old.save(B);
            }
            old.judge();
            let first = paths::server_saves_dir(&old.data, A);
            assert_eq!(first.join("7/game.srm").is_file(), !two);
            assert_eq!(legacy.exists(), two);
        }
    }
}
