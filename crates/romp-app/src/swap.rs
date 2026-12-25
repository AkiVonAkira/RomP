//! Replaces the files and folders of one save together. Whatever fails or is cut short, the old
//! ones or the new ones are in place, all of them: a list of them is written before the first is
//! touched, the old ones are moved aside, and `recover` puts them back unless every new one
//! made it.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// The list while files are being replaced; what it names is put back.
const UNDO: &str = ".romp-replacing";
/// The list once all of them are; what was moved aside is removed.
const DONE: &str = ".romp-replaced";
const OLD: &str = ".romp-old";
const NEW: &str = ".romp-new";

pub enum New {
    Nothing,
    File(Vec<u8>),
    /// Files by their path inside the folder.
    Folder(Vec<(PathBuf, Vec<u8>)>),
}

pub struct Target {
    pub path: PathBuf,
    pub new: New,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    was_there: bool,
}

impl Entry {
    fn beside(&self, ending: &str) -> PathBuf {
        beside(&self.path, ending)
    }
}

fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(ending);
    path.with_file_name(name)
}

/// Whether a name is one a replacement cut short left behind, which is no part of a save.
pub fn is_leftover(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.ends_with(OLD) || name.ends_with(NEW))
}

/// `live` folders under `root` replaced by `files`, whose folder is the first `depth` parts of
/// their name. A live folder with no new files is removed.
pub fn folders(
    root: &Path,
    live: Vec<PathBuf>,
    files: Vec<(String, Vec<u8>)>,
    depth: impl Fn(&str) -> usize,
) -> Vec<Target> {
    let mut found: BTreeMap<PathBuf, Vec<(PathBuf, Vec<u8>)>> =
        live.into_iter().map(|path| (path, Vec::new())).collect();
    for (name, body) in files {
        let (mut folder, mut rest) = (root.to_path_buf(), PathBuf::new());
        for (i, part) in name.split('/').enumerate() {
            if i < depth(&name) {
                folder.push(part);
            } else {
                rest.push(part);
            }
        }
        found.entry(folder).or_default().push((rest, body));
    }
    found
        .into_iter()
        .map(|(path, files)| Target {
            path,
            new: if files.is_empty() {
                New::Nothing
            } else {
                New::Folder(files)
            },
        })
        .collect()
}

