//! Replaces the files and folders of one save together. Whatever fails or is cut short, the old
//! ones or the new ones are in place, all of them: a list of them is written before the first is
//! touched, the old ones are moved aside, and `recover` puts them back unless every new one
//! made it.
use romp_proto::save_file;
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

type Files = Vec<(PathBuf, Vec<u8>)>;

pub enum New {
    Nothing,
    File(Vec<u8>),
    Dated(Vec<u8>, std::time::SystemTime),
    /// Files by their path inside the folder.
    Folder(Files),
}

pub struct Target {
    pub path: PathBuf,
    pub new: New,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: PathBuf,
    was_there: bool,
    /// Where what was there goes, and where the new one is written before it takes its place.
    old: PathBuf,
    new: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
struct List {
    entries: Vec<Entry>,
    /// What earlier replacements moved aside and could not remove yet.
    left: Vec<PathBuf>,
}

impl List {
    fn aside(self) -> impl Iterator<Item = PathBuf> {
        let entries = self.entries.into_iter().flat_map(|e| [e.old, e.new]);
        entries.chain(self.left)
    }
}

fn beside(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(ending);
    path.with_file_name(name)
}

/// A name beside `path` that nothing has: a leftover that can't be removed keeps its own.
fn free(path: &Path, ending: &str) -> io::Result<PathBuf> {
    let mut candidate = beside(path, ending);
    let mut n = 1;
    while there(&candidate)? {
        candidate = beside(path, &format!("{ending}{n}"));
        n += 1;
    }
    Ok(candidate)
}

/// Whether a name is one a replacement cut short left behind, which is no part of a save.
pub fn is_leftover(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        let name = name.trim_end_matches(|c: char| c.is_ascii_digit());
        name.ends_with(OLD) || name.ends_with(NEW)
    })
}

/// Whether names that differ only in letter case are one file here, as they are by default on
/// Windows and macOS. A function that compares names takes this as an argument, so each rule is
/// tested everywhere.
pub const ANY_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// A name as this computer tells it from others.
pub fn told_apart_by(name: &str, any_case: bool) -> String {
    if any_case {
        name.to_lowercase()
    } else {
        name.to_string()
    }
}

/// Refuses a save with two files this computer would put in one place, the second over the first.
pub fn no_clash(files: &[(String, Vec<u8>)], any_case: bool) -> io::Result<()> {
    let mut seen = std::collections::HashSet::new();
    let clash = files
        .iter()
        .find(|(name, _)| !seen.insert(told_apart_by(name, any_case)));
    match clash {
        None => Ok(()),
        Some((name, _)) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("it has two files this computer can't keep apart: {name}"),
        )),
    }
}

/// `live` folders under `root` replaced by `files`, whose folder is the first `depth` parts of
/// their name. A live folder with no new files is removed. Where letter case makes no difference
/// a live folder and a new one spelled another way are one target, under the new spelling.
pub fn folders(
    root: &Path,
    live: Vec<PathBuf>,
    files: Vec<(String, Vec<u8>)>,
    depth: impl Fn(&str) -> usize,
    any_case: bool,
) -> io::Result<Vec<Target>> {
    no_clash(&files, any_case)?;
    let key = |path: &Path| match path.to_str() {
        Some(name) => PathBuf::from(told_apart_by(name, any_case)),
        None => path.to_path_buf(),
    };
    let mut found: BTreeMap<PathBuf, (PathBuf, Files)> = live
        .into_iter()
        .map(|path| (key(&path), (path, Vec::new())))
        .collect();
    for (name, body) in files {
        let (mut folder, mut rest) = (root.to_path_buf(), PathBuf::new());
        for (i, part) in name.split('/').enumerate() {
            if i < depth(&name) {
                folder.push(part);
            } else {
                rest.push(part);
            }
        }
        let (path, files) = found.entry(key(&folder)).or_default();
        if files.is_empty() {
            *path = folder;
        }
        files.push((rest, body));
    }
    Ok(found
        .into_values()
        .map(|(path, files)| Target {
            path,
            new: if files.is_empty() {
                New::Nothing
            } else {
                New::Folder(files)
            },
        })
        .collect())
}

