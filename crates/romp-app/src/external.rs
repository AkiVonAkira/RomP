use serde::{Deserialize, Serialize};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LOG_TAIL: usize = 40;

#[derive(Debug, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    /// `sha256:<hex>`, computed by GitHub when the asset was uploaded.
    pub digest: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: String,
    exe: String,
    /// The installed asset's published digest. Missing in manifests written before updates.
    #[serde(default)]
    digest: Option<String>,
    /// When GitHub was last asked for a newer build, in seconds since the Unix epoch.
    #[serde(default)]
    checked: u64,
}

const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// What `Emulator::ensure` is downloading, for the game page to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    Installing,
    Updating,
}

/// An emulator Romp downloads from its GitHub releases and starts as its own program.
pub struct Emulator {
    pub name: &'static str,
    pub dir: PathBuf,
    pub pick: fn(&[Asset]) -> Option<&Asset>,
    pub exe_in: fn(&Path, &str) -> PathBuf,
}

impl Emulator {
    fn manifest(&self) -> Option<Manifest> {
        serde_json::from_slice(&std::fs::read(self.dir.join("manifest.json")).ok()?).ok()
    }

    fn write_manifest(&self, manifest: &Manifest) -> Result<(), String> {
        std::fs::write(
            self.dir.join("manifest.json"),
            serde_json::to_vec_pretty(manifest).expect("manifest json"),
        )
        .map_err(|e| e.to_string())
    }

    pub fn installed(&self) -> Option<PathBuf> {
        let exe = self.dir.join(self.manifest()?.exe);
        exe.is_file().then_some(exe)
    }

    /// Whether GitHub should be asked for a newer build: at most once a day.
    pub fn due(&self, now: std::time::SystemTime) -> bool {
        self.manifest()
            .is_none_or(|m| unix_secs(now).saturating_sub(m.checked) >= CHECK_EVERY.as_secs())
    }

    /// The emulator to start: installed when missing, updated first when a newer build is out.
    /// A failed update keeps the build that's installed, so the game still plays.
    pub async fn ensure(
        &self,
        http: &reqwest::Client,
        releases: Option<&str>,
        offline: bool,
        now: std::time::SystemTime,
        fetching: impl Fn(Fetch),
    ) -> Result<PathBuf, String> {
        let name = self.name;
        let Some(installed) = self.installed() else {
            let releases = releases
                .ok_or_else(|| tr::tr!("{name} has no download for this computer", name))?;
            fetching(Fetch::Installing);
            return self.install(http, releases).await;
        };
        let Some(releases) = releases.filter(|_| !offline && self.due(now)) else {
            return Ok(installed);
        };
        if let Some(mut manifest) = self.manifest() {
            manifest.checked = unix_secs(now);
            if let Err(e) = self.write_manifest(&manifest) {
                tracing::warn!("could not note the {name} update check: {e}");
            }
        }
        let updated = async {
            let release = self.fetch_release(http, releases).await?;
            let digest = (self.pick)(&release.assets).and_then(|a| a.digest.clone());
            if digest.is_some() && digest == self.manifest().and_then(|m| m.digest) {
                return Ok(installed.clone());
            }
            fetching(Fetch::Updating);
            self.install_from(http, release, now).await
        };
        Ok(updated.await.unwrap_or_else(|e| {
            tracing::warn!("{name} was not updated: {e}");
            installed
        }))
    }

    pub async fn install(&self, http: &reqwest::Client, releases: &str) -> Result<PathBuf, String> {
        let release = self.fetch_release(http, releases).await?;
        self.install_from(http, release, std::time::SystemTime::now())
            .await
    }

    async fn fetch_release(
        &self,
        http: &reqwest::Client,
        releases: &str,
    ) -> Result<Release, String> {
        let name = self.name;
        let unreachable = |_| tr::tr!("Could not reach GitHub to download {name}", name);
        http.get(releases)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(unreachable)?
            .error_for_status()
            .map_err(|e| tr::tr!("{name} is not available right now ({e})", name, e))?
            .json()
            .await
            .map_err(|e| e.to_string())
    }

