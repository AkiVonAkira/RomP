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

    pub fn identify(mut self, data: &Path, player: Account, intent: Intent) -> io::Result<Self> {
        let _guard = lock(data)?;
        let owner = self.read_owner(data)?;
        let may_claim = match intent {
            Intent::Pair => {
                !owner.damaged && !self.saves(data).try_exists()? && !paths::has_flat_saves(data)?
            }
            #[cfg(test)]
            Intent::Stored => {
                !owner.damaged && (self.player.is_none() || self.owner == Some(player))
            }
        };
        self.player = Some(player);
        self.owner = owner.known.or(may_claim.then_some(player));
        owner.write(self.owner)?;
        Ok(self)
    }

    pub fn claim(
        self,
        data: &Path,
        server: &str,
        player: Account,
        answer: Option<i64>,
        store: &crate::store::SyncStore,
    ) -> io::Result<Self> {
        // Lock order: data file lock (try_lock) -> store mutex -> saves mutex -> backup file lock.
        let _guard = lock(data)?;
        let owner = self.read_owner(data)?;
        let still_active = || store.with(|s| s.account() == Some(self)).unwrap_or(false);
        if !still_active() {
            return Err(io::Error::other("The sign-in changed."));
        }
        let mut copied = Vec::new();
        if let Some(id) = answer.filter(|_| owner.known.is_none()) {
            crate::saves::before_claim(still_active, &data.join("saves"), None, &mut copied)?;
            crate::saves::before_claim(still_active, &self.saves(data), Some(id), &mut copied)?;
        }
        let may_claim = answer.is_some()
            || (!owner.damaged && (self.player.is_none() || self.owner == Some(player)));
        let confirmed = Self {
            player: Some(player),
            owner: owner.known.or(may_claim.then_some(player)),
            ..self
        };
        if confirmed.personal() != self.personal() {
            return Err(io::Error::other(
                "Another player owns this folder. Pair again.",
            ));
        }
        store
            .with(|store| -> io::Result<Self> {
                if store.account() != Some(self) {
                    return Err(io::Error::other("The sign-in changed."));
                }
                crate::saves::mark_claimed_folders(store, &copied)?;
                owner.write(confirmed.owner)?;
                if let Some(id) = answer {
                    crate::saves::confirm_game(&confirmed.saves(data).join(id.to_string()))?;
                }
                if confirmed != self {
                    store.set_account(server, confirmed);
                    if self.unconfirmed() && !confirmed.unconfirmed() {
                        crate::saves::queue_saves(store, &confirmed.saves(data));
                    }
                }
                Ok(confirmed)
            })
            .map_err(|_| io::Error::other("The sign-in changed."))?
    }

    fn read_owner(self, data: &Path) -> io::Result<OwnerState> {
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
        Ok(OwnerState {
            paths,
            copies,
            known,
            damaged,
        })
    }
}

struct OwnerState {
    paths: [PathBuf; 2],
    copies: [io::Result<Vec<u8>>; 2],
    known: Option<Account>,
    damaged: bool,
}

impl OwnerState {
    fn write(&self, owner: Option<Account>) -> io::Result<()> {
        let Some(owner) = owner else {
            return Ok(());
        };
        let hash = paths::fnv1a(&serde_json::to_vec(&owner)?);
        let bytes = serde_json::to_vec(&(owner, hash))?;
        for (path, copy) in self.paths.iter().zip(&self.copies) {
            if copy.as_deref().ok() != Some(&bytes) {
                if let Err(e) = crate::saves::replace_file(path, &bytes) {
                    if self.known.is_none() {
                        return Err(io::Error::other(format!("{}: {e}", path.display())));
                    }
                    tracing::warn!("repairing {}: {e}", path.display());
                }
            }
        }
        Ok(())
    }
}

pub enum Intent {
    Pair,
    #[cfg(test)]
    Stored,
}

#[derive(Debug)]
pub(crate) struct Lock(pub(crate) std::fs::File);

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
