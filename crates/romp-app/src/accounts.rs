//! Whose saves a folder holds. A game has the same id for every user of a RomM server, so what one
//! of them played must never pass for the next one's. No folder is moved or renamed for this: the
//! first account to use one keeps it, under the name every version of RomP knows, and each other
//! account gets its own beside it.
//!
//! A file in each folder says whose it is, and nothing else does. Folders of an older RomP, which
//! wrote no such file, get theirs once, at the first start after the update (`judge_once`).
#[cfg(test)]
mod orders;
pub mod recovery;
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
    #[serde(default)]
    pub name: String,
}

impl Account {
    pub fn is(&self, other: &Account) -> bool {
        self.server == other.server && self.id == other.id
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
            account: account.filter(|a| a.server == paths::server_key(server)),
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
            Self::Account(account) => who.account.as_ref().map_or(0, |a| u8::from(account.is(a))),
            Self::SignIn { server, sign_in } if (server, sign_in) == (&who.server, &who.mark) => 4,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: std::time::SystemTime,
}

type Files = std::collections::BTreeMap<PathBuf, Stamp>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Marker {
    #[serde(flatten)]
    owner: Owner,
    #[serde(default)]
    decision: recovery::Decision,
    #[serde(default)]
    files: Files,
    #[serde(default)]
    playing: std::collections::BTreeSet<PathBuf>,
}

fn marker(folder: &Path) -> io::Result<Option<Marker>> {
    match std::fs::read(folder.join(CLAIM)) {
        Ok(json) => {
            let value: serde_json::Value = serde_json::from_slice(&json)?;
            if value.get("server").is_some()
                && value.get("sign_in").is_none()
                && value.get("id").is_none_or(serde_json::Value::is_null)
            {
                return Ok(Some(Marker::new(UNKNOWN)));
            }
            Ok(Some(serde_json::from_value(value)?))
        }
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

impl Marker {
    fn new(owner: Owner) -> Self {
        Self {
            owner,
            decision: Default::default(),
            files: Files::new(),
            playing: Default::default(),
        }
    }

    fn save(&self, folder: &Path) -> io::Result<()> {
        crate::saves::replace_file(&folder.join(CLAIM), &serde_json::to_vec(self)?)
    }
}

fn owner(folder: &Path) -> io::Result<Option<Owner>> {
    Ok(marker(folder)?.map(|m| m.owner))
}

pub(crate) fn lock(dir: &Path) -> io::Result<std::fs::File> {
    romp_proto::save_file::create_dirs(dir)?;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(".romp-lock"))?;
    file.lock()?;
    Ok(file)
}

fn inventory(root: &Path) -> io::Result<Files> {
    fn visit(root: &Path, rel: &Path, out: &mut Files) -> io::Result<()> {
        if rel.components().count() > 64 {
            return Err(io::Error::other("save folders go too deep"));
        }
        for entry in std::fs::read_dir(root.join(rel))? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".romp-") || crate::swap::is_leftover(&name) {
                continue;
            }
            let path = rel.join(name);
            let meta = entry.metadata()?;
            if meta.is_dir() {
                visit(root, &path, out)?;
            } else if meta.is_file() {
                out.insert(
                    path,
                    Stamp {
                        size: meta.len(),
                        modified: meta.modified()?,
                    },
                );
            } else {
                return Err(io::Error::other(
                    "a save folder contains a link or special file",
                ));
            }
        }
        Ok(())
    }
    let mut files = Files::new();
    if root.try_exists()? {
        visit(root, Path::new(""), &mut files)?;
    }
    Ok(files)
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
    Ok(names(folder)?.iter().any(|name| name != CLAIM))
}

pub fn apart(folder: &Path, who: &SignIn) -> bool {
    used(folder).unwrap_or(true)
        && owner(folder).map_or(true, |owner| {
            owner.is_none_or(|o| !matches!(o, Owner::Account(_)) && o.likeness(who) == 0)
        })
}

const JUDGED: &str = "old_saves_judged";

pub fn judge_once(store: &Store, data: &Path) {
    if store.get(JUDGED).is_some() {
        return;
    }
    let judge = || -> io::Result<()> {
        let saves = data.join("saves");
        for parent in [&saves, data] {
            let _guard = lock(parent)?;
            for name in names(parent)? {
                let folder = parent.join(&name);
                let candidate = if parent == data {
                    name == "lichii"
                } else {
                    name.starts_with("server-") || name.parse::<i64>().is_ok()
                };
                if candidate && folder.is_dir() && owner(&folder)?.is_none() && used(&folder)? {
                    write(&folder, &UNKNOWN)?;
                }
            }
        }
        Ok(())
    };
    match judge() {
        Ok(()) => store.set(JUDGED, "1"),
        Err(e) => tracing::warn!("marking old saves: {e}"),
    }
}

