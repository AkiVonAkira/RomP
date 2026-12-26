use super::{hold, permanent_copy, replace_file, GameSaves, Store, CONFIRM};
use crate::{
    accounts::{self, SignIn},
    paths,
    swap::{self, New, Target},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub enum PortAction {
    Use,
    Pack,
    Download,
}

/// The live files are shared by every account with this download. Only the
/// packed save belongs to the account that requested the sync.
pub fn prepare_port(
    store: &Store,
    game: &GameSaves,
    action: PortAction,
) -> io::Result<Option<accounts::Lock>> {
    if game.folder.as_ref().and_then(|f| f.port.as_ref()).is_none() {
        return Ok(None);
    }
    let lock = PortLock::new(store, game.rom_id)?;
    lock.prepare(game, action)?;
    Ok(Some(lock.guard))
}

pub(crate) struct PortLock {
    guard: accounts::Lock,
    id: i64,
    who: SignIn,
    journal: PathBuf,
}

impl PortLock {
    pub fn new(store: &Store, id: i64) -> io::Result<Self> {
        let who = store
            .account()
            .ok_or_else(|| io::Error::other("Sign in to use this save."))?;
        // Never read a list of paths to undo from a downloaded game.
        let journal = paths::data_dir()
            .join("ports")
            .join(paths::server_name(who.server))
            .join(id.to_string());
        let guard = accounts::lock(&journal).map_err(|e| {
            io::Error::other(format!(
                "Can't lock the save. Close the game in other windows and try again. {e}"
            ))
        })?;
        Ok(Self {
            guard,
            who,
            journal,
            id,
        })
    }

    pub fn save_dir(&self) -> PathBuf {
        self.who.saves(&paths::data_dir()).join(self.id.to_string())
    }

    pub fn set_aside(&self, old: &Path) -> io::Result<PathBuf> {
        if swap::unfinished(&self.journal) {
            return Err(io::Error::other(
                "Finish restoring the save before removing this download.",
            ));
        }
        let base = paths::roms_dir()
            .join("recovered-ports")
            .join(paths::server_name(self.who.server));
        fs::create_dir_all(&base)?;
        let dest = tempfile::Builder::new()
            .prefix(&format!("{}-", self.id))
            .tempdir_in(base)?
            .keep();
        let path = dest.join(old.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        fs::rename(old, &path)?;
        Ok(path)
    }

    pub fn prepare(&self, game: &GameSaves, action: PortAction) -> io::Result<()> {
        let who = self.who;
        let journal = &self.journal;
        let Some(folder) = &game.folder else {
            return Ok(());
        };
        let Some(root) = &folder.port else {
            return Ok(());
        };
        let data = paths::data_dir();
        let dir = |player: SignIn| player.saves(&data).join(game.rom_id.to_string());
        if game.rom_id != self.id || dir(who) != game.dir || !root.is_dir() {
            return Err(io::Error::other("The game or sign-in changed."));
        }
        folder.check_paths()?;
        swap::recover(journal)?;
        let marker = root.join(".romp-player");
        let last = match fs::read(&marker) {
            Ok(bytes) => {
                let (player, id): (SignIn, i64) = serde_json::from_slice(&bytes)?;
                if player.server != who.server || id != game.rom_id {
                    return Err(io::Error::other(
                        "This download belongs to another game or server.",
                    ));
                }
                Some(player)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let previous = dir(last.unwrap_or(SignIn {
            player: who.owner,
            ..who
        }));
        let _held = hold(&[&game.dir, &previous]);
        swap::recover(&game.dir)?;
        let fresh = matches!(action, PortAction::Download) && last.is_none();
        if !fresh && previous != game.dir {
            swap::recover(&previous)?;
        }
        let live = if fresh {
            Vec::new()
        } else {
            folder.save_files()?
        };

        let unknown = last.is_none()
            || (previous == game.dir
                && last.is_some_and(|old| old.player.is_some() && old.player != who.player));
        if !live.is_empty() {
            let old = previous.join(&game.save_file);
            if unknown {
                permanent_copy(&previous)?;
                replace_file(&previous.join(CONFIRM), b"")?;
            } else if previous.join(super::PLAYING).try_exists()? {
                super::backup(&previous, &game.save_file)?;
            }
            crate::azahar_saves::pack_changed(&old, &live, |bytes| folder.read_zip(bytes))?;
            if unknown {
                permanent_copy(&previous)?;
            }
        }
        if matches!(action, PortAction::Pack) || (last == Some(who) && !live.is_empty()) {
            return Ok(());
        }
        let mut targets = if previous != game.dir || live.is_empty() {
            match fs::read(game.sram_path()) {
                Ok(bytes) => folder.targets(folder.read_zip(&bytes)?)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound && fresh => Vec::new(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => folder.targets(Vec::new())?,
                Err(e) => return Err(e),
            }
        } else {
            Vec::new()
        };
        if last != Some(who) {
            targets.push(Target {
                path: marker,
                new: New::File(serde_json::to_vec(&(who, game.rom_id))?),
            });
        }
        if !targets.is_empty() {
            swap::replace(journal, &targets)?;
        }
        Ok(())
    }
}
