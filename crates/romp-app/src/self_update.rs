//! Putting a newer RomP in place of this one, for installs RomP owns: a Mac app, a Windows
//! folder or an AppImage someone downloaded.
//!
//! The files are replaced after this RomP has quit: Windows can't replace a running program in one
//! step, so there a copy of this RomP does it. Every file has its name throughout, the old one or
//! the new one, so whatever is cut short, there is a RomP to start. The program goes last.
//!
//! `.romp-update/old` has every old file before the first one is replaced, and nothing changes it
//! after that. It goes once the version the update named has had its window open. `pending.json`
//! says how far an update is, so whoever comes next, a second helper, the old RomP, the new one or
//! another version, goes on from there: each step can be cut short and done again.

use crate::accounts::Lock;
use crate::updates::{Platform, Release};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;

const STAGING: &str = ".romp-update";
const PENDING: &str = "pending.json";
/// The version of the RomP that opened after an update, written by itself.
const OPENED: &str = "opened";
/// Locked from the download until the new RomP has opened. It stays there, unlike all else in
/// staging, so that every window locks the same file.
const UNDER_WAY: &str = "under-way";
/// What a release's folder may hold at the top; a name ending in `/` is a folder.
const RELEASE_FILES: &str = include_str!("../../../packaging/windows/files.txt");
/// Release ZIPs hold about 120 files and 160 MB.
const MAX_FILES: usize = 5_000;
const MAX_UNPACKED: u64 = 1 << 30;
/// How long Windows may keep a file of a RomP that is quitting, or of a virus scanner.
const IN_USE_FOR: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    /// Nothing is replaced.
    Ready,
    /// Every file that will be replaced is in `old`, whole. Some may be replaced.
    Kept,
    /// The old files are being put back, the program first. The new ones may be gone.
    Undoing,
}

/// An update that is being put in place, or is and hasn't opened yet.
#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    from: String,
    to: String,
    phase: Phase,
    /// In the order they are replaced.
    files: Vec<Moved>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Moved {
    name: String,
    /// The new one, inside staging.
    new: PathBuf,
    /// Whether something by this name was there before.
    replaced: bool,
    /// The SHA-256 of the new one, as `sum` takes it.
    sha256: String,
}

/// An update that goes in place of `program` once this RomP has quit.
#[derive(Debug)]
pub struct Ready {
    program: PathBuf,
    staging: Option<Staging>,
}

impl Ready {
    /// Keeps other windows out of `staging` until the update is handed over.
    pub fn holding(self, staging: Staging) -> Self {
        let staging = Some(staging);
        Self { staging, ..self }
    }
}

/// The folder for an update, which no other window touches meanwhile.
#[derive(Debug)]
pub struct Staging {
    pub dir: PathBuf,
    _lock: Lock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Install {
    MacApp { app: PathBuf },
    WindowsFolder { dir: PathBuf },
    AppImage { file: PathBuf },
}

impl Install {
    /// The folder holding this install, where the update is unpacked so it moves in by renaming.
    pub fn place(&self) -> &Path {
        match self {
            Self::MacApp { app } => app.parent().unwrap_or(app),
            Self::WindowsFolder { dir } => dir,
            Self::AppImage { file } => file.parent().unwrap_or(file),
        }
    }
}

/// How this RomP was installed, when it is one RomP can update itself. Homebrew and the
/// Linux packages have their own way to update.
pub fn install_for(
    platform: Platform,
    exe: &Path,
    appimage: Option<&Path>,
    homebrew: bool,
) -> Option<Install> {
    match platform {
        Platform::MacOs if !homebrew => {
            let app = exe.ancestors().nth(3)?;
            let bundled = app.extension().is_some_and(|e| e == "app")
                && exe.parent()?.ends_with("Contents/MacOS");
            // macOS runs an app opened where it was downloaded from a read-only copy elsewhere.
            let translocated = app
                .components()
                .any(|c| c.as_os_str() == "AppTranslocation");
            (bundled && !translocated).then(|| Install::MacApp {
                app: app.to_path_buf(),
            })
        }
        Platform::Windows => Some(Install::WindowsFolder {
            dir: exe.parent()?.to_path_buf(),
        }),
        Platform::AppImage => Some(Install::AppImage {
            file: appimage?.to_path_buf(),
        }),
        _ => None,
    }
}

/// This RomP's install, when it can update itself and its folder can be changed.
pub fn here() -> Option<Install> {
    installed().filter(|install| writable(install.place()))
}

/// This RomP's install, when it is one RomP updates and none of RomP's data can be mistaken for a
/// part of an update.
pub fn installed() -> Option<Install> {
    this_install().filter(|install| is_apart(install.place(), &crate::paths::data_dir()))
}

fn this_install() -> Option<Install> {
    let exe = std::env::current_exe().ok()?;
    let appimage = crate::updates::running_appimage();
    install_for(
        Platform::current(),
        &exe,
        appimage.as_deref(),
        crate::updates::homebrew(),
    )
}

/// Whether an update beside this RomP was begun and not ended. Logs nothing, unlike `installed`.
pub fn under_way() -> bool {
    this_install().is_some_and(|install| read_pending(install.place()).is_some())
}

/// How long a RomP that handed over to another one during an update waits for that one to open.
const HANDED_OVER_FOR: Duration = Duration::from_secs(120);

/// Waits, in a RomP that handed over to another one while an update is under way, until that one
/// has said it opened or the update has ended. The helper that started this RomP waits for it, and
/// would undo the update if it ended first.
pub fn handed_over() {
    if let Some(install) = this_install() {
        if !wait_for_opened(install.place(), HANDED_OVER_FOR) {
            tracing::warn!("the RomP this one handed over to didn't say it opened");
        }
    }
}

fn wait_for_opened(place: &Path, patience: Duration) -> bool {
    let until = std::time::Instant::now() + patience;
    let opened = place.join(STAGING).join(OPENED);
    while read_pending(place).is_some() && !opened.exists() {
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

fn is_apart(place: &Path, data: &Path) -> bool {
    let staging = place.join(STAGING);
    if !are_apart(&staging, data) {
        tracing::warn!(
            "RomP doesn't update itself or clean up after an update here, as one of these folders \
             is inside the other: {}, {}",
            data.display(),
            staging.display()
        );
        return false;
    }
    true
}

/// Whether neither folder holds the other, wherever links lead.
fn are_apart(a: &Path, b: &Path) -> bool {
    let (a, b) = (real(a), real(b));
    !a.starts_with(&b) && !b.starts_with(&a)
}

/// Where `path` really is. What isn't there yet is taken to be in the folder that is.
fn real(path: &Path) -> PathBuf {
    match (std::fs::canonicalize(path), path.parent(), path.file_name()) {
        (Ok(real), ..) => real,
        (Err(_), Some(parent), Some(name)) => real(parent).join(name),
        _ => path.to_path_buf(),
    }
}

fn writable(dir: &Path) -> bool {
    #[cfg(test)]
    if crate::swap::fault::step(crate::swap::fault::Step::Write).is_err() {
        return false;
    }
    tempfile::tempfile_in(dir).is_ok()
}

/// An empty folder beside the install for the update, left over from no earlier one.
pub fn staging(install: &Install) -> Result<Staging, String> {
    let dir = install.place().join(STAGING);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let Some(lock) = take(&dir).map_err(|e| e.to_string())? else {
        return Err(tr::tr!("Another RomP window is updating it"));
    };
    if dir.join(PENDING).exists() {
        return Err(tr::tr!("Restart RomP to finish the last update first"));
    }
    empty(&dir).map_err(|e| e.to_string())?;
    Ok(Staging { dir, _lock: lock })
}

/// Locks staging, unless another window has it. A disk that can't lock files doesn't stop anyone.
fn take(staging: &Path) -> std::io::Result<Option<Lock>> {
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(staging.join(UNDER_WAY))?;
    let taken = matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock));
    Ok((!taken).then_some(Lock(file)))
}

fn empty(staging: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(staging)? {
        let entry = entry?;
        if entry.file_name() != UNDER_WAY {
            crate::swap::remove(&entry.path())?;
        }
    }
    Ok(())
}

/// Downloads `release` into `staging`, telling `progress` how much has come (0 to 1), and keeps
/// it only when it is the size the feed says and matches the feed's SHA-256.
pub async fn download(
    release: &Release,
    staging: &Path,
    progress: impl Fn(f32),
) -> Result<PathBuf, String> {
    let path = staging.join(&release.file);
    let result = fetch(release, &path, progress).await.and_then(|hex| {
        if hex.eq_ignore_ascii_case(&release.sha256) {
            Ok(())
        } else {
            Err(tr::tr!("The download did not match its checksum"))
        }
    });
    match result {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e)
        }
    }
}