fn beside(first: &Path, ending: &str) -> PathBuf {
    let mut name = first.file_name().unwrap_or_default().to_os_string();
    name.push(format!("-{ending}"));
    first.with_file_name(name)
}

pub fn enter(first: &Path, who: &SignIn) -> io::Result<Option<PathBuf>> {
    let parent = first.parent().unwrap_or(Path::new("."));
    let _guard = lock(parent)?;
    crate::swap::recover(parent)?;
    let Some(path) = folder(first, who)? else {
        return Ok(None);
    };
    let new = Owner::of(who);
    let before = marker(&path)?;
    if before.as_ref().is_none_or(|m| m.owner.likeness(who) == 0)
        && (used(&path)? || before.as_ref().is_some_and(|m| m.owner != UNKNOWN))
    {
        return Err(io::Error::other("the save folder is no longer empty"));
    }
    let mut current = before.clone().unwrap_or_else(|| Marker::new(new.clone()));
    current.owner = new;
    let shared = shared_pc(parent, &current.owner)?;
    let mut files = tracked(&path)?;
    if shared && before.is_some() {
        let mut suspect = None;
        for rel in files.keys().filter(|rel| {
            current.files.get(*rel) != files.get(*rel)
                && !current.playing.iter().any(|game| rel.starts_with(game))
        }) {
            let dest = match &suspect {
                Some(folder) => folder,
                None => {
                    let folder = unclaimed(first)?;
                    write(&folder, &UNKNOWN)?;
                    suspect.insert(folder)
                }
            };
            let to = dest.join(rel);
            romp_proto::save_file::create_dirs(to.parent().unwrap())?;
            crate::swap::rename(&path.join(rel), &to)?;
        }
        if suspect.is_some() {
            files = tracked(&path)?;
        }
    }
    current.files = files;
    current.playing.clear();
    if before.as_ref() != Some(&current) {
        current.save(&path)?;
    }
    Ok(Some(path))
}

fn tracked(root: &Path) -> io::Result<Files> {
    if root
        .file_name()
        .is_some_and(|s| s.to_string_lossy().starts_with("lichii"))
    {
        let saves = crate::lichii::Home(root.into()).save_root();
        let rel = saves.strip_prefix(root).unwrap();
        return Ok(inventory(&saves)?
            .into_iter()
            .map(|(p, s)| (rel.join(p), s))
            .collect());
    }
    inventory(root)
}