/// Replaces every target or none. `dir` keeps the list, so `recover` must be given the same one.
pub fn replace(dir: &Path, targets: &[Target]) -> io::Result<()> {
    recover(dir)?;
    let entries = targets
        .iter()
        .map(|t| {
            Ok(Entry {
                path: t.path.clone(),
                was_there: there(&t.path)?,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    std::fs::create_dir_all(dir)?;
    let undo = dir.join(UNDO);
    let list = serde_json::to_vec(&entries)?;
    let staged = beside(&undo, NEW);
    write(&staged, &list).and_then(|()| rename(&staged, &undo))?;
    let replaced = put(targets, &entries).and_then(|()| rename(&undo, &dir.join(DONE)));
    if let Err(e) = replaced {
        if let Err(undoing) = put_back(dir, &entries) {
            tracing::warn!(
                "putting a save back, which is tried again before it is used: {undoing}"
            );
        }
        return Err(e);
    }
    if let Err(e) = clear(dir, &entries) {
        tracing::warn!("removing a replaced save, which is tried again later: {e}");
    }
    Ok(())
}

/// Finishes or undoes a replacement that was cut short. Must come before the save is read or a
/// game starts on it.
pub fn recover(dir: &Path) -> io::Result<()> {
    if let Some(entries) = read_list(&dir.join(DONE))? {
        clear(dir, &entries)?;
    }
    if let Some(entries) = read_list(&dir.join(UNDO))? {
        tracing::warn!(
            "putting back a save in {} that was only half replaced",
            dir.display()
        );
        put_back(dir, &entries)?;
    }
    // A list that was never finished, so nothing was replaced by it.
    let _ = remove(&beside(&dir.join(UNDO), NEW));
    Ok(())
}

fn read_list(path: &Path) -> io::Result<Option<Vec<Entry>>> {
    match std::fs::read(path) {
        Ok(json) => Ok(Some(serde_json::from_slice(&json)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn put(targets: &[Target], entries: &[Entry]) -> io::Result<()> {
    for (target, entry) in targets.iter().zip(entries) {
        let new = entry.beside(NEW);
        remove(&new)?;
        match &target.new {
            New::Nothing => {}
            New::File(bytes) => write(&new, bytes)?,
            New::Folder(files) => {
                for (name, bytes) in files {
                    write(&new.join(name), bytes)?;
                }
            }
        }
    }
    for (target, entry) in targets.iter().zip(entries) {
        if entry.was_there {
            match rename(&entry.path, &entry.beside(OLD)) {
                // Two spellings of one folder, where case makes no difference: it has moved.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                moved => moved?,
            }
        }
        if !matches!(target.new, New::Nothing) {
            rename(&entry.beside(NEW), &entry.path)?;
        }
    }
    Ok(())
}

fn put_back(dir: &Path, entries: &[Entry]) -> io::Result<()> {
    for entry in entries.iter().rev() {
        let old = entry.beside(OLD);
        if there(&old)? {
            remove(&entry.path)?;
            rename(&old, &entry.path)?;
        } else if !entry.was_there {
            remove(&entry.path)?;
        }
        remove(&entry.beside(NEW))?;
    }
    remove(&dir.join(UNDO))
}

fn clear(dir: &Path, entries: &[Entry]) -> io::Result<()> {
    for entry in entries {
        remove(&entry.beside(OLD))?;
        remove(&entry.beside(NEW))?;
    }
    remove(&dir.join(DONE))
}

fn there(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Writes a new file, with its folder, and waits until the disk has it: a rename can otherwise
/// reach the disk before the bytes do.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::File::create(path)?;
    #[cfg(test)]
    fault::step(fault::Step::Write).inspect_err(|_| {
        let _ = file.write_all(&bytes[..bytes.len() / 2]);
    })?;
    file.write_all(bytes)?;
    file.sync_all()
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    fault::step(fault::Step::Rename)?;
    std::fs::rename(from, to)
}

pub fn remove(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    fault::step(fault::Step::Remove)?;
    let removed = match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Makes this thread's file changes fail from a given one on.
#[cfg(test)]
pub mod fault {
    use std::cell::Cell;
    use std::io;

    #[derive(Clone, Copy, PartialEq)]
    pub enum Step {
        Write,
        Rename,
        Remove,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Kind {
        /// One change fails, as on a file another program holds.
        Once,
        /// Nothing more can be written, but files still move and go.
        DiskFull,
        /// Nothing at all happens any more, as when RomP or the computer dies.
        Crash,
    }

    thread_local! {
        static FAULT: Cell<Option<(usize, Kind)>> = const { Cell::new(None) };
    }

    pub(super) fn step(step: Step) -> io::Result<()> {
        let Some((left, kind)) = FAULT.get() else {
            return Ok(());
        };
        if left > 0 {
            FAULT.set(Some((left - 1, kind)));
            return Ok(());
        }
        match kind {
            Kind::Once => FAULT.set(Some((usize::MAX, kind))),
            Kind::DiskFull if step != Step::Write => return Ok(()),
            Kind::DiskFull | Kind::Crash => {}
        }
        Err(io::Error::from(io::ErrorKind::StorageFull))
    }

    /// Runs `run` with the change after `after` others failing, and says whether one did.
    pub fn at<T>(after: usize, kind: Kind, run: impl FnOnce() -> T) -> (T, bool) {
        FAULT.set(Some((after, kind)));
        let result = run();
        let left = FAULT.take().map_or(0, |(left, _)| left);
        (result, left == 0 || left > usize::MAX / 2)
    }
}
