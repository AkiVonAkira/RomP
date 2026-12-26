use anyhow::{anyhow, Context, Result};
use romp_proto::frame::FrameReader;
use romp_proto::msg::{AppMsg, RunnerMsg, EXIT_SAVING};
use romp_proto::socket::{UnixListener, UnixStream};
use romp_proto::wire;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOG_TAIL: usize = 40;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_GRACE: Duration = Duration::from_secs(3);
const WRITE_TIMEOUT: Duration = Duration::from_millis(50);

pub struct SessionConfig {
    /// The game's name, for the lines that mark where it starts and ends in the log.
    pub title: String,
    pub runner: PathBuf,
    pub core: PathBuf,
    pub rom: PathBuf,
    pub system_dir: PathBuf,
    pub save_dir: PathBuf,
    pub states_dir: PathBuf,
    pub jit: bool,
    pub vulkan: bool,
    /// A run in which the emulator may install a system, which the sandbox lets it write.
    pub install_system: bool,
    pub load_slot: Option<u8>,
    pub volume: u8,
    pub auto_state: bool,
    /// Where the game's disc is kept once unpacked from an archive, when the player keeps them.
    pub disc_cache: Option<PathBuf>,
    pub options: Vec<(String, String)>,
}

#[derive(Debug)]
pub enum SessionEvent {
    Runner(RunnerMsg),
    Ended {
        code: Option<i32>,
        log_tail: Vec<String>,
    },
}

/// How an emulator ended, which says how far the saves it left can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// It said it was done, so all it writes is on disk.
    Done,
    /// It crashed or didn't finish unloading. What the runner writes for it is whole, as that is
    /// put in place by a rename; what it writes itself may not be.
    CutShort,
    /// It hung and had to be stopped before it had saved.
    Hung,
    /// Part of it may still run and write its save.
    Unknown,
}

impl Ending {
    fn of(code: Option<i32>, said_done: bool, killed: bool) -> Ending {
        match code {
            _ if said_done => Ending::Done,
            _ if killed => Ending::Hung,
            Some(EXIT_SAVING) => Ending::Hung,
            _ => Ending::CutShort,
        }
    }

    /// A program RomP only starts, by its exit code: it writes its saves itself, whatever code
    /// it ends with, unless it crashed. Windows gives a crash a negative one.
    pub fn of_program(code: Option<i32>) -> Ending {
        match code {
            Some(0..) => Ending::Done,
            _ => Ending::CutShort,
        }
    }

    pub fn trusts(self, game: &crate::saves::GameSaves) -> bool {
        match self {
            Ending::Done => true,
            Ending::CutShort => game.folder.is_none() && game.save_file == crate::saves::SRAM_FILE,
            Ending::Hung | Ending::Unknown => false,
        }
    }
}

/// What is known of how an emulator ends, for all who wait for it and the thread that reads what
/// it says: whoever learns something first, all of them end up with the same answer.
#[derive(Default)]
struct End {
    said_done: bool,
    /// RomP stopped it, as it did not stop by itself.
    killed: bool,
    /// The exit code, once the process is gone and its last words are read.
    code: Option<Option<i32>>,
}

impl End {
    fn ending(&self, code: Option<i32>) -> Ending {
        Ending::of(code, self.said_done, self.killed)
    }
}

/// An emulator that was asked to stop.
pub struct Stopping {
    child: Arc<Mutex<Child>>,
    end: Arc<Mutex<End>>,
    grace: Duration,
}

