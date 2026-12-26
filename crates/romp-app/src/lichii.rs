//! Lichii plays Switch and Switch 2 games as its own program, with RomP's own copy of its data.
use crate::external::{Asset, Emulator, Spawn};
use crate::title_saves::Folder;
use std::io;
use std::path::{Path, PathBuf};

pub const NAME: &str = "Lichii";
pub const PLATFORMS: [&str; 2] = ["switch", "switch-2"];
/// RomM keeps one firmware folder for both consoles, under `switch`.
pub const BIOS_PLATFORM: &str = "switch";
pub const BIOS_DIR: &str = "switch";
const RELEASES: &str = "https://api.github.com/repos/zortos293/Lichii/releases/tags/nightly";
pub const KEYS: &str = "prod.keys";
pub const FIRMWARE: &str = "the Switch firmware (a Firmware zip of .nca files)";
const FIRMWARE_MARK: &str = ".romp-firmware";
const PROFILES: &str = "nand/system/save/8000000000000010/su/avators/profiles.dat";
const PROFILES_SIZE: usize = 0x650;
const USER_SIZE: usize = 0xC8;
const SAVES: &str = "nand/user/save/0000000000000000";
const BOOT_EXTENSIONS: [&str; 7] = ["nsp", "xci", "nsz", "xcz", "nca", "nro", "nup"];
/// RomM's folders for the files that sit beside a Switch game and never start it.
const ADD_ON_FOLDERS: [&str; 7] = [
    "update", "updates", "patch", "patches", "dlc", "mod", "mods",
];
const CONTENT_FOLDERS: [&str; 5] = ["update", "updates", "patch", "patches", "dlc"];

/// Settings RomP starts Lichii with until the player changes them: (section, key, value).
const DEFAULTS: [(&str, &str, &str); 6] = [
    ("Renderer", "gpu_accuracy", "0"),
    ("Renderer", "use_asynchronous_shaders", "true"),
    ("Renderer", "async_presentation", "true"),
    ("Renderer", "nvdec_emulation", "2"),
    ("System", "use_docked_mode", "1"),
    ("Core", "memory_layout_mode", "2"),
];

/// Lichii's own first-run prompts and updater stay out of the way: RomP updates it, and
/// closes it by closing the game.
const UI_DEFAULTS: [(&str, &str, &str); 3] = [
    ("UI", "firstStart", "false"),
    ("UI", "check_for_updates", "false"),
    ("UI", "confirmStop", "2"),
];

pub fn plays(platform_slug: &str) -> bool {
    PLATFORMS.contains(&platform_slug)
}

fn asset_name() -> Option<&'static str> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some("lichii-windows-x86_64-pgo.zip")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("lichii-linux-x86_64-pgo.AppImage")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("lichii-linux-aarch64.AppImage")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("lichii-macos-arm64.zip")
    } else {
        None
    }
}

/// Lichii publishes a rolling build under the `nightly` tag rather than as the latest release.
pub fn releases() -> Option<&'static str> {
    asset_name().map(|_| RELEASES)
}

fn release_asset(assets: &[Asset]) -> Option<&Asset> {
    let wanted = asset_name()?;
    assets.iter().find(|a| a.name == wanted)
}

fn exe_in(dir: &Path, asset: &str) -> PathBuf {
    if cfg!(target_os = "macos") {
        dir.join("lichii.app/Contents/MacOS/lichii")
    } else if cfg!(windows) {
        dir.join("lichii.exe")
    } else {
        dir.join(asset)
    }
}

pub fn emulator(dir: PathBuf) -> Emulator {
    Emulator {
        name: NAME,
        dir,
        pick: release_asset,
        exe_in,
    }
}

/// Lichii's settings, keys, firmware and saves, apart from any Lichii installed outside RomP.
/// It is kept beside the builds rather than in one, as each update replaces the build folder.
pub struct Home(pub PathBuf);

