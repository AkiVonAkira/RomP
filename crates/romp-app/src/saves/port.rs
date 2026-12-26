use super::{hold, permanent_copy, replace_file, GameSaves, Store, CONFIRM};
use crate::{
    accounts::{self, SignIn},
    paths,
    swap::{self, New, Target},
};
use std::{fs, io};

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
    let Some(folder) = &game.folder else {
        return Ok(None);
    };
    let Some(root) = &folder.port else {
        return Ok(None);
    };
    let who = store
        .account()
        .ok_or_else(|| io::Error::other("Sign in to use this save."))?;
    let data = paths::data_dir();
    let dir = |player: SignIn| player.saves(&data).join(game.rom_id.to_string());
    if dir(who) != game.dir || !root.is_dir() {
        return Err(io::Error::other("The game or sign-in changed."));
    }
    let _held = hold();
    // The undo list contains paths. Never read it from a downloaded game.
    let journal = data
        .join("ports")
        .join(paths::server_name(who.server))
        .join(game.rom_id.to_string());
    let guard = accounts::lock(&journal).map_err(|e| {
        io::Error::other(format!(
            "Can't lock the save. Close the game in other windows and try again. {e}"
        ))
    })?;
    folder.check_paths()?;
    swap::recover(&journal)?;
    swap::recover(&game.dir)?;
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
    if previous != game.dir {
        swap::recover(&previous)?;
    }
    let live = folder.save_files()?;
    let zip = game.sram_path();
    let restore = matches!(action, PortAction::Download) && last.is_none() && zip.try_exists()?;
    let unknown = last.is_none()
        || (previous == game.dir
            && last.is_some_and(|old| old.player.is_some() && old.player != who.player));
    if !live.is_empty() && !restore {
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
        return Ok(Some(guard));
    }
    let mut targets = if previous != game.dir || live.is_empty() || restore {
        let files = match fs::read(zip) {
            Ok(bytes) => folder.read_zip(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        folder.targets(files)?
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
        swap::replace(&journal, &targets)?;
    }
    Ok(Some(guard))
}
