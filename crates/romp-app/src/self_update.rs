//! Putting a newer RomP in place of this one, for installs RomP owns: a Mac app, a Windows
//! folder or an AppImage someone downloaded.
//!
//! The replaced files stay in `.romp-update/old` until the newer RomP has its window open.
//! `pending.json` lists them from before the first one moves, so an update that is cut short,
//! or a newer RomP that doesn't start, ends with this version back in place.

use crate::updates::{Platform, Release};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Mutex;
use std::time::Duration;

const STAGING: &str = ".romp-update";
const PENDING: &str = "pending.json";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Held while staging is emptied, so cleaning up after one update can't take the next one's files.
static STAGING_USE: Mutex<()> = Mutex::new(());

/// An update that is being put in place, or is and hasn't started yet.
#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    from: String,
    to: String,
    files: Vec<Moved>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Moved {
    name: String,
    /// Whether something by this name was there before.
    replaced: bool,
}

/// An update in place of this RomP, to start once this one has quit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    install: Install,
    program: PathBuf,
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
pub fn staging(install: &Install) -> Result<PathBuf, String> {
    let _in_use = STAGING_USE.lock();
    let dir = install.place().join(STAGING);
    if dir.join(PENDING).exists() {
        return Err(tr::tr!("Restart RomP to finish the last update first"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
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

/// Unpacks and checks the downloaded update to version `to`, then puts it in place of this
/// install. When it fails, this version is in place as before.
pub fn install(install: &Install, downloaded: &Path, to: &str) -> Result<Installed, String> {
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
            let name = downloaded.file_name().unwrap_or_default().to_string_lossy();
            let archive = std::fs::File::open(downloaded).map_err(|e| e.to_string())?;
            crate::external::extract(archive, &name, &new).map_err(unpack_failed)?;
            let top = only_entry(&new, Path::is_dir).ok_or_else(empty)?;
            let program = "romp.exe";
            if !top.join(program).is_file() || !top.join("romp-runner.exe").is_file() {
                return Err(empty());
            }
            let mut moves = std::fs::read_dir(&top)
                .map_err(|e| e.to_string())?
                .map(|entry| {
                    let path = entry.map_err(|e| e.to_string())?.path();
                    let name = name_of(&path);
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
    swap(place, &moves, to)?;
    Ok(Installed {
        install: install.clone(),
        program,
    })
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

/// Moves each new file or folder to its name in `place`, the one already there going into
/// `old`. When one move fails, all of them are undone.
fn swap(place: &Path, moves: &[(PathBuf, String)], to: &str) -> Result<(), String> {
    let failed = |e: std::io::Error| tr::tr!("Could not put the update in place ({e})", e);
    let staging = place.join(STAGING);
    let old = staging.join("old");
    std::fs::create_dir_all(&old).map_err(failed)?;
    let pending = Pending {
        from: VERSION.into(),
        to: to.into(),
        files: moves
            .iter()
            .map(|(_, name)| Moved {
                name: name.clone(),
                replaced: exists(&place.join(name)),
            })
            .collect(),
    };
    write_pending(&staging, &pending).map_err(failed)?;
    let moved = moves
        .iter()
        .try_for_each(|(new, name)| put(new, &place.join(name), &old.join(name)));
    if let Err(e) = moved {
        if let Err(e) = roll_back(place, &pending) {
            tracing::error!("putting this RomP back: {e}");
        }
        return Err(failed(e));
    }
    Ok(())
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn write_pending(staging: &Path, pending: &Pending) -> std::io::Result<()> {
    let part = staging.join("pending.part");
    let mut file = std::fs::File::create(&part)?;
    file.write_all(&serde_json::to_vec(pending).expect("pending update serializes"))?;
    file.sync_all()?;
    std::fs::rename(part, staging.join(PENDING))
}

fn read_pending(place: &Path) -> Option<Pending> {
    let bytes = std::fs::read(place.join(STAGING).join(PENDING)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Puts `new` at `target`, keeping what was there as `aside`.
fn put(new: &Path, target: &Path, aside: &Path) -> std::io::Result<()> {
    // A file on Unix is replaced in one step, so there is a program at `target` throughout.
    if cfg!(unix) && target.is_file() && std::fs::hard_link(target, aside).is_ok() {
        return std::fs::rename(new, target);
    }
    if exists(target) {
        std::fs::rename(target, aside)?;
    }
    std::fs::rename(new, target)
}

/// Puts back what `pending` replaced. It can stop at any point and be run again.
fn roll_back(place: &Path, pending: &Pending) -> std::io::Result<()> {
    let staging = place.join(STAGING);
    let undone = staging.join("undone");
    if undone.exists() {
        std::fs::remove_dir_all(&undone)?;
    }
    std::fs::create_dir_all(&undone)?;
    for file in pending.files.iter().rev() {
        let target = place.join(&file.name);
        let aside = staging.join("old").join(&file.name);
        if file.replaced && !exists(&aside) {
            continue;
        }
        if exists(&target) {
            std::fs::rename(&target, undone.join(&file.name))?;
        }
        if file.replaced {
            std::fs::rename(&aside, &target)?;
        }
    }
    std::fs::remove_file(staging.join(PENDING))
}

/// Undoes an update that was cut short before its RomP was in place, as this version finds out
/// when it starts. Returns the version that didn't make it.
pub fn recover(install: &Install) -> Option<String> {
    let pending = read_pending(install.place()).filter(|p| p.from == VERSION)?;
    if let Err(e) = roll_back(install.place(), &pending) {
        tracing::error!("undoing the update to RomP {}: {e}", pending.to);
    }
    Some(pending.to)
}

/// Says that this RomP started, so the version it replaced can go.
pub fn started(install: &Install) {
    let place = install.place();
    if read_pending(place).is_some_and(|p| p.from == VERSION) {
        return;
    }
    let _ = std::fs::remove_file(place.join(STAGING).join(PENDING));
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
        let _in_use = STAGING_USE.lock();
        for _ in 0..40 {
            if staging.join(PENDING).exists() {
                return;
            }
            let _ = std::fs::remove_dir_all(&staging);
            if !staging.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

/// Starts the updated RomP and waits until it has its window open. If it stops before that,
/// puts this version back and starts it instead.
pub fn hand_over(update: &Installed) -> std::io::Result<()> {
    let place = update.install.place();
    match start(&update.program, None) {
        Ok(mut child) => {
            if has_started(&mut child, &place.join(STAGING).join(PENDING)) {
                return Ok(());
            }
            tracing::error!("the updated RomP stopped before it opened");
        }
        Err(e) => tracing::error!("starting the updated RomP: {e}"),
    }
    let Some(pending) = read_pending(place) else {
        return Ok(());
    };
    let mut tries = 0;
    while let Err(e) = roll_back(place, &pending) {
        tries += 1;
        if tries == 20 {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    start(&update.program, Some(&pending.to)).map(drop)
}

/// Waits for the updated RomP to open or stop. However long it takes to open, it isn't
/// stopped or replaced while it runs.
fn has_started(child: &mut Child, pending: &Path) -> bool {
    loop {
        let stopped = !matches!(child.try_wait(), Ok(None));
        if !pending.exists() {
            return true;
        }
        if stopped {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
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
        assert_eq!(first, dir.path().join(".romp-update"));
        std::fs::write(first.join("old"), b"x").unwrap();
        let again = staging(&install).unwrap();
        assert_eq!(left_in(&again), 0);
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
            .join(format!("RomP-{TO}-windows-x86_64.zip"));
        windows_zip(
            &downloaded,
            &[
                ("romp.exe", b"new"),
                ("romp-runner.exe", b"new runner"),
                ("shaders/b", b""),
                ("added.dll", b"dll"),
            ],
        );
        (dir, install, downloaded)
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
        let update = self::install(&install, &downloaded, TO).unwrap();
        assert_eq!(update.program, dir.path().join("romp.exe"));
        let text = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(text("romp.exe"), "new");
        assert_eq!(text("romp-runner.exe"), "new runner");
        assert_eq!(text("notes.txt"), "mine");
        assert!(dir.path().join("shaders/b").is_file());
        assert!(!dir.path().join("shaders/a").exists());
        assert_eq!(text(".romp-update/old/romp.exe"), "old");
        assert_eq!(read_pending(dir.path()).unwrap().to, TO);
        assert!(
            staging(&install).is_err(),
            "another update would drop the old files"
        );
    }

    #[test]
    fn an_update_cut_short_at_any_step_is_undone() {
        let (whole, ..) = windows();
        let before = files(whole.path());
        let steps = 4;
        for done in 0..=steps {
            for replaced in [false, true] {
                let (dir, install, downloaded) = windows();
                self::install(&install, &downloaded, TO).unwrap();
                let pending = read_pending(dir.path()).unwrap();
                assert_eq!(pending.files.len(), steps);
                assert_eq!(pending.files.last().unwrap().name, "romp.exe");
                // Takes back the moves after `done`, the first of them up to halfway.
                for (i, file) in pending.files.iter().enumerate().skip(done).rev() {
                    let target = dir.path().join(&file.name);
                    let aside = dir.path().join(STAGING).join("old").join(&file.name);
                    std::fs::rename(&target, dir.path().join(STAGING).join(&file.name)).unwrap();
                    if file.replaced && !(replaced && i == done) {
                        std::fs::rename(&aside, &target).unwrap();
                    }
                }
                assert_eq!(recover(&install).as_deref(), Some(TO));
                assert_eq!(files(dir.path()), before, "after {done} moves");
                assert!(read_pending(dir.path()).is_none());
                assert_eq!(recover(&install), None);
            }
        }
    }

    #[test]
    fn a_move_that_fails_puts_every_file_back() {
        let (dir, install, _) = windows();
        let before = files(dir.path());
        let new = dir.path().join(STAGING).join("new");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("added.dll"), "dll").unwrap();
        std::fs::write(new.join("romp-runner.exe"), "new runner").unwrap();
        let moves = ["added.dll", "romp-runner.exe", "romp.exe"].map(|n| (new.join(n), n.into()));
        assert!(swap(install.place(), &moves, TO).is_err());
        assert_eq!(files(dir.path()), before);
        assert!(read_pending(dir.path()).is_none());
    }

    #[test]
    fn a_file_that_is_not_an_update_changes_nothing() {
        let (dir, install, downloaded) = windows();
        let before = files(dir.path());
        std::fs::write(&downloaded, b"half a zip").unwrap();
        assert!(self::install(&install, &downloaded, TO).is_err());
        windows_zip(&downloaded, &[("romp.exe", b"new")]);
        assert!(self::install(&install, &downloaded, TO).is_err());
        assert_eq!(files(dir.path()), before);
        assert!(read_pending(dir.path()).is_none());
    }

    #[test]
    fn an_update_never_replaces_the_data_folder() {
        let (dir, _, _) = windows();
        let place = dir.path();
        let moves = ["shaders", "romp.exe"].map(|n| (PathBuf::new(), n.to_string()));
        assert!(keeps_data(place, &moves, &place.join("data")).is_ok());
        assert!(keeps_data(place, &moves, place).is_ok());
        assert!(keeps_data(place, &moves, &place.join("shaders")).is_err());
        assert!(keeps_data(place, &moves, &place.join("shaders/data")).is_err());
    }

    #[test]
    fn only_the_new_version_ends_an_update() {
        let (dir, install, downloaded) = windows();
        self::install(&install, &downloaded, TO).unwrap();
        started(&install);
        assert!(
            read_pending(dir.path()).is_some(),
            "this version was replaced and didn't start again"
        );
        let mut pending = read_pending(dir.path()).unwrap();
        pending.from = "0.25.1-kayzel.1".into();
        pending.to = VERSION.into();
        write_pending(&dir.path().join(STAGING), &pending).unwrap();
        assert_eq!(recover(&install), None);
        started(&install);
        assert!(read_pending(dir.path()).is_none());
        let after = files(dir.path());
        clean_up(&install);
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while dir.path().join(STAGING).exists() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(files(dir.path()), after);
    }

    /// An AppImage whose old version is `old`, updated to one that runs `new`. Both are scripts
    /// with the folder they are in as `$here`.
    #[cfg(unix)]
    fn updated(old: &str, new: &str) -> (tempfile::TempDir, Installed) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("RomP.AppImage");
        let script = |body| format!("#!/bin/sh\nhere='{}'\n{body}\n", dir.path().display());
        std::fs::write(&file, script(old)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let install = Install::AppImage { file };
        let downloaded = staging(&install).unwrap().join("RomP.AppImage");
        std::fs::write(&downloaded, script(new)).unwrap();
        let update = self::install(&install, &downloaded, TO).unwrap();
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
        hand_over(&update).unwrap();
        assert_eq!(
            wait_for(&dir.path().join("ran")),
            format!("old --update-failed {TO}\n")
        );
        assert!(read_pending(dir.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_version_that_cannot_run_gives_way_to_the_old_one() {
        let (dir, update) = updated("echo old > \"$here/ran\"", "exit 3");
        std::fs::write(&update.program, b"\x7fELF not really").unwrap();
        hand_over(&update).unwrap();
        assert_eq!(wait_for(&dir.path().join("ran")), "old\n");
    }

    #[cfg(unix)]
    #[test]
    fn the_old_version_stays_until_the_new_one_opens() {
        let (dir, update) = updated(
            "echo old > \"$here/ran\"",
            "sleep 0.4; cp \"$here/.romp-update/old/RomP.AppImage\" \"$here/kept\"; \
             rm \"$here/.romp-update/pending.json\"; sleep 5",
        );
        let began = std::time::Instant::now();
        hand_over(&update).unwrap();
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
        assert!(std::fs::read_to_string(&file).unwrap().ends_with("new\n"));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(recover(&update.install).as_deref(), Some(TO));
        assert!(std::fs::read_to_string(&file).unwrap().ends_with("old\n"));
    }
}