impl Home {
    /// Windows Lichii takes its data folder from `EDEN_APPDATA_ROAMING`; elsewhere it uses a
    /// `user` folder in the folder it starts in.
    pub fn user(&self) -> PathBuf {
        if cfg!(windows) {
            self.0.join("lichii")
        } else {
            self.0.join("user")
        }
    }

    fn keys_dir(&self) -> PathBuf {
        self.user().join("keys")
    }

    fn registered(&self) -> PathBuf {
        self.user().join("nand/system/Contents/registered")
    }

    fn config(&self) -> PathBuf {
        self.user().join("config/qt-config.ini")
    }

    fn title_config(&self, title_id: &str) -> PathBuf {
        self.user()
            .join("config/custom")
            .join(format!("{title_id}.ini"))
    }

    fn mods_dir(&self, title_id: &str) -> PathBuf {
        self.user().join("load").join(title_id)
    }

    pub fn spawn(&self, exe: &Path, rom: &Path, fullscreen: bool) -> Spawn {
        let mut spawn = Spawn::new(exe);
        if cfg!(windows) {
            spawn.env.push((
                "EDEN_APPDATA_ROAMING".into(),
                self.0.clone().into_os_string(),
            ));
        } else {
            spawn.cwd = Some(self.0.clone());
        }
        if fullscreen {
            spawn.args.push("-f".into());
        }
        spawn.args.push("-g".into());
        spawn.args.push(rom.into());
        spawn
    }

    pub fn install_bios(&self, bios: &Path) -> io::Result<()> {
        std::fs::create_dir_all(self.user())?;
        for name in [KEYS, "title.keys"] {
            let Some(from) = find_file(bios, |n| n.eq_ignore_ascii_case(name)) else {
                continue;
            };
            let to = self.keys_dir().join(name);
            let bytes = std::fs::read(&from)?;
            if std::fs::read(&to).ok().as_deref() != Some(bytes.as_slice()) {
                crate::saves::replace_file(&to, &bytes)?;
            }
        }
        match find_firmware(bios) {
            Some(zip) => self.install_firmware(&zip),
            None => Ok(()),
        }
    }

