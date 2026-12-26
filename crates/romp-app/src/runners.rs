//! Programs the player names to start a platform's games, in `runners.toml` beside RomP's
//! data, and native ports that name their own program in a `romp-port.toml`.
use crate::external::Spawn;
use crate::title_saves::Folder;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

pub const CONFIG: &str = "runners.toml";
pub const MANIFEST: &str = "romp-port.toml";
/// Platforms whose games are programs of their own, started by a `romp-port.toml`.
pub const NATIVE: [&str; 6] = ["ports", "win", "pc", "windows", "linux", "mac"];
const MANIFEST_DEPTH: usize = 3;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    platform: BTreeMap<String, Runner>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runner {
    name: Option<String>,
    exe: Exe,
    #[serde(default = "rom_only")]
    args: Vec<String>,
    cwd: Option<String>,
    #[serde(default, alias = "save_path")]
    saves: Paths,
    /// Unpacks a downloaded zip or 7z first; `{rom}` is then the unpacked folder.
    #[serde(default)]
    pub unpack: bool,
}

fn rom_only() -> Vec<String> {
    vec!["{rom}".into()]
}

/// A native port's own `romp-port.toml`. Its paths are inside the folder it is in.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    name: Option<String>,
    exe: Exe,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    #[serde(default)]
    saves: Paths,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Exe {
    Everywhere(String),
    PerSystem {
        windows: Option<String>,
        linux: Option<String>,
        macos: Option<String>,
        default: Option<String>,
    },
}