    async fn install_from(
        &self,
        http: &reqwest::Client,
        release: Release,
        now: std::time::SystemTime,
    ) -> Result<PathBuf, String> {
        let name = self.name;
        let unreachable = |_| tr::tr!("Could not reach GitHub to download {name}", name);
        let asset = (self.pick)(&release.assets)
            .ok_or_else(|| tr::tr!("{name} has no download for this computer", name))?;
        let bytes = http
            .get(&asset.browser_download_url)
            .send()
            .await
            .map_err(unreachable)?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .bytes()
            .await
            .map_err(|e| e.to_string())?;
        if !matches_digest(asset.digest.as_deref(), &bytes) {
            return Err(tr::tr!(
                "The {name} download did not match its checksum",
                name
            ));
        }
        let digest = asset.digest.clone().unwrap_or_default();
        let version_dir = self.dir.join(build_dir(&release.tag_name, &digest));
        let file = asset.name.clone();
        let dir = version_dir.clone();
        tokio::task::spawn_blocking(move || unpack(&bytes, &dir, &file))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| tr::tr!("Could not unpack {name}: {e}", name, e))?;
        let exe = (self.exe_in)(&version_dir, &asset.name);
        if !exe.is_file() {
            return Err(tr::tr!(
                "The {name} download did not contain the emulator",
                name
            ));
        }
        let manifest = Manifest {
            digest: Some(digest),
            checked: unix_secs(now),
            version: release.tag_name.clone(),
            exe: exe
                .strip_prefix(&self.dir)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned(),
        };
        self.write_manifest(&manifest)?;
        remove_old_builds(&self.dir, &version_dir);
        Ok(exe)
    }
}

fn unix_secs(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A folder per build rather than per tag: a rolling release keeps its tag, and the build in
/// use must not be unpacked over.
fn build_dir(tag: &str, digest: &str) -> String {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    format!("{tag}-{}", &hex[..hex.len().min(12)])
}

/// Folders only: files beside the builds, like xemu's hard disk template, are kept.
fn remove_old_builds(dir: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.filter_map(Result::ok).map(|e| e.path()) {
        if path.is_dir() && path != keep {
            if let Err(e) = std::fs::remove_dir_all(&path) {
                tracing::warn!("could not remove the old build {}: {e}", path.display());
            }
        }
    }
}

/// A release asset without a digest is refused, so a download is never installed unchecked.
fn matches_digest(digest: Option<&str>, bytes: &[u8]) -> bool {
    digest
        .and_then(|d| d.strip_prefix("sha256:"))
        .is_some_and(|hex| hex.eq_ignore_ascii_case(&crate::cores::sha256_hex(bytes)))
}

fn unpack(bytes: &[u8], dir: &Path, name: &str) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    if name.ends_with(".zip") && cfg!(target_os = "macos") {
        unpack_with(bytes, dir, name, |archive| {
            let mut ditto = std::process::Command::new("/usr/bin/ditto");
            ditto.args(["-x", "-k"]).arg(archive).arg(dir);
            ditto
        })
    } else if name.ends_with(".zip") {
        zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .and_then(|mut archive| archive.extract(dir))
            .map_err(|e| e.to_string())
    } else if name.ends_with(".7z") {
        unpack_7z(bytes, dir, name)
    } else {
        let exe = dir.join(name);
        std::fs::write(&exe, bytes).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// Unpacks with a macOS tool, which keeps the symbolic links inside app bundles.
fn unpack_with(
    bytes: &[u8],
    dir: &Path,
    name: &str,
    command: impl FnOnce(&Path) -> std::process::Command,
) -> Result<(), String> {
    let archive = dir.join(name);
    std::fs::write(&archive, bytes).map_err(|e| e.to_string())?;
    let status = command(&archive).status().map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&archive);
    match status? {
        s if s.success() => Ok(()),
        s => Err(format!("unpacking failed ({s})")),
    }
}

#[cfg(target_os = "macos")]
fn unpack_7z(bytes: &[u8], dir: &Path, name: &str) -> Result<(), String> {
    unpack_with(bytes, dir, name, |archive| {
        let mut tar = std::process::Command::new("/usr/bin/tar");
        tar.arg("-xf").arg(archive).arg("-C").arg(dir);
        tar
    })
}

#[cfg(not(target_os = "macos"))]
fn unpack_7z(bytes: &[u8], dir: &Path, name: &str) -> Result<(), String> {
    extract(std::io::Cursor::new(bytes), name, dir)
}

/// Unpacks a .zip or .7z into `dir`, refusing entries that would land outside it.
pub fn extract<R: Read + Seek>(reader: R, name: &str, dir: &Path) -> Result<(), String> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".zip") {
        return zip::ZipArchive::new(reader)
            .and_then(|mut archive| archive.extract(dir))
            .map_err(|e| e.to_string());
    }
    if !lower.ends_with(".7z") {
        return Err(format!("{name} is not a zip or 7z archive"));
    }
    let mut archive = sevenz_rust2::ArchiveReader::new(reader, sevenz_rust2::Password::empty())
        .map_err(|e| e.to_string())?;
    archive
        .for_each_entries(|entry, data| {
            let rel = Path::new(entry.name());
            if rel.as_os_str().is_empty()
                || !rel
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                return Err(std::io::Error::other(format!("unsafe path {}", entry.name())).into());
            }
            let path = dir.join(rel);
            if entry.is_directory() {
                std::fs::create_dir_all(&path)?;
                return Ok(true);
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::io::copy(data, &mut std::fs::File::create(&path)?)?;
            Ok(true)
        })
        .map_err(|e| e.to_string())
}

