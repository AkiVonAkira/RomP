//! Putting a newer RomP in place of this one, for installs RomP owns: a Mac app, a Windows
//! folder or an AppImage someone downloaded.
//!
//! The files are replaced after this RomP has quit: Windows can't replace a running program in one
//! step, so there a copy of this RomP does it. Every file has its name throughout, the old one or
//! the new one, so whatever is cut short, there is a RomP to start. The program goes last.
//!
//! The replaced files stay in `.romp-update/old` until the newer RomP has its window open and
//! says it is the version it should be. `pending.json` lists them from before the first one
//! moves, so an update that is cut short, or a newer RomP that doesn't start, ends with this
//! version back in place.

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

/// An update that is being put in place, or is and hasn't started yet.
#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    from: String,
    to: String,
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
    let exe = std::env::current_exe().ok()?;
    let appimage = crate::updates::running_appimage();
    install_for(
        Platform::current(),
        &exe,
        appimage.as_deref(),
        crate::updates::homebrew(),
    )
    .filter(|install| writable(install.place()))
}

fn writable(dir: &Path) -> bool {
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
            romp_proto::save_file::remove(&entry.path())?;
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
        .map(|(new, name)| Moved {
            name: name.clone(),
            new: new.strip_prefix(staging).unwrap_or(new).to_path_buf(),
            replaced: exists(&place.join(name)),
        })
        .collect();
    let pending = Pending {
        from: VERSION.into(),
        to: to.into(),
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
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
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

/// Puts each new file or folder at its name in `place`, keeping the one already there in `old`.
fn swap(place: &Path, pending: &Pending) -> std::io::Result<()> {
    let staging = place.join(STAGING);
    let old = staging.join("old");
    romp_proto::save_file::create_dirs(&old)?;
    for file in &pending.files {
        let target = place.join(&file.name);
        let aside = old.join(&file.name);
        if target.is_file() {
            keep(&target, &aside)?;
        } else if exists(&target) {
            rename(&target, &aside)?;
        }
        rename(&staging.join(&file.new), &target)?;
    }
    Ok(())
}

/// Makes `aside` the same file as `target`, which stays where it is. `aside` is whole or not there.
fn keep(target: &Path, aside: &Path) -> std::io::Result<()> {
    if std::fs::hard_link(target, aside).is_ok() {
        return Ok(());
    }
    let mut part = aside.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    crate::swap::copy(target, &part)?;
    std::fs::set_permissions(&part, std::fs::metadata(target)?.permissions())?;
    rename(&part, aside)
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
    romp_proto::save_file::replace(&staging.join("pending.part"), &staging.join(PENDING), &json)
}

fn read_pending(place: &Path) -> Option<Pending> {
    let bytes = std::fs::read(place.join(STAGING).join(PENDING)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Puts back what `pending` replaced. It can stop at any point and be run again, and every file
/// that was there has its name throughout.
fn roll_back(place: &Path, pending: &Pending) -> std::io::Result<()> {
    let staging = place.join(STAGING);
    let undone = staging.join("undone");
    crate::swap::remove(&undone)?;
    romp_proto::save_file::create_dirs(&undone)?;
    for file in pending.files.iter().rev() {
        let target = place.join(&file.name);
        let aside = staging.join("old").join(&file.name);
        if file.replaced && !exists(&aside) {
            continue;
        }
        if file.replaced && target.is_file() && aside.is_file() {
            // This may be the running RomP, kept aside and not replaced yet.
            let (kept, there) = (std::fs::File::open(&aside)?, std::fs::File::open(&target)?);
            if !crate::swap::same_bytes(kept, there)? {
                rename(&aside, &target)?;
            }
            continue;
        }
        if exists(&target) {
            rename(&target, &undone.join(&file.name))?;
        }
        if file.replaced {
            rename(&aside, &target)?;
        }
    }
    crate::swap::remove(&staging.join(PENDING))
}

/// Whether another process is putting an update of this version in place right now, so that
/// this one has to leave the files alone.
pub fn under_way(install: &Install) -> bool {
    let place = install.place();
    read_pending(place).is_some_and(|p| p.from == VERSION) && is_locked(&place.join(STAGING))
}

fn is_locked(staging: &Path) -> bool {
    matches!(take(staging), Ok(None))
}

/// Undoes an update that was cut short before its RomP was in place, as this version finds out
/// when it starts. Returns the version that didn't make it.
pub fn recover(install: &Install) -> Option<String> {
    read_pending(install.place())?;
    let _lock = take(&install.place().join(STAGING)).ok()??;
    // Read again now that nobody else can end it.
    let pending = read_pending(install.place()).filter(|p| p.from == VERSION)?;
    if let Err(e) = roll_back(install.place(), &pending) {
        tracing::error!("undoing the update to RomP {}: {e}", pending.to);
    }
    Some(pending.to)
}

/// Says that this RomP opened, and which version it is, to the one that waits for it. When none
/// waits any more, the version it replaced can go.
pub fn started(install: &Install) {
    let staging = install.place().join(STAGING);
    if read_pending(install.place()).is_none_or(|p| p.from == VERSION) {
        return;
    }
    let said = if is_locked(&staging) {
        let part = staging.join("opened.part");
        romp_proto::save_file::replace(&part, &staging.join(OPENED), VERSION.as_bytes())
    } else {
        std::fs::remove_file(staging.join(PENDING))
    };
    if let Err(e) = said {
        tracing::warn!("finishing the update: {e}");
    }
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
            if !staging.exists() {
                return;
            }
            if let Ok(Some(_lock)) = take(&staging) {
                if !staging.join(PENDING).exists() && empty(&staging).is_ok() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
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

/// Starts a copy of `program` from staging, which can replace it as soon as this process ends.
fn start_helper(program: &Path) -> std::io::Result<()> {
    let place = program.parent().unwrap_or(program);
    let dir = place.join(STAGING).join("helper");
    std::fs::create_dir_all(&dir)?;
    let helper = dir.join(name_of(program));
    std::fs::copy(program, &helper)?;
    for entry in std::fs::read_dir(place)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "dll") {
            std::fs::copy(&path, dir.join(name_of(&path)))?;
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
/// of that fails, puts this version back and starts it instead.
pub fn finish(program: &Path) -> std::io::Result<()> {
    let place = program.parent().unwrap_or(program);
    let staging = place.join(STAGING);
    let lock = Lock(std::fs::File::create(staging.join(UNDER_WAY))?);
    if let Err(e) = lock.0.lock() {
        tracing::warn!("saying that an update is under way: {e}");
    }
    // Another window can have undone it in between.
    let Some(pending) = read_pending(place).filter(|p| p.from == VERSION) else {
        return start(program, None).map(drop);
    };
    let updated = swap(place, &pending)
        .map_err(|e| e.to_string())
        .and_then(|()| open_updated(program, &staging, &pending.to));
    let Err(e) = updated else {
        return std::fs::remove_file(staging.join(PENDING));
    };
    tracing::error!("updating to RomP {}: {e}", pending.to);
    roll_back(place, &pending)?;
    start(program, Some(&pending.to)).map(drop)
}

/// Waits for the updated RomP to open and to say it is version `to`. However long it takes to
/// open, it isn't stopped or replaced while it runs, unless it is another version.
fn open_updated(program: &Path, staging: &Path, to: &str) -> Result<(), String> {
    let mut child = start(program, None).map_err(|e| e.to_string())?;
    loop {
        let stopped = !matches!(child.try_wait(), Ok(None));
        match std::fs::read_to_string(staging.join(OPENED)) {
            Ok(version) if version == to => return Ok(()),
            Ok(version) => {
                let _ = child.kill();
                let _ = child.wait();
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
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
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
        for (name, bytes) in [
            ("romp.exe", "old"),
            ("romp-runner.exe", "old runner"),
            ("libstdc++-6.dll", "old dll"),
            ("shaders/a", ""),
            ("notes.txt", "mine"),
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
        let pending = read_pending(dir.path()).unwrap();
        assert_eq!(pending.files.last().unwrap().name, "romp.exe");
        swap(dir.path(), &pending).unwrap();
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

    /// The version of the RomP someone can start from a folder as a kill left it. Windows needs
    /// the program and the libraries it loads, each whole.
    fn can_start(dir: &Path) -> String {
        let text = |name: &str| {
            std::fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("no {name}: {e}"))
        };
        assert!(["old dll", "new dll"].contains(&text("libstdc++-6.dll").as_str()));
        text("romp.exe")
    }

    #[test]
    fn a_kill_at_any_step_leaves_a_romp_that_starts_and_settles_the_update() {
        use crate::swap::fault::{at, Kind::Crash};
        let (old, ..) = prepared();
        let before = files(old.path());
        let (new, _, pending) = prepared();
        swap(new.path(), &pending).unwrap();
        let after = files(new.path());
        let (mut updating, mut undoing) = (0, 0);
        loop {
            let (dir, install, pending) = prepared();
            let place = dir.path();
            let (_, killed) = at(updating, Crash, || swap(place, &pending));
            if can_start(place) == "new" {
                assert_eq!(files(place), after, "killed at {updating}");
                if !killed {
                    break;
                }
                updating += 1;
                continue;
            }
            let (_, killed) = at(undoing, Crash, || recover(&install));
            assert_eq!(can_start(place), "old", "killed at {updating}, {undoing}");
            if killed {
                recover(&install);
                undoing += 1;
            } else {
                updating += 1;
                undoing = 0;
            }
            assert_eq!(files(place), before);
            assert_eq!(recover(&install), None);
        }
        assert!(updating > 5, "{updating}");
    }

    #[test]
    fn a_move_that_fails_puts_every_file_back() {
        use crate::swap::fault::{at, Kind::Once};
        let (old, ..) = windows();
        let before = files(old.path());
        for step in 0.. {
            let (dir, _, pending) = prepared();
            let (done, _) = at(step, Once, || swap(dir.path(), &pending));
            if done.is_ok() {
                assert!(step > 5, "{step}");
                break;
            }
            roll_back(dir.path(), &pending).unwrap();
            assert_eq!(files(dir.path()), before);
            assert!(read_pending(dir.path()).is_none());
        }
    }

    #[test]
    fn a_disk_without_hard_links_keeps_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (target, aside) = (dir.path().join("romp.exe"), dir.path().join("old.exe"));
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&aside, "in the way of a link").unwrap();
        keep(&target, &aside).unwrap();
        std::fs::write(&target, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), "old");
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
            std::fs::create_dir_all(dir.path().join("saves/1")).unwrap();
            std::fs::write(dir.path().join("saves/1/game.srm"), "mine").unwrap();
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

    #[test]
    fn only_the_new_version_ends_an_update() {
        let (dir, install, mut pending) = prepared();
        let staging = dir.path().join(STAGING);
        started(&install);
        assert!(read_pending(dir.path()).is_some(), "this is the old one");
        pending.from = "0.25.1-kayzel.1".into();
        pending.to = VERSION.into();
        write_pending(&staging, &pending).unwrap();
        assert_eq!(recover(&install), None);
        let lock = take(&staging).unwrap().unwrap();
        started(&install);
        assert!(read_pending(dir.path()).is_some());
        let opened = std::fs::read_to_string(staging.join(OPENED)).unwrap();
        assert_eq!(opened, VERSION, "the old one waits to be told");
        drop(lock);
        started(&install);
        assert!(read_pending(dir.path()).is_none());
        let after = files(dir.path());
        clean_up(&install);
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while left_in(&dir.path().join(STAGING)) > 1 {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(files(dir.path()), after);
    }

    #[test]
    fn a_second_window_leaves_an_update_that_is_under_way_alone() {
        let (dir, install, mut pending) = prepared();
        assert!(!under_way(&install), "nobody is at it");
        let _lock = take(&dir.path().join(STAGING)).unwrap().unwrap();
        assert!(under_way(&install));
        assert_eq!(recover(&install), None);
        assert!(read_pending(dir.path()).is_some());
        pending.from = "0.25.1-kayzel.1".into();
        write_pending(&dir.path().join(STAGING), &pending).unwrap();
        assert!(!under_way(&install), "this is the new version");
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
        swap(dir.path(), &read_pending(dir.path()).unwrap()).unwrap();
        assert!(std::fs::read_to_string(&file).unwrap().ends_with("new\n"));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
        let install = Install::AppImage { file: file.clone() };
        assert_eq!(recover(&install).as_deref(), Some(TO));
        assert!(std::fs::read_to_string(&file).unwrap().ends_with("old\n"));
    }
}