    /// The firmware zip's name and size mark what is unpacked, so the same zip is unpacked once.
    fn install_firmware(&self, zip: &Path) -> io::Result<()> {
        let name = zip.file_name().map(|n| n.to_string_lossy().into_owned());
        let mark = format!("{}\n{}\n", name.unwrap_or_default(), zip.metadata()?.len());
        let registered = self.registered();
        if std::fs::read_to_string(registered.join(FIRMWARE_MARK)).ok() == Some(mark.clone()) {
            return Ok(());
        }
        let stage = romp_unpack::Stage::new(&registered)?;
        let unpacked = unpack(zip, stage.path(), |name| {
            let file = Path::new(name).file_name()?;
            has_extension(Path::new(file), "nca").then(|| file.into())
        })?;
        if unpacked.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the firmware zip has no .nca files",
            ));
        }
        romp_unpack::write(&stage.path().join(FIRMWARE_MARK), mark.as_bytes())?;
        stage.publish()
    }

    pub fn missing(&self) -> Vec<String> {
        let mut missing = Vec::new();
        if !self.keys_dir().join(KEYS).is_file() {
            missing.push(KEYS.to_string());
        }
        if find_file(&self.registered(), |n| {
            n.to_ascii_lowercase().ends_with(".nca")
        })
        .is_none()
        {
            missing.push(FIRMWARE.to_string());
        }
        missing
    }

    pub fn profile(&self) -> Option<String> {
        let bytes = std::fs::read(self.user().join(PROFILES)).ok()?;
        if bytes.len() < PROFILES_SIZE {
            return None;
        }
        (0..8).find_map(|i| {
            let at = 0x10 + i * USER_SIZE;
            let uuid: [u8; 16] = bytes[at..at + 16].try_into().ok()?;
            (uuid != [0; 16]).then(|| profile_dir(uuid))
        })
    }

    /// Lichii's profile, made before its first start when there is none yet, so that a save
    /// from RomM has a place to go before Lichii has ever run.
    pub fn ensure_profile(&self, now: std::time::SystemTime) -> io::Result<String> {
        if let Some(profile) = self.profile() {
            return Ok(profile);
        }
        let mut uuid = [0u8; 16];
        getrandom::fill(&mut uuid).expect("system random numbers");
        uuid[0] |= 1;
        let path = self.user().join(PROFILES);
        crate::saves::replace_file(&path, &profiles_dat(uuid, now))?;
        Ok(profile_dir(uuid))
    }

    pub fn save_root(&self) -> PathBuf {
        self.user().join(SAVES)
    }

    pub fn saves_dir(&self, title_id: &str) -> Option<PathBuf> {
        Some(self.save_root().join(self.profile()?).join(title_id))
    }

    pub fn save_folder(&self, title_id: &str) -> Option<Folder> {
        Folder::new(vec![(title_id.to_string(), self.saves_dir(title_id)?)])
    }

    pub fn configure(&self, title_id: Option<&str>, content: &[PathBuf]) -> io::Result<()> {
        let path = self.config();
        let mut ini = Ini::parse(&std::fs::read_to_string(&path).unwrap_or_default());
        for (section, key, value) in DEFAULTS.into_iter().chain(UI_DEFAULTS) {
            ini.seed(section, key, value, false);
        }
        ini.remove_where("UI", |key| {
            key.starts_with("Paths\\external_content_dirs\\")
        });
        for (i, dir) in content.iter().enumerate() {
            let dir = dir.to_string_lossy().replace('\\', "/");
            ini.set(
                "UI",
                &format!("Paths\\external_content_dirs\\{}\\path", i + 1),
                &dir,
            );
        }
        ini.set(
            "UI",
            "Paths\\external_content_dirs\\size",
            &content.len().to_string(),
        );
        crate::saves::replace_file(&path, ini.text().as_bytes())?;
        // A Switch 2 game's own settings win over the global ones, so they are seeded too.
        if let Some(title_id) = title_id.filter(|t| t.starts_with("04")) {
            let path = self.title_config(title_id);
            let mut ini = Ini::parse(&std::fs::read_to_string(&path).unwrap_or_default());
            for (section, key, value) in DEFAULTS {
                ini.seed(section, key, value, true);
            }
            crate::saves::replace_file(&path, ini.text().as_bytes())?;
        }
        Ok(())
    }

    pub fn install_mods(&self, title_id: &str, mods: &Path) -> io::Result<()> {
        let dest = self.mods_dir(title_id);
        let mut zips: Vec<PathBuf> = std::fs::read_dir(mods)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && has_extension(p, "zip"))
            .collect();
        zips.sort();
        for zip in zips {
            let (Some(stem), Some(name)) = (zip.file_stem(), zip.file_name()) else {
                continue;
            };
            let mark = format!(".romp-{}", name.to_string_lossy());
            let size = zip.metadata()?.len().to_string();
            if std::fs::read_to_string(dest.join(&mark)).ok().as_deref() == Some(size.as_str()) {
                continue;
            }
            let archive = zip::ZipArchive::new(io::BufReader::new(std::fs::File::open(&zip)?))
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            // Lichii wants each mod in a folder of its own: a zip of bare exefs or romfs
            // folders gets one named after the zip.
            let bare = (0..archive.len()).any(|i| {
                archive
                    .name_for_index(i)
                    .and_then(Result::ok)
                    .is_some_and(|n| {
                        let top = n.split('/').next().unwrap_or_default().to_ascii_lowercase();
                        matches!(top.as_str(), "exefs" | "romfs" | "cheats")
                    })
            });
            let into = if bare { Path::new(stem) } else { Path::new("") };
            let stage = romp_unpack::Stage::new(&dest)?;
            let mut files = unpack(&zip, stage.path(), |name| Some(into.join(name)))?;
            let mark = stage.path().join(mark);
            romp_unpack::write(&mark, size.as_bytes())?;
            files.push(mark.clone());
            stage.merge_into(&dest, files, &mark)?;
        }
        Ok(())
    }
}