/// Unpacks a downloaded archive into a folder beside it and removes the archive, returning
/// what `find` picks in the unpacked folder. When it picks nothing the archive is kept and
/// `nothing` says why.
pub fn unpack_game<T>(
    archive: &Path,
    find: impl Fn(&Path) -> Option<PathBuf>,
    nothing: impl FnOnce() -> String,
    before_publish: impl FnOnce(&Path) -> std::io::Result<T>,
    cancelled: impl Fn() -> bool,
) -> Result<PathBuf, crate::download::DownloadError> {
    use crate::download::DownloadError::{Cancelled, Unpack};
    let (Some(parent), Some(stem), Some(ext)) =
        (archive.parent(), archive.file_stem(), archive.extension())
    else {
        return Err(Unpack(tr::tr!("The download has no name")));
    };
    if Path::new(stem).file_name().is_none() {
        return Err(Unpack(tr::tr!("The download has no name")));
    }
    let dir = parent.join(stem);
    let marker = ".romp-unpacked";
    let source = archive.file_name().unwrap().as_encoded_bytes();
    let io_error = |e: std::io::Error| Unpack(e.to_string());
    let stage = romp_unpack::Stage::new(&dir).map_err(io_error)?;
    if cancelled() {
        return Err(Cancelled);
    }
    let file = match std::fs::File::open(archive) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The first installer removes the archive before releasing the lock.
            if std::fs::read(dir.join(marker)).is_ok_and(|bytes| bytes == source) {
                return find(&dir).ok_or_else(|| io_error(e));
            }
            return Err(io_error(e));
        }
        Err(e) => return Err(io_error(e)),
    };
    let result = romp_unpack::extract(
        std::io::BufReader::new(file),
        &ext.to_string_lossy().to_ascii_lowercase(),
        stage.path(),
        romp_unpack::all,
        |_, _| {
            if cancelled() {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            Ok(())
        },
    );
    if cancelled() {
        return Err(Cancelled);
    }
    result.map_err(|e| {
        let e = format!("{e:#}");
        Unpack(tr::tr!("Could not unpack the game: {e}", e))
    })?;
    let found = find(stage.path()).ok_or_else(|| Unpack(nothing()))?;
    let installed = within(&dir, &found, stage.path());
    romp_unpack::write(&stage.path().join(marker), source).map_err(io_error)?;
    if cancelled() {
        return Err(Cancelled);
    }
    let _guard = before_publish(&dir).map_err(io_error)?;
    stage.publish().map_err(io_error)?;
    let _ = std::fs::remove_file(archive);
    Ok(installed)
}