impl Exe {
    fn here(&self) -> Option<&str> {
        match self {
            Exe::Everywhere(exe) => Some(exe),
            Exe::PerSystem {
                windows,
                linux,
                macos,
                default,
            } => {
                let own = if cfg!(windows) {
                    windows
                } else if cfg!(target_os = "macos") {
                    macos
                } else {
                    linux
                };
                own.as_deref().or(default.as_deref())
            }
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(untagged)]
enum Paths {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl Paths {
    fn list(&self) -> &[String] {
        match self {
            Paths::None => &[],
            Paths::One(one) => std::slice::from_ref(one),
            Paths::Many(many) => many,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Choice {
    Runner { platform: String, runner: Runner },
    Port { manifest: PathBuf, port: Port },
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// The player's runners, read each time so an edit applies to the next game started. A
    /// file that doesn't parse runs nothing, and says why in the log.
    pub fn load(data_dir: &Path) -> Config {
        let path = data_dir.join(CONFIG);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Config::default();
        };
        Config::parse(&text).unwrap_or_else(|e| {
            tracing::warn!("{} is not used: {e}", path.display());
            Config::default()
        })
    }

    pub fn runner(&self, platform: &str) -> Option<&Runner> {
        self.platform.get(platform)
    }
}

pub fn plays(config: &Config, platform: &str) -> bool {
    config.runner(platform).is_some() || NATIVE.contains(&platform)
}

pub fn unpacks(config: &Config, platform: &str) -> bool {
    config
        .runner(platform)
        .map_or(NATIVE.contains(&platform), |r| r.unpack)
}

pub fn choose(config: &Config, platform: &str, rom: Option<&Path>) -> Option<Choice> {
    if let Some(runner) = config.runner(platform) {
        return Some(Choice::Runner {
            platform: platform.to_string(),
            runner: runner.clone(),
        });
    }
    // Only a native platform's games are looked through: a game played from RomM's library
    // folder sits beside every other game of its platform.
    if !NATIVE.contains(&platform) {
        return None;
    }
    port(rom?).unwrap_or_else(|e| {
        tracing::warn!("{e}");
        None
    })
}

pub fn port(rom: &Path) -> Result<Option<Choice>, String> {
    let Some(manifest) = find_manifest(rom) else {
        return Ok(None);
    };
    let port = std::fs::read_to_string(&manifest)
        .map_err(|e| e.to_string())
        .and_then(|text| toml::from_str::<Port>(&text).map_err(|e| e.to_string()));
    let port = port.map_err(|e| format!("Could not read {}: {e}", manifest.display()))?;
    Ok(Some(Choice::Port { manifest, port }))
}

/// The `romp-port.toml` nearest the top of a game's folder, a few folders deep at most.
pub fn find_manifest(rom: &Path) -> Option<PathBuf> {
    if rom.file_name().is_some_and(|n| n == MANIFEST) {
        return Some(rom.to_path_buf());
    }
    let top = if rom.is_dir() { rom } else { rom.parent()? };
    let mut level = vec![top.to_path_buf()];
    for _ in 0..=MANIFEST_DEPTH {
        let mut found: Vec<PathBuf> = level
            .iter()
            .map(|dir| dir.join(MANIFEST))
            .filter(|p| p.is_file())
            .collect();
        found.sort();
        if let Some(found) = found.into_iter().next() {
            return Some(found);
        }
        level = level
            .iter()
            .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
    }
    None
}

pub struct Vars<'a> {
    pub rom: &'a Path,
    pub save_dir: &'a Path,
    pub rom_id: i64,
}

impl Vars<'_> {
    fn rom_dir(&self) -> &Path {
        if self.rom.is_dir() {
            self.rom
        } else {
            self.rom.parent().unwrap_or(self.rom)
        }
    }

    /// The ID a dump's name carries in brackets: a Switch title ID or a PlayStation serial,
    /// such as `[CUSA00552]`; else RomM's ID for the game.
    pub fn game_id(&self) -> String {
        let name = self
            .rom
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        crate::lichii::title_id(&name)
            .or_else(|| serial(&name))
            .unwrap_or_else(|| self.rom_id.to_string())
    }

    fn expand(&self, text: &str, exe_dir: &Path) -> String {
        text.replace("{rom_dir}", &self.rom_dir().to_string_lossy())
            .replace("{rom}", &self.rom.to_string_lossy())
            .replace("{save_dir}", &self.save_dir.to_string_lossy())
            .replace("{game_id}", &self.game_id())
            .replace("{exe_dir}", &exe_dir.to_string_lossy())
    }
}

fn serial(name: &str) -> Option<String> {
    name.split('[')
        .skip(1)
        .filter_map(|part| part.split_once(']').map(|(id, _)| id.replace('-', "")))
        .find(|id| {
            id.len() == 9
                && id[..4].bytes().all(|b| b.is_ascii_uppercase())
                && id[4..].bytes().all(|b| b.is_ascii_digit())
        })
}

fn inside(rel: &str) -> Option<PathBuf> {
    let path = Path::new(rel);
    (!rel.is_empty() && path.components().all(|c| matches!(c, Component::Normal(_))))
        .then(|| path.to_path_buf())
}

#[derive(Debug)]
pub struct Plan {
    pub name: String,
    /// Names the saves on RomM, so another runner's are never taken for these.
    pub emulator: String,
    pub spawn: Spawn,
    pub saves: Option<Folder>,
}

pub fn plan(choice: &Choice, vars: &Vars) -> Result<Plan, String> {
    match choice {
        Choice::Runner { platform, runner } => runner_plan(platform, runner, vars),
        Choice::Port { manifest, port } => port_plan(manifest, port, vars),
    }
}

fn label(name: Option<&str>, exe: &Path) -> String {
    name.map(String::from).unwrap_or_else(|| {
        exe.file_stem()
            .map_or_else(|| "the game".into(), |s| s.to_string_lossy().into_owned())
    })
}

fn emulator_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let clean = clean.trim_matches('-');
    if clean.is_empty() {
        "port".into()
    } else {
        clean.into()
    }
}

fn runner_plan(platform: &str, runner: &Runner, vars: &Vars) -> Result<Plan, String> {
    let no_exe = || {
        tr::tr!(
            "runners.toml names no program for {platform} on this computer",
            platform
        )
    };
    let exe = PathBuf::from(runner.exe.here().ok_or_else(no_exe)?);
    let exe_dir = exe.parent().unwrap_or(Path::new("")).to_path_buf();
    let exe = PathBuf::from(vars.expand(&exe.to_string_lossy(), &exe_dir));
    // A bare name such as `flatpak` is looked up on PATH when it starts.
    let on_path = exe.components().count() == 1;
    if !on_path && !exe.is_file() {
        let path = exe.display().to_string();
        return Err(tr::tr!(
            "The program runners.toml names, {path}, is not there",
            path
        ));
    }
    let name = label(runner.name.as_deref(), &exe);
    let mut spawn = Spawn::new(&exe);
    spawn.args = runner
        .args
        .iter()
        .map(|a| vars.expand(a, &exe_dir).into())
        .collect();
    spawn.cwd = match &runner.cwd {
        Some(cwd) => Some(PathBuf::from(vars.expand(cwd, &exe_dir))),
        None if on_path => None,
        None => Some(exe_dir.clone()),
    };
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for save in runner.saves.list() {
        let expanded = vars.expand(save, &exe_dir);
        let (key, path) = match inside(&expanded) {
            Some(rel) => (
                rel.to_string_lossy().replace('\\', "/"),
                vars.rom_dir().join(rel),
            ),
            None => {
                let path = PathBuf::from(&expanded);
                if !path.is_absolute() {
                    return Err(tr::tr!(
                        "runners.toml has a save path RomP can't use: {expanded}",
                        expanded
                    ));
                }
                let key = path
                    .file_name()
                    .map_or_else(|| "save".into(), |n| n.to_string_lossy().into_owned());
                (key, path)
            }
        };
        let mut unique = key.clone();
        let mut n = 2;
        while entries.iter().any(|(k, _)| *k == unique) {
            unique = format!("{key}-{n}");
            n += 1;
        }
        entries.push((unique, path));
    }
    Ok(Plan {
        emulator: format!("{}-{}", emulator_name(platform), emulator_name(&name)),
        name,
        spawn,
        saves: Folder::new(entries),
    })
}

fn bad_port_path(what: &str) -> String {
    tr::tr!(
        "{name} names a path outside its folder: {what}",
        name = MANIFEST,
        what
    )
}

fn port_plan(manifest: &Path, port: &Port, vars: &Vars) -> Result<Plan, String> {
    let dir = manifest.parent().unwrap_or(Path::new(""));
    let exe = port
        .exe
        .here()
        .ok_or_else(|| tr::tr!("{name} names no program for this computer", name = MANIFEST))?;
    let exe = dir.join(inside(exe).ok_or_else(|| bad_port_path(exe))?);
    if !exe.is_file() {
        let path = exe.display().to_string();
        return Err(tr::tr!(
            "The program {name} names, {path}, is not there",
            name = MANIFEST,
            path
        ));
    }
    make_executable(&exe);
    let name = label(port.name.as_deref(), &exe);
    let mut spawn = Spawn::new(&exe);
    spawn.args = port
        .args
        .iter()
        .map(|a| vars.expand(a, dir).into())
        .collect();
    spawn.cwd = Some(match &port.cwd {
        Some(cwd) => dir.join(inside(cwd).ok_or_else(|| bad_port_path(cwd))?),
        None => dir.to_path_buf(),
    });
    let (emulator, saves) = port_saves(manifest, port)?;
    Ok(Plan {
        emulator,
        name,
        spawn,
        saves,
    })
}

pub fn port_saves(manifest: &Path, port: &Port) -> Result<(String, Option<Folder>), String> {
    let dir = manifest.parent().unwrap_or(Path::new(""));
    // A save path from a downloaded game is only ever inside the game's folder: a sync
    // replaces what is there.
    let mut declared: Vec<PathBuf> = Vec::new();
    let entries = port
        .saves
        .list()
        .iter()
        .map(|save| {
            let rel = inside(save).ok_or_else(|| bad_port_path(save))?;
            if rel.components().next().is_some_and(|p| {
                p.as_os_str()
                    .as_encoded_bytes()
                    .eq_ignore_ascii_case(b".romp-player")
            }) {
                return Err(bad_port_path(save));
            }
            let name = rel.to_string_lossy().replace('\\', "/");
            let key = PathBuf::from(name.to_lowercase());
            if declared
                .iter()
                .any(|other| key.starts_with(other) || other.starts_with(&key))
            {
                return Err(tr::tr!(
                    "Save paths in romp-port.toml overlap at {save}.",
                    save
                ));
            }
            declared.push(key);
            Ok((name, dir.join(rel)))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let name = label(
        port.name.as_deref(),
        Path::new(port.exe.here().unwrap_or("port")),
    );
    let saves = if entries.is_empty() {
        None
    } else {
        Some(Folder::port(dir, entries).ok_or_else(|| bad_port_path("saves"))?)
    };
    Ok((emulator_name(&name), saves))
}

/// A zip keeps no Unix permissions, so a port's program may come out unable to run.
fn make_executable(exe: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = exe.metadata() {
            let mode = meta.permissions().mode();
            if mode & 0o111 == 0 {
                let _ =
                    std::fs::set_permissions(exe, std::fs::Permissions::from_mode(mode | 0o755));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = exe;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &Path, body: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn args(plan: &Plan) -> Vec<String> {
        plan.spawn
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn runners_toml_maps_platforms_to_programs() {
        let config = Config::parse(
            r#"
            [platform.ps4]
            name = "shadPS4"
            exe = "C:/Emu/shadPS4.exe"
            args = ["-g", "{rom}"]
            save_path = "{save_dir}/user/savedata/{game_id}"

            [platform.switch]
            exe = { windows = "C:/Emu/eden.exe", linux = "/opt/eden", default = "eden" }
            saves = ["saves", "/abs/{game_id}"]
            unpack = true
            "#,
        )
        .unwrap();
        assert!(plays(&config, "ps4"));
        assert!(
            plays(&config, "ports"),
            "native ports play without a runner"
        );
        assert!(!plays(&config, "snes"));
        assert!(unpacks(&config, "switch"));
        assert!(!unpacks(&config, "ps4"));
        assert!(unpacks(&config, "win"));
        let ps4 = config.runner("ps4").unwrap();
        assert_eq!(ps4.saves.list(), ["{save_dir}/user/savedata/{game_id}"]);
        assert!(Config::parse("[platform.ps4]\nexe = 'x'\nmystery = 1").is_err());
        assert!(matches!(
            choose(&config, "ps4", None),
            Some(Choice::Runner { .. })
        ));
        assert!(choose(&config, "ports", None).is_none());
    }

    #[test]
    fn a_runner_fills_in_its_placeholders_and_finds_its_saves() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("emu/shadPS4.exe");
        put(&exe, b"exe");
        let rom = dir.path().join("roms/ps4/7/Bloodborne [CUSA-00900].pkg");
        put(&rom, b"pkg");
        let save_dir = dir.path().join("saves/7");
        let text = format!(
            "[platform.ps4]\nexe = '{}'\nargs = ['-g', '{{rom}}', '--id={{game_id}}']\nsaves = ['{{save_dir}}/{{game_id}}', 'local', '{{save_dir}}/{{game_id}}']\n",
            exe.display()
        );
        let config = Config::parse(&text).unwrap();
        let choice = choose(&config, "ps4", Some(&rom)).unwrap();
        let vars = Vars {
            rom: &rom,
            save_dir: &save_dir,
            rom_id: 7,
        };
        let plan = plan(&choice, &vars).unwrap();
        assert_eq!(plan.name, "shadPS4");
        assert_eq!(plan.emulator, "ps4-shadps4");
        assert_eq!(
            args(&plan),
            ["-g", &rom.to_string_lossy(), "--id=CUSA00900"]
        );
        assert_eq!(plan.spawn.cwd.as_deref(), Some(exe.parent().unwrap()));
        let expected = Folder::new(vec![
            ("CUSA00900".into(), save_dir.join("CUSA00900")),
            ("local".into(), rom.parent().unwrap().join("local")),
            ("CUSA00900-2".into(), save_dir.join("CUSA00900")),
        ])
        .unwrap();
        assert_eq!(plan.saves, Some(expected));

        let missing = Config::parse("[platform.ps4]\nexe = '/nowhere/emu'").unwrap();
        let choice = choose(&missing, "ps4", Some(&rom)).unwrap();
        assert!(plan_err(&choice, &vars).contains("/nowhere/emu"));
    }

    fn plan_err(choice: &Choice, vars: &Vars) -> String {
        plan(choice, vars).unwrap_err()
    }

    #[test]
    fn game_ids_come_from_the_name_or_romm() {
        let vars = |rom: &'static str| Vars {
            rom: Path::new(rom),
            save_dir: Path::new("/s"),
            rom_id: 42,
        };
        assert_eq!(
            vars("/r/Zelda [0100ABCD12345000].nsp").game_id(),
            "0100ABCD12345000"
        );
        assert_eq!(vars("/r/Game [CUSA12345].pkg").game_id(), "CUSA12345");
        assert_eq!(vars("/r/Game (USA).pkg").game_id(), "42");
    }

    #[test]
    fn a_port_starts_from_its_manifest_and_syncs_its_own_saves() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("roms/ports/9/Ship of Harkinian");
        put(&game.join("soh.exe"), b"exe");
        put(&game.join("soh.appimage"), b"elf");
        put(
            &game.join(MANIFEST),
            br#"
            name = "Ship of Harkinian"
            exe = { windows = "soh.exe", linux = "soh.appimage", macos = "soh.app/Contents/MacOS/soh" }
            args = ["--fullscreen"]
            saves = ["Save", "shipofharkinian.json"]
            "#,
        );
        let config = Config::default();
        let choice = choose(&config, "ports", Some(&dir.path().join("roms/ports/9"))).unwrap();
        let Choice::Port { manifest, .. } = &choice else {
            panic!("a port")
        };
        assert_eq!(*manifest, game.join(MANIFEST));
        let vars = Vars {
            rom: &game,
            save_dir: Path::new("/s"),
            rom_id: 9,
        };
        if cfg!(target_os = "macos") {
            return;
        }
        let plan = plan(&choice, &vars).unwrap();
        assert_eq!(plan.name, "Ship of Harkinian");
        assert_eq!(plan.emulator, "ship-of-harkinian");
        assert_eq!(args(&plan), ["--fullscreen"]);
        assert_eq!(plan.spawn.cwd.as_deref(), Some(game.as_path()));
        let exe = if cfg!(windows) {
            "soh.exe"
        } else {
            "soh.appimage"
        };
        assert_eq!(plan.spawn.program, game.join(exe));
        assert_eq!(
            plan.saves,
            Folder::port(
                &game,
                vec![
                    ("Save".into(), game.join("Save")),
                    (
                        "shipofharkinian.json".into(),
                        game.join("shipofharkinian.json")
                    ),
                ]
            )
        );
    }

    #[test]
    fn a_port_can_never_reach_outside_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        put(&dir.path().join("game.exe"), b"exe");
        let vars = Vars {
            rom: dir.path(),
            save_dir: Path::new("/s"),
            rom_id: 1,
        };
        for manifest in [
            "exe = 'game.exe'\nsaves = ['../../Documents']",
            "exe = 'game.exe'\nsaves = ['/home/me']",
            "exe = '../game.exe'",
            "exe = 'game.exe'\ncwd = '..'",
        ] {
            put(&dir.path().join(MANIFEST), manifest.as_bytes());
            let choice = choose(&Config::default(), "ports", Some(dir.path())).unwrap();
            assert!(plan(&choice, &vars).is_err(), "{manifest}");
        }
    }

    #[test]
    fn the_shallowest_manifest_wins_and_a_broken_one_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        put(&dir.path().join("a/b/romp-port.toml"), b"exe = 'deep'");
        put(&dir.path().join("z/romp-port.toml"), b"exe = 'shallow'");
        assert_eq!(
            find_manifest(dir.path()),
            Some(dir.path().join("z/romp-port.toml"))
        );
        put(&dir.path().join("romp-port.toml"), b"exe = [broken");
        assert!(choose(&Config::default(), "ports", Some(dir.path())).is_none());
        assert_eq!(
            find_manifest(&dir.path().join("a/b/x.bin")),
            Some(dir.path().join("a/b/romp-port.toml"))
        );
    }

    #[test]
    fn a_bare_program_name_starts_from_path_and_other_platforms_keep_their_emulator() {
        let dir = tempfile::tempdir().unwrap();
        put(&dir.path().join("game.exe"), b"exe");
        put(&dir.path().join(MANIFEST), b"exe = 'game.exe'");
        assert!(
            choose(&Config::default(), "snes", Some(dir.path())).is_none(),
            "a manifest only counts on a native platform"
        );
        let config = Config::parse("[platform.psx]\nexe = 'duckstation'\n").unwrap();
        let choice = choose(&config, "psx", Some(&dir.path().join("game.exe"))).unwrap();
        let vars = Vars {
            rom: dir.path(),
            save_dir: Path::new("/s"),
            rom_id: 1,
        };
        let plan = plan(&choice, &vars).unwrap();
        assert_eq!(plan.spawn.program, Path::new("duckstation"));
        assert_eq!(plan.spawn.cwd, None);
        assert_eq!(plan.saves, None);
    }

    #[test]
    fn a_runners_file_that_does_not_parse_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Config::load(dir.path()).platform.is_empty());
        std::fs::write(dir.path().join(CONFIG), "[platform.ps4\n").unwrap();
        assert!(Config::load(dir.path()).platform.is_empty());
        std::fs::write(dir.path().join(CONFIG), "[platform.ps4]\nexe = 'x'\n").unwrap();
        assert!(Config::load(dir.path()).runner("ps4").is_some());
    }
}
