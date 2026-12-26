use std::fs::{self, File};
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

/// The lock file stays put across renames. Closing it (including on process death)
/// gives the next owner exclusive access to both recovery directories.
pub struct Stage {
    _lock: File,
    target: PathBuf,
    next: PathBuf,
    previous: PathBuf,
}

impl Stage {
    pub fn new(target: &Path) -> io::Result<Self> {
        let mut name = std::ffi::OsString::from(".");
        name.push(target.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        name.push(".romp-unpack");
        let work = target.with_file_name(name);
        fs::create_dir_all(&work)?;
        if !fs::symlink_metadata(&work)?.is_dir() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let lock_path = work.join("romp-v1.lock");
        if fs::read_dir(&work)?.next().is_some() && !lock_path.is_file() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        lock.lock()?;
        let next = work.join("next");
        let previous = work.join("previous");
        if previous.try_exists()? {
            if target.try_exists()? {
                let _ = fs::remove_dir_all(&previous);
            } else {
                fs::rename(&previous, target)?;
            }
        }
        if next.try_exists()? {
            fs::remove_dir_all(&next)?;
        }
        fs::create_dir(&next)?;
        Ok(Self {
            _lock: lock,
            target: target.into(),
            next,
            previous,
        })
    }

    pub fn path(&self) -> &Path {
        &self.next
    }

    pub fn publish(&self) -> io::Result<()> {
        self.replace(|from, to| fs::rename(from, to))
    }

    /// Moves files out of the stage into a folder other programs keep files in too, `last` after
    /// all others. A file already there with the same content is left alone, as a program that
    /// has it open can keep it from being replaced on Windows.
    pub fn merge_into(&self, dir: &Path, mut files: Vec<PathBuf>, last: &Path) -> io::Result<()> {
        files.sort_by_key(|path| *path == last);
        let mut moves = Vec::new();
        for path in files {
            let rel = path.strip_prefix(&self.next).map_err(io::Error::other)?;
            let target = dir.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| at(parent, &e))?;
            }
            if !same(&path, &target)? {
                replaceable(&target).map_err(|e| at(&target, &e))?;
                moves.push((path, target));
            }
        }
        // Whatever is known to be in the way was found before the first file is replaced.
        for (path, target) in moves {
            if target.is_dir() {
                fs::remove_dir(&target).map_err(|e| at(&target, &e))?;
            }
            fs::rename(&path, &target).map_err(|e| at(&target, &e))?;
        }
        sync_dir(dir)
    }

    fn replace(&self, publish: impl FnOnce(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
        sync_dir(&self.next)?;
        let replace = self.target.try_exists()?;
        if replace {
            if self.previous.try_exists()? {
                fs::remove_dir_all(&self.previous)?;
            }
            if !fs::symlink_metadata(&self.target)?.is_dir() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            fs::rename(&self.target, &self.previous)?;
        }
        if let Err(error) = publish(&self.next, &self.target) {
            if replace {
                fs::rename(&self.previous, &self.target)?;
            }
            return Err(error);
        }
        sync_dir(self.target.parent().unwrap())?;
        if replace {
            // Windows can keep an old file open. The next lock holder retries cleanup.
            let _ = fs::remove_dir_all(&self.previous);
        }
        Ok(())
    }
}

/// Only an empty folder may go, as whatever is in one may be the player's, and Windows keeps a
/// file that is open.
fn replaceable(target: &Path) -> io::Result<()> {
    if target.is_dir() && fs::read_dir(target)?.next().is_some() {
        return Err(io::Error::other("a folder with files in it is in the way"));
    }
    #[cfg(windows)]
    if target.is_file() {
        File::options().write(true).open(target)?;
    }
    Ok(())
}

fn at(path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(
        e.kind(),
        format!("could not replace {}: {e}", path.display()),
    )
}

fn same(a: &Path, b: &Path) -> io::Result<bool> {
    match fs::metadata(b) {
        Ok(there) if there.is_file() && there.len() == fs::metadata(a)?.len() => {}
        _ => return Ok(false),
    }
    let mut files = [File::open(a)?, File::open(b)?].map(io::BufReader::new);
    loop {
        let [a, b] = &mut files;
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        let n = left.len().min(right.len());
        if left[..n] != right[..n] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(left.len() == right.len());
        }
        a.consume(n);
        b.consume(n);
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.next);
    }
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn an_open_windows_directory_can_be_replaced_after_it_closes() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("game");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("old"), b"complete").unwrap();
        let stage = Stage::new(&target).unwrap();
        fs::write(stage.path().join("new"), b"updated").unwrap();
        let handle = File::options()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&target)
            .unwrap();
        assert!(stage.publish().is_err());
        drop(handle);
        assert_eq!(fs::read(target.join("old")).unwrap(), b"complete");
        stage.publish().unwrap();
        assert_eq!(fs::read(target.join("new")).unwrap(), b"updated");
    }

    #[test]
    fn opening_after_interrupted_publication_restores_the_old_game() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("game");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("old"), b"complete").unwrap();
        let stage = Stage::new(&target).unwrap();
        fs::rename(&target, &stage.previous).unwrap();
        let unrelated = tmp.path().join("game.unpacking");
        fs::create_dir(&unrelated).unwrap();
        // Recreate the state left behind when the OS closes a dead process's lock.
        let abandoned = stage.path().to_owned();
        drop(stage);
        fs::create_dir(&abandoned).unwrap();
        fs::write(abandoned.join("new"), b"partial").unwrap();
        let retry = Stage::new(&target).unwrap();
        assert_eq!(fs::read(target.join("old")).unwrap(), b"complete");
        assert!(!retry.path().join("new").exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn unrelated_work_directories_are_not_reclaimed() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tmp.path().join(".game.romp-unpack/next");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("save"), b"progress").unwrap();
        assert!(Stage::new(&tmp.path().join("game")).is_err());
        assert_eq!(fs::read(other.join("save")).unwrap(), b"progress");
    }

    #[test]
    fn a_failed_second_rename_puts_the_old_game_back() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("game");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("old"), b"complete").unwrap();
        let stage = Stage::new(&target).unwrap();
        let old = stage.previous.clone();
        let result = stage.replace(|_, _| Err(io::ErrorKind::PermissionDenied.into()));
        assert!(result.is_err());
        assert_eq!(fs::read(target.join("old")).unwrap(), b"complete");
        assert!(!old.exists());
    }

    #[test]
    fn an_unreplaceable_target_survives() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("game");
        fs::write(&target, b"save").unwrap();
        let stage = Stage::new(&target).unwrap();
        assert!(stage.publish().is_err());
        assert_eq!(fs::read(&target).unwrap(), b"save");
    }
}