/// The same path below another folder, without the slash that joining nothing adds.
fn within(dir: &Path, path: &Path, below: &Path) -> PathBuf {
    match path.strip_prefix(below) {
        Ok(rel) if !rel.as_os_str().is_empty() => dir.join(rel),
        _ => dir.to_path_buf(),
    }
}

pub fn is_archive(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("7z") || e.eq_ignore_ascii_case("zip"))
}

/// A program to start, kept as data so a launch can wait while the player is asked something.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Spawn {
    pub program: PathBuf,
    pub args: Vec<std::ffi::OsString>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl Spawn {
    pub fn new(program: &Path) -> Spawn {
        Spawn {
            program: program.to_path_buf(),
            ..Spawn::default()
        }
    }

    pub fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args).envs(self.env.iter().cloned());
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command
    }
}

/// A program that was started.
pub struct Running {
    waiter: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    pub fn wait(mut self) {
        if let Some(waiter) = self.waiter.take() {
            let _ = waiter.join();
        }
    }
}

/// What is known once a program RomP started is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// All of it has ended, the program itself with this code.
    Over(Option<i32>),
    /// The system can't say whether a part of it still runs.
    Unknown,
}

/// How many times in a row the system may fail to say what still runs.
const ASK_AGAIN: u32 = 50;

/// Waits for `child` and then for all it started, which `running` tells of.
fn wait_for_all(
    child: &mut std::process::Child,
    every: Duration,
    mut running: impl FnMut() -> std::io::Result<bool>,
) -> Ended {
    let code = match child.wait() {
        Ok(status) => status.code(),
        Err(e) => {
            tracing::error!("waiting for a program: {e}");
            return Ended::Unknown;
        }
    };
    let mut failed = 0;
    loop {
        match running() {
            Ok(false) => return Ended::Over(code),
            Ok(true) => failed = 0,
            Err(e) => {
                failed += 1;
                if failed == ASK_AGAIN {
                    tracing::error!("asking what a program left running: {e}");
                    return Ended::Unknown;
                }
            }
        }
        std::thread::sleep(every);
    }
}

const STDERR_DRAIN: Duration = Duration::from_millis(200);

type StderrState = std::sync::Arc<(
    std::sync::Mutex<(std::collections::VecDeque<String>, bool)>,
    std::sync::Condvar,
)>;

fn spawn_stderr_reader(stderr: std::process::ChildStderr, label: String) -> StderrState {
    use std::io::BufRead;
    let state: StderrState = std::sync::Arc::default();
    let reader = state.clone();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            tracing::debug!("[{label}] {line}");
            let mut guard = reader.0.lock().unwrap();
            if guard.0.len() == LOG_TAIL {
                guard.0.pop_front();
            }
            guard.0.push_back(line);
        }
        reader.0.lock().unwrap().1 = true;
        reader.1.notify_one();
    });
    state
}

fn take_stderr_tail(state: &StderrState) -> Vec<String> {
    let (mut guard, _) = state
        .1
        .wait_timeout_while(state.0.lock().unwrap(), STDERR_DRAIN, |s| !s.1)
        .unwrap();
    std::mem::take(&mut guard.0).into()
}

#[cfg(unix)]
mod tree {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::time::Duration;

    pub(super) struct Tree(libc::pid_t);

    pub(super) fn spawn(command: &mut Command) -> std::io::Result<(Child, Tree)> {
        command.process_group(0);
        let child = command.spawn()?;
        let pgid = child.id() as libc::pid_t;
        Ok((child, Tree(pgid)))
    }