/// The save folder name Lichii gives a user: the UUID's high then low half, as hex.
fn profile_dir(uuid: [u8; 16]) -> String {
    let lo = u64::from_le_bytes(uuid[..8].try_into().expect("8 bytes"));
    let hi = u64::from_le_bytes(uuid[8..].try_into().expect("8 bytes"));
    format!("{hi:016X}{lo:016X}")
}

/// Lichii's `profiles.dat` with one user, laid out as its ProfileDataRaw: 0x10 bytes of
/// padding, then eight 0xC8-byte users of UUID, UUID again, creation time, name and 0x80
/// bytes of extra data.
fn profiles_dat(uuid: [u8; 16], now: std::time::SystemTime) -> Vec<u8> {
    let mut out = vec![0u8; PROFILES_SIZE];
    let user = &mut out[0x10..0x10 + USER_SIZE];
    user[..16].copy_from_slice(&uuid);
    user[16..32].copy_from_slice(&uuid);
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    user[32..40].copy_from_slice(&secs.to_le_bytes());
    user[40..44].copy_from_slice(b"RomP");
    out
}

fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn find_file(dir: &Path, wanted: impl Fn(&str) -> bool) -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.file_name().is_some_and(|n| wanted(&n.to_string_lossy())))
        .collect();
    found.sort();
    found.into_iter().next()
}

/// The newest firmware zip in RomM's Switch folder, by the version numbers in its name.
pub fn find_firmware(bios: &Path) -> Option<PathBuf> {
    let mut zips: Vec<PathBuf> = std::fs::read_dir(bios)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && has_extension(p, "zip")
                && p.file_name().is_some_and(|n| {
                    n.to_string_lossy()
                        .to_ascii_lowercase()
                        .contains("firmware")
                })
        })
        .collect();
    zips.sort_by_key(|p| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        let numbers: Vec<u64> = name
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse().ok())
            .collect();
        (numbers, p.clone())
    });
    zips.pop()
}

pub fn missing_bios(bios: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    if find_file(bios, |n| n.eq_ignore_ascii_case(KEYS)).is_none() {
        missing.push(KEYS.to_string());
    }
    if find_firmware(bios).is_none() {
        missing.push(FIRMWARE.to_string());
    }
    missing
}

/// Unpacks the files of a zip that `place` gives a place in `dir`, and returns where they are.
fn unpack(
    zip: &Path,
    dir: &Path,
    place: impl Fn(&str) -> Option<PathBuf>,
) -> io::Result<Vec<PathBuf>> {
    let file = io::BufReader::new(std::fs::File::open(zip)?);
    romp_unpack::extract(file, "zip", dir, |name| Ok(place(name)), |_, _| Ok(()))
        .map(|files| files.into_iter().map(|(_, path)| path).collect())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:#}")))
}

/// The 16-digit title ID a Switch dump's name carries in brackets, such as `[0100ABCD12345000]`.
pub fn title_id(name: &str) -> Option<String> {
    name.split('[')
        .skip(1)
        .filter_map(|part| part.split_once(']').map(|(id, _)| id))
        .find(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_uppercase)
}

/// Whether a file of a Switch game, by its path in the game's folder, can start it: an update,
/// DLC or mod beside the game never does.
pub fn is_boot_file(rel: &Path) -> bool {
    let in_add_on = rel.parent().is_some_and(|dir| {
        dir.components().any(|c| {
            ADD_ON_FOLDERS.contains(
                &c.as_os_str()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .as_str(),
            )
        })
    });
    let ext = rel
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    !in_add_on && BOOT_EXTENSIONS.contains(&ext.as_str())
}

