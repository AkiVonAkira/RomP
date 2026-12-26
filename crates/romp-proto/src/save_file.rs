//! Files that hold a player's progress: each step here is on the disk before it returns, so a
//! power cut leaves the steps done before it, in the order they were done.
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// Waits until the disk has what a folder lists. Windows has no such call: there `rename` waits
/// itself, and a new file is listed once it is flushed.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    steps::add("list", dir);
    #[cfg(unix)]
    match std::fs::File::open(dir)?.sync_all() {
        // Some network and FUSE file systems can't flush a folder.
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) => Ok(()),
        synced => synced,
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

pub fn create_dirs(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    let above = parent(dir);
    create_dirs(above)?;
    match std::fs::create_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        made => made?,
    }
    sync_dir(above)
}

/// Writes a new file, with its folder.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    create_dirs(parent(path))?;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(test)]
    steps::add("flush", path);
    sync_dir(parent(path))
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    move_file(from, to)?;
    #[cfg(test)]
    steps::add("rename", to);
    sync_dir(parent(to))?;
    if parent(from) != parent(to) {
        sync_dir(parent(from))?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(windows)]
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    // Rust's own functions make a path absolute, which lets it be longer than 260 characters.
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let full = std::path::absolute(path)?;
        let text = full.as_os_str();
        let plain = text.to_string_lossy();
        let mut name = std::ffi::OsString::new();
        if !plain.starts_with(r"\\") {
            name.push(r"\\?\");
        }
        name.push(text);
        Ok(name.encode_wide().chain([0]).collect())
    };
    let (from, to) = (wide(from)?, wide(to)?);
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    // SAFETY: both are nul-terminated and outlive the call.
    match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// Removes a file or a folder. Nothing there is no error.
pub fn remove(path: &Path) -> io::Result<()> {
    let removed = match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(()) => sync_dir(parent(path)),
    }
}

/// Puts `bytes` in the place of a file, which is the old one or the new one at any moment.
/// `staged` is beside it.
pub fn replace(staged: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    write(staged, bytes)
        .and_then(|()| rename(staged, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(staged);
        })
}

/// A new folder for a backup. Its name is the time, or one past the newest there: with a clock
/// set back it would otherwise sort as the oldest and be the first to go.
pub fn new_backup_dir(dir: &Path) -> io::Result<PathBuf> {
    let root = dir.join("backup");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut stamp = stamped_backups(dir)
        .last()
        .map_or(now, |(newest, _)| now.max(newest.saturating_add(1)));
    create_dirs(&root)?;
    loop {
        let target = root.join(format!("{stamp:015}"));
        match std::fs::create_dir(&target) {
            Ok(()) => {
                sync_dir(&root)?;
                return Ok(target);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                stamp = stamp.checked_add(1).ok_or(e)?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The backup folders with their stamps, oldest first.
pub fn stamped_backups(dir: &Path) -> Vec<(u128, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir.join("backup")) else {
        return Vec::new();
    };
    let mut stamped: Vec<(u128, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            if !name.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            Some((name.parse().ok()?, p))
        })
        .collect();
    stamped.sort_by_key(|(stamp, _)| *stamp);
    stamped
}

/// What reached the disk, in order, as a test can't cut the power.
#[cfg(test)]
mod steps {
    use std::cell::RefCell;
    use std::path::Path;

    thread_local! {
        static STEPS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub fn add(what: &str, path: &Path) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        STEPS.with_borrow_mut(|steps| steps.push(format!("{what} {name}")));
    }

    pub fn take() -> Vec<String> {
        STEPS.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_file_is_on_the_disk_before_its_name_and_the_name_before_it_returns() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let path = game.join("game.srm");
        steps::take();
        replace(&game.join("game.tmp"), &path, b"first").unwrap();
        let above = dir.path().file_name().unwrap().to_string_lossy();
        assert_eq!(
            steps::take(),
            [
                &format!("list {above}"),
                "flush game.tmp",
                "list game",
                "rename game.srm",
                "list game"
            ]
        );
        replace(&game.join("game.tmp"), &path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(&game).unwrap().count(), 1);
    }

    #[test]
    fn a_folder_moves_and_goes_with_both_places_on_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a/save"), dir.path().join("b/save"));
        write(&from.join("slot"), b"1").unwrap();
        create_dirs(&dir.path().join("b")).unwrap();
        steps::take();
        rename(&from, &to).unwrap();
        assert_eq!(steps::take(), ["rename save", "list b", "list a"]);
        assert_eq!(std::fs::read(to.join("slot")).unwrap(), b"1");
        remove(&to).unwrap();
        assert_eq!(steps::take(), ["list b"]);
        remove(&to).unwrap();
    }

    #[test]
    fn a_backup_made_after_the_clock_went_back_is_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..10 {
            create_dirs(&dir.path().join(format!("backup/99999999999999{n}"))).unwrap();
        }
        let first = new_backup_dir(dir.path()).unwrap();
        let second = new_backup_dir(dir.path()).unwrap();
        let newest: Vec<PathBuf> = stamped_backups(dir.path())
            .into_iter()
            .rev()
            .map(|(_, path)| path)
            .take(2)
            .collect();
        assert_eq!(newest, [second, first]);
    }
}
