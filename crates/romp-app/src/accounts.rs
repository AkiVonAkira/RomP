//! Whose saves a folder holds. A game has the same id for every user of a RomM server, so what one
//! of them played must never pass for the next one's. No folder is moved or renamed for this: the
//! first account to use one keeps it, under the name every version of RomP knows, and each other
//! account gets its own beside it.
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
        let name = self.name.eq_ignore_ascii_case(&other.name);
        u8::from(self.id == other.id) * 2 + u8::from(name)
    }

    pub fn is(&self, other: &Account) -> bool {
        self.likeness(other) > 0
    }
}

/// Who used a folder that names no one, as an older version of RomP wrote to it.
#[derive(Debug, Clone, Copy)]
pub enum Past<'a> {
    /// Whoever is signed in: the sign-in is still the one that version made.
    Same,
    /// The account that was signed in last.
    Known(&'a Account),
    Unknown,
}

fn owner(folder: &Path) -> io::Result<Option<Account>> {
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

/// Whether there is anything in a folder RomP used before it told accounts apart, or beside it
/// from before it told servers apart (see `paths::game_save_dir`).
fn used(first: &Path) -> io::Result<bool> {
    let names = |dir: &Path| match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    };
    let beside = names(first.parent().unwrap_or(Path::new(".")))?;
    Ok(names(first)?.iter().any(|name| name != CLAIM)
        || beside.iter().any(|name| name.parse::<i64>().is_ok()))
}

pub fn is_unnamed(first: &Path) -> bool {
    owner(first).is_ok_and(|owner| owner.is_none())
}

/// The folder of saves that are no one's as far as RomP knows, where it isn't `chosen`.
pub fn left_apart(first: &Path, chosen: Option<&Path>) -> bool {
    chosen != Some(first) && is_unnamed(first) && used(first).unwrap_or(true)
}

fn beside(first: &Path, ending: &str) -> PathBuf {
    let mut name = first.file_name().unwrap_or_default().to_os_string();
    name.push(format!("-{ending}"));
    first.with_file_name(name)
}

/// The folder an account has where `first` is the one RomP used before it told accounts apart.
/// None when that one is or may be someone's and nothing says who is signed in. The folder is the
/// account's from now on, and one with saves in it from an older version of RomP goes to the
/// account that `past` says made them.
pub fn enter(first: &Path, who: Option<&Account>, past: Past) -> io::Result<Option<PathBuf>> {
    if let (None, Past::Known(before), true) = (owner(first)?, past, used(first)?) {
        claim(first, before)?;
    }
    let folder = folder(first, who, matches!(past, Past::Same))?;
    if let (Some(folder), Some(who)) = (&folder, who) {
        claim(folder, who)?;
    }
    Ok(folder)
}