fn folders_beside(game: &Path, names: &[&str]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(game)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name().is_some_and(|n| {
                    names.contains(&n.to_string_lossy().to_ascii_lowercase().as_str())
                })
        })
        .collect();
    found.sort();
    found
}

pub fn content_dirs(game: &Path) -> Vec<PathBuf> {
    folders_beside(game, &CONTENT_FOLDERS)
}

pub fn mod_dirs(game: &Path) -> Vec<PathBuf> {
    folders_beside(game, &["mod", "mods"])
}

/// Lines of a Lichii ini file, changed in place so everything RomP doesn't set stays as it is.
struct Ini {
    lines: Vec<String>,
}

impl Ini {
    fn parse(text: &str) -> Ini {
        Ini {
            lines: text.lines().map(String::from).collect(),
        }
    }

    fn text(&self) -> String {
        let mut text = self.lines.join("\n");
        text.push('\n');
        text
    }

    fn section(&self, section: &str) -> Option<std::ops::Range<usize>> {
        let header = format!("[{section}]");
        let start = self.lines.iter().position(|l| l.trim() == header)? + 1;
        let end = self.lines[start..]
            .iter()
            .position(|l| l.trim_start().starts_with('['))
            .map_or(self.lines.len(), |i| start + i);
        Some(start..end)
    }

    fn key_at(&self, line: usize) -> Option<&str> {
        self.lines[line].split_once('=').map(|(k, _)| k.trim())
    }

    fn find(&self, section: &str, key: &str) -> Option<usize> {
        self.section(section)?
            .find(|&i| self.key_at(i) == Some(key))
    }

