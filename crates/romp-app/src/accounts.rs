//! An address keeps the released save path. Only an identified second player
//! needs a new one. An unconfirmed pairing never becomes confirmed on restart.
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
    pub fn token_key(self, server: &str) -> String {
        format!("{server}#user-{}-{}", self.id, self.created_us)
    }

    pub fn from_user(user: &User) -> Option<Self> {
        Some(Self {
            id: user.id?,
            created_us: crate::sync::parse_iso_us(user.created_at.as_deref()?)?,
        })
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignIn {
    pub server: u32,
    pub player: Option<Account>,
    pub owner: Option<Account>,
}

impl SignIn {
    pub fn stored(server: &str) -> Self {
        Self {
            server: paths::server_hash(server),
            player: None,
            owner: None,
        }
    }

    pub fn personal(self) -> bool {
        self.owner.is_some() && self.owner != self.player
    }

    pub fn unconfirmed(self) -> bool {
        self.player.is_some() && self.owner.is_none()
    }

    fn key(self) -> String {
        let server = paths::server_name(self.server);
        match self.player.filter(|_| self.personal()) {
            Some(who) => format!("{server}-user-{}-{}", who.id, who.created_us),
            None => server,
        }
    }

    pub fn sync_scope(self) -> Option<String> {
        self.owner?;
        Some(self.player?.token_key(&self.key()))
    }

    pub fn saves(self, data: &Path) -> PathBuf {
        data.join("saves").join(self.key())
    }

    pub fn lichii(self, data: &Path, first: bool) -> PathBuf {
        if first && !self.personal() {
            data.join("lichii")
        } else {
            data.join(format!("lichii-{}", self.key()))
        }
    }

    pub fn copies(self, data: &Path) -> [PathBuf; 2] {
        let key = paths::server_name(self.server);
        ["json", "backup.json"].map(|ext| data.join(format!("{key}.save-owner.{ext}")))
    }

    pub fn pair(data: &Path, server: &str, player: Account) -> io::Result<Self> {
        Self::stored(server).identify(data, player, Intent::Pair)
    }

    pub fn identify(
        mut self,
        data: &Path,
        player: Account,
        intent: Intent<'_>,
    ) -> io::Result<Self> {
        let _guard = lock(data)?;
        let paths = self.copies(data);
        let copies = paths.each_ref().map(std::fs::read);
        let known = copies.iter().find_map(|r| {
            let (who, checksum) =
                serde_json::from_slice::<(Account, u64)>(r.as_ref().ok()?).ok()?;
            (paths::fnv1a(&serde_json::to_vec(&who).ok()?) == checksum).then_some(who)
        });
        if known.is_none() {
            for (path, result) in paths.iter().zip(&copies) {
                if let Err(e) = result {
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(io::Error::other(format!("{}: {e}", path.display())));
                    }
                }
            }
        }
        let damaged = known.is_none() && copies.iter().any(Result::is_ok);
        let may_claim = match intent {
            Intent::Pair => {
                !damaged && !self.saves(data).try_exists()? && !paths::has_flat_saves(data)?
            }
            Intent::Stored => !damaged && (self.player.is_none() || self.owner == Some(player)),
            Intent::Local(id, store) => {
                if known.is_none() {
                    crate::saves::before_claim(store, &data.join("saves"), None)?;
                    crate::saves::before_claim(store, &self.saves(data), Some(id))?;
                }
                true
            }
        };
        self.player = Some(player);
        self.owner = known.or(may_claim.then_some(player));
        if let Some(owner) = self.owner {
            let hash = paths::fnv1a(&serde_json::to_vec(&owner)?);
            let bytes = serde_json::to_vec(&(owner, hash))?;
            for (path, copy) in paths.iter().zip(copies) {
                if copy.as_deref().ok() != Some(&bytes) {
                    if let Err(e) = crate::saves::replace_file(path, &bytes) {
                        if known.is_none() {
                            return Err(io::Error::other(format!("{}: {e}", path.display())));
                        }
                        tracing::warn!("repairing {}: {e}", path.display());
                    }
                }
            }
        }
        Ok(self)
    }
}

pub enum Intent<'a> {
    Pair,
    Stored,
    Local(i64, &'a crate::store::Store),
}

pub(crate) struct Lock(std::fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        // A child between fork and exec can still have this file open.
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock(dir: &Path) -> io::Result<Lock> {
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
    Ok(Lock(file))
}