    impl Tree {
        pub(super) fn wait(self, child: &mut Child) -> super::Ended {
            super::wait_for_all(child, Duration::from_millis(20), || {
                if unsafe { libc::kill(-self.0, 0) } == 0 {
                    return Ok(true);
                }
                let e = std::io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::EPERM) => Ok(true),
                    Some(libc::ESRCH) => Ok(false),
                    _ => Err(e),
                }
            })
        }
    }
}

#[cfg(windows)]
mod tree {
    use std::io;
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    use std::process::{Child, Command};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        QueryInformationJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
    };

    pub(super) struct Handle(pub(super) HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
    // SAFETY: Win32 job handles can be queried and closed from any thread.
    unsafe impl Send for Handle {}

    pub(super) struct Tree(Handle);

    pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        spawn_in(command, Handle(job))
    }

    /// Starts `command` inside `job`, or not at all: without it, RomP couldn't tell when the
    /// save is no longer written. It is suspended until it is in the job.
    pub(super) fn spawn_in(command: &mut Command, job: Handle) -> io::Result<(Child, Tree)> {
        command.creation_flags(CREATE_SUSPENDED);
        let mut child = command.spawn()?;
        let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
        let ready = match assigned {
            0 => Err(io::Error::last_os_error()),
            _ => resume_process(child.id()),
        };
        if let Err(e) = ready {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok((child, Tree(job)))
    }

    impl Tree {
        pub(super) fn wait(self, child: &mut Child) -> super::Ended {
            super::wait_for_all(child, Duration::from_millis(100), || {
                active_processes(self.0 .0).map(|n| n > 0)
            })
        }
    }

    pub(super) fn active_processes(job: HANDLE) -> io::Result<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicAccountingInformation,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        match ok {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(info.ActiveProcesses),
        }
    }

    fn resume_process(pid: u32) -> io::Result<()> {
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let _snap = Handle(snap);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..unsafe { std::mem::zeroed() }
        };
        let mut resumed = false;
        let mut ok = unsafe { Thread32First(snap, &mut entry) };
        while ok != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if !thread.is_null() {
                    let _thread = Handle(thread);
                    resumed |= unsafe { ResumeThread(thread) } != u32::MAX;
                }
            }
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            ok = unsafe { Thread32Next(snap, &mut entry) };
        }
        resumed
            .then_some(())
            .ok_or_else(|| io::Error::other("could not resume started process"))
    }
}

/// Starts the emulator and calls `on_exit` with its exit code and the last lines it printed.
pub fn launch(
    command: std::process::Command,
    label: &str,
    on_exit: impl FnOnce(Option<i32>, Vec<String>) + Send + 'static,
) -> std::io::Result<Running> {
    launch_inner(command, label, false, |ended, log| match ended {
        Ended::Over(code) => on_exit(code, log),
        Ended::Unknown => on_exit(None, log),
    })
}

/// Starts a port and waits for its whole process tree before calling `on_exit`.
pub fn launch_tree(
    command: std::process::Command,
    label: &str,
    on_exit: impl FnOnce(Ended, Vec<String>) + Send + 'static,
) -> std::io::Result<Running> {
    launch_inner(command, label, true, on_exit)
}