/// Replaces every target or none. `dir` keeps the list, so `recover` must be given the same one.
pub fn replace(dir: &Path, targets: &[Target]) -> io::Result<()> {
    let left = put_right(dir)?;
    let entries = targets
        .iter()
        .map(|t| {
            Ok(Entry {
                path: t.path.clone(),
                was_there: there(&t.path)?,
                old: free(&t.path, OLD)?,
                new: free(&t.path, NEW)?,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    save_file::create_dirs(dir)?;
    let list = List { entries, left };
    write_list(&dir.join(UNDO), &list)?;
    let replaced =
        put(targets, &list.entries).and_then(|()| rename(&dir.join(UNDO), &dir.join(DONE)));
    if let Err(e) = replaced {
        if let Err(undoing) = put_back(dir, list.entries) {
            tracing::warn!(
                "putting a save back, which is tried again before it is used: {undoing}"
            );
        }
        return Err(e);
    }
    clear(dir);
    Ok(())
}

/// Whether a replacement in `dir` was cut short, so a save is there whatever its files say.
pub fn unfinished(dir: &Path) -> bool {
    [UNDO, DONE].iter().any(|list| dir.join(list).exists())
}

/// Finishes or undoes a replacement that was cut short. Must come before the save is read or a
/// game starts on it. Fails only when a save may still be half replaced.
pub fn recover(dir: &Path) -> io::Result<()> {
    put_right(dir).map(|_| ())
}

/// `recover`, with what is still aside.
fn put_right(dir: &Path) -> io::Result<Vec<PathBuf>> {
    // First, as a finished list may name a place that the one cut short used again.
    if let Some(list) = read_list(&dir.join(UNDO))? {
        tracing::warn!(
            "putting back a save in {} that was only half replaced",
            dir.display()
        );
        put_back(dir, list.entries)?;
    }
    // Lists that were never finished, so nothing went by them.
    for list in [UNDO, DONE] {
        let _ = remove(&beside(&dir.join(list), NEW));
    }
    Ok(clear(dir))
}

fn write_list(path: &Path, list: &List) -> io::Result<()> {
    let staged = beside(path, NEW);
    write(&staged, &serde_json::to_vec(list)?)?;
    rename(&staged, path)
}

fn read_list(path: &Path) -> io::Result<Option<List>> {
    match std::fs::read(path) {
        Ok(json) => Ok(Some(serde_json::from_slice(&json)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn put(targets: &[Target], entries: &[Entry]) -> io::Result<()> {
    for (target, entry) in targets.iter().zip(entries) {
        match &target.new {
            New::Nothing => {}
            New::File(bytes) => write(&entry.new, bytes)?,
            New::Dated(bytes, at) => {
                write(&entry.new, bytes)?;
                set_time(&entry.new, *at)?;
            }
            New::Folder(files) => {
                for (name, bytes) in files {
                    write(&entry.new.join(name), bytes)?;
                }
            }
        }
    }
    for (target, entry) in targets.iter().zip(entries) {
        if entry.was_there {
            rename(&entry.path, &entry.old)?;
        }
        if !matches!(target.new, New::Nothing) {
            rename(&entry.new, &entry.path)?;
        }
    }
    Ok(())
}

fn put_back(dir: &Path, entries: Vec<Entry>) -> io::Result<()> {
    let mut left = Vec::new();
    for entry in entries.into_iter().rev() {
        if there(&entry.old)? {
            remove(&entry.path)?;
            rename(&entry.old, &entry.path)?;
        } else if !entry.was_there {
            remove(&entry.path)?;
        }
        left.extend(cannot_remove(entry.new));
    }
    if !left.is_empty() {
        let done = dir.join(DONE);
        left.extend(read_list(&done)?.into_iter().flat_map(List::aside));
        let entries = Vec::new();
        write_list(&done, &List { entries, left })?;
    }
    // Last, and only now: undoing it again would remove a save made since.
    remove(&dir.join(UNDO))
}

/// Removes what finished replacements moved aside, and returns what can't be removed yet, as a
/// read-only file or one another program holds. The new save is whole, so nothing waits for it.
fn clear(dir: &Path) -> Vec<PathBuf> {
    let done = dir.join(DONE);
    let list = read_list(&done).unwrap_or_else(|e| {
        tracing::warn!("reading {}: {e}", done.display());
        None
    });
    let Some(list) = list else {
        return Vec::new();
    };
    let left: Vec<PathBuf> = list.aside().filter_map(cannot_remove).collect();
    if left.is_empty() {
        cannot_remove(done);
    }
    left
}

fn cannot_remove(path: PathBuf) -> Option<PathBuf> {
    let e = remove(&path).err()?;
    tracing::warn!(
        "removing {}, which is tried again later: {e}",
        path.display()
    );
    Some(path)
}

fn there(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Each change below is on the disk when it returns, so a power cut leaves what a kill would.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    fault::step(fault::Step::Write).inspect_err(|_| {
        let _ = save_file::write(path, &bytes[..bytes.len() / 2]);
    })?;
    save_file::write(path, bytes)
}

pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    use std::io::Seek;
    let mut source = std::fs::File::open(from)?;
    write(to, &[])?;
    let mut dest = std::fs::File::options().read(true).write(true).open(to)?;
    let copied = io::copy(&mut source, &mut dest)?;
    if copied != source.metadata()?.len() {
        return Err(io::Error::other("the save changed during the copy"));
    }
    source.rewind()?;
    dest.rewind()?;
    if !same_bytes(source, dest)? {
        return Err(io::Error::other("the copy is not the same"));
    }
    copy_time(from, to)
}

pub fn same_bytes(mut source: std::fs::File, mut dest: std::fs::File) -> io::Result<bool> {
    use std::io::Read;
    if source.metadata()?.len() != dest.metadata()?.len() {
        return Ok(false);
    }
    let (mut original, mut saved) = ([0; 16384], [0; 16384]);
    loop {
        let n = source.read(&mut original)?;
        if n == 0 {
            return Ok(true);
        }
        dest.read_exact(&mut saved[..n])?;
        if original[..n] != saved[..n] {
            return Ok(false);
        }
    }
}

pub fn copy_time(from: &Path, to: &Path) -> io::Result<()> {
    let modified = std::fs::metadata(from)?.modified()?;
    set_time(to, modified)
}

fn set_time(to: &Path, modified: std::time::SystemTime) -> io::Result<()> {
    let file = std::fs::File::options().write(true).open(to)?;
    file.set_modified(modified)?;
    file.sync_all()
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    fault::step(fault::Step::Rename)?;
    save_file::rename(from, to)
}

pub fn remove(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    fault::step(fault::Step::Remove).inspect_err(|_| {
        // A folder goes file by file, so it can be cut short halfway.
        let first = std::fs::read_dir(path).ok().and_then(|mut d| d.next());
        if let Some(Ok(first)) = first {
            let _ = std::fs::remove_file(first.path());
        }
    })?;
    save_file::remove(path)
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

    pub fn step(step: Step) -> io::Result<()> {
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
        start(after, kind);
        let result = run();
        (result, stop())
    }

    /// `at` for work that waits in between, on one thread.
    pub fn start(after: usize, kind: Kind) {
        FAULT.set(Some((after, kind)));
    }

    /// Whether a change failed since `start`.
    pub fn stop() -> bool {
        let left = FAULT.take().map_or(0, |(left, _)| left);
        left == 0 || left > usize::MAX / 2
    }
}

#[cfg(test)]
mod tests {
    use super::fault::Kind;
    use super::*;

    type Tree = BTreeMap<PathBuf, Vec<u8>>;

    fn tree(dir: &Path) -> Tree {
        let mut found = Tree::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(tree(&path));
            } else {
                let body = std::fs::read(&path).unwrap();
                found.insert(path, body);
            }
        }
        found
    }

    fn put(dir: &Path, name: &str, body: &[u8]) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// A folder replaced, a file replaced, one that goes and one that comes.
    fn targets(dir: &Path, body: &[u8]) -> Vec<Target> {
        let folder = vec![
            (PathBuf::from("a"), body.to_vec()),
            (PathBuf::from("deep/b"), body.to_vec()),
        ];
        [
            ("title", New::Folder(folder)),
            ("game.srm", New::File(body.to_vec())),
            ("auto.state", New::Nothing),
            ("added", New::File(body.to_vec())),
        ]
        .map(|(name, new)| Target {
            path: dir.join(name),
            new,
        })
        .into()
    }

    fn old_save(dir: &Path) {
        for name in ["title/a", "title/gone", "game.srm", "auto.state"] {
            put(dir, name, b"old");
        }
    }

    fn leftovers(dir: &Path) -> Vec<PathBuf> {
        let mut names = tree(dir).into_keys();
        let mut found: Vec<PathBuf> = names
            .by_ref()
            .filter(|p| p.to_string_lossy().contains(".romp-"))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_save_is_whole_after_two_kills_in_a_row_at_any_step() {
        // What is asked of the computer after the kill, and what of a save left whole.
        let whole = tempfile::tempdir().unwrap();
        let shape = |body: &'static [u8], dir: &Path| -> Tree {
            let names: &[&str] = match body {
                b"old" => &["title/a", "title/gone", "game.srm", "auto.state"],
                _ => &["title/a", "title/deep/b", "game.srm", "added"],
            };
            names.iter().map(|n| (dir.join(n), body.to_vec())).collect()
        };
        assert_ne!(shape(b"old", whole.path()), shape(b"new", whole.path()));
        let (mut first, mut both) = (0, 0);
        loop {
            let mut second = 0;
            let mut killed_first = false;
            loop {
                let dir = tempfile::tempdir().unwrap();
                let at = dir.path();
                old_save(at);
                let (_, killed) =
                    fault::at(first, Kind::Crash, || replace(at, &targets(at, b"new")));
                killed_first |= killed;
                let (_, killed) = fault::at(second, Kind::Crash, || recover(at));
                let here = format!("killed after {first}, then after {second}");
                recover(at).unwrap_or_else(|e| panic!("{here}: {e}"));
                assert_eq!(leftovers(at), Vec::<PathBuf>::new(), "{here}");
                let now = tree(at);
                assert!(
                    now == shape(b"old", at) || now == shape(b"new", at),
                    "{here}: {now:?}"
                );
                // The game goes on, and its next save goes in.
                recover(at).unwrap();
                assert_eq!(tree(at), now, "{here}");
                replace(at, &targets(at, b"next")).unwrap();
                let next: Tree = shape(b"new", at)
                    .into_keys()
                    .map(|path| (path, b"next".to_vec()))
                    .collect();
                assert_eq!(tree(at), next, "{here}");
                if !killed {
                    break;
                }
                both += 1;
                second += 1;
            }
            if !killed_first {
                break;
            }
            first += 1;
        }
        assert!(first > 12 && both > 30, "only {first} steps, {both} pairs");
    }

    #[cfg(unix)]
    #[test]
    fn an_old_file_that_cannot_be_removed_stops_nothing_and_goes_later() {
        use std::os::unix::fs::PermissionsExt;
        let allow = |dir: &Path, mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(dir, mode).unwrap();
        };
        let body = |dir: &Path| std::fs::read(dir.join("title/a")).unwrap();
        for after in 0.. {
            let dir = tempfile::tempdir().unwrap();
            let at = dir.path();
            old_save(at);
            put(at, "title/locked/kept", b"old");
            allow(&at.join("title/locked"), 0o555);
            if std::fs::write(at.join("title/locked/try"), b"").is_ok() {
                return; // This user may write anywhere.
            }
            replace(at, &targets(at, b"new")).unwrap();
            let locked = at.join("title.romp-old/locked");
            assert!(locked.join("kept").exists());
            for _ in 0..2 {
                recover(at).unwrap();
                assert_eq!(body(at), b"new");
            }
            // The next one goes in beside what is left, or puts back the save it found.
            let (_, killed) = fault::at(after, Kind::Crash, || replace(at, &targets(at, b"next")));
            recover(at).unwrap();
            let now = body(at);
            assert!(now == b"new" || now == b"next", "after {after}: {now:?}");
            assert_eq!(std::fs::read(at.join("game.srm")).unwrap(), now);
            allow(&locked, 0o755);
            recover(at).unwrap();
            assert_eq!(leftovers(at), Vec::<PathBuf>::new(), "after {after}");
            assert_eq!(body(at), now);
            if !killed {
                break;
            }
        }
    }

    #[test]
    fn a_list_of_what_to_remove_that_cannot_be_read_stops_nothing() {
        let dir = tempfile::tempdir().unwrap();
        old_save(dir.path());
        put(dir.path(), DONE, b"{");
        recover(dir.path()).unwrap();
        replace(dir.path(), &targets(dir.path(), b"new")).unwrap();
        assert_eq!(leftovers(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_folder_spelled_two_ways_is_one_where_letter_case_makes_no_difference() {
        let root = Path::new("/saves");
        let files = |names: &[&str]| -> Vec<(String, Vec<u8>)> {
            names.iter().map(|n| (n.to_string(), vec![1])).collect()
        };
        let made = |live: &[&str], names: &[&str], any_case| -> Vec<(PathBuf, usize)> {
            let live = live.iter().map(|n| root.join(n)).collect();
            folders(root, live, files(names), |_| 2, any_case)
                .unwrap()
                .into_iter()
                .map(|t| {
                    let count = match t.new {
                        New::Folder(files) => files.len(),
                        _ => 0,
                    };
                    (t.path, count)
                })
                .collect()
        };
        for (live, zip) in [
            ("t/pcse00286", "t/PCSE00286"),
            ("t/PCSE00286", "t/pcse00286"),
        ] {
            let names = [format!("{zip}/a"), format!("{zip}/b")];
            let names = [&names[0][..], &names[1]];
            assert_eq!(made(&[live], &names, true), [(root.join(zip), 2)]);
            let mut apart = vec![(root.join(live), 0), (root.join(zip), 2)];
            apart.sort();
            assert_eq!(made(&[live], &names, false), apart);
        }
        // Two spellings in the zip itself are one folder too.
        let both = ["t/PCSE00286/a", "t/pcse00286/b"];
        assert_eq!(made(&[], &both, true), [(root.join("t/PCSE00286"), 2)]);
        assert_eq!(made(&[], &both, false).len(), 2);
        let clash = files(&["t/PCSE00286/a", "t/pcse00286/A"]);
        assert!(no_clash(&clash, false).is_ok());
        assert!(folders(root, Vec::new(), clash, |_| 2, true).is_err());
    }

    #[test]
    fn leftovers_are_told_from_saves() {
        for name in ["title.romp-old", "title.romp-new", "title.romp-old12"] {
            assert!(is_leftover(name.as_ref()), "{name}");
        }
        for name in ["title", "PCSE00286", "romp-old.srm"] {
            assert!(!is_leftover(name.as_ref()), "{name}");
        }
    }
}
