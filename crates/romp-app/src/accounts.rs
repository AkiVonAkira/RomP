//! The first account keeps the released version's folders. Every other account has its
//! own stable paths, including Lichii's shared NAND. Opening a stored sign-in never
//! depends on reading, locking or updating the ownership files.
#[cfg(test)]
mod orders;

use crate::{paths, romm::types::User};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: i64,
    pub created_us: i64,
}

impl Account {
    // RomM returns no installation UUID. Its user row keeps both values across
    // renames, changes of address and replacement device tokens.
    pub fn from_user(user: &User) -> Option<Self> {
        let created = user.created_at.as_deref()?;
        Some(Self {
            id: user.id?,
            created_us: crate::sync::parse_iso_us(created)?,
        })
    }

    fn key(self) -> String {
        format!("user-{}-{}", self.id, self.created_us)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignIn {
    Original { folder: u32, owner: Option<Account> },
    Personal(Account),
}

impl SignIn {
    pub fn stored(server: &str) -> Self {
        Self::Original {
            folder: paths::server_hash(server),
            owner: None,
        }
    }

    pub fn account(self) -> Option<Account> {
        match self {
            Self::Original { owner, .. } => owner,
            Self::Personal(who) => Some(who),
        }
    }

    pub fn saves(self, data: &Path) -> PathBuf {
        data.join("saves").join(match self {
            Self::Original { folder, .. } => format!("server-{folder:08x}"),
            Self::Personal(who) => who.key(),
        })
    }

    pub fn lichii(self, data: &Path) -> PathBuf {
        match self {
            Self::Original { .. } => data.join("lichii"),
            Self::Personal(who) => data.join(format!("lichii-{}", who.key())),
        }
    }

    // A crash between saving a token and switching the library must never leave
    // another account's token under the active key.
    pub fn token_key(self, server: &str) -> String {
        match self {
            Self::Original { .. } => server.to_owned(),
            Self::Personal(who) => format!("{server}#{}", who.key()),
        }
    }

    pub fn confirm(self, data: &Path, account: Option<Account>) -> io::Result<Self> {
        let Self::Original { folder, owner } = self else {
            return Ok(self);
        };
        let record = update(data, folder, owner.or(account))?;
        Ok(Self::Original {
            folder,
            owner: owner
                .or(account.filter(|a| record.owner == Some(*a) && record.folder == folder)),
        })
    }
}

pub fn pair(data: &Path, folder: u32, who: Account) -> io::Result<SignIn> {
    let record = update(data, folder, Some(who))?;
    Ok(if record.owner == Some(who) {
        SignIn::Original {
            folder: record.folder,
            owner: Some(who),
        }
    } else {
        SignIn::Personal(who)
    })
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    folder: u32,
    owner: Option<Account>,
}

const COPIES: [&str; 2] = ["save-owner.json", "save-owner.backup.json"];

fn read(path: &Path) -> io::Result<Option<Record>> {
    let bytes = match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let Ok((record, checksum)) = serde_json::from_slice::<(Record, u64)>(&bytes) else {
        return Ok(None);
    };
    Ok((paths::fnv1a(&serde_json::to_vec(&record)?) == checksum).then_some(record))
}

fn update(data: &Path, folder: u32, account: Option<Account>) -> io::Result<Record> {
    let _guard = lock(data)?;
    let paths = COPIES.map(|name| data.join(name));
    let copies = paths.each_ref().map(|path| read(path));
    let known = copies
        .iter()
        .find_map(|r| r.as_ref().ok().copied().flatten());
    if known.is_none() {
        for (path, result) in paths.iter().zip(&copies) {
            if let Err(e) = result {
                return Err(io::Error::other(format!("{}: {e}", path.display())));
            }
        }
    }
    let mut record = known.unwrap_or(Record {
        folder,
        owner: None,
    });
    record.owner = record.owner.or(account);
    let checksum = paths::fnv1a(&serde_json::to_vec(&record)?);
    let bytes = serde_json::to_vec(&(record, checksum))?;
    for (path, result) in paths.iter().zip(copies) {
        if result.ok().flatten() != Some(record) {
            if let Err(e) = crate::saves::replace_file(path, &bytes) {
                if known != Some(record) {
                    return Err(io::Error::other(format!("{}: {e}", path.display())));
                }
                tracing::warn!("repairing {}: {e}", path.display());
            }
        }
    }
    Ok(record)
}

pub(crate) fn lock(dir: &Path) -> io::Result<std::fs::File> {
    romp_proto::save_file::create_dirs(dir)?;
    let path = dir.join(".romp-lock");
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
    file.try_lock()
        .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
    Ok(file)
}