#[cfg(any(target_os = "macos", test))]
const OUR_TEAM: &str = "TeamIdentifier=924P7DYRFC";
#[cfg(any(target_os = "macos", test))]
const NOTARIZED: &str = "source=Notarized Developer ID";

/// Unpacks and checks the downloaded update to version `to`. Nothing is replaced yet.
pub fn prepare(install: &Install, downloaded: &Path, to: &str) -> Result<Ready, String> {
    let staging = downloaded.parent().ok_or("no staging folder")?;
    let new = staging.join("new");
    std::fs::create_dir_all(&new).map_err(|e| e.to_string())?;
    let unpack_failed = |e| tr::tr!("Could not unpack the update ({e})", e);
    let empty = || tr::tr!("The update did not contain RomP");
    let (moves, program) = match install {
        Install::MacApp { app } => {
            let status = std::process::Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(downloaded)
                .arg(&new)
                .status()
                .map_err(|e| unpack_failed(e.to_string()))?;
            if !status.success() {
                return Err(unpack_failed(status.to_string()));
            }
            let found = only_entry(&new, |p| p.extension().is_some_and(|e| e == "app"))
                .ok_or_else(empty)?;
            verify_mac(&found)?;
            (vec![(found, name_of(app))], app.clone())
        }
        Install::WindowsFolder { dir } => {
            unpack(downloaded, &new, MAX_FILES, MAX_UNPACKED).map_err(unpack_failed)?;
            let top = only_entry(&new, |_| true)
                .filter(|top| top.is_dir())
                .ok_or_else(empty)?;
            let program = "romp.exe";
            if !top.join(program).is_file() || !top.join("romp-runner.exe").is_file() {
                return Err(empty());
            }
            let mut moves = std::fs::read_dir(&top)
                .map_err(|e| e.to_string())?
                .map(|entry| {
                    let path = entry.map_err(|e| e.to_string())?.path();
                    let name = name_of(&path);
                    if !in_a_release(&name, path.is_dir()) {
                        return Err(tr::tr!(
                            "The update has a file that isn't part of RomP: {name}",
                            name
                        ));
                    }
                    Ok((path, name))
                })
                .collect::<Result<Vec<_>, String>>()?;
            // Last, so until then the RomP someone would start is the one that undoes the rest.
            moves.sort_by_key(|(_, name)| name == program);
            (moves, dir.join(program))
        }
        Install::AppImage { file } => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(downloaded, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| e.to_string())?;
            }
            (
                vec![(downloaded.to_path_buf(), name_of(file))],
                file.clone(),
            )
        }
    };
    let place = install.place();
    keeps_data(place, &moves, &crate::paths::data_dir())?;
    let files = moves
        .iter()
        .map(|(new, name)| {
            Ok(Moved {
                name: name.clone(),
                new: new.strip_prefix(staging).unwrap_or(new).to_path_buf(),
                replaced: false,
                sha256: sum(new)?,
            })
        })
        .collect::<std::io::Result<_>>()
        .map_err(|e| e.to_string())?;
    let pending = Pending {
        from: VERSION.into(),
        to: to.into(),
        phase: Phase::Ready,
        files,
    };
    write_pending(staging, &pending).map_err(|e| e.to_string())?;
    Ok(Ready {
        program,
        staging: None,
    })
}

fn in_a_release(name: &str, folder: bool) -> bool {
    RELEASE_FILES
        .lines()
        .any(|line| match line.strip_suffix('/') {
            Some(line) => folder && line == name,
            None => !folder && line == name,
        })
}

fn unpack(zip: &Path, to: &Path, files: usize, bytes: u64) -> Result<(), String> {
    let open = || std::fs::File::open(zip).map(std::io::BufReader::new);
    let archive = open()
        .map_err(zip::result::ZipError::from)
        .and_then(zip::ZipArchive::new)
        .map_err(|e| e.to_string())?;
    let too_large = || tr::tr!("it is larger than any RomP");
    if archive.len() > files {
        return Err(too_large());
    }
    let within = |done: u64, total: u64| {
        if done.max(total) > bytes {
            return Err(std::io::Error::other(too_large()));
        }
        Ok(())
    };
    let reader = open().map_err(|e| e.to_string())?;
    romp_unpack::extract(reader, "zip", to, romp_unpack::all, within)
        .map(drop)
        .map_err(|e| format!("{e:#}"))
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Refuses an update that would replace the folder holding RomP's own data.
fn keeps_data(place: &Path, moves: &[(PathBuf, String)], data: &Path) -> Result<(), String> {
    let data = real(data);
    if moves
        .iter()
        .any(|(_, name)| data.starts_with(real(&place.join(name))))
    {
        return Err(tr::tr!(
            "RomP's data is in a folder this update would replace. Move it first"
        ));
    }
    Ok(())
}

fn only_entry(dir: &Path, wanted: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut found = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| wanted(p));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Puts each new file or folder at its name in `place`, once `old` has what is there now. Goes on
/// where an earlier one was cut short.
fn swap(place: &Path, pending: &mut Pending) -> std::io::Result<()> {
    let staging = place.join(STAGING);
    if pending.phase == Phase::Ready {
        let old = staging.join("old");
        crate::swap::remove(&old)?;
        romp_proto::save_file::create_dirs(&old)?;
        for file in &mut pending.files {
            std::fs::symlink_metadata(staging.join(&file.new))?;
            let target = place.join(&file.name);
            file.replaced = exists(&target);
            if file.replaced {
                keep(&target, &old.join(&file.name))?;
            }
        }
        pending.phase = Phase::Kept;
        write_pending(&staging, pending)?;
    }
    for file in &pending.files {
        let new = staging.join(&file.new);
        let target = place.join(&file.name);
        // One that isn't there was moved by an earlier helper, or taken by a virus scanner.
        if exists(&new) {
            if target.is_dir() {
                put_away(&staging, &target)?;
            }
            rename(&new, &target)?;
        }
        if sum(&target)? != file.sha256 {
            let problem = format!("{} is not the one of the update", file.name);
            return Err(std::io::Error::other(problem));
        }
    }
    Ok(())
}

/// The SHA-256 of a file, or of the names in a folder and what each of them holds.
fn sum(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut hasher = Sha256::new();
    let kind = std::fs::symlink_metadata(path)?.file_type();
    if kind.is_dir() {
        let entries = std::fs::read_dir(path)?;
        let mut paths = entries
            .map(|entry| Ok(entry?.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        for path in paths {
            hasher.update(format!("{}\n{}\n", name_of(&path), sum(&path)?));
        }
    } else if kind.is_symlink() {
        hasher.update(std::fs::read_link(path)?.as_os_str().as_encoded_bytes());
    } else {
        let mut file = std::fs::File::open(path)?;
        let mut bytes = vec![0; 1 << 16];
        loop {
            match file.read(&mut bytes)? {
                0 => break,
                n => hasher.update(&bytes[..n]),
            }
        }
    }
    Ok(hex(hasher))
}

fn hex(hasher: Sha256) -> String {
    let bytes = hasher.finalize();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Moves something that is in `old`, or only in the update, out of the way.
fn put_away(staging: &Path, target: &Path) -> std::io::Result<()> {
    let away = staging.join("away");
    romp_proto::save_file::create_dirs(&away)?;
    let away = away.join(name_of(target));
    crate::swap::remove(&away)?;
    rename(target, &away)
}

/// Makes `copy` the same file or folder as `from`, which stays as it is. Never a hard link:
/// Windows doesn't remove one while the program it leads to runs, so the RomP that was put back
/// could not remove the backup, nor update again.
fn keep(from: &Path, copy: &Path) -> std::io::Result<()> {
    let kind = std::fs::symlink_metadata(from)?.file_type();
    #[cfg(unix)]
    if kind.is_symlink() {
        return std::os::unix::fs::symlink(std::fs::read_link(from)?, copy);
    }
    if kind.is_dir() {
        romp_proto::save_file::create_dirs(copy)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            keep(&entry.path(), &copy.join(entry.file_name()))?;
        }
        return Ok(());
    }
    crate::swap::copy(from, copy)?;
    std::fs::set_permissions(copy, std::fs::metadata(from)?.permissions())
}

/// Replaces `to` in one step. Windows refuses while a program there still runs or is read.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let until = std::time::Instant::now() + IN_USE_FOR;
    loop {
        match crate::swap::rename(from, to) {
            Err(e) if in_use(&e) && std::time::Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(100));
            }
            done => return done,
        }
    }
}