impl Stopping {
    /// Waits until the emulator is gone, killing it after the grace period.
    pub fn wait(self) -> Ending {
        // The runner's last words are read once it is gone, unless a program it left behind keeps
        // the socket open.
        const LAST_WORDS: Duration = Duration::from_secs(2);
        let deadline = Instant::now() + self.grace;
        let mut gone: Option<Instant> = None;
        loop {
            {
                let mut child = self.child.lock().unwrap();
                let mut end = self.end.lock().unwrap();
                if let Some(code) = end.code {
                    return end.ending(code);
                }
                if let Ok(Some(status)) = child.try_wait() {
                    if gone.get_or_insert_with(Instant::now).elapsed() >= LAST_WORDS {
                        return end.ending(status.code());
                    }
                } else if !end.killed && Instant::now() >= deadline {
                    tracing::warn!("the emulator did not stop in time and is stopped now");
                    end.killed = true;
                    let _ = child.kill();
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub struct Session {
    stream: UnixStream,
    pub frames: FrameReader,
    events: Receiver<SessionEvent>,
    child: Arc<Mutex<Child>>,
    end: Arc<Mutex<End>>,
}

pub fn runner_args(cfg: &SessionConfig, socket: &Path, frames: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--core".into(),
        cfg.core.clone().into_os_string(),
        "--rom".into(),
        cfg.rom.clone().into_os_string(),
        "--system-dir".into(),
        cfg.system_dir.clone().into_os_string(),
        "--save-dir".into(),
        cfg.save_dir.clone().into_os_string(),
        "--states-dir".into(),
        cfg.states_dir.clone().into_os_string(),
        "--socket".into(),
        socket.as_os_str().to_owned(),
        "--frames".into(),
        frames.into(),
    ];
    if let Some(slot) = cfg.load_slot {
        args.push("--load-slot".into());
        args.push(slot.to_string().into());
    }
    if cfg.jit {
        args.push("--jit".into());
    }
    if cfg.vulkan {
        args.push("--vulkan".into());
    }
    if cfg.install_system {
        args.push("--install-system".into());
    }
    if !cfg.auto_state {
        args.push("--no-auto-state".into());
    }
    if let Some(dir) = &cfg.disc_cache {
        args.push("--disc-cache".into());
        args.push(dir.clone().into_os_string());
    }
    if cfg.volume < 100 {
        args.push("--volume".into());
        args.push(cfg.volume.to_string().into());
    }
    for (key, value) in &cfg.options {
        args.push("--option".into());
        args.push(format!("{key}={value}").into());
    }
    args
}

impl Session {
    pub fn start(cfg: &SessionConfig) -> Result<Self> {
        let core = cfg
            .core
            .file_stem()
            .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
        tracing::info!("{}", crate::logs::game_started(&cfg.title, &core));
        let id = unique_id();
        let frames_name = format!("/romp-{id}");
        let frames = FrameReader::create(&frames_name).context("create frame buffer")?;
        let socket = std::env::temp_dir().join(format!("romp-{id}.sock"));
        let listener = UnixListener::bind(&socket).context("bind runner socket")?;
        listener.set_nonblocking(true)?;
        let mut command = Command::new(&cfg.runner);
        command
            .args(runner_args(cfg, &socket, &frames_name))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let spawned = command.spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_file(&socket);
                return Err(e).with_context(|| format!("start {}", cfg.runner.display()));
            }
        };
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let cemu = core == "cemu_libretro";
        let log_thread = spawn_log_reader(
            child.stderr.take().expect("stderr is piped"),
            tail.clone(),
            cemu,
        );
        let accepted = accept(&listener, &mut child);
        let _ = std::fs::remove_file(&socket);
        let stream = match accepted {
            Ok(s) => s,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = log_thread.join();
                let log = tail
                    .lock()
                    .unwrap()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(e.context(log));
            }
        };

        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let child = Arc::new(Mutex::new(child));
        let (tx, events) = mpsc::channel();
        let mut reader = stream.try_clone()?;
        let wait_child = child.clone();
        let title = cfg.title.clone();
        let end = Arc::new(Mutex::new(End::default()));
        let known = end.clone();
        std::thread::spawn(move || {
            while let Ok(mut msg) = wire::read_msg::<_, RunnerMsg>(&mut reader) {
                if cemu {
                    if let RunnerMsg::Exited { error: Some(error) } = &mut msg {
                        crate::cemu::redact(error);
                    }
                }
                if matches!(msg, RunnerMsg::Exited { .. }) {
                    known.lock().unwrap().said_done = true;
                }
                let _ = tx.send(SessionEvent::Runner(msg));
            }
            let code = loop {
                match wait_child.lock().unwrap().try_wait() {
                    Ok(Some(status)) => break status.code(),
                    Ok(None) => {}
                    Err(_) => break None,
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            known.lock().unwrap().code = Some(code);
            let _ = log_thread.join();
            tracing::info!("{}", crate::logs::game_ended(&title, code));
            let log_tail = tail.lock().unwrap().iter().cloned().collect();
            let _ = tx.send(SessionEvent::Ended { code, log_tail });
        });
        Ok(Self {
            stream,
            frames,
            events,
            child,
            end,
        })
    }

    pub fn send(&mut self, msg: &AppMsg) {
        if let Err(e) = wire::write_msg(&mut self.stream, msg) {
            tracing::warn!("send to runner: {e}");
        }
    }

    pub fn poll_events(&self) -> Vec<SessionEvent> {
        self.events.try_iter().collect()
    }

    pub fn stop(&mut self) -> Stopping {
        self.send(&AppMsg::Shutdown);
        Stopping {
            child: self.child.clone(),
            end: self.end.clone(),
            grace: STOP_GRACE,
        }
    }
}

fn unique_id() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{:x}{:x}{:x}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// What macOS's OpenGL prints for every shader an emulator links, hundreds of times a game,
/// about names the shader simply doesn't use.
fn is_shader_chatter(line: &str) -> bool {
    line.starts_with("WARNING: Could not find")
        && (line.ends_with("to match BindAttributeLocation request.")
            || line.ends_with("to match FragDataBinding request."))
}

fn spawn_log_reader(
    stderr: ChildStderr,
    tail: Arc<Mutex<VecDeque<String>>>,
    cemu: bool,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut raw = Vec::new();
        let mut chatter: u32 = 0;
        while matches!(reader.read_until(b'\n', &mut raw), Ok(n) if n > 0) {
            let mut line = String::from_utf8_lossy(&raw).trim_end().to_string();
            if cemu {
                crate::cemu::redact(&mut line);
            }
            raw.clear();
            if is_shader_chatter(&line) {
                chatter += 1;
                if chatter > 1 {
                    continue;
                }
            }
            tracing::info!(target: "runner", "{line}");
            let mut tail = tail.lock().unwrap();
            if tail.len() == LOG_TAIL {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        if chatter > 1 {
            tracing::info!(
                target: "runner",
                "left out {} more OpenGL shader warnings like the first",
                chatter - 1
            );
        }
    })
}

fn accept(listener: &UnixListener, child: &mut Child) -> Result<UnixStream> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
        if let Some(status) = child.try_wait()? {
            return Err(anyhow!("the emulator exited before starting ({status})"));
        }
        if Instant::now() > deadline {
            return Err(anyhow!("the emulator did not start in time"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_opengl_shader_warnings_count_as_chatter() {
        assert!(is_shader_chatter(
            "WARNING: Could not find vertex shader attribute 'rawtex4' to match BindAttributeLocation request."
        ));
        assert!(is_shader_chatter(
            "WARNING: Could not find fragment shader output 'ocol1' to match FragDataBinding request."
        ));
        assert!(!is_shader_chatter("WARNING: Could not find the game"));
        assert!(!is_shader_chatter(
            "[core L2] Suppressed popup: Warning - Failed to load Vulkan library."
        ));
    }

    fn config(runner: PathBuf) -> SessionConfig {
        SessionConfig {
            title: "Pokémon Blue".into(),
            runner,
            core: "/cores/snes9x_libretro.dylib".into(),
            rom: "/roms/Pokémon \"Blue\" (USA).gb".into(),
            system_dir: "/data/system".into(),
            save_dir: "/data/saves/7".into(),
            states_dir: "/data/saves/7".into(),
            jit: false,
            install_system: false,
            vulkan: false,
            load_slot: None,
            volume: 100,
            auto_state: true,
            disc_cache: None,
            options: Vec::new(),
        }
    }

    #[test]
    fn runner_args_preserve_unicode_paths() {
        let mut cfg = config("/bin/runner".into());
        cfg.jit = true;
        cfg.load_slot = Some(2);
        cfg.options = vec![("puae_kickstart".into(), "auto".into())];
        let args = runner_args(&cfg, Path::new("/tmp/c.sock"), "/romp-1");
        let expected: Vec<OsString> = [
            "--core",
            "/cores/snes9x_libretro.dylib",
            "--rom",
            "/roms/Pokémon \"Blue\" (USA).gb",
            "--system-dir",
            "/data/system",
            "--save-dir",
            "/data/saves/7",
            "--states-dir",
            "/data/saves/7",
            "--socket",
            "/tmp/c.sock",
            "--frames",
            "/romp-1",
            "--load-slot",
            "2",
            "--jit",
            "--option",
            "puae_kickstart=auto",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        assert_eq!(args, expected);
    }

    #[test]
    fn states_dir_is_passed_to_the_runner() {
        let mut cfg = config("/bin/runner".into());
        cfg.states_dir = "/data/saves/7/swanstation".into();
        let args = runner_args(&cfg, Path::new("/tmp/c.sock"), "/romp-1");
        let at = args.iter().position(|a| a == "--states-dir").unwrap();
        assert_eq!(args[at + 1], OsString::from("/data/saves/7/swanstation"));
    }

    #[test]
    fn only_a_run_that_installs_a_system_tells_the_runner_so() {
        let mut cfg = config("/bin/runner".into());
        let asks = |cfg: &SessionConfig| {
            runner_args(cfg, Path::new("/tmp/c.sock"), "/romp-1")
                .iter()
                .any(|a| a == "--install-system")
        };
        assert!(!asks(&cfg));
        cfg.install_system = true;
        assert!(asks(&cfg));
    }

    #[test]
    fn a_kept_disc_folder_is_passed_to_the_runner_only_when_there_is_one() {
        let mut cfg = config("/bin/runner".into());
        let kept = |cfg: &SessionConfig| {
            let args = runner_args(cfg, Path::new("/tmp/c.sock"), "/romp-1");
            args.iter()
                .position(|a| a == "--disc-cache")
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(kept(&cfg), None);
        cfg.disc_cache = Some("/data/unpacked/7".into());
        assert_eq!(kept(&cfg), Some("/data/unpacked/7".into()));
    }

    #[test]
    fn automatic_saves_can_be_turned_off() {
        let mut cfg = config("/bin/runner".into());
        let has_flag = |cfg: &SessionConfig| {
            runner_args(cfg, Path::new("/tmp/c.sock"), "/romp-1")
                .iter()
                .any(|a| a == "--no-auto-state")
        };
        assert!(!has_flag(&cfg));
        cfg.auto_state = false;
        assert!(has_flag(&cfg));
    }

    #[test]
    fn lowered_volume_is_passed_to_the_runner() {
        let mut cfg = config("/bin/runner".into());
        let volume = |cfg: &SessionConfig| {
            let args = runner_args(cfg, Path::new("/tmp/c.sock"), "/romp-1");
            args.iter()
                .position(|a| a == "--volume")
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(volume(&cfg), None);
        cfg.volume = 40;
        assert_eq!(volume(&cfg), Some("40".into()));
    }

    #[cfg(unix)]
    #[test]
    fn start_reports_runner_stderr_when_runner_exits_early() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-runner");
        std::fs::write(&script, "#!/bin/sh\necho 'core exploded' >&2\nexit 3\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = Session::start(&config(script))
            .err()
            .expect("start should fail");
        let text = format!("{err:#}");
        assert!(text.contains("core exploded"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn log_survives_non_utf8_stderr_lines() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-runner");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'title \\377\\376\\n' >&2\necho 'still logging' >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = Session::start(&config(script)).err().unwrap();
        let text = format!("{err:#}");
        assert!(text.contains("still logging"), "{text}");
    }

    #[test]
    fn start_fails_cleanly_for_missing_runner() {
        let err = Session::start(&config("/nonexistent/romp-runner".into()))
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("/nonexistent/romp-runner"));
    }

    #[test]
    fn only_a_save_known_to_be_whole_is_trusted() {
        use Ending::*;
        let cases = [
            (Some(0), true, false, Done),
            (Some(1), true, false, Done),
            (Some(0), true, true, Done),
            (
                Some(romp_proto::msg::EXIT_UNLOADING),
                false,
                false,
                CutShort,
            ),
            (Some(EXIT_SAVING), false, false, Hung),
            (None, false, true, Hung),
            (Some(1), false, true, Hung),
            (None, false, false, CutShort),
            (Some(0), false, false, CutShort),
        ];
        for (code, said_done, killed, ending) in cases {
            assert_eq!(
                Ending::of(code, said_done, killed),
                ending,
                "{code:?} {said_done} {killed}"
            );
        }
        assert_eq!(Ending::of_program(Some(0)), Done);
        assert_eq!(Ending::of_program(Some(1)), Done);
        assert_eq!(Ending::of_program(None), CutShort);
        assert_eq!(Ending::of_program(Some(-1_073_741_819)), CutShort);
    }

    /// Not a test by itself: the emulator the tests below start, which is this program again.
    #[cfg(unix)]
    #[test]
    fn stand_in_runner() {
        let (Ok(socket), Ok(mode)) = (
            std::env::var("ROMP_TEST_SOCKET"),
            std::env::var("ROMP_TEST_MODE"),
        ) else {
            return;
        };
        let save = std::env::var("ROMP_TEST_SAVE").unwrap();
        let mut stream = UnixStream::connect(&socket).unwrap();
        while !matches!(wire::read_msg(&mut stream).unwrap(), AppMsg::Shutdown) {}
        std::fs::write(&save, b"half").unwrap();
        match mode.as_str() {
            "hangs" => std::thread::sleep(Duration::from_secs(60)),
            "crashes" => std::process::abort(),
            "gives up" => std::process::exit(EXIT_SAVING),
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(400));
        wire::write_msg(&mut stream, &RunnerMsg::Exited { error: None }).unwrap();
        if mode == "leaves a program behind" {
            let held = std::os::fd::OwnedFd::from(stream.try_clone().unwrap());
            let left = Command::new("sh")
                .args(["-c", "sleep 6 &"])
                .stdout(held)
                .status();
            assert!(left.unwrap().success());
        }
        // What an emulator writes as it unloads comes after its last message.
        std::thread::sleep(Duration::from_millis(400));
        std::fs::write(&save, b"whole").unwrap();
        std::process::exit(0);
    }

    /// A script that starts `stand_in_runner`, and the save it writes.
    #[cfg(unix)]
    fn stand_in(dir: &Path, mode: &str) -> (PathBuf, PathBuf) {
        let (script, save) = (dir.join("runner"), dir.join("save"));
        let text = format!(
            "#!/bin/sh\nwhile [ \"$1\" != --socket ]; do shift; done\n\
             ROMP_TEST_SOCKET=\"$2\" ROMP_TEST_MODE='{mode}' ROMP_TEST_SAVE='{}' \
             exec '{}' --exact session::tests::stand_in_runner\n",
            save.display(),
            std::env::current_exe().unwrap().display()
        );
        // Written by another program: a test that starts one while this process has the script open
        // to write would hold it open too, and it could not be run.
        let written = Command::new("sh")
            .args(["-c", "printf %s \"$1\" >\"$2\" && chmod +x \"$2\"", "sh"])
            .args([text.as_ref(), script.as_os_str()])
            .status();
        assert!(written.unwrap().success());
        (script, save)
    }

    /// As when RomP quits while a closed game is still finishing.
    #[cfg(unix)]
    #[test]
    fn two_who_wait_for_a_hung_emulator_both_learn_it_was_killed() {
        let dir = tempfile::tempdir().unwrap();
        let (script, _) = stand_in(dir.path(), "hangs");
        let mut session = Session::start(&config(script)).unwrap();
        let first = session.stop();
        let first = std::thread::spawn(move || first.wait());
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(session.stop().wait(), Ending::Hung);
        assert_eq!(first.join().unwrap(), Ending::Hung);
    }

    #[cfg(unix)]
    #[test]
    fn stopping_waits_until_the_emulator_is_gone_and_its_save_written() {
        for (mode, ending, saved) in [
            ("finishes", Ending::Done, "whole"),
            ("hangs", Ending::Hung, "half"),
            ("crashes", Ending::CutShort, "half"),
            ("gives up", Ending::Hung, "half"),
            ("leaves a program behind", Ending::Done, "whole"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (script, save) = stand_in(dir.path(), mode);
            let mut session = Session::start(&config(script)).unwrap();
            let asked = Instant::now();
            let stopping = session.stop();
            assert!(
                asked.elapsed() < Duration::from_millis(300),
                "the window waits"
            );
            let child = stopping.child.clone();
            assert_eq!(stopping.wait(), ending, "{mode}");
            assert!(
                matches!(child.lock().unwrap().try_wait(), Ok(Some(_))),
                "{mode}"
            );
            assert_eq!(std::fs::read_to_string(&save).unwrap(), saved, "{mode}");
            let killed = asked.elapsed() >= STOP_GRACE;
            assert_eq!(killed, mode == "hangs", "{mode}: {:?}", asked.elapsed());
        }
    }
}