    fn set(&mut self, section: &str, key: &str, value: &str) {
        let line = format!("{key}={value}");
        if let Some(i) = self.find(section, key) {
            self.lines[i] = line;
            return;
        }
        match self.section(section) {
            Some(range) => {
                // After the section's last key, so blank lines between sections stay between.
                let at = range
                    .clone()
                    .rev()
                    .find(|&i| self.key_at(i).is_some())
                    .map_or(range.start, |i| i + 1);
                self.lines.insert(at, line);
            }
            None => {
                if self.lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    self.lines.push(String::new());
                }
                self.lines.push(format!("[{section}]"));
                self.lines.push(line);
            }
        }
    }

    fn remove_where(&mut self, section: &str, matches: impl Fn(&str) -> bool) {
        let Some(range) = self.section(section) else {
            return;
        };
        let doomed: Vec<usize> = range
            .filter(|&i| self.key_at(i).is_some_and(&matches))
            .collect();
        for i in doomed.into_iter().rev() {
            self.lines.remove(i);
        }
    }

    /// Sets a value Lichii then reads as chosen, unless the player already set the key, which
    /// Lichii records as `key`, `key\default` or, in a game's own file, `key\use_global`.
    fn seed(&mut self, section: &str, key: &str, value: &str, per_game: bool) {
        let set = [
            key.to_string(),
            format!("{key}\\default"),
            format!("{key}\\use_global"),
        ];
        if set.iter().any(|k| self.find(section, k).is_some()) {
            return;
        }
        if per_game {
            self.set(section, &format!("{key}\\use_global"), "false");
        }
        self.set(section, &format!("{key}\\default"), "false");
        self.set(section, key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for (name, data) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn asset(name: &str) -> Asset {
        Asset {
            name: name.into(),
            browser_download_url: format!("https://example.com/{name}"),
            digest: None,
        }
    }

    #[test]
    fn picks_the_nightly_build_for_this_computer() {
        let assets = [
            "lichii-linux-aarch64.AppImage",
            "lichii-linux-x86_64-pgo.AppImage",
            "lichii-linux-x86_64.AppImage",
            "lichii-macos-arm64.dmg",
            "lichii-macos-arm64.zip",
            "lichii-windows-x86_64-pgo.zip",
            "lichii-windows-x86_64.zip",
        ]
        .map(asset);
        let picked = release_asset(&assets).map(|a| a.name.as_str());
        assert_eq!(picked, asset_name());
        if cfg!(all(windows, target_arch = "x86_64")) {
            assert_eq!(picked, Some("lichii-windows-x86_64-pgo.zip"));
            assert!(exe_in(Path::new("b"), "x").ends_with("lichii.exe"));
        }
        assert_eq!(releases().is_some(), asset_name().is_some());
        assert!(RELEASES.ends_with("/releases/tags/nightly"));
    }

    #[test]
    fn title_ids_come_from_the_brackets_in_the_name() {
        assert_eq!(
            title_id("Zelda [0100abcd12345000][v0].nsp").as_deref(),
            Some("0100ABCD12345000")
        );
        assert_eq!(
            title_id("Game (USA) [En] [0400486024DEC000].xci").as_deref(),
            Some("0400486024DEC000")
        );
        assert_eq!(title_id("Game [v131072].nsp"), None);
        assert_eq!(title_id("Game.nsp"), None);
    }

    #[test]
    fn only_the_base_game_boots() {
        assert!(is_boot_file(Path::new("Game [0100].nsp")));
        assert!(is_boot_file(Path::new("Game/Game.XCI")));
        for add_on in [
            "update/Game v1.nsp",
            "Patch/Game.nsp",
            "dlc/Pack.nsp",
            "mod/Dynamic-fps.zip",
            "Game/DLC/Pack.nsp",
            "readme.txt",
        ] {
            assert!(!is_boot_file(Path::new(add_on)), "{add_on}");
        }
    }

    #[test]
    fn keys_and_firmware_install_once_and_missing_ones_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let bios = dir.path().join("system/switch");
        std::fs::create_dir_all(&bios).unwrap();
        let home = Home(dir.path().join("home"));
        assert_eq!(missing_bios(&bios), [KEYS, FIRMWARE]);
        assert_eq!(home.missing(), [KEYS, FIRMWARE]);

        std::fs::write(bios.join("PROD.KEYS"), b"header_key = 00").unwrap();
        std::fs::write(bios.join("title.keys"), b"t").unwrap();
        std::fs::write(
            bios.join("Firmware 19.0.1.zip"),
            zip_of(&[("old.nca", b"old")]),
        )
        .unwrap();
        std::fs::write(
            bios.join("Firmware 20.1.0.zip"),
            zip_of(&[
                ("fw/a.nca", b"a"),
                ("fw/b.cnmt.nca", b"b"),
                ("notes.txt", b"n"),
            ]),
        )
        .unwrap();
        assert!(missing_bios(&bios).is_empty());
        home.install_bios(&bios).unwrap();
        assert!(home.missing().is_empty());
        let registered = home.registered();
        assert_eq!(std::fs::read(registered.join("a.nca")).unwrap(), b"a");
        assert!(registered.join("b.cnmt.nca").is_file());
        assert!(!registered.join("old.nca").exists(), "the newest zip wins");
        assert!(!registered.join("notes.txt").exists());
        assert_eq!(
            std::fs::read(home.keys_dir().join(KEYS)).unwrap(),
            b"header_key = 00"
        );
        assert!(home.keys_dir().join("title.keys").is_file());

        std::fs::write(registered.join("installed-by-lichii.nca"), b"x").unwrap();
        home.install_bios(&bios).unwrap();
        assert!(
            registered.join("installed-by-lichii.nca").is_file(),
            "the same zip isn't unpacked again"
        );
    }

    #[test]
    fn firmware_and_mods_with_a_name_windows_cannot_write_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        std::fs::create_dir_all(home.registered()).unwrap();
        std::fs::write(home.registered().join("a.nca"), b"old").unwrap();
        let zip = dir.path().join("Firmware 21.zip");
        std::fs::write(&zip, zip_of(&[("a.nca", b"new"), ("fw/con.nca", b"c")])).unwrap();
        let error = home.install_firmware(&zip).unwrap_err().to_string();
        assert!(error.contains("fw/con.nca"), "{error}");
        assert_eq!(
            std::fs::read(home.registered().join("a.nca")).unwrap(),
            b"old"
        );

        let mods = dir.path().join("mod");
        std::fs::create_dir_all(&mods).unwrap();
        let bad = zip_of(&[("Mod/exefs/main.ips", b"new"), ("Mod/nul", b"n")]);
        std::fs::write(mods.join("Mod.zip"), bad).unwrap();
        let load = home.mods_dir("0100ABCD12345000");
        std::fs::create_dir_all(load.join("Mod/exefs")).unwrap();
        std::fs::write(load.join("Mod/exefs/main.ips"), b"old").unwrap();
        let error = home.install_mods("0100ABCD12345000", &mods).unwrap_err();
        assert!(error.to_string().contains("Mod/nul"), "{error}");
        assert_eq!(
            std::fs::read(load.join("Mod/exefs/main.ips")).unwrap(),
            b"old"
        );
    }

    #[test]
    fn a_firmware_zip_without_ncas_leaves_what_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        std::fs::create_dir_all(home.registered()).unwrap();
        std::fs::write(home.registered().join("a.nca"), b"a").unwrap();
        let zip = dir.path().join("Firmware 21.zip");
        std::fs::write(&zip, zip_of(&[("readme.txt", b"r")])).unwrap();
        assert!(home.install_firmware(&zip).is_err());
        assert!(home.registered().join("a.nca").is_file());
        assert!(!home.registered().with_extension("unpacking").exists());
    }

    #[test]
    fn a_first_profile_is_one_lichii_reads_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_path_buf());
        assert_eq!(home.profile(), None);
        assert!(home.save_folder("0100ABCD12345000").is_none());
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let made = home.ensure_profile(now).unwrap();
        assert_eq!(made.len(), 32);
        assert_eq!(home.ensure_profile(now).unwrap(), made, "made once");
        let bytes = std::fs::read(home.user().join(PROFILES)).unwrap();
        assert_eq!(bytes.len(), PROFILES_SIZE);
        assert_eq!(
            bytes[0x10..0x20],
            bytes[0x20..0x30],
            "uuid2 repeats the uuid"
        );
        assert_eq!(&bytes[0x38..0x3C], b"RomP");
        assert!(bytes[0x10 + USER_SIZE..].iter().all(|&b| b == 0));
        let folder = home.save_folder("0100ABCD12345000").unwrap();
        let save = home.user().join(SAVES).join(&made).join("0100ABCD12345000");
        assert_eq!(
            folder,
            Folder::new(vec![("0100ABCD12345000".into(), save)]).unwrap()
        );
    }

    #[test]
    fn profile_folders_are_named_as_lichii_names_them() {
        let mut uuid = [0u8; 16];
        uuid[0] = 0x01;
        uuid[15] = 0xAB;
        assert_eq!(profile_dir(uuid), "AB000000000000000000000000000001");
    }

    #[test]
    fn settings_are_seeded_once_and_the_players_stay() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_path_buf());
        let update = dir.path().join("Game/update");
        home.configure(Some("0100ABCD12345000"), std::slice::from_ref(&update))
            .unwrap();
        let text = std::fs::read_to_string(home.config()).unwrap();
        assert!(text.contains("[Renderer]\ngpu_accuracy\\default=false\ngpu_accuracy=0\n"));
        assert!(text.contains("memory_layout_mode=2"));
        assert!(text.contains("use_docked_mode=1"));
        assert!(text.contains("[UI]\nfirstStart\\default=false\nfirstStart=false\n"));
        let path = update.to_string_lossy().replace('\\', "/");
        assert!(text.contains(&format!("Paths\\external_content_dirs\\1\\path={path}\n")));
        assert!(text.contains("Paths\\external_content_dirs\\size=1\n"));
        assert!(!text.contains("[Paths]"));
        assert!(
            !home.title_config("0100ABCD12345000").exists(),
            "Switch games use the global settings"
        );

        let players = text
            .replace("gpu_accuracy=0", "gpu_accuracy=1")
            .replace("[Controls]", "")
            + "[Controls]\nplayer_0_button_a=\"engine:keyboard,code:67\"\n";
        std::fs::write(home.config(), players).unwrap();
        home.configure(Some("0400486024DEC000"), &[]).unwrap();
        let text = std::fs::read_to_string(home.config()).unwrap();
        assert!(text.contains("gpu_accuracy=1"), "the player's choice stays");
        assert!(text.contains("player_0_button_a=\"engine:keyboard,code:67\""));
        assert!(text.contains("Paths\\external_content_dirs\\size=0"));
        assert!(!text.contains("Paths\\external_content_dirs\\1\\path"));
        assert_eq!(text.matches("[Renderer]").count(), 1);

        let custom = std::fs::read_to_string(home.title_config("0400486024DEC000")).unwrap();
        assert!(custom.contains(
            "[Core]\nmemory_layout_mode\\use_global=false\nmemory_layout_mode\\default=false\nmemory_layout_mode=2\n"
        ));
        let chosen = custom.replace(
            "memory_layout_mode\\use_global=false\nmemory_layout_mode\\default=false\nmemory_layout_mode=2",
            "memory_layout_mode\\use_global=true",
        );
        std::fs::write(home.title_config("0400486024DEC000"), chosen).unwrap();
        home.configure(Some("0400486024DEC000"), &[]).unwrap();
        let custom = std::fs::read_to_string(home.title_config("0400486024DEC000")).unwrap();
        assert!(custom.contains("memory_layout_mode\\use_global=true"));
        assert!(!custom.contains("memory_layout_mode=2"));
    }

    #[test]
    fn mods_unpack_into_their_own_folder_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let mods = dir.path().join("Game/mod");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(
            mods.join("Dynamic-fps.zip"),
            zip_of(&[("Dynamic-fps/exefs/main.ips", b"ips")]),
        )
        .unwrap();
        std::fs::write(mods.join("60fps.zip"), zip_of(&[("exefs/60.ips", b"60")])).unwrap();
        home.install_mods("0100ABCD12345000", &mods).unwrap();
        let load = home.mods_dir("0100ABCD12345000");
        assert_eq!(
            std::fs::read(load.join("Dynamic-fps/exefs/main.ips")).unwrap(),
            b"ips"
        );
        assert_eq!(
            std::fs::read(load.join("60fps/exefs/60.ips")).unwrap(),
            b"60"
        );
        std::fs::write(load.join("Dynamic-fps/exefs/main.ips"), b"edited").unwrap();
        home.install_mods("0100ABCD12345000", &mods).unwrap();
        assert_eq!(
            std::fs::read(load.join("Dynamic-fps/exefs/main.ips")).unwrap(),
            b"edited",
            "an unpacked zip isn't unpacked again"
        );
    }

    #[test]
    fn content_folders_beside_the_game_are_found_whatever_their_case() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["Update", "dlc", "mod", "screenshots"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        assert_eq!(
            content_dirs(dir.path()),
            [dir.path().join("Update"), dir.path().join("dlc")]
        );
        assert_eq!(mod_dirs(dir.path()), [dir.path().join("mod")]);
    }

    #[test]
    fn lichii_starts_on_romps_copy_of_its_data() {
        let home = Home(PathBuf::from("/data/lichii"));
        let spawn = home.spawn(Path::new("/b/lichii"), Path::new("/g/Game.nsp"), true);
        let args: Vec<String> = spawn
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["-f", "-g", "/g/Game.nsp"]);
        if cfg!(windows) {
            assert_eq!(spawn.env[0].0, "EDEN_APPDATA_ROAMING");
            assert_eq!(home.user(), Path::new("/data/lichii/lichii"));
        } else {
            assert_eq!(spawn.cwd.as_deref(), Some(Path::new("/data/lichii")));
            assert_eq!(home.user(), Path::new("/data/lichii/user"));
        }
    }
}