fn in_use(e: &std::io::Error) -> bool {
    const ACCESS_DENIED: i32 = 5;
    const SHARING_VIOLATION: i32 = 32;
    cfg!(windows) && matches!(e.raw_os_error(), Some(ACCESS_DENIED | SHARING_VIOLATION))
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn write_pending(staging: &Path, pending: &Pending) -> std::io::Result<()> {
    let json = serde_json::to_vec(pending).expect("pending update serializes");
    let part = staging.join("pending.part");
    crate::swap::write(&part, &json)?;
    rename(&part, &staging.join(PENDING))
}

fn read_pending(place: &Path) -> Option<Pending> {
    let bytes = std::fs::read(place.join(STAGING).join(PENDING)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Puts the old files back, from `old`, which stays whole. The program goes first, so as long as
/// the new one is there, everything else is new too.
fn undo(place: &Path, pending: &mut Pending) -> std::io::Result<()> {
    let staging = place.join(STAGING);
    if pending.phase == Phase::Ready {
        return crate::swap::remove(&staging.join(PENDING));
    }
    start_undoing(&staging, pending)?;
    let back = staging.join("back");
    romp_proto::save_file::create_dirs(&back)?;
    for file in pending.files.iter().rev() {
        let target = place.join(&file.name);
        if !file.replaced {
            if exists(&target) {
                put_away(&staging, &target)?;
            }
            continue;
        }
        let old = staging.join("old").join(&file.name);
        // This may be the RomP that runs, which Windows doesn't let anyone replace.
        if is_same_file(&old, &target)? {
            continue;
        }
        let back = back.join(&file.name);
        crate::swap::remove(&back)?;
        keep(&old, &back)?;
        if target.is_dir() {
            put_away(&staging, &target)?;
        }
        rename(&back, &target)?;
    }
    crate::swap::remove(&staging.join(PENDING))
}

fn start_undoing(staging: &Path, pending: &mut Pending) -> std::io::Result<()> {
    if pending.phase == Phase::Undoing {
        return Ok(());
    }
    pending.phase = Phase::Undoing;
    write_pending(staging, pending)
}

fn is_same_file(a: &Path, b: &Path) -> std::io::Result<bool> {
    Ok(a.is_file()
        && b.is_file()
        && crate::swap::same_bytes(std::fs::File::open(a)?, std::fs::File::open(b)?)?)
}

/// What a RomP that starts does about an update that isn't finished.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    Open,
    /// The update to this version was undone.
    Undone(String),
    /// Another process is putting an update in place and opens its RomP next.
    Leave,
    /// The update to this version has to be undone while this RomP doesn't run.
    GiveWay(String),
    /// The update has to be undone, and that can't even begin.
    Stuck,
}

/// Settles an update that was cut short, unless someone is still at it.
pub fn settle(install: &Install) -> Start {
    settle_as(install.place(), VERSION)
}

fn settle_as(place: &Path, me: &str) -> Start {
    if read_pending(place).is_none() {
        return Start::Open;
    }
    let lock = take(&place.join(STAGING));
    // Read again, as nobody else can change it now, or someone just did.
    let Some(mut pending) = read_pending(place) else {
        return Start::Open;
    };
    if matches!(lock, Ok(None)) {
        // The one that has it waits to be told by the RomP it started. While it puts the old files
        // back, no RomP may run: Windows doesn't let it replace one that does.
        return if pending.from == me || pending.phase == Phase::Undoing {
            Start::Leave
        } else {
            Start::Open
        };
    }
    let expected = pending.to == me;
    if expected && pending.phase != Phase::Undoing && writable(place) && is_whole(place, &pending) {
        return Start::Open;
    }
    let to = pending.to.clone();
    let untouched = pending.phase == Phase::Ready;
    let done = lock.and_then(|_lock| match untouched {
        true => undo(place, &mut pending),
        false => start_undoing(&place.join(STAGING), &mut pending),
    });
    if let Err(e) = &done {
        tracing::error!("undoing the update to RomP {to}: {e}");
    }
    match done {
        _ if untouched && expected => Start::Open,
        _ if untouched => Start::Undone(to),
        Ok(()) => Start::GiveWay(to),
        Err(_) => Start::Stuck,
    }
}

/// Whether every file of the update is in place as it was unpacked.
fn is_whole(place: &Path, pending: &Pending) -> bool {
    pending
        .files
        .iter()
        .all(|file| sum(&place.join(&file.name)).is_ok_and(|sum| sum == file.sha256))
}

/// Ends an update once the version it named has had its window open, so that the old files can go.
/// Nothing else may do that. Fails when a file of the update is gone by now, or another one.
fn accept(place: &Path, pending: &Pending) -> Result<(), String> {
    if !is_whole(place, pending) {
        return Err("a file of the update is missing or another one".into());
    }
    // One that stays is ended the next time that version opens.
    if let Err(e) = crate::swap::remove(&place.join(STAGING).join(PENDING)) {
        tracing::warn!("finishing the update: {e}");
    }
    Ok(())
}

/// Says how to put the old files back by hand, as docs/releasing.md does, when an update that has
/// to be undone isn't.
pub fn say_stuck(place: &Path) {
    let Some(text) = by_hand(place) else {
        return;
    };
    tracing::error!("{text}");
    #[cfg(not(test))]
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("RomP")
        .set_description(text)
        .show();
}

fn by_hand(place: &Path) -> Option<String> {
    read_pending(place).filter(|p| p.phase != Phase::Ready)?;
    let staging = place.join(STAGING);
    Some(tr::tr!(
        "RomP could not undo an update that didn't work. Start RomP to try again. If you see this \
         again, close every RomP, copy everything in {0} into {1} and replace the files there, \
         then delete {2}.",
        staging.join("old").display(),
        place.display(),
        staging.display()
    ))
}

/// Says that this RomP has had its window open, and which version it is, to the one that waits for
/// it. When none waits any more and this is the version the update named, the old one can go.
pub fn started(install: &Install) {
    if let Err(e) = started_as(install.place(), VERSION) {
        tracing::warn!("finishing the update: {e}");
    }
}

fn started_as(place: &Path, me: &str) -> std::io::Result<()> {
    let staging = place.join(STAGING);
    let Some(pending) = read_pending(place).filter(|p| p.from != me) else {
        return Ok(());
    };
    let Some(_lock) = take(&staging)? else {
        let part = staging.join("opened.part");
        crate::swap::write(&part, me.as_bytes())?;
        return rename(&part, &staging.join(OPENED));
    };
    if pending.to != me || pending.phase == Phase::Undoing {
        return Ok(());
    }
    // The next start undoes one that isn't accepted, as this RomP runs.
    accept(place, &pending).map_err(std::io::Error::other)
}

#[cfg(any(target_os = "macos", test))]
fn signed_by_us(codesign_details: &str, spctl_report: &str) -> bool {
    codesign_details.lines().any(|l| l.trim() == OUR_TEAM)
        && spctl_report.lines().any(|l| l.trim() == NOTARIZED)
}

/// Whether `app` is signed by RomP's developer and notarized by Apple, as releases are.
#[cfg(target_os = "macos")]
fn verify_mac(app: &Path) -> Result<(), String> {
    let run = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .arg(app)
            .output()
            .map(|out| {
                (
                    out.status.success(),
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                )
            })
            .unwrap_or_default()
    };
    let (intact, _) = run("/usr/bin/codesign", &["--verify", "--deep", "--strict"]);
    let (_, details) = run("/usr/bin/codesign", &["-dv", "--verbose=2"]);
    let (accepted, report) = run("/usr/sbin/spctl", &["--assess", "--type", "execute", "-vv"]);
    if intact && accepted && signed_by_us(&details, &report) {
        Ok(())
    } else {
        tracing::warn!("refused update: {details} {report}");
        Err(tr::tr!("The update isn't signed by RomP's developer"))
    }
}

#[cfg(not(target_os = "macos"))]
fn verify_mac(_app: &Path) -> Result<(), String> {
    Err(tr::tr!("The update isn't signed by RomP's developer"))
}

/// Removes what an earlier update left beside the install. The RomP it replaced may still be
/// quitting, and Windows keeps a running program's file until then.
pub fn clean_up(install: &Install) {
    let staging = install.place().join(STAGING);
    std::thread::spawn(move || {
        for _ in 0..40 {
            if !staging.exists() || clean(&staging) {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

fn clean(staging: &Path) -> bool {
    let Ok(Some(_lock)) = take(staging) else {
        return false;
    };
    !staging.join(PENDING).exists() && empty(staging).is_ok()
}

/// Puts the update in place and starts it, once everything of this RomP but the process is gone.
pub fn hand_over(update: Ready) -> std::io::Result<()> {
    if cfg!(windows) {
        match start_helper(&update.program) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::error!("starting the copy that updates RomP: {e}"),
        }
    }
    drop(update.staging);
    finish(&update.program)
}

/// Undoes an update that `settle` found, and starts the old RomP. This one has to end, whether
/// that worked or not.
pub fn give_way(install: &Install) -> std::io::Result<()> {
    let program = match install {
        Install::MacApp { app } => app.clone(),
        Install::WindowsFolder { dir } => dir.join("romp.exe"),
        Install::AppImage { file } => file.clone(),
    };
    if cfg!(windows) {
        return start_helper(&program).inspect_err(|_| say_stuck(install.place()));
    }
    finish(&program)
}

/// Starts a copy of the old RomP from staging, which can replace `program` as soon as this
/// process ends.
fn start_helper(program: &Path) -> std::io::Result<()> {
    let place = program.parent().unwrap_or(program);
    let staging = place.join(STAGING);
    let replaced = read_pending(place).is_some_and(|p| p.phase != Phase::Ready);
    let old = if replaced {
        staging.join("old")
    } else {
        place.to_path_buf()
    };
    let dir = staging.join("helper");
    std::fs::create_dir_all(&dir)?;
    let helper = dir.join(name_of(program));
    for entry in std::fs::read_dir(old)? {
        let path = entry?.path();
        let copy = dir.join(name_of(&path));
        let needed = copy == helper || path.extension().is_some_and(|e| e == "dll");
        // One that was cut short may have left them, and may not be quite gone.
        if needed && !is_same_file(&path, &copy)? {
            std::fs::copy(&path, &copy)?;
        }
    }
    std::process::Command::new(helper)
        .arg("--finish-update")
        .arg(program)
        .current_dir(place)
        .spawn()
        .map(drop)
}

/// Replaces the files, starts the updated RomP and waits until it has its window open. When any
/// of that fails, puts the old version back and starts it instead. After another one that was cut
/// short, does what is left of that.
pub fn finish(program: &Path) -> std::io::Result<()> {
    let place = program.parent().unwrap_or(program);
    let staging = place.join(STAGING);
    let open = |to: &str| open_updated(program, &staging, to);
    match finish_as(place, VERSION, open).inspect_err(|_| say_stuck(place))? {
        Finished::Updated => Ok(()),
        Finished::Undone(to) => start(program, Some(&to)).map(drop),
        // Another window can have undone it in between.
        Finished::Nothing => start(program, None).map(drop),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Finished {
    Updated,
    Undone(String),
    Nothing,
}

/// `open` starts the RomP of the update, waits until it is up and returns what closes it.
fn finish_as<C: FnOnce()>(
    place: &Path,
    me: &str,
    open: impl FnOnce(&str) -> Result<C, String>,
) -> std::io::Result<Finished> {
    let staging = place.join(STAGING);
    let lock = Lock(std::fs::File::create(staging.join(UNDER_WAY))?);
    if let Err(e) = lock.0.lock() {
        tracing::warn!("saying that an update is under way: {e}");
    }
    let Some(mut pending) =
        read_pending(place).filter(|p| p.from == me || p.phase == Phase::Undoing)
    else {
        return Ok(Finished::Nothing);
    };
    if pending.phase != Phase::Undoing {
        // Said to an earlier one, if it is there.
        crate::swap::remove(&staging.join(OPENED))?;
        let updated = swap(place, &mut pending)
            .map_err(|e| e.to_string())
            .and_then(|()| open(&pending.to))
            .and_then(|close| accept(place, &pending).inspect_err(|_| close()));
        match updated {
            Ok(()) => return Ok(Finished::Updated),
            Err(e) => tracing::error!("updating to RomP {}: {e}", pending.to),
        }
    }
    undo(place, &mut pending)?;
    Ok(Finished::Undone(pending.to))
}

/// Waits for the updated RomP to open and to say it is version `to`. However long it takes to
/// open, it isn't stopped or replaced while it runs, unless it is another version. Returns what
/// stops it.
fn open_updated(program: &Path, staging: &Path, to: &str) -> Result<impl FnOnce(), String> {
    let mut child = start(program, None).map_err(|e| e.to_string())?;
    let close = |mut child: Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    loop {
        let stopped = !matches!(child.try_wait(), Ok(None));
        match std::fs::read_to_string(staging.join(OPENED)) {
            Ok(version) if version == to => return Ok(move || close(child)),
            Ok(version) => {
                close(child);
                return Err(format!("it is RomP {version}"));
            }
            Err(_) if stopped => return Err("it stopped before it opened".into()),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn start(program: &Path, failed: Option<&str>) -> std::io::Result<Child> {
    let mut command = if cfg!(target_os = "macos") {
        // -W, so that the process waited for stops when RomP does.
        let mut open = std::process::Command::new("/usr/bin/open");
        open.args(["-n", "-W"]).arg(program).arg("--args");
        open
    } else {
        std::process::Command::new(program)
    };
    if let Some(version) = failed {
        command.args(["--update-failed", version]);
    }
    command.spawn()
}

/// Writes the release's file to `path` and returns its SHA-256.
async fn fetch(release: &Release, path: &Path, progress: impl Fn(f32)) -> Result<String, String> {
    let failed = |e: String| tr::tr!("Could not download the update ({e})", e);
    let mut response = crate::updates::client(&release.url)
        .map_err(|e| failed(e.to_string()))?
        .get(&release.url)
        .send()
        .await
        .map_err(|e| failed(e.to_string()))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(failed(response.status().to_string()));
    }
    let mut out = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(|e| failed(e.to_string()))? {
        received += chunk.len() as u64;
        if received > release.size {
            break;
        }
        out.write_all(&chunk).map_err(|e| e.to_string())?;
        hasher.update(&chunk);
        progress((received as f64 / release.size as f64) as f32);
    }
    if received != release.size {
        return Err(tr::tr!("The download was not complete"));
    }
    out.sync_all().map_err(|e| e.to_string())?;
    Ok(hex(hasher))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mac(exe: &str, homebrew: bool) -> Option<Install> {
        install_for(Platform::MacOs, Path::new(exe), None, homebrew)
    }

    #[test]
    fn a_mac_app_updates_in_place() {
        assert_eq!(
            mac("/Applications/RomP.app/Contents/MacOS/romp", false),
            Some(Install::MacApp {
                app: PathBuf::from("/Applications/RomP.app")
            })
        );
    }

    #[test]
    fn homebrew_and_translocated_apps_do_not() {
        assert_eq!(
            mac("/Applications/RomP.app/Contents/MacOS/romp", true),
            None
        );
        assert_eq!(
            mac(
                "/private/var/folders/x/AppTranslocation/ABC/d/RomP.app/Contents/MacOS/romp",
                false
            ),
            None
        );
        assert_eq!(mac("/Users/a/src/RomP/target/debug/romp", false), None);
    }

    #[test]
    fn windows_updates_its_folder() {
        assert_eq!(
            install_for(
                Platform::Windows,
                Path::new("C:/Games/RomP/romp.exe"),
                None,
                false
            ),
            Some(Install::WindowsFolder {
                dir: PathBuf::from("C:/Games/RomP")
            })
        );
    }

    #[test]
    fn an_appimage_updates_its_file() {
        let exe = Path::new("/tmp/.mount_x/usr/bin/romp");
        assert_eq!(
            install_for(
                Platform::AppImage,
                exe,
                Some(Path::new("/home/a/RomP.AppImage")),
                false
            ),
            Some(Install::AppImage {
                file: PathBuf::from("/home/a/RomP.AppImage")
            })
        );
        assert_eq!(install_for(Platform::AppImage, exe, None, false), None);
    }

    #[test]
    fn packages_do_not() {
        for platform in [Platform::Deb, Platform::Rpm, Platform::Linux] {
            assert_eq!(
                install_for(platform, Path::new("/usr/bin/romp"), None, false),
                None
            );
        }
    }

    #[test]
    fn each_install_says_which_folder_holds_it() {
        let app = Install::MacApp {
            app: PathBuf::from("/Applications/RomP.app"),
        };
        assert_eq!(app.place(), Path::new("/Applications"));
        let image = Install::AppImage {
            file: PathBuf::from("/home/a/RomP.AppImage"),
        };
        assert_eq!(image.place(), Path::new("/home/a"));
    }

    #[test]
    fn a_normal_folder_is_writable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(writable(dir.path()));
        assert!(!writable(&dir.path().join("missing")));
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_folder_is_not_writable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = writable(dir.path());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!result);
    }

    async fn serve(body: &'static [u8], status: u16) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/RomP.zip"))
            .respond_with(wiremock::ResponseTemplate::new(status).set_body_bytes(body))
            .mount(&server)
            .await;
        server
    }

    /// A release whose file the feed describes as `bytes`.
    fn offered(server: &wiremock::MockServer, bytes: &[u8]) -> Release {
        Release {
            version: "0.31.0-kayzel.1".into(),
            notes: String::new(),
            url: format!("{}/RomP.zip", server.uri()),
            file: "RomP.zip".into(),
            size: bytes.len() as u64,
            sha256: crate::cores::sha256_hex(bytes),
        }
    }

    fn left_in(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    #[tokio::test]
    async fn a_download_that_matches_its_checksum_is_kept() {
        let server = serve(b"new romp", 200).await;
        let staging = tempfile::tempdir().unwrap();
        let seen = std::sync::Mutex::new(Vec::new());
        let file = download(&offered(&server, b"new romp"), staging.path(), |p| {
            seen.lock().unwrap().push(p);
        })
        .await
        .unwrap();
        assert_eq!(file, staging.path().join("RomP.zip"));
        assert_eq!(std::fs::read(&file).unwrap(), b"new romp");
        assert_eq!(seen.lock().unwrap().last(), Some(&1.0));
    }

    #[tokio::test]
    async fn a_changed_short_long_or_failed_download_leaves_nothing() {
        for (body, status) in [
            (&b"new rom!"[..], 200),
            (b"new", 200),
            (b"", 200),
            (b"new romp and more", 200),
            (b"new romp", 404),
            (b"new romp", 302),
        ] {
            let server = serve(body, status).await;
            let staging = tempfile::tempdir().unwrap();
            let result = download(&offered(&server, b"new romp"), staging.path(), |_| {}).await;
            assert!(result.is_err(), "{body:?} {status}");
            assert_eq!(left_in(staging.path()), 0);
        }
    }

    #[tokio::test]
    async fn a_connection_cut_halfway_leaves_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/RomP.zip", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = std::io::Read::read(&mut stream, &mut [0; 1024]);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nnew ")
                .unwrap();
        });
        let release = Release {
            version: "0.31.0-kayzel.1".into(),
            notes: String::new(),
            url,
            file: "RomP.zip".into(),
            size: 8,
            sha256: crate::cores::sha256_hex(b"new romp"),
        };
        let staging = tempfile::tempdir().unwrap();
        assert!(download(&release, staging.path(), |_| {}).await.is_err());
        server.join().unwrap();
        assert_eq!(left_in(staging.path()), 0);
    }

    #[test]
    fn staging_starts_empty_beside_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let install = Install::WindowsFolder {
            dir: dir.path().to_path_buf(),
        };
        let first = staging(&install).unwrap();
        assert_eq!(first.dir, dir.path().join(".romp-update"));
        std::fs::write(first.dir.join("old"), b"x").unwrap();
        drop(first);
        let again = staging(&install).unwrap();
        assert_eq!(left_in(&again.dir), 1, "only the lock");
    }

    #[test]
    fn another_window_leaves_a_download_alone() {
        let dir = tempfile::tempdir().unwrap();
        let install = Install::WindowsFolder {
            dir: dir.path().to_path_buf(),
        };
        let mine = staging(&install).unwrap();
        let file = mine.dir.join("RomP.zip");
        std::fs::write(&file, b"half").unwrap();
        clean_up(&install);
        std::thread::sleep(Duration::from_millis(600));
        assert!(file.exists());
        assert!(staging(&install).is_err());
        drop(mine);
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while file.exists() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn signed_by_us_needs_our_team_and_notarization() {
        let ours = "Identifier=com.rompemu.romp\nTeamIdentifier=924P7DYRFC\n";
        let notarized = "RomP.app: accepted\nsource=Notarized Developer ID\n";
        assert!(signed_by_us(ours, notarized));
        assert!(!signed_by_us("TeamIdentifier=ABCDE12345\n", notarized));
        assert!(!signed_by_us(
            ours,
            "RomP.app: accepted\nsource=Developer ID\n"
        ));
        assert!(!signed_by_us(
            "Signature=adhoc\nTeamIdentifier=not set\n",
            "RomP.app: rejected\n"
        ));
    }

    const TO: &str = "0.31.0-kayzel.1";

    fn windows_zip(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, bytes) in files {
            zip.start_file(
                format!("RomP-{TO}-windows-x86_64/{name}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    /// A Windows folder with a RomP, someone's own file in it, and an update ready to go in.
    fn windows() -> (tempfile::TempDir, Install, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let at = |name| dir.path().join(name);
        std::fs::create_dir(at("shaders")).unwrap();
        std::fs::create_dir_all(at("saves/1")).unwrap();
        for (name, bytes) in [
            ("romp.exe", "old"),
            ("romp-runner.exe", "old runner"),
            ("libstdc++-6.dll", "old dll"),
            ("shaders/a", ""),
            ("notes.txt", "mine"),
            ("romp.db", "my settings"),
            ("saves/1/game.srm", "my save"),
        ] {
            std::fs::write(at(name), bytes).unwrap();
        }
        let install = Install::WindowsFolder {
            dir: dir.path().to_path_buf(),
        };
        let downloaded = staging(&install)
            .unwrap()
            .dir
            .join(format!("RomP-{TO}-windows-x86_64.zip"));
        windows_zip(
            &downloaded,
            &[
                ("romp.exe", b"new"),
                ("romp-runner.exe", b"new runner"),
                ("libstdc++-6.dll", b"new dll"),
                ("shaders/b", b""),
                ("LICENSE", b"new license"),
            ],
        );
        (dir, install, downloaded)
    }

    /// The folder and its update, ready to replace the files.
    fn prepared() -> (tempfile::TempDir, Install, Pending) {
        let (dir, install, downloaded) = windows();
        prepare(&install, &downloaded, TO).unwrap();
        let pending = read_pending(dir.path()).unwrap();
        (dir, install, pending)
    }

    /// Every file in `dir` outside staging, with what it holds.
    fn files(dir: &Path) -> Vec<(String, String)> {
        fn walk(dir: &Path, root: &Path, found: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if !path.ends_with(STAGING) {
                        walk(&path, root, found);
                    }
                } else {
                    let name = path.strip_prefix(root).unwrap().to_string_lossy();
                    let text = std::fs::read_to_string(&path).unwrap();
                    found.push((name.replace('\\', "/"), text));
                }
            }
        }
        let mut found = Vec::new();
        walk(dir, dir, &mut found);
        found.sort();
        found
    }

    #[test]
    fn a_windows_update_goes_in_and_keeps_the_old_files_until_it_starts() {
        let (dir, install, downloaded) = windows();
        let before = files(dir.path());
        let update = prepare(&install, &downloaded, TO).unwrap();
        assert_eq!(update.program, dir.path().join("romp.exe"));
        assert_eq!(files(dir.path()), before, "RomP still runs");
        let mut pending = read_pending(dir.path()).unwrap();
        assert_eq!(pending.files.last().unwrap().name, "romp.exe");
        swap(dir.path(), &mut pending).unwrap();
        let text = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(text("romp.exe"), "new");
        assert_eq!(text("romp-runner.exe"), "new runner");
        assert_eq!(text("notes.txt"), "mine");
        assert!(dir.path().join("shaders/b").is_file());
        assert!(!dir.path().join("shaders/a").exists());
        assert_eq!(text(".romp-update/old/romp.exe"), "old");
        assert!(
            staging(&install).is_err(),
            "another update would drop the old files"
        );
    }

    /// What the feed didn't name, in the ZIP by mistake.
    const WRONG: &str = "0.30.0-kayzel.9";
    /// A build that doesn't start at all.
    const BROKEN: &str = "broken";

    /// A helper that puts the update in place and starts its RomP, which is really `new`.
    fn helper(place: &Path, new: &str) -> std::io::Result<Finished> {
        finish_as(place, VERSION, |to| {
            if new == BROKEN {
                return Err("it stopped before it opened".into());
            }
            started_as(place, new).map_err(|e| e.to_string())?;
            match std::fs::read_to_string(place.join(STAGING).join(OPENED)) {
                Ok(version) if version == to => Ok(|| {}),
                other => Err(format!("{other:?}")),
            }
        })
    }

    /// Someone starts the RomP that is in the folder, whose new one is really `new`.
    fn start_romp(place: &Path, new: &str) {
        let me = match can_start(place).as_str() {
            "old" => VERSION,
            _ if new == BROKEN => return,
            _ => new,
        };
        match settle_as(place, me) {
            Start::GiveWay(_) => drop(helper(place, new)),
            Start::Leave => panic!("nobody else is at it"),
            Start::Stuck => {}
            Start::Open | Start::Undone(_) => is_open(place, me),
        }
    }

    fn is_open(place: &Path, me: &str) {
        let _ = started_as(place, me);
        clean(&place.join(STAGING));
    }

    /// The program in `place`. Windows needs it and the libraries it loads, each whole.
    fn can_start(place: &Path) -> String {
        let text = |name: &str| {
            std::fs::read_to_string(place.join(name)).unwrap_or_else(|e| panic!("no {name}: {e}"))
        };
        assert!(["old dll", "new dll"].contains(&text("libstdc++-6.dll").as_str()));
        let program = text("romp.exe");
        assert!(["old", "new"].contains(&program.as_str()), "{program}");
        program
    }

    /// What every kill must leave: a program, and all the old files while it isn't settled.
    fn assert_safe(place: &Path, before: &[(String, String)]) {
        let new = can_start(place) == "new";
        let Some(pending) = read_pending(place) else {
            return;
        };
        if pending.phase == Phase::Ready {
            assert!(!new);
            assert_eq!(files(place), before);
            return;
        }
        for file in pending.files.iter().filter(|f| f.name != "LICENSE") {
            assert!(file.replaced, "{}", file.name);
        }
        let old: Vec<_> = before
            .iter()
            .filter(|(name, _)| {
                let top = name.split('/').next().unwrap();
                pending.files.iter().any(|f| f.name == top)
            })
            .cloned()
            .collect();
        assert_eq!(files(&place.join(STAGING).join("old")), old);
    }

    /// Kills a helper that updates to `new`, and whoever comes next, at every step. Returns how it
    /// can end: whether it took the steps by hand, and with which program.
    fn two_kills(new: &str) -> Vec<(bool, String)> {
        use crate::swap::fault::{at, Kind::Crash};
        let (ready, ..) = prepared();
        let before = files(ready.path());
        let updated = tempfile::tempdir().unwrap();
        copy_over(ready.path(), updated.path());
        assert_eq!(helper(updated.path(), TO).unwrap(), Finished::Updated);
        let after = files(updated.path());
        type Next = fn(&Path, &str);
        let next: [(&str, Next); 3] = [
            ("a second helper", |place, new| drop(helper(place, new))),
            ("RomP is started", start_romp),
            ("RomP was open already", |place, new| {
                if can_start(place) == "new" && new != BROKEN {
                    is_open(place, new);
                }
            }),
        ];
        let mut ends = std::collections::BTreeSet::new();
        for first in 0.. {
            let cut = tempfile::tempdir().unwrap();
            copy_over(ready.path(), cut.path());
            let (_, killed) = at(first, Crash, || helper(cut.path(), new));
            assert_safe(cut.path(), &before);
            for (who, next) in next {
                for second in 0.. {
                    let dir = tempfile::tempdir().unwrap();
                    let place = dir.path();
                    copy_over(cut.path(), place);
                    let (_, killed) = at(second, Crash, || next(place, new));
                    let at = format!("{new}, {who}, killed at {first} and {second}");
                    assert_safe(place, &before);
                    start_romp(place, new);
                    start_romp(place, new);
                    let by_hand = new == BROKEN && can_start(place) == "new";
                    let now = if by_hand {
                        // What docs/releasing.md tells people to do.
                        assert_safe(place, &before);
                        copy_over(&place.join(STAGING).join("old"), place);
                        std::fs::remove_dir_all(place.join(STAGING)).unwrap();
                        let now = files(place);
                        assert!(before.iter().all(|file| now.contains(file)), "{at}");
                        now
                    } else {
                        assert_eq!(left_in(&place.join(STAGING)), 1, "{at}: only the lock");
                        files(place)
                    };
                    let whole = by_hand || now == before || new == TO && now == after;
                    assert!(whole, "{at}: {now:?}");
                    ends.insert((by_hand, can_start(place)));
                    if !killed {
                        break;
                    }
                }
            }
            if !killed {
                assert!(first > 15, "{first}");
                break;
            }
        }
        ends.into_iter().collect()
    }

    fn copy_over(from: &Path, to: &Path) {
        for entry in std::fs::read_dir(from).unwrap() {
            let from = entry.unwrap().path();
            let to = to.join(name_of(&from));
            if from.is_dir() {
                std::fs::create_dir_all(&to).unwrap();
                copy_over(&from, &to);
            } else {
                std::fs::copy(&from, &to).unwrap();
            }
        }
    }

    #[test]
    fn two_kills_at_any_step_leave_all_old_or_all_new_files() {
        let ends = [(false, "new".into()), (false, "old".into())];
        assert_eq!(two_kills(TO), ends);
    }

    #[test]
    fn two_kills_at_any_step_with_a_wrong_version_leave_all_old_files() {
        assert_eq!(two_kills(WRONG), [(false, "old".into())]);
    }

    #[test]
    fn two_kills_at_any_step_with_a_broken_version_leave_all_old_files_or_a_whole_backup() {
        let ends = [(false, "old".into()), (true, "old".into())];
        assert_eq!(two_kills(BROKEN), ends);
    }

    #[test]
    fn a_change_that_fails_puts_every_file_back() {
        use crate::swap::fault::{at, Kind::Once};
        let (old, ..) = windows();
        let before = files(old.path());
        for step in 0.. {
            let (dir, ..) = prepared();
            let place = dir.path();
            let (done, failed) = at(step, Once, || helper(place, TO));
            assert_safe(place, &before);
            if !failed {
                assert_eq!(done.unwrap(), Finished::Updated);
                assert!(step > 15, "{step}");
                break;
            }
            start_romp(place, TO);
            start_romp(place, TO);
            assert!(read_pending(place).is_none());
            if can_start(place) == "old" {
                assert_eq!(files(place), before, "{step}");
            }
        }
    }

    /// Windows neither removes nor replaces a file while the program in it runs, whatever other
    /// names it has.
    #[test]
    fn the_backup_shares_no_file_with_the_romp_that_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (target, copy) = (dir.path().join("romp.exe"), dir.path().join("old.exe"));
        std::fs::write(&target, "old").unwrap();
        keep(&target, &copy).unwrap();
        std::fs::write(&target, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "old");

        let (dir, _) = replaced();
        let place = dir.path();
        assert_eq!(helper(place, BROKEN).unwrap(), Finished::Undone(TO.into()));
        std::fs::write(place.join("romp.exe"), "written over").unwrap();
        let kept = std::fs::read_to_string(place.join(STAGING).join("old/romp.exe"));
        assert_eq!(kept.unwrap(), "old");
    }

    #[test]
    fn a_zip_with_a_name_that_is_not_romps_is_refused_whole() {
        let odd: [&[(&str, &[u8])]; 5] = [
            &[("saves/1/game.srm", b"theirs")],
            &[("romp.db", b"theirs")],
            &[("shaders", b"a file")],
            &[("LICENSE/saves", b"a folder")],
            &[("../romp.db", b"theirs")],
        ];
        for more in odd {
            let (dir, install, downloaded) = windows();
            let before = files(dir.path());
            let mut all: Vec<(&str, &[u8])> = vec![("romp.exe", b"new"), ("romp-runner.exe", b"")];
            all.extend(more);
            windows_zip(&downloaded, &all);
            assert!(prepare(&install, &downloaded, TO).is_err(), "{more:?}");
            assert_eq!(files(dir.path()), before);
            assert!(read_pending(dir.path()).is_none());
        }
    }

    #[test]
    fn a_zip_that_unpacks_to_too_much_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("a.zip");
        windows_zip(&zip, &[("a", &[0; 600]), ("b", &[0; 600])]);
        let to = |name| dir.path().join(name);
        for name in ["whole", "files", "bytes"] {
            std::fs::create_dir(to(name)).unwrap();
        }
        assert_eq!(unpack(&zip, &to("whole"), 2, 1200), Ok(()));
        assert!(unpack(&zip, &to("files"), 1, 1200).is_err());
        assert!(unpack(&zip, &to("bytes"), 2, 1199).is_err());
    }

    #[test]
    fn a_file_that_is_not_an_update_changes_nothing() {
        let (dir, install, downloaded) = windows();
        let before = files(dir.path());
        std::fs::write(&downloaded, b"half a zip").unwrap();
        assert!(prepare(&install, &downloaded, TO).is_err());
        windows_zip(&downloaded, &[("romp.exe", b"new")]);
        assert!(prepare(&install, &downloaded, TO).is_err());
        assert_eq!(files(dir.path()), before);
        assert!(read_pending(dir.path()).is_none());
    }

    #[test]
    fn an_update_never_replaces_the_data_folder() {
        let (dir, _, _) = windows();
        let place = dir.path();
        std::fs::create_dir(place.join("shaders/data")).unwrap();
        let moves = ["shaders", "romp.exe"].map(|n| (PathBuf::new(), n.to_string()));
        assert!(keeps_data(place, &moves, &place.join("data")).is_ok());
        assert!(keeps_data(place, &moves, place).is_ok());
        assert!(keeps_data(place, &moves, &place.join("shaders")).is_err());
        assert!(keeps_data(place, &moves, &place.join("shaders/data")).is_err());
    }

    /// An update whose files are all in place, and whose helper is gone.
    fn replaced() -> (tempfile::TempDir, Install) {
        let (dir, install, mut pending) = prepared();
        swap(dir.path(), &mut pending).unwrap();
        (dir, install)
    }

    #[test]
    fn only_the_version_the_update_named_ends_it() {
        let (dir, _) = replaced();
        let place = dir.path();
        for other in [VERSION, WRONG] {
            started_as(place, other).unwrap();
            assert!(!clean(&place.join(STAGING)));
            assert!(read_pending(place).is_some(), "{other}");
        }
        assert_eq!(settle_as(place, TO), Start::Open);
        assert!(!clean(&place.join(STAGING)), "its window isn't open yet");
        started_as(place, TO).unwrap();
        assert!(read_pending(place).is_none());
        assert!(clean(&place.join(STAGING)));
        assert_eq!(left_in(&place.join(STAGING)), 1, "only the lock");
        assert_eq!(can_start(place), "new");
    }

    #[test]
    fn a_start_decides_by_phase_lock_version_files_and_whether_it_can_write() {
        use crate::swap::fault::{at, Kind::DiskFull};
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Is {
            Open,
            Undone,
            Leave,
            GiveWay,
            Stuck,
        }
        use Is::*;
        use Phase::*;
        let (from, to, other) = (VERSION, TO, WRONG);
        let (held, free) = (true, false);
        // The files all match or one is missing, then the same on a full disk.
        #[rustfmt::skip]
        let table = [
            (None,          held, from,  [Open,    Open,    Open,    Open]),
            (None,          held, to,    [Open,    Open,    Open,    Open]),
            (None,          held, other, [Open,    Open,    Open,    Open]),
            (None,          free, from,  [Open,    Open,    Open,    Open]),
            (None,          free, to,    [Open,    Open,    Open,    Open]),
            (None,          free, other, [Open,    Open,    Open,    Open]),
            // Nothing is replaced yet, so whoever starts isn't the update's doing and can open.
            (Some(Ready),   held, from,  [Leave,   Leave,   Leave,   Leave]),
            (Some(Ready),   held, to,    [Open,    Open,    Open,    Open]),
            (Some(Ready),   held, other, [Open,    Open,    Open,    Open]),
            (Some(Ready),   free, from,  [Undone,  Undone,  Undone,  Undone]),
            (Some(Ready),   free, to,    [Open,    Open,    Open,    Open]),
            (Some(Ready),   free, other, [Undone,  Undone,  Undone,  Undone]),
            // The helper is there and waits for the RomP it started.
            (Some(Kept),    held, from,  [Leave,   Leave,   Leave,   Leave]),
            (Some(Kept),    held, to,    [Open,    Open,    Open,    Open]),
            (Some(Kept),    held, other, [Open,    Open,    Open,    Open]),
            // Only the whole update may stay, and only when the rest of it can be done.
            (Some(Kept),    free, from,  [GiveWay, GiveWay, Stuck,   Stuck]),
            (Some(Kept),    free, to,    [Open,    GiveWay, Stuck,   Stuck]),
            (Some(Kept),    free, other, [GiveWay, GiveWay, Stuck,   Stuck]),
            (Some(Undoing), held, from,  [Leave,   Leave,   Leave,   Leave]),
            (Some(Undoing), held, to,    [Leave,   Leave,   Leave,   Leave]),
            (Some(Undoing), held, other, [Leave,   Leave,   Leave,   Leave]),
            // The helper undoes it, or says that it can't.
            (Some(Undoing), free, from,  [GiveWay, GiveWay, GiveWay, GiveWay]),
            (Some(Undoing), free, to,    [GiveWay, GiveWay, GiveWay, GiveWay]),
            (Some(Undoing), free, other, [GiveWay, GiveWay, GiveWay, GiveWay]),
        ];
        let (new, _) = replaced();
        let mut wrong = Vec::new();
        for (phase, lock, version, expected) in table {
            for (column, expected) in expected.into_iter().enumerate() {
                let dir = tempfile::tempdir().unwrap();
                let place = dir.path();
                let staging = place.join(STAGING);
                copy_over(new.path(), place);
                match phase {
                    Some(phase) => {
                        let mut pending = read_pending(place).unwrap();
                        pending.phase = phase;
                        write_pending(&staging, &pending).unwrap();
                    }
                    None => std::fs::remove_file(staging.join(PENDING)).unwrap(),
                }
                if column % 2 == 1 {
                    std::fs::remove_file(place.join("romp-runner.exe")).unwrap();
                }
                let _lock = lock.then(|| take(&staging).unwrap().unwrap());
                let settled = match column {
                    0 | 1 => settle_as(place, version),
                    _ => at(0, DiskFull, || settle_as(place, version)).0,
                };
                let got = match settled {
                    Start::Open => Open,
                    Start::Undone(_) => Undone,
                    Start::Leave => Leave,
                    Start::GiveWay(_) => GiveWay,
                    Start::Stuck => Stuck,
                };
                if got != expected {
                    let row = (phase, lock, version, column);
                    wrong.push(format!("{row:?} is {got:?}, not {expected:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn a_new_version_that_misses_a_file_does_not_end_the_update() {
        let (old, ..) = windows();
        let (dir, _) = replaced();
        let place = dir.path();
        std::fs::remove_file(place.join("romp-runner.exe")).unwrap();
        assert!(started_as(place, TO).is_err());
        assert!(!clean(&place.join(STAGING)));
        start_romp(place, TO);
        assert_eq!(files(place), files(old.path()));
    }

    #[test]
    fn a_file_that_goes_missing_while_the_new_version_opens_undoes_the_update() {
        let (old, ..) = windows();
        let (dir, ..) = prepared();
        let place = dir.path();
        let closed = std::cell::Cell::new(false);
        let finished = finish_as(place, VERSION, |_| {
            assert_eq!(can_start(place), "new");
            std::fs::remove_file(place.join("romp-runner.exe")).unwrap();
            started_as(place, TO).unwrap();
            Ok(|| {
                assert_eq!(can_start(place), "new", "it still runs");
                closed.set(true);
            })
        });
        assert_eq!(finished.unwrap(), Finished::Undone(TO.into()));
        assert!(closed.get());
        assert_eq!(files(place), files(old.path()));
    }

    #[test]
    fn a_wrong_version_gives_way_to_the_old_one() {
        let (old, ..) = windows();
        let (dir, _) = replaced();
        let place = dir.path();
        assert_eq!(settle_as(place, WRONG), Start::GiveWay(TO.into()));
        assert_eq!(helper(place, WRONG).unwrap(), Finished::Undone(TO.into()));
        assert_eq!(files(place), files(old.path()));
        assert_eq!(settle_as(place, VERSION), Start::Open);
    }

    #[test]
    fn a_second_helper_leaves_the_backup_of_the_first_one() {
        use crate::swap::fault::{at, Kind::Crash};
        let (old, ..) = windows();
        let old = files(old.path());
        let halfway = (0..50).find_map(|step| {
            let (dir, ..) = prepared();
            let _ = at(step, Crash, || helper(dir.path(), TO));
            let runner = std::fs::read_to_string(dir.path().join("romp-runner.exe")).unwrap();
            (runner == "new runner").then_some(dir)
        });
        let dir = halfway.unwrap();
        let place = dir.path();
        assert_eq!(can_start(place), "old");
        assert_eq!(helper(place, BROKEN).unwrap(), Finished::Undone(TO.into()));
        assert_eq!(files(place), old);
    }

    #[test]
    fn a_staged_file_that_goes_missing_undoes_the_update() {
        use crate::swap::fault::{at, Kind::Crash};
        let (old, ..) = windows();
        for gone in ["romp-runner.exe", "shaders/b", "romp.exe"] {
            let kept = (0..200).find_map(|step| {
                let (dir, _, mut pending) = prepared();
                let _ = at(step, Crash, || swap(dir.path(), &mut pending));
                let phase = read_pending(dir.path()).unwrap().phase;
                (phase == Phase::Kept).then_some(dir)
            });
            let dir = kept.unwrap();
            let place = dir.path();
            assert_eq!(files(place), files(old.path()), "nothing is replaced yet");
            let top = only_entry(&place.join(STAGING).join("new"), |_| true).unwrap();
            std::fs::remove_file(top.join(gone)).unwrap();
            assert_eq!(helper(place, TO).unwrap(), Finished::Undone(TO.into()));
            assert_eq!(files(place), files(old.path()), "{gone}");
        }
    }

    #[test]
    fn an_undo_that_cannot_finish_is_tried_again_and_says_where_the_old_files_are() {
        let (old, ..) = windows();
        let (dir, _) = replaced();
        let place = dir.path();
        let in_the_way = place.join(STAGING).join("back");
        std::fs::write(&in_the_way, "").unwrap();
        assert!(helper(place, WRONG).is_err());
        for version in [WRONG, VERSION, TO] {
            assert_eq!(read_pending(place).unwrap().phase, Phase::Undoing);
            started_as(place, version).unwrap();
            assert!(!clean(&place.join(STAGING)));
            assert_eq!(settle_as(place, version), Start::GiveWay(TO.into()));
            assert!(helper(place, WRONG).is_err());
            let text = by_hand(place).unwrap();
            let kept = place.join(STAGING).join("old");
            assert!(text.contains(&kept.display().to_string()), "{text}");
            assert!(kept.join("romp.exe").is_file());
        }
        std::fs::remove_file(in_the_way).unwrap();
        assert_eq!(helper(place, WRONG).unwrap(), Finished::Undone(TO.into()));
        assert_eq!(files(place), files(old.path()));
        assert_eq!(by_hand(place), None);
    }

    #[test]
    fn a_romp_that_starts_leaves_an_update_that_is_under_way_alone() {
        let (dir, _, _) = prepared();
        let place = dir.path();
        let _lock = take(&place.join(STAGING)).unwrap().unwrap();
        assert_eq!(settle_as(place, VERSION), Start::Leave);
        assert_eq!(settle_as(place, TO), Start::Open);
        assert_eq!(settle_as(place, WRONG), Start::Open);
        started_as(place, WRONG).unwrap();
        let opened = std::fs::read_to_string(place.join(STAGING).join(OPENED)).unwrap();
        assert_eq!(opened, WRONG, "the helper waits to be told");
        assert_eq!(read_pending(place).unwrap().phase, Phase::Ready);
    }

    #[test]
    fn a_romp_that_handed_over_during_an_update_waits_until_the_other_one_opened() {
        let (dir, _, _) = prepared();
        let place = dir.path().to_path_buf();
        let _helper = take(&place.join(STAGING)).unwrap().unwrap();
        assert!(!wait_for_opened(&place, Duration::from_millis(200)));
        let other = {
            let place = place.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                started_as(&place, TO).unwrap();
            })
        };
        let begun = std::time::Instant::now();
        assert!(wait_for_opened(&place, Duration::from_secs(10)));
        assert!(begun.elapsed() >= Duration::from_millis(300));
        other.join().unwrap();
        let none = tempfile::tempdir().unwrap();
        assert!(wait_for_opened(none.path(), Duration::ZERO));
    }

    #[test]
    fn no_update_where_the_data_and_the_update_folder_are_inside_one_another() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("RomP");
        std::fs::create_dir(&place).unwrap();
        let staging = place.join(STAGING);
        assert!(is_apart(&place, &dir.path().join("data")));
        assert!(is_apart(&place, &place.join("data")));
        for data in [
            dir.path(),
            &place,
            &staging,
            &staging.join("data"),
            &staging.join("old/data"),
        ] {
            assert!(!is_apart(&place, data), "{}", data.display());
        }
        std::fs::create_dir(&staging).unwrap();
        assert!(!is_apart(&place, &staging.join("data")));
    }

    #[cfg(unix)]
    #[test]
    fn links_do_not_hide_that_the_data_is_in_the_update_folder() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("RomP");
        let staging = place.join(STAGING);
        std::fs::create_dir_all(staging.join("mine")).unwrap();
        let link = |to: &Path, name: &str| {
            let link = dir.path().join(name);
            std::os::unix::fs::symlink(to, &link).unwrap();
            link
        };
        let data = link(&staging.join("mine"), "data");
        assert!(!is_apart(&place, &data));
        assert!(!is_apart(&place, &data.join("not there yet")));
        let linked = link(&place, "linked");
        assert!(!is_apart(&linked, &place));
        assert!(is_apart(&linked, &place.join("data")));
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::remove_dir_all(&staging).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &staging).unwrap();
        assert!(!is_apart(&place, &elsewhere.join("data")));
        assert!(!is_apart(&place, dir.path()));
    }

    /// An AppImage whose old version is `old`, with an update ready that runs `new`. Both are
    /// scripts with the folder they are in as `$here`.
    #[cfg(unix)]
    fn updated(old: &str, new: &str) -> (tempfile::TempDir, Ready) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("RomP.AppImage");
        let script = |body| format!("#!/bin/sh\nhere='{}'\n{body}\n", dir.path().display());
        std::fs::write(&file, script(old)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let install = Install::AppImage { file };
        let downloaded = staging(&install).unwrap().dir.join("RomP.AppImage");
        std::fs::write(&downloaded, script(new)).unwrap();
        let update = prepare(&install, &downloaded, TO).unwrap();
        (dir, update)
    }

    #[cfg(unix)]
    fn wait_for(path: &Path) -> String {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match std::fs::read_to_string(path) {
                Ok(text) if text.ends_with('\n') => return text,
                _ => assert!(std::time::Instant::now() < until, "no {}", path.display()),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_stops_before_it_opens_gives_way_to_the_old_one() {
        let (dir, update) = updated("echo \"old $*\" > \"$here/ran\"", "exit 3");
        hand_over(update).unwrap();
        assert_eq!(
            wait_for(&dir.path().join("ran")),
            format!("old --update-failed {TO}\n")
        );
        assert!(read_pending(dir.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_is_another_one_gives_way_to_the_old_one() {
        let (dir, update) = updated(
            "echo \"old $*\" > \"$here/ran\"",
            "echo $$ > \"$here/pid\"; cd \"$here/.romp-update\"; \
             printf 0.30.0-kayzel.9 > o; mv o opened; exec sleep 30",
        );
        hand_over(update).unwrap();
        assert_eq!(
            wait_for(&dir.path().join("ran")),
            format!("old --update-failed {TO}\n")
        );
        let pid = wait_for(&dir.path().join("pid"));
        assert!(
            !Path::new("/proc").join(pid.trim()).exists(),
            "it still runs"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_whose_file_changes_before_it_opens_is_closed() {
        let (dir, update) = updated(
            "echo \"old $*\" > \"$here/ran\"",
            "echo >> \"$here/RomP.AppImage\"; echo $$ > \"$here/pid\"; cd \"$here/.romp-update\"; \
             printf 0.31.0-kayzel.1 > o; mv o opened; exec sleep 30",
        );
        hand_over(update).unwrap();
        assert_eq!(
            wait_for(&dir.path().join("ran")),
            format!("old --update-failed {TO}\n")
        );
        let pid = wait_for(&dir.path().join("pid"));
        assert!(
            !Path::new("/proc").join(pid.trim()).exists(),
            "it still runs"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_cannot_run_gives_way_to_the_old_one() {
        let (dir, update) = updated("echo old > \"$here/ran\"", "exit 3");
        let staged = dir.path().join(STAGING).join("RomP.AppImage");
        std::fs::write(staged, b"\x7fELF not really").unwrap();
        hand_over(update).unwrap();
        assert_eq!(wait_for(&dir.path().join("ran")), "old\n");
    }

    #[cfg(unix)]
    #[test]
    fn the_old_version_stays_until_the_new_one_opens() {
        let (dir, update) = updated(
            "echo old > \"$here/ran\"",
            "sleep 0.4; cp \"$here/.romp-update/old/RomP.AppImage\" \"$here/kept\"; \
             cd \"$here/.romp-update\"; printf 0.31.0-kayzel.1 > o; mv o opened; sleep 5",
        );
        let began = std::time::Instant::now();
        hand_over(update).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(400));
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "it waited for it to quit"
        );
        assert!(dir.path().join("kept").is_file());
        assert!(!dir.path().join("ran").exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_appimage_update_replaces_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, update) = updated("old", "new");
        let file = dir.path().join("RomP.AppImage");
        assert_eq!(update.program, file);
        let mut pending = read_pending(dir.path()).unwrap();
        swap(dir.path(), &mut pending).unwrap();
        assert!(std::fs::read_to_string(&file).unwrap().ends_with("new\n"));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
    }

    #[cfg(unix)]
    #[test]
    fn a_wrong_appimage_that_starts_by_itself_puts_the_old_one_back_and_starts_it() {
        let (dir, _) = updated("echo \"old $*\" > \"$here/ran\"", "echo new");
        let place = dir.path();
        swap(place, &mut read_pending(place).unwrap()).unwrap();
        let file = place.join("RomP.AppImage");
        assert_eq!(settle_as(place, WRONG), Start::GiveWay(TO.into()));
        // This test is a version the update knows nothing of, as the wrong one is.
        let mut pending = read_pending(place).unwrap();
        pending.from = "0.25.1-kayzel.1".into();
        write_pending(&place.join(STAGING), &pending).unwrap();
        give_way(&Install::AppImage { file }).unwrap();
        assert_eq!(
            wait_for(&place.join("ran")),
            format!("old --update-failed {TO}\n")
        );
        assert!(read_pending(place).is_none());
    }
}