fn folder(first: &Path, who: Option<&Account>, same: bool) -> io::Result<Option<PathBuf>> {
    let taken = owner(first)?;
    let free = taken.is_none() && (same || !used(first)?);
    let Some(who) = who else {
        return Ok(free.then(|| first.to_path_buf()));
    };
    let start = beside(first, "");
    let start = start.file_name().unwrap_or_default().to_string_lossy();
    let mut best = taken
        .as_ref()
        .map(|t| (t.likeness(who), first.to_path_buf()));
    let others = match std::fs::read_dir(first.parent().unwrap_or(Path::new("."))) {
        Ok(entries) => entries.collect::<io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    for entry in others {
        if !entry.file_name().to_string_lossy().starts_with(&*start) {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(theirs) = owner(&path)? else {
            continue;
        };
        let likeness = theirs.likeness(who);
        if best.as_ref().is_none_or(|(most, _)| likeness > *most) {
            best = Some((likeness, path));
        }
    }
    if let Some((1.., path)) = best {
        return Ok(Some(path));
    }
    if free {
        return Ok(Some(first.to_path_buf()));
    }
    let own = format!("{}-{}", who.server, who.id);
    let mut path = beside(first, &own);
    let mut n = 2;
    while path.exists() {
        path = beside(first, &format!("{own}-{n}"));
        n += 1;
    }
    Ok(Some(path))
}

fn claim(folder: &Path, who: &Account) -> io::Result<()> {
    match owner(folder)? {
        Some(owner) if owner == *who => return Ok(()),
        Some(owner) if !owner.is(who) => {
            return Err(io::Error::other(format!(
                "{} is another account's",
                folder.display()
            )))
        }
        _ => {}
    }
    crate::saves::replace_file(&folder.join(CLAIM), &serde_json::to_vec(who)?)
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

    fn enter(first: &Path, who: &Account) -> PathBuf {
        super::enter(first, Some(who), Past::Same).unwrap().unwrap()
    }

    /// Saves as an older version of RomP left them, which said nowhere whose they are.
    fn old_saves(data: &Path) -> PathBuf {
        let first = data.join("server-1");
        std::fs::create_dir_all(first.join("7")).unwrap();
        std::fs::write(first.join("7/game.srm"), b"ada's").unwrap();
        first
    }

    #[test]
    fn old_saves_go_to_the_account_that_made_them_and_never_to_the_next_one() {
        let (ada, bo) = (who("server-1", 1, ""), who("server-1", 2, "bo"));
        let data = tempfile::tempdir().unwrap();
        let first = old_saves(data.path());
        let bos = super::enter(&first, Some(&bo), Past::Known(&ada));
        assert_ne!(bos.unwrap().unwrap(), first);
        let back = who("server-1", 1, "ada");
        let adas = super::enter(&first, Some(&back), Past::Known(&bo));
        assert_eq!(adas.unwrap().unwrap(), first);
    }

    #[test]
    fn old_saves_no_one_can_be_named_for_stay_where_they_are() {
        let bo = who("server-1", 2, "bo");
        for legacy in [false, true] {
            let data = tempfile::tempdir().unwrap();
            let mut first = old_saves(data.path());
            if legacy {
                std::fs::rename(first.join("7"), data.path().join("7")).unwrap();
                first = data.path().join("server-1");
                std::fs::remove_dir(&first).unwrap();
            }
            assert_eq!(super::enter(&first, None, Past::Unknown).unwrap(), None);
            for _ in 0..2 {
                let bos = super::enter(&first, Some(&bo), Past::Unknown).unwrap();
                assert_ne!(bos.as_deref(), Some(&*first));
                assert!(left_apart(&first, bos.as_deref()));
            }
        }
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
        std::fs::create_dir_all(first.join("7")).unwrap();
        std::fs::write(first.join("7/game.srm"), b"ada's").unwrap();
        let (ada, bo) = (who("server-1", 1, "ada"), who("server-1", 2, "bo"));
        for _ in 0..2 {
            assert_eq!(enter(&first, &ada), first, "where older versions look");
            let other = enter(&first, &bo);
            assert_ne!(other, first);
            assert!(!other.join("7").exists());
        }
        assert_eq!(std::fs::read(first.join("7/game.srm")).unwrap(), b"ada's");
        let none = super::enter(&first, None, Past::Same).unwrap();
        assert_eq!(none, None, "anyone's");
    }

    #[test]
    fn a_folder_no_one_has_yet_is_used_before_it_is_known_who_is_signed_in() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        for past in [Past::Unknown, Past::Same] {
            let free = super::enter(&first, None, past).unwrap();
            assert_eq!(free.as_ref(), Some(&first));
            std::fs::create_dir_all(&first).unwrap();
        }
        std::fs::create_dir_all(first.join("7")).unwrap();
        assert!(super::enter(&first, None, Past::Same).unwrap().is_some());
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
        assert!(super::enter(&first, Some(&ada), Past::Same).is_err());
        assert!(super::enter(&first, None, Past::Same).is_err());
    }
}
