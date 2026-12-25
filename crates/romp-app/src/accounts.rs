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

fn owner(folder: &Path) -> io::Result<Option<Account>> {
    match std::fs::read(folder.join(CLAIM)) {
        Ok(json) => Ok(Some(serde_json::from_slice(&json)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn beside(first: &Path, ending: &str) -> PathBuf {
    let mut name = first.file_name().unwrap_or_default().to_os_string();
    name.push(format!("-{ending}"));
    first.with_file_name(name)
}

/// The folder an account has where `first` is the one RomP used before it told accounts apart.
/// None when that one is taken and nothing says who is signed in, as offline after an older
/// version of RomP signed in: it may be anyone's.
pub fn folder(first: &Path, who: Option<&Account>) -> io::Result<Option<PathBuf>> {
    let taken = owner(first)?;
    let Some(who) = who else {
        return Ok(taken.is_none().then(|| first.to_path_buf()));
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
    if taken.is_none() {
        return Ok(Some(first.to_path_buf()));
    }
    let own = format!("{}-{}", who.server, who.id);
    let mut path = beside(first, &own);
    let mut n = 2;
    while owner(&path)?.is_some() {
        path = beside(first, &format!("{own}-{n}"));
        n += 1;
    }
    Ok(Some(path))
}

/// Keeps a folder `folder` gave for this account from now on.
pub fn claim(folder: &Path, who: &Account) -> io::Result<()> {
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
        let folder = folder(first, Some(who)).unwrap().unwrap();
        claim(&folder, who).unwrap();
        folder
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
        assert_eq!(folder(&first, None).unwrap(), None, "anyone's");
    }

    #[test]
    fn a_folder_no_one_has_yet_is_used_before_it_is_known_who_is_signed_in() {
        let data = tempfile::tempdir().unwrap();
        let first = data.path().join("server-1");
        assert_eq!(folder(&first, None).unwrap(), Some(first.clone()));
        std::fs::create_dir_all(&first).unwrap();
        assert_eq!(folder(&first, None).unwrap(), Some(first));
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
        assert!(folder(&first, Some(&who("server-1", 1, "ada"))).is_err());
        assert!(folder(&first, None).is_err());
    }
}