fn shared_pc(parent: &Path, new: &Owner) -> io::Result<bool> {
    let flag = parent.join(".romp-shared");
    if flag.try_exists()? || parent.join("saves/.romp-shared").try_exists()? {
        return Ok(true);
    }
    let Owner::Account(account) = new else {
        return Ok(false);
    };
    for name in names(parent)? {
        if !(name.starts_with("server-") || name.starts_with("lichii")) {
            continue;
        }
        if let Some(Owner::Account(other)) = owner(&parent.join(name))? {
            if !other.is(account) {
                crate::saves::replace_file(&flag, b"1")?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn unclaimed(first: &Path) -> io::Result<PathBuf> {
    for n in 1.. {
        let path = beside(first, &format!("unknown-{n}"));
        if !path.try_exists()? {
            return Ok(path);
        }
    }
    unreachable!()
}

pub(crate) fn remember(dir: &Path, playing: bool) -> io::Result<()> {
    let Some(root) = dir.ancestors().skip(1).find(|p| p.join(CLAIM).is_file()) else {
        return Ok(());
    };
    let Some(parent) = root.parent() else {
        return Ok(());
    };
    let _guard = lock(parent)?;
    let Some(mut mark) = marker(root)? else {
        return Ok(());
    };
    if mark.owner == UNKNOWN {
        return Ok(());
    }
    let rel = dir.strip_prefix(root).unwrap();
    if playing {
        mark.playing.insert(rel.into());
    } else {
        mark.playing.remove(rel);
        mark.files.retain(|p, _| !p.starts_with(rel));
        for (file, stamp) in inventory(dir)? {
            mark.files.insert(rel.join(file), stamp);
        }
    }
    mark.save(root)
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
    let free = matches!(taken, None | Some(Owner::Unknown { .. })) && !used(first)?;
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
    Marker::new(owner.clone()).save(folder)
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
    fn only_the_same_user_id_keeps_the_folder_after_a_rename() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        enter(&first, &who("server-1", 1, "ada"));
        let bos = enter(&first, &who("server-1", 2, "bo"));
        assert_eq!(enter(&first, &who("server-1", 1, "ada-l")), first);
        assert_ne!(enter(&first, &who("server-1", 9, "Bo")), bos);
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
    }

    impl Old {
        fn new(server: Option<&str>, id: Option<&str>) -> Self {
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
            judge_once(&self.store, &self.data);
        }
    }

    #[test]
    fn old_settings_never_assign_a_folder() {
        for server in [None, Some(A), Some(B)] {
            let old = Old::new(server, Some("1"));
            let first = old.save(A);
            old.put(&old.data.join("lichii/user"));
            old.judge();
            assert_eq!(owner(&first).unwrap(), Some(UNKNOWN));
            assert_eq!(owner(&old.data.join("lichii")).unwrap(), Some(UNKNOWN));
        }
    }

    #[test]
    fn games_of_two_servers_leave_it_open_whose_the_switch_saves_are() {
        let old = Old::new(Some(A), None);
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
        let old = Old::new(None, Some("1"));
        let first = old.save(A);
        old.put(&old.data.join("saves/8"));
        use crate::swap::fault;
        fault::at(2, fault::Kind::Crash, || old.judge());
        assert!(old.store.get(JUDGED).is_none());
        old.judge();
        assert_eq!(owner(&first).unwrap(), Some(UNKNOWN));
        assert!(old.data.join("saves/8/game.srm").is_file());
        assert!(old.store.get(JUDGED).is_some());
    }

    #[test]
    fn what_an_older_romp_writes_after_the_judging_is_no_ones() {
        let old = Old::new(Some(A), Some("1"));
        old.judge();
        let first = old.save(A);
        old.judge();
        let who = SignIn::new(A, "t", None);
        assert_eq!(super::enter(&first, &who).unwrap(), None);
        assert!(apart(&first, &who));
    }

    #[test]
    fn saves_from_before_servers_were_told_apart_stay_unclaimed() {
        for two in [false, true] {
            let old = Old::new(Some(A), None);
            let legacy = old.data.join("saves/7");
            old.put(&legacy);
            if two {
                old.save(B);
            }
            old.judge();
            let first = paths::server_saves_dir(&old.data, A);
            assert!(!first.join("7/game.srm").is_file());
            assert!(legacy.exists());
        }
    }

    #[test]
    fn regression_reused_username_and_idless_marker() {
        let old = Old::new(None, None);
        let first = old.data.join("server-1");
        enter(&first, &who("server-1", 1, "Ann"));
        old.put(&first.join("7"));
        assert_ne!(enter(&first, &who("server-1", 2, "Ann")), first);
        std::fs::write(first.join(CLAIM), br#"{"server":"server-1","name":"Ann"}"#).unwrap();
        assert_ne!(enter(&first, &who("server-1", 1, "Ann")), first);
    }

    #[test]
    fn regression_simultaneous_claims() {
        let data = tempfile::tempdir().unwrap();
        for n in 0..32 {
            let first = data.path().join(format!("pc{n}/server-1"));
            std::fs::create_dir_all(&first).unwrap();
            let start = std::sync::Barrier::new(2);
            let claim = |id| {
                start.wait();
                enter(&first, &who("server-1", id, ""))
            };
            std::thread::scope(|s| {
                let b = s.spawn(|| claim(2));
                assert_ne!(claim(1), b.join().unwrap());
            });
        }
    }

    #[test]
    fn regression_pairing_does_not_prove_ownership() {
        let old = Old::new(Some(A), Some("2"));
        let first = old.save(A);
        old.judge();
        let bo = SignIn::new(A, "bo", Some(who(&paths::server_key(A), 2, "Bo")));
        assert_ne!(super::enter(&first, &bo).unwrap(), Some(first));
    }

    #[test]
    fn regression_unexpected_writes_on_shared_pc() {
        let old = Old::new(None, None);
        let first = old.data.join("server-1");
        let ann = who("server-1", 1, "Ann");
        enter(&first, &ann);
        old.put(&first.join("7"));
        enter(&first, &ann);
        assert!(first.join("7/game.srm").exists());
        enter(&first, &who("server-1", 2, "Bo"));
        std::fs::write(first.join("7/game.srm"), b"Bo changed it").unwrap();
        let mine = enter(&first, &ann);
        assert!(!mine.join("7/game.srm").exists());
    }
}