fn launch_inner(
    mut command: std::process::Command,
    label: &str,
    wait_for_tree: bool,
    on_exit: impl FnOnce(Ended, Vec<String>) + Send + 'static,
) -> std::io::Result<Running> {
    let label = label.to_string();
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let (mut child, tree) = if wait_for_tree {
        let (child, tree) = tree::spawn(&mut command)?;
        (child, Some(tree))
    } else {
        (command.spawn()?, None)
    };
    let stderr = spawn_stderr_reader(child.stderr.take().expect("stderr is piped"), label);
    let waiter = std::thread::spawn(move || {
        let ended = match tree {
            Some(tree) => tree.wait(&mut child),
            None => wait_for_all(&mut child, Duration::ZERO, || Ok(false)),
        };
        let tail = take_stderr_tail(&stderr);
        on_exit(ended, tail);
    });
    Ok(Running {
        waiter: Some(waiter),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_emulator(dir: &Path) -> Emulator {
        Emulator {
            name: "Emu",
            dir: dir.to_path_buf(),
            pick: |assets| assets.first(),
            exe_in: |dir, asset| dir.join(asset),
        }
    }

    async fn release_server(tag: &str, bytes: &'static [u8]) -> MockServer {
        let server = MockServer::start().await;
        let release = serde_json::json!({
            "tag_name": tag,
            "assets": [{
                "name": "emu.AppImage",
                "browser_download_url": format!("{}/emu.AppImage", server.uri()),
                "digest": format!("sha256:{}", crate::cores::sha256_hex(bytes)),
            }],
        });
        Mock::given(path("/releases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(release))
            .mount(&server)
            .await;
        Mock::given(path("/emu.AppImage"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes))
            .mount(&server)
            .await;
        server
    }

    fn build_dirs(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .count()
    }

    const HOUR: Duration = Duration::from_secs(60 * 60);

    fn releases(server: &MockServer) -> String {
        format!("{}/releases", server.uri())
    }

    /// An install by a RomP from before updates: no digest, never checked.
    fn older_install(dir: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(dir.join("v1")).unwrap();
        std::fs::write(dir.join("v1/emu.AppImage"), bytes).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{"version":"v1","exe":"v1/emu.AppImage"}"#,
        )
        .unwrap();
    }

    async fn ensure_seeing(
        emu: &Emulator,
        releases: &str,
        offline: bool,
        now: std::time::SystemTime,
    ) -> (Result<PathBuf, String>, Vec<Fetch>) {
        let seen = Mutex::new(Vec::new());
        let result = emu
            .ensure(&reqwest::Client::new(), Some(releases), offline, now, |f| {
                seen.lock().unwrap().push(f);
            })
            .await;
        (result, seen.into_inner().unwrap())
    }

    #[tokio::test]
    async fn checks_at_most_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let emu = test_emulator(dir.path());
        let one = release_server("v1", b"one").await;
        emu.install(&reqwest::Client::new(), &releases(&one))
            .await
            .unwrap();
        let now = std::time::SystemTime::now();
        assert!(!emu.due(now + 23 * HOUR));
        assert!(emu.due(now + 25 * HOUR));
        let older = tempfile::tempdir().unwrap();
        older_install(older.path(), b"one");
        assert!(test_emulator(older.path()).due(now));
    }

    #[tokio::test]
    async fn an_update_is_found_by_its_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let emu = test_emulator(dir.path());
        let one = release_server("v1", b"one").await;
        let installed = emu
            .install(&reqwest::Client::new(), &releases(&one))
            .await
            .unwrap();
        let later = std::time::SystemTime::now() + 25 * HOUR;
        let (exe, seen) = ensure_seeing(&emu, &releases(&one), false, later).await;
        assert_eq!(exe.unwrap(), installed);
        assert!(seen.is_empty(), "same build, nothing fetched");
        let two = release_server("v2", b"two").await;
        let (exe, seen) = ensure_seeing(&emu, &releases(&two), false, later + 25 * HOUR).await;
        assert_eq!(std::fs::read(exe.unwrap()).unwrap(), b"two");
        assert_eq!(seen, [Fetch::Updating]);

        let older = tempfile::tempdir().unwrap();
        older_install(older.path(), b"one");
        let emu = test_emulator(older.path());
        let now = std::time::SystemTime::now();
        let (_, seen) = ensure_seeing(&emu, &releases(&one), false, now).await;
        assert_eq!(seen, [Fetch::Updating], "no digest on record: update once");
        let (_, seen) = ensure_seeing(&emu, &releases(&one), false, now + 25 * HOUR).await;
        assert!(seen.is_empty());
    }

    #[tokio::test]
    async fn a_failed_update_plays_the_installed_build() {
        let dir = tempfile::tempdir().unwrap();
        let emu = test_emulator(dir.path());
        let one = release_server("v1", b"one").await;
        let installed = emu
            .install(&reqwest::Client::new(), &releases(&one))
            .await
            .unwrap();
        let down = MockServer::start().await;
        Mock::given(path("/releases"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&down)
            .await;
        let later = std::time::SystemTime::now() + 25 * HOUR;
        let (exe, _) = ensure_seeing(&emu, &releases(&down), false, later).await;
        assert_eq!(exe.unwrap(), installed);
        let (exe, _) = ensure_seeing(&emu, &releases(&down), false, later + HOUR).await;
        assert_eq!(
            exe.unwrap(),
            installed,
            "the failed check counts for the day"
        );
    }

    #[tokio::test]
    async fn offline_never_asks_github() {
        let dir = tempfile::tempdir().unwrap();
        let emu = test_emulator(dir.path());
        let one = release_server("v1", b"one").await;
        let installed = emu
            .install(&reqwest::Client::new(), &releases(&one))
            .await
            .unwrap();
        let watched = MockServer::start().await;
        Mock::given(path("/releases"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&watched)
            .await;
        let later = std::time::SystemTime::now() + 25 * HOUR;
        let (exe, seen) = ensure_seeing(&emu, &releases(&watched), true, later).await;
        assert_eq!(exe.unwrap(), installed);
        assert!(seen.is_empty());
    }

    #[tokio::test]
    async fn an_update_installs_beside_and_removes_older_builds() {
        let dir = tempfile::tempdir().unwrap();
        let emu = test_emulator(dir.path());
        let http = reqwest::Client::new();
        let one = release_server("continuous", b"one").await;
        let old = emu
            .install(&http, &format!("{}/releases", one.uri()))
            .await
            .unwrap();
        std::fs::write(dir.path().join("xbox_hdd.qcow2"), b"disk").unwrap();
        let two = release_server("continuous", b"two").await;
        let exe = emu
            .install(&http, &format!("{}/releases", two.uri()))
            .await
            .unwrap();
        assert_ne!(
            old.parent(),
            exe.parent(),
            "a rolling release gets a new folder"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"two");
        assert_eq!(emu.installed(), Some(exe));
        assert_eq!(build_dirs(dir.path()), 1, "only the new build is kept");
        assert_eq!(
            std::fs::read(dir.path().join("xbox_hdd.qcow2")).unwrap(),
            b"disk"
        );
    }

    #[test]
    fn a_download_must_match_the_digest_github_published() {
        let sha256 = crate::cores::sha256_hex(b"binary");
        assert!(matches_digest(Some(&format!("sha256:{sha256}")), b"binary"));
        assert!(matches_digest(
            Some(&format!("sha256:{}", sha256.to_ascii_uppercase())),
            b"binary"
        ));
        assert!(!matches_digest(Some(&format!("sha256:{sha256}")), b"other"));
        assert!(
            !matches_digest(Some(&sha256), b"binary"),
            "needs the sha256: prefix"
        );
        assert!(!matches_digest(None, b"binary"), "no digest, no install");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seven_zip_archives_keep_app_bundle_links() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("A.app/Contents/Versions/A")).unwrap();
        std::fs::write(src.join("A.app/Contents/Versions/A/lib"), b"code").unwrap();
        std::os::unix::fs::symlink("A", src.join("A.app/Contents/Versions/Current")).unwrap();
        let archive = dir.path().join("a.7z");
        let status = std::process::Command::new("/usr/bin/tar")
            .args(["--format", "7zip", "-cf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src)
            .arg("A.app")
            .status()
            .unwrap();
        if !status.success() {
            return;
        }
        let out = dir.path().join("out");
        unpack(&std::fs::read(&archive).unwrap(), &out, "a.7z").unwrap();
        let link = out.join("A.app/Contents/Versions/Current");
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(link.join("lib")).unwrap(), b"code");
        assert!(!out.join("a.7z").exists(), "the archive is removed");
    }

    #[test]
    fn plain_downloads_become_executables() {
        let dir = tempfile::tempdir().unwrap();
        unpack(b"elf", dir.path(), "emu.AppImage").unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("emu.AppImage")).unwrap(),
            b"elf"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("emu.AppImage"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn launch_waits_for_child_after_parent_exits() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        let script = format!(
            "(sleep 0.35; printf ok > '{}') >/dev/null 2>&1 &",
            done.display()
        );
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", &script]);
        let (tx, rx) = std::sync::mpsc::channel();
        let _running = launch_tree(cmd, "launcher", move |code, _| {
            let _ = tx.send((code, done.is_file()));
        })
        .unwrap();
        let (ended, wrote) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ended, Ended::Over(Some(0)));
        assert!(wrote, "on_exit fired before the launched child finished");
    }

    fn quick() -> std::process::Child {
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        let flag = if cfg!(windows) { "/c" } else { "-c" };
        let mut command = std::process::Command::new(shell);
        command.args([flag, "exit 3"]).spawn().unwrap()
    }

    #[test]
    fn a_program_is_not_over_while_the_system_cannot_say() {
        let failed = || Err(std::io::Error::other("no answer"));
        let ended = wait_for_all(&mut quick(), Duration::ZERO, failed);
        assert_eq!(ended, Ended::Unknown);
        let mut answers = [failed(), Ok(true), failed(), Ok(false)].into_iter();
        let ended = wait_for_all(&mut quick(), Duration::ZERO, || answers.next().unwrap());
        assert_eq!(ended, Ended::Over(Some(3)));
    }

    #[cfg(windows)]
    #[test]
    fn a_port_that_cannot_be_put_in_a_job_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let mut command = std::process::Command::new("cmd");
        command.args(["/c", "mkdir"]).arg(&ran);
        let no_job = tree::Handle(std::ptr::null_mut());
        assert!(tree::spawn_in(&mut command, no_job).is_err());
        std::thread::sleep(Duration::from_millis(500));
        assert!(!ran.exists());
        assert!(tree::active_processes(std::ptr::dangling_mut()).is_err());
        let (mut child, tree) = tree::spawn(&mut command).unwrap();
        assert_eq!(tree.wait(&mut child), Ended::Over(Some(0)));
        assert!(ran.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn emulator_launch_does_not_wait_for_outliving_child() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let script = format!(
            "sh -c 'echo $$ > \"$1\"; exec sleep 30' _ '{}' </dev/null >/dev/null 2>&1 & while [ ! -s '{}' ]; do sleep 0.01; done",
            pid_file.display(),
            pid_file.display()
        );
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", &script]);
        let (tx, rx) = std::sync::mpsc::channel();
        let _running = launch(cmd, "emu", move |code, _| {
            let _ = tx.send(code);
        })
        .unwrap();
        let result = rx.recv_timeout(Duration::from_secs(2));
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        assert_eq!(
            result.expect("emulator launch waited for an outliving child"),
            Some(0)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn launch_does_not_hang_when_detached_grandchild_keeps_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!(
            "echo parent-err >&2; setsid sh -c 'echo $$ > \"$1\"; exec sleep 30' _ '{}' </dev/null >/dev/null & while [ ! -s '{}' ]; do sleep 0.01; done",
            pid_file.display(),
            pid_file.display()
        );
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", &script]);
        let (tx, rx) = std::sync::mpsc::channel();
        let _running = launch_tree(cmd, "detached", move |code, log| {
            let _ = tx.send((code, log));
        })
        .unwrap();
        let result = rx.recv_timeout(Duration::from_secs(2));
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid.trim().parse::<i32>() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let (ended, log) = result.expect("on_exit hung on detached grandchild holding stderr");
        assert_eq!(ended, Ended::Over(Some(0)));
        assert!(log.iter().any(|l| l.contains("parent-err")), "{log:?}");
    }
}
