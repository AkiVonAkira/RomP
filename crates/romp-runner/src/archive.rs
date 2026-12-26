use anyhow::{anyhow, Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use tracing::info;

pub struct LoadedRom {
    pub effective_path: PathBuf,
    pub bytes: Option<Vec<u8>>,
}

/// Cores that boot a game from inside a zip. Others that list zips, such as Atari800,
/// Caprice32 and Fuse, open one but don't start what's in it, so they get it unpacked.
const OPENS_ZIPS: [&str; 8] = [
    "fbneo",
    "vita3k",
    "dosbox_pure",
    "puae",
    "vice_x64sc",
    "vice_xvic",
    "vice_xplus4",
    "vice_x128",
];

pub fn opens_zips(core: &Path) -> bool {
    core.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_suffix("_libretro"))
        .is_some_and(|id| OPENS_ZIPS.contains(&id))
}

/// ScummVM needs the whole game tree. A hook names the target explicitly;
/// otherwise the core detects the game from the parent of any data file.
pub fn open_scummvm(
    path: &Path,
    session: &str,
    unpacking: &mut dyn FnMut(u8),
) -> Result<LoadedRom> {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let effective_path = if matches!(ext.as_str(), "zip" | "7z") {
        scratch(session, |base| {
            let entries = extract_entries_single_pass(path, &ext, base, None, unpacking)?;
            let hooks: Vec<_> = entries
                .iter()
                .filter(|(_, file)| {
                    file.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("scummvm"))
                })
                .collect();
            Ok(match hooks.as_slice() {
                [(_, file)] => file.clone(),
                [] => entries
                    .iter()
                    .filter(|(_, file)| {
                        !file.extension().is_some_and(|e| {
                            ["txt", "nfo", "pdf", "md", "jpg", "png", "html"]
                                .iter()
                                .any(|x| e.eq_ignore_ascii_case(x))
                        })
                    })
                    .min_by_key(|(name, _)| (name.matches('/').count(), name))
                    .map(|(_, file)| file.clone())
                    .context("No ScummVM game files found in the archive")?,
                _ => anyhow::bail!(
                    "Several .scummvm launchers found. Keep one game and its launcher per archive."
                ),
            })
        })?
    } else {
        path.to_owned()
    };
    Ok(LoadedRom {
        effective_path,
        bytes: None,
    })
}

pub fn open_rom(
    rom_path: &Path,
    session_id: &str,
    disc_cache: Option<&Path>,
    need_fullpath: bool,
    valid_extensions: &str,
    opens_zips: bool,
    unpacking: &mut dyn FnMut(u8),
) -> Result<LoadedRom> {
    let ext = rom_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if let Some(ext_str) = ext.as_deref() {
        // .7z is never passed through: cores that list it often cannot decode it.
        if ext_str == "zip" && opens_zips && core_accepts_extension(valid_extensions, ext_str) {
            // A zip holding only a disc is unpacked anyway: Beetle Saturn, for one, takes zips
            // only as arcade (ST-V) sets and otherwise boots with no disc.
            if let Some(disc) = disc_only_zip(rom_path)? {
                return extract_disc_image_archive(
                    rom_path, ext_str, session_id, disc_cache, disc, unpacking,
                );
            }
            info!(
                archive = %rom_path.display(),
                ext = %ext_str,
                "core consumes archive natively; passing through without extraction"
            );
            let bytes = if !need_fullpath {
                Some(
                    std::fs::read(rom_path)
                        .with_context(|| format!("read {}", rom_path.display()))?,
                )
            } else {
                None
            };
            return Ok(LoadedRom {
                effective_path: rom_path.to_path_buf(),
                bytes,
            });
        }
        if let Some(disc) = detect_disc_image_kind(rom_path, ext_str, valid_extensions)? {
            return extract_disc_image_archive(
                rom_path, ext_str, session_id, disc_cache, disc, unpacking,
            );
        }
        match ext_str {
            "zip" => return open_zip(rom_path, session_id, need_fullpath, valid_extensions),
            "7z" => return open_7z(rom_path, session_id, need_fullpath, valid_extensions),
            _ => {}
        }
    }
    let bytes = if !need_fullpath {
        Some(std::fs::read(rom_path).with_context(|| format!("read {}", rom_path.display()))?)
    } else {
        None
    };
    Ok(LoadedRom {
        effective_path: rom_path.to_path_buf(),
        bytes,
    })
}

/// Whether the core lists this file's type. Cores that list none take anything, and RomP's own
/// .m3u playlists go to cores whether or not they mention them.
pub fn plays(valid_extensions: &str, path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return valid_extensions.trim().is_empty();
    };
    valid_extensions.trim().is_empty()
        || ext.eq_ignore_ascii_case("m3u")
        || core_accepts_extension(valid_extensions, ext)
}

fn core_accepts_extension(valid_extensions: &str, ext: &str) -> bool {
    valid_extensions
        .split('|')
        .any(|e| e.trim().eq_ignore_ascii_case(ext))
}

fn open_zip(
    zip_path: &Path,
    session_id: &str,
    need_fullpath: bool,
    valid_extensions: &str,
) -> Result<LoadedRom> {
    let f = std::fs::File::open(zip_path)
        .with_context(|| format!("open archive {}", zip_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(f).with_context(|| format!("read zip {}", zip_path.display()))?;

    let mut candidates: Vec<(usize, String, u64)> = Vec::new();
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .with_context(|| format!("scan zip entry {i}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?.to_string();
        let Some(entry_ext) = Path::new(&name)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        if core_accepts_extension(valid_extensions, &entry_ext) {
            candidates.push((i, name, entry.size()));
        }
    }
    if candidates.is_empty() {
        return Err(anyhow!(
            "no recognised ROM entries in archive {}",
            zip_path.display()
        ));
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.2));
    let (idx, name, size) = candidates[0].clone();
    if candidates.len() > 1 {
        let list: Vec<String> = candidates
            .iter()
            .map(|(_, n, s)| format!("{n} ({s} B)"))
            .collect();
        info!(
            archive = %zip_path.display(),
            chosen = %name,
            chosen_size = size,
            candidates = %list.join(", "),
            "multi-rom archive; picked largest"
        );
    } else {
        info!(archive = %zip_path.display(), entry = %name, size, "extracted ROM from archive");
    }

    let mut entry = archive
        .by_index(idx)
        .with_context(|| format!("decompress zip entry {name}"))?;
    let bytes =
        read_entry(&mut entry, size).with_context(|| format!("decompress zip entry {name}"))?;
    cartridge(zip_path, session_id, need_fullpath, &name, bytes)
}

fn settle(bytes: &mut [u8]) {
    let at = |b: &[u8], i: usize| {
        b.get(i..i + 4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]) as usize * 0x200)
    };
    let parts: Vec<usize> = if bytes.get(0x100..0x104) == Some(b"NCSD") {
        (0..8).filter_map(|i| at(bytes, 0x120 + i * 8)).collect()
    } else {
        vec![0]
    };
    for start in parts {
        let Some(head) = bytes.get(start + 0x100..start + 0x1A4) else {
            continue;
        };
        let Some(first) = at(head, 0xA0).filter(|&o| o > 0).map(|o| start + o) else {
            continue;
        };
        if head[..4] == *b"NCCH"
            && head[0x8F] & 4 == 0
            && bytes.get(first..first + 8) == Some(b".code\0\0\0")
        {
            bytes[start + 0x18B] = 0;
            bytes[start + 0x18F] |= 4;
        }
    }
}

fn open_7z(
    archive_path: &Path,
    session_id: &str,
    need_fullpath: bool,
    valid_extensions: &str,
) -> Result<LoadedRom> {
    let mut reader =
        sevenz_rust2::ArchiveReader::open(archive_path, sevenz_rust2::Password::empty())
            .with_context(|| format!("read 7z {}", archive_path.display()))?;

    let mut candidates: Vec<(String, u64)> = Vec::new();
    for entry in &reader.archive().files {
        if entry.is_directory() {
            continue;
        }
        let Some(entry_ext) = Path::new(entry.name())
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        if core_accepts_extension(valid_extensions, &entry_ext) {
            candidates.push((entry.name().to_string(), entry.size()));
        }
    }
    if candidates.is_empty() {
        return Err(anyhow!(
            "no recognised ROM entries in archive {}",
            archive_path.display()
        ));
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.1));
    let (name, size) = candidates[0].clone();
    if candidates.len() > 1 {
        let list: Vec<String> = candidates
            .iter()
            .map(|(n, s)| format!("{n} ({s} B)"))
            .collect();
        info!(
            archive = %archive_path.display(),
            chosen = %name,
            chosen_size = size,
            candidates = %list.join(", "),
            "multi-rom 7z archive; picked largest"
        );
    } else {
        info!(archive = %archive_path.display(), entry = %name, size, "extracted ROM from 7z archive");
    }

    let mut bytes: Vec<u8> = Vec::new();
    let chosen_name = name.clone();
    reader
        .for_each_entries(|entry, reader| {
            if entry.name() == chosen_name {
                bytes = read_entry(reader, size)?;
                return Ok(false);
            }
            Ok(true)
        })
        .with_context(|| format!("decompress 7z entry {name}"))?;
    cartridge(archive_path, session_id, need_fullpath, &name, bytes)
}

fn cartridge(
    archive_path: &Path,
    session_id: &str,
    need_fullpath: bool,
    name: &str,
    mut bytes: Vec<u8>,
) -> Result<LoadedRom> {
    settle(&mut bytes);
    let file_name = Path::new(name)
        .file_name()
        .ok_or_else(|| anyhow!("invalid entry name in archive: {name}"))?;
    if !need_fullpath {
        return Ok(LoadedRom {
            effective_path: archive_path.with_file_name(file_name),
            bytes: Some(bytes),
        });
    }
    let effective_path = scratch(session_id, |base| {
        let path = base.join(file_name);
        romp_unpack::write(&path, &bytes)?;
        Ok(path)
    })?;
    Ok(LoadedRom {
        effective_path,
        bytes: None,
    })
}

enum DiscImageKind {
    Cue(String),
    Gdi(String),
    Chd(String),
    Image(String),
}

fn detect_disc_image_kind(
    archive_path: &Path,
    ext: &str,
    valid: &str,
) -> Result<Option<DiscImageKind>> {
    let wii_u = core_accepts_extension(valid, "wua") || core_accepts_extension(valid, "rpx");
    match ext {
        "zip" => detect_disc_image_in_zip(archive_path, wii_u),
        "7z" => detect_disc_image_in_7z(archive_path, wii_u),
        _ => Ok(None),
    }
}

fn detect_disc_image_in_zip(archive_path: &Path, wii_u: bool) -> Result<Option<DiscImageKind>> {
    let f = std::fs::File::open(archive_path)
        .with_context(|| format!("open archive {}", archive_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(f).with_context(|| format!("read zip {}", archive_path.display()))?;
    let mut index_kind: Option<DiscImageKind> = None;
    let mut data_kind: Option<DiscImageKind> = None;
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .with_context(|| format!("scan zip entry {i}"))?;
        if entry.is_dir() {
            continue;
        }
        record_disc_entry(&entry.name()?, wii_u, &mut index_kind, &mut data_kind);
    }
    Ok(index_kind.or(data_kind))
}

/// The zip's disc image, if the zip holds nothing else but its tracks and harmless extras.
fn disc_only_zip(archive_path: &Path) -> Result<Option<DiscImageKind>> {
    const DISC_FILES: [&str; 18] = [
        "cue", "bin", "img", "sub", "ccd", "gdi", "raw", "chd", "iso", "wav", "ogg", "mp3", "flac",
        "ecm", "txt", "nfo", "sfv", "md5",
    ];
    let f = std::fs::File::open(archive_path)
        .with_context(|| format!("open archive {}", archive_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(f).with_context(|| format!("read zip {}", archive_path.display()))?;
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .with_context(|| format!("scan zip entry {i}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?;
        let ext = Path::new(name.as_ref())
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if !ext.is_some_and(|e| DISC_FILES.contains(&e.as_str())) {
            return Ok(None);
        }
    }
    detect_disc_image_in_zip(archive_path, false)
}

fn detect_disc_image_in_7z(archive_path: &Path, wii_u: bool) -> Result<Option<DiscImageKind>> {
    let reader = sevenz_rust2::ArchiveReader::open(archive_path, sevenz_rust2::Password::empty())
        .with_context(|| format!("read 7z {}", archive_path.display()))?;
    let mut index_kind: Option<DiscImageKind> = None;
    let mut data_kind: Option<DiscImageKind> = None;
    for entry in &reader.archive().files {
        if entry.is_directory() {
            continue;
        }
        record_disc_entry(entry.name(), wii_u, &mut index_kind, &mut data_kind);
    }
    Ok(index_kind.or(data_kind))
}

fn record_disc_entry(
    name: &str,
    wii_u: bool,
    index_kind: &mut Option<DiscImageKind>,
    data_kind: &mut Option<DiscImageKind>,
) {
    let Some(ext) = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
    else {
        return;
    };
    // Only Cemu treats a title.tmd or code/*.rpx as the game. A folder
    // game can itself contain files with disc extensions.
    if wii_u {
        if data_kind.is_none()
            && matches!(ext.as_str(), "iso" | "wua" | "wux" | "wud" | "rpx" | "tmd")
        {
            *data_kind = Some(DiscImageKind::Image(name.to_string()));
        }
        return;
    }
    match ext.as_str() {
        "cue" if index_kind.is_none() => *index_kind = Some(DiscImageKind::Cue(name.to_string())),
        "gdi" if index_kind.is_none() => *index_kind = Some(DiscImageKind::Gdi(name.to_string())),
        "chd" if data_kind.is_none() => *data_kind = Some(DiscImageKind::Chd(name.to_string())),
        "iso" if data_kind.is_none() => *data_kind = Some(DiscImageKind::Image(name.to_string())),
        _ => {}
    }
}

fn extract_disc_image_archive(
    archive_path: &Path,
    archive_ext: &str,
    session_id: &str,
    disc_cache: Option<&Path>,
    kind: DiscImageKind,
    unpacking: &mut dyn FnMut(u8),
) -> Result<LoadedRom> {
    let primary_entry_name = match &kind {
        DiscImageKind::Cue(n)
        | DiscImageKind::Gdi(n)
        | DiscImageKind::Chd(n)
        | DiscImageKind::Image(n) => n.clone(),
    };
    let primary = disc_path(&primary_entry_name, &primary_entry_name)?;
    let mut extract = |base: &Path| -> Result<PathBuf> {
        unpack_disc(
            archive_path,
            archive_ext,
            base,
            &kind,
            &primary_entry_name,
            unpacking,
        )?;
        Ok(base.join(primary))
    };
    let effective_path = if let Some(cache) = disc_cache {
        // Only this game's directory is writable in the runner sandbox.
        let target = cache.join(".romp-disc");
        let stage = romp_unpack::Stage::new(&target)?;
        let marker = UnpackedMarker::of(archive_path, &primary.to_string_lossy())?;
        for dir in [target.as_path(), cache] {
            let path = dir.join(primary);
            if UnpackedMarker::read(dir).as_ref() == Some(&marker) && path.is_file() {
                return Ok(LoadedRom {
                    effective_path: dunce::canonicalize(&path).unwrap_or(path),
                    bytes: None,
                });
            }
        }
        extract(stage.path())?;
        marker.write(stage.path())?;
        stage.publish()?;
        let path = target.join(primary);
        dunce::canonicalize(&path).unwrap_or(path)
    } else {
        scratch(session_id, extract)?
    };
    Ok(LoadedRom {
        effective_path,
        bytes: None,
    })
}

fn unpack_disc(
    archive_path: &Path,
    archive_ext: &str,
    base: &Path,
    kind: &DiscImageKind,
    primary_entry_name: &str,
    unpacking: &mut dyn FnMut(u8),
) -> Result<()> {
    let primary = disc_path(primary_entry_name, primary_entry_name)?;
    let primary_out_path = base.join(primary);
    let extracted = extract_entries_single_pass(
        archive_path,
        archive_ext,
        base,
        Some(primary_entry_name),
        unpacking,
    )?;

    let renamed = match kind {
        DiscImageKind::Cue(_) => {
            let cue_bytes = std::fs::read(&primary_out_path)
                .with_context(|| format!("read extracted cue {}", primary_out_path.display()))?;
            let refs = parse_cue_referenced_files(&cue_bytes);
            rename_data_files_to_index_refs(base, &extracted, &refs, primary_entry_name)?
        }
        DiscImageKind::Gdi(_) => {
            let gdi_bytes = std::fs::read(&primary_out_path)
                .with_context(|| format!("read extracted gdi {}", primary_out_path.display()))?;
            let refs = parse_gdi_referenced_files(&gdi_bytes);
            rename_data_files_to_index_refs(base, &extracted, &refs, primary_entry_name)?
        }
        DiscImageKind::Image(_)
            if primary.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("wud") || ext.eq_ignore_ascii_case("wux")
            }) =>
        {
            let expected = primary_out_path.with_extension("key");
            if !expected.exists() {
                let key = extracted
                    .iter()
                    .map(|(_, path)| path)
                    .filter(|path| {
                        path.extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("key"))
                    })
                    .min_by_key(|path| {
                        path.file_name()
                            .is_some_and(|name| name.eq_ignore_ascii_case("game.key"))
                    });
                if let Some(key) = key {
                    std::fs::rename(key, expected)?;
                }
            }
            0
        }
        DiscImageKind::Chd(_) | DiscImageKind::Image(_) => 0,
    };

    info!(
        archive = %archive_path.display(),
        primary = %primary_entry_name,
        extracted_files = extracted.len(),
        renamed = renamed,
        "extracted disc image from archive"
    );
    Ok(())
}

fn scratch(session: &str, extract: impl FnOnce(&Path) -> Result<PathBuf>) -> Result<PathBuf> {
    let root = scratch_dir(session);
    // Windows creates and labels the session root before entering the sandbox.
    let created = match std::fs::create_dir(&root) {
        Ok(()) => true,
        Err(e)
            if cfg!(windows)
                && e.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::read_dir(&root)?.next().is_none() =>
        {
            false
        }
        Err(e) => return Err(e.into()),
    };
    let publish = || -> Result<PathBuf> {
        let stage = tempfile::tempdir_in(&root)?;
        let path = extract(stage.path())?;
        let target = root.join("game");
        let published = target.join(path.strip_prefix(stage.path())?);
        std::fs::rename(stage.path(), target)?;
        Ok(dunce::canonicalize(&published).unwrap_or(published))
    };
    publish().inspect_err(|_| {
        if created {
            let _ = std::fs::remove_dir(&root);
        }
    })
}

const UNPACKED_MARKER: &str = ".romp-unpacked";

/// Which archive a kept disc was unpacked from. Written only once the disc is whole, so a
/// launch cut short leaves none and the next one unpacks again.
#[derive(Debug, PartialEq)]
struct UnpackedMarker {
    archive: String,
    size: u64,
    modified: u128,
    primary: String,
}

impl UnpackedMarker {
    fn of(archive_path: &Path, primary: &str) -> Result<Self> {
        let meta = std::fs::metadata(archive_path)
            .with_context(|| format!("stat {}", archive_path.display()))?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Ok(Self {
            archive: archive_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size: meta.len(),
            modified,
            primary: primary.to_string(),
        })
    }

    fn read(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(UNPACKED_MARKER)).ok()?;
        let value = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                .map(str::to_string)
        };
        let primary = value("primary")?;
        if folder_path(&primary).is_err() {
            return None;
        }
        Some(Self {
            archive: value("archive")?,
            size: value("size")?.parse().ok()?,
            modified: value("modified")?.parse().ok()?,
            primary,
        })
    }

    fn write(&self, dir: &Path) -> Result<()> {
        let path = dir.join(UNPACKED_MARKER);
        let text = format!(
            "archive={}\nsize={}\nmodified={}\nprimary={}\n",
            self.archive, self.size, self.modified, self.primary
        );
        romp_unpack::write(&path, text.as_bytes())
            .with_context(|| format!("write {}", path.display()))
    }
}

fn extract_entries_single_pass(
    archive_path: &Path,
    archive_ext: &str,
    base: &Path,
    disc: Option<&str>,
    unpacking: &mut dyn FnMut(u8),
) -> Result<Vec<(String, PathBuf)>> {
    let wanted = |name: &str| match disc {
        Some(primary) => is_disc_relevant_entry(name, primary),
        None => !name
            .split('/')
            .any(|p| p == "__MACOSX" || p.starts_with("._") || p == ".DS_Store"),
    };
    let select = |name: &str| {
        if !wanted(name) {
            return Ok(None);
        }
        let relative = match disc {
            Some(primary) => disc_path(name, primary)?,
            None => folder_path(name.trim_start_matches("./"))?,
        };
        Ok(Some(relative.to_owned()))
    };
    let mut last = 0;
    unpacking(0);
    romp_unpack::extract(
        std::fs::File::open(archive_path)?,
        archive_ext,
        base,
        select,
        |done, total| {
            let percent = (done.min(total).saturating_mul(100))
                .checked_div(total)
                .unwrap_or(100) as u8;
            if percent != last {
                unpacking(percent);
                last = percent;
            }
            Ok(())
        },
    )
}

/// All of an entry of `size` bytes. A size too big for this computer is an error and not a crash.
fn read_entry(from: &mut dyn Read, size: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(usize::try_from(size).unwrap_or(usize::MAX))?;
    from.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn wii_u_folder(primary: &str) -> bool {
    Path::new(primary)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rpx") || ext.eq_ignore_ascii_case("tmd"))
}

// Reject absolute paths, parent components and Windows drive prefixes on every host.
fn folder_path(name: &str) -> std::io::Result<&Path> {
    if name.contains(['\\', ':']) || name.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return Err(std::io::Error::other(format!(
            "invalid archive entry: {name}"
        )));
    }
    Ok(Path::new(name))
}

fn disc_path<'a>(name: &'a str, primary: &str) -> std::io::Result<&'a Path> {
    if wii_u_folder(primary) {
        folder_path(name)
    } else {
        let file = Path::new(name)
            .file_name()
            .ok_or_else(|| std::io::Error::other(format!("invalid disc entry: {name}")))?;
        Ok(Path::new(file))
    }
}

fn is_disc_relevant_entry(entry_name: &str, primary_entry: &str) -> bool {
    if wii_u_folder(primary_entry) {
        return true;
    }
    if entry_name == primary_entry {
        return true;
    }
    let primary = Path::new(primary_entry);
    if primary.extension().is_some_and(|ext| {
        ["wua", "wux", "wud"]
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
    }) {
        let entry = Path::new(entry_name);
        return entry.parent() == primary.parent()
            && entry.file_name().is_some_and(|file| {
                file.eq_ignore_ascii_case("game.key")
                    || primary
                        .with_extension("key")
                        .file_name()
                        .is_some_and(|name| file.eq_ignore_ascii_case(name))
            });
    }
    let ext = Path::new(entry_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "cue" | "gdi" | "bin" | "iso" | "raw" | "img" | "chd"
    )
}

fn rename_data_files_to_index_refs(
    base: &Path,
    extracted: &[(String, PathBuf)],
    references: &[String],
    primary_entry: &str,
) -> Result<usize> {
    let primary_basename = Path::new(primary_entry)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let mut consumed: Vec<usize> = Vec::new();
    let mut renamed_count = 0usize;
    for ref_name in references {
        // A line such as `..` names no file, and joined as it is would leave the folder.
        let Some(ref_basename) = Path::new(ref_name).file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let target_path = base.join(ref_basename);
        if target_path.exists() {
            if let Some(idx) = extracted.iter().position(|(_, p)| p == &target_path) {
                consumed.push(idx);
            }
            continue;
        }
        let ref_ext = Path::new(ref_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let chosen = extracted
            .iter()
            .enumerate()
            .find(|(idx, (arch_name, on_disk))| {
                if consumed.contains(idx) {
                    return false;
                }
                let arch_basename = Path::new(arch_name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if arch_basename == primary_basename {
                    return false;
                }
                let on_disk_ext = on_disk
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                on_disk_ext == ref_ext
            });
        let Some((idx, (arch_name, on_disk_path))) = chosen else {
            return Err(anyhow!(
                "cue/gdi references {ref_name} but no extracted file with matching extension"
            ));
        };
        consumed.push(idx);
        std::fs::rename(on_disk_path, &target_path).with_context(|| {
            format!(
                "rename {} → {}",
                on_disk_path.display(),
                target_path.display()
            )
        })?;
        info!(
            cue_ref = %ref_name,
            archive_entry = %arch_name,
            renamed_to = %target_path.display(),
            "cue/gdi reference resolved by extension rename"
        );
        renamed_count += 1;
    }
    Ok(renamed_count)
}

fn parse_cue_referenced_files(cue_bytes: &[u8]) -> Vec<String> {
    let text = std::str::from_utf8(cue_bytes).unwrap_or("");
    let mut files = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let rest = trimmed
            .strip_prefix("FILE ")
            .or_else(|| trimmed.strip_prefix("file "))
            .or_else(|| trimmed.strip_prefix("File "));
        let Some(rest) = rest else { continue };
        let rest = rest.trim();
        let name = if let Some(start) = rest.strip_prefix('"') {
            start.split('"').next().unwrap_or("").to_string()
        } else {
            rest.split_whitespace().next().unwrap_or("").to_string()
        };
        if !name.is_empty() {
            files.push(name);
        }
    }
    files
}

fn parse_gdi_referenced_files(gdi_bytes: &[u8]) -> Vec<String> {
    let text = std::str::from_utf8(gdi_bytes).unwrap_or("");
    let mut files = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if idx == 0 {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let with_quotes = trimmed.find('"');
        let name = if let Some(q) = with_quotes {
            let after = &trimmed[q + 1..];
            after.split('"').next().unwrap_or("").to_string()
        } else {
            trimmed.split_whitespace().nth(4).unwrap_or("").to_string()
        };
        if !name.is_empty() {
            files.push(name);
        }
    }
    files
}

pub fn scratch_dir(session_id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("romp-rom-{session_id}"))
}

pub fn remove_stale_scratch(tmp: &Path) {
    let Ok(entries) = std::fs::read_dir(tmp) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("romp-rom-"))
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if !is_running(pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
fn is_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
fn is_running(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return unsafe { GetLastError() } != ERROR_INVALID_PARAMETER;
    }
    let mut code = 0;
    let queried = unsafe { GetExitCodeProcess(process, &mut code) } != 0;
    unsafe { CloseHandle(process) };
    !queried || code == STILL_ACTIVE as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sheet_line_that_names_no_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("game");
        std::fs::create_dir(&base).unwrap();
        let track = base.join("track");
        std::fs::write(&track, b"data").unwrap();
        let extracted = [("Game/track".to_string(), track.clone())];
        let sheet = b"FILE \"..\" BINARY\nFILE \"a/..\" BINARY\n";
        let refs = parse_cue_referenced_files(sheet);
        assert_eq!(refs, ["..", "a/.."]);
        let renamed = rename_data_files_to_index_refs(&base, &extracted, &refs, "Game/a.cue");
        assert_eq!(renamed.unwrap(), 0);
        assert_eq!(std::fs::read(track).unwrap(), b"data");
    }

    #[test]
    fn scummvm_keeps_the_game_tree_and_prefers_its_hook() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("game.zip");
        zip_of(
            &zip,
            &[
                ("readme.txt", b"notes"),
                ("Game/play.scummvm", b"scumm:atlantis"),
                ("Game/ATLANTIS.000", b"data"),
                ("Game/audio/speech.sof", b"speech"),
                ("__MACOSX/._play.scummvm", b"metadata"),
            ],
        );
        let tag = format!("scummvm-zip-{}", std::process::id());
        let rom = open_scummvm(&zip, &tag, &mut |_| {}).unwrap();
        assert_eq!(
            rom.effective_path,
            scratch_dir(&tag).join("game/Game/play.scummvm")
        );
        assert_eq!(
            std::fs::read(scratch_dir(&tag).join("game/Game/audio/speech.sof")).unwrap(),
            b"speech"
        );
        std::fs::remove_dir_all(scratch_dir(&tag)).unwrap();
    }

    #[test]
    fn scummvm_can_detect_a_game_in_a_solid_archive_without_a_hook() {
        let dir = tempfile::tempdir().unwrap();
        let archive = disc_7z(
            dir.path(),
            &[("ATLANTIS.000", b"first"), ("ATLANTIS.001", b"second")],
        );
        let tag = format!("scummvm-7z-{}", std::process::id());
        let rom = open_scummvm(&archive, &tag, &mut |_| {}).unwrap();
        assert_eq!(rom.effective_path.file_name().unwrap(), "ATLANTIS.000");
        assert!(rom.effective_path.with_extension("001").is_file());
        std::fs::remove_dir_all(scratch_dir(&tag)).unwrap();
    }

    #[test]
    fn vita3k_opens_its_own_zips() {
        assert!(opens_zips(Path::new("/c/vita3k/vita3k_libretro.dylib")));
    }

    #[test]
    fn the_largest_rom_in_a_7z_is_loaded() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("readme.txt"), b"not a rom").unwrap();
        std::fs::write(src.join("small.sfc"), b"small").unwrap();
        std::fs::write(src.join("game.sfc"), b"the whole game").unwrap();
        let archive = tmp.path().join("game.7z");
        sevenz_rust2::compress_to_path(&src, &archive).unwrap();

        let rom = open_rom(
            &archive,
            "test-7z",
            None,
            false,
            "sfc|smc",
            false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rom.bytes.as_deref(), Some(&b"the whole game"[..]));
        assert_eq!(rom.effective_path, tmp.path().join("game.sfc"));
    }

    #[test]
    fn unpacking_a_disc_from_a_7z_says_how_far_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("readme.txt"), b"not the disc").unwrap();
        let disc: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("Game.iso"), &disc).unwrap();
        let archive = tmp.path().join("Game.7z");
        sevenz_rust2::compress_to_path(&src, &archive).unwrap();
        let session = format!("test-7z-disc-{}", std::process::id());

        let mut said = Vec::new();
        let rom = open_rom(
            &archive,
            &session,
            None,
            true,
            "iso|chd",
            false,
            &mut |percent| {
                said.push(percent);
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&rom.effective_path).unwrap(), disc);
        assert!(rom
            .effective_path
            .starts_with(dunce::canonicalize(scratch_dir(&session)).unwrap()));
        let _ = std::fs::remove_dir_all(scratch_dir(&session));
        assert_eq!(said.first(), Some(&0));
        assert_eq!(said.last(), Some(&100));
        assert!(said.len() > 2 && said.is_sorted(), "{said:?}");
    }

    #[test]
    fn stale_scratch_dirs_of_dead_runners_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let live = tmp.path().join(format!("romp-rom-{}", std::process::id()));
        let dead = tmp.path().join("romp-rom-2147483000");
        let other = tmp.path().join("unrelated");
        for dir in [&live, &dead, &other] {
            std::fs::create_dir_all(dir.join("disc")).unwrap();
        }
        remove_stale_scratch(tmp.path());
        assert!(live.exists());
        assert!(!dead.exists());
        assert!(other.exists());
    }

    #[test]
    fn a_bad_archive_never_owns_an_existing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("kept");
        std::fs::create_dir(&cache).unwrap();
        let archive = tmp.path().join("bad.zip");
        std::fs::write(&archive, b"broken").unwrap();
        let save = cache.join("older.sav");
        let download = cache.join("concurrent.part");
        for file in [&save, &download] {
            std::fs::write(file, b"intact").unwrap();
        }
        assert!(open_rom(
            &archive,
            "bad",
            Some(&cache),
            true,
            "iso",
            false,
            &mut |_| {}
        )
        .is_err());
        for file in [save, download] {
            assert_eq!(std::fs::read(file).unwrap(), b"intact");
        }
    }

    #[test]
    fn a_failed_replacement_preserves_the_previous_disc_and_its_saves() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("kept");
        let archive = tmp.path().join("game.zip");
        zip_of(&archive, &[("old.iso", b"old")]);
        let (old, _) = launch(&archive, &cache);
        let save = old.with_extension("sav");
        std::fs::write(&save, b"intact").unwrap();
        understating_zip(&archive, "new.iso", &vec![0; 1_000_000], 10);
        assert!(open_rom(
            &archive,
            "failed",
            Some(&cache),
            true,
            "iso",
            false,
            &mut |_| {}
        )
        .is_err());
        assert_eq!(std::fs::read(old).unwrap(), b"old");
        assert_eq!(std::fs::read(save).unwrap(), b"intact");
    }

    #[test]
    fn an_existing_wii_u_folder_is_reused_without_unpacking() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("game.zip");
        let cache = tmp.path().join("kept");
        let primary = "game/code/start.rpx";
        zip_of(&archive, &[(primary, b"game")]);
        std::fs::create_dir_all(cache.join("game/code")).unwrap();
        std::fs::write(cache.join(primary), b"game").unwrap();
        UnpackedMarker::of(&archive, primary)
            .unwrap()
            .write(&cache)
            .unwrap();
        let game = open_rom(
            &archive,
            "legacy",
            Some(&cache),
            true,
            "rpx",
            false,
            &mut |_| panic!("already unpacked"),
        )
        .unwrap();
        assert_eq!(
            game.effective_path,
            dunce::canonicalize(cache.join(primary)).unwrap()
        );
    }

    #[test]
    fn two_launches_unpack_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("game.zip");
        let cache = tmp.path().join("kept");
        zip_of(&archive, &[("game.iso", &vec![1; 2 << 20])]);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                barrier.wait();
                launch(&archive, &cache)
            });
            let first = open_rom(
                &archive,
                "first",
                Some(&cache),
                true,
                "iso",
                false,
                &mut |p| {
                    if p == 0 {
                        barrier.wait();
                    }
                },
            )
            .unwrap();
            let (second, said) = other.join().unwrap();
            assert!(said.is_empty());
            assert_eq!(second, first.effective_path);
            assert_eq!(std::fs::read(second).unwrap(), vec![1; 2 << 20]);
        });
    }

    #[test]
    fn a_dead_runner_cannot_publish_half_a_disc() {
        const CHILD: &str = "ROMP_TEST_INTERRUPTED_UNPACK";
        if let Some(dir) = std::env::var_os(CHILD) {
            let root = PathBuf::from(dir);
            let _ = open_rom(
                &root.join("game.zip"),
                "interrupted",
                Some(&root.join("cache")),
                true,
                "iso",
                false,
                &mut |percent| {
                    if percent > 0 && percent < 100 {
                        std::process::exit(42);
                    }
                },
            );
            panic!("expected to stop partway through extraction");
        }
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("game.zip");
        let cache = tmp.path().join("cache");
        zip_of(&archive, &[("old.iso", b"old")]);
        let (old, _) = launch(&archive, &cache);
        zip_of(&archive, &[("new.iso", &vec![7; 2 << 20])]);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "archive::tests::a_dead_runner_cannot_publish_half_a_disc",
            ])
            .env(CHILD, tmp.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(42));
        assert_eq!(std::fs::read(old).unwrap(), b"old");
        let (game, said) = launch(&archive, &cache);
        assert!(!said.is_empty());
        assert_eq!(std::fs::read(game).unwrap(), vec![7; 2 << 20]);
        assert!(launch(&archive, &cache).1.is_empty());
    }

    #[test]
    fn a_scratch_collision_keeps_the_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("game.zip");
        zip_of(&archive, &[("game.scummvm", b"data")]);
        let session = format!("occupied-{}", std::process::id());
        let root = scratch_dir(&session);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("save"), b"progress").unwrap();
        assert!(open_scummvm(&archive, &session, &mut |_| {}).is_err());
        assert_eq!(std::fs::read(root.join("save")).unwrap(), b"progress");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn zip_of(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, data) in files {
            zip.start_file(*name, options).unwrap();
            std::io::Write::write_all(&mut zip, data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn a_generic_key_is_named_after_the_extracted_disc() {
        let tmp = tempfile::tempdir().unwrap();
        let zip = tmp.path().join("game.zip");
        let cache = tmp.path().join("cache");
        zip_of(
            &zip,
            &[
                ("folder/Test.wux", b"disc"),
                ("folder/game.key", b"key"),
                ("other/Test.key", b"wrong"),
            ],
        );
        let game = open_rom(
            &zip,
            "test",
            Some(&cache),
            true,
            "wua|wux|wud",
            false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            std::fs::read(game.effective_path.with_extension("key")).unwrap(),
            b"key"
        );
    }

    #[test]
    fn wii_u_disc_keys_stay_in_their_own_folder() {
        let disc = "Europe/Racer.wux";
        assert!(is_disc_relevant_entry("Europe/game.key", disc));
        assert!(is_disc_relevant_entry("Europe/Racer.KEY", disc));
        assert!(!is_disc_relevant_entry("USA/game.key", disc));
        assert!(!is_disc_relevant_entry("Europe/other.key", disc));
    }

    #[test]
    fn wii_u_images_stream_to_disk_with_their_key_and_reuse_the_cache() {
        for ext in ["wux", "WUD", "wua"] {
            let tmp = tempfile::tempdir().unwrap();
            let zip = tmp.path().join("game.zip");
            let cache = tmp.path().join("cache");
            zip_of(
                &zip,
                &[
                    (&format!("folder/game.{ext}"), b"disc"),
                    ("folder/game.key", b"key"),
                    ("other.key", b"ignored"),
                ],
            );
            let mut progress = Vec::new();
            for _ in 0..2 {
                let game = open_rom(
                    &zip,
                    "test",
                    Some(&cache),
                    true,
                    "wua|wux|wud",
                    false,
                    &mut |p| progress.push(p),
                )
                .unwrap();
                assert!(game.bytes.is_none());
                assert_eq!(std::fs::read(&game.effective_path).unwrap(), b"disc");
                assert_eq!(
                    std::fs::read(game.effective_path.with_extension("key")).unwrap(),
                    b"key"
                );
                assert!(!game.effective_path.with_file_name("other.key").exists());
            }
            assert_eq!(progress.iter().filter(|&&p| p == 0).count(), 1);
            assert_eq!(progress.last(), Some(&100));
        }
    }

    #[test]
    fn a_wii_u_folder_keeps_its_content_beside_code() {
        let tmp = tempfile::tempdir().unwrap();
        let zip = tmp.path().join("game.zip");
        let cache = tmp.path().join("cache");
        zip_of(
            &zip,
            &[
                ("game/code/game.rpx", b"code"),
                ("game/content/files/data", b"data"),
            ],
        );
        let game = open_rom(
            &zip,
            "test",
            Some(&cache),
            true,
            "rpx|tmd",
            false,
            &mut |_| {},
        )
        .unwrap();
        assert!(game.effective_path.ends_with("game/code/game.rpx"));
        assert_eq!(
            std::fs::read(cache.join(".romp-disc/game/content/files/data")).unwrap(),
            b"data"
        );
        for bad in [
            "../escape",
            "a/../../escape",
            "/absolute",
            "C:/other",
            "a\\..\\escape",
        ] {
            assert!(disc_path(bad, "title.tmd").is_err());
        }
    }

    fn cart(exefs_name: &[u8], flags7: u8) -> Vec<u8> {
        let mut b = vec![0u8; 0x4400];
        b[0x100..0x104].copy_from_slice(b"NCSD");
        b[0x120..0x124].copy_from_slice(&0x20u32.to_le_bytes());
        b[0x4100..0x4104].copy_from_slice(b"NCCH");
        b[0x418B] = 1;
        b[0x418F] = flags7;
        b[0x41A0..0x41A4].copy_from_slice(&1u32.to_le_bytes());
        b[0x4200..0x4200 + exefs_name.len()].copy_from_slice(exefs_name);
        b
    }

    fn unpacked(game: &[u8]) -> Vec<u8> {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("Game.zip");
        zip_of(&archive, &[("Game.3ds", game), ("readme.txt", b"hi")]);
        let session = format!(
            "test-3ds-{}",
            tmp.path().file_name().unwrap().to_string_lossy()
        );
        let rom = open_rom(
            &archive,
            &session,
            None,
            true,
            "3ds|cci|cxi",
            false,
            &mut |_| {},
        )
        .unwrap();
        let out = std::fs::read(&rom.effective_path).unwrap();
        let _ = std::fs::remove_dir_all(scratch_dir(&session));
        out
    }

    #[test]
    fn a_3ds_cart_unpacked_from_a_zip_plays() {
        let out = unpacked(&cart(b".code\0\0\0", 0));
        assert_eq!((out[0x418B], out[0x418F]), (0, 4));
        assert_eq!(out[..0x4100], cart(b".code\0\0\0", 0)[..0x4100]);
    }

    #[test]
    fn other_3ds_carts_are_unpacked_as_they_are() {
        for game in [
            cart(&[0x9c, 0x31, 0xe7, 0x02, 0x5a, 0xb0, 0x11, 0x7f], 0),
            cart(b".code\0\0\0", 4),
        ] {
            assert_eq!(unpacked(&game), game);
        }
    }

    const CUE: &[u8] =
        b"FILE \"Game (Track 01).bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n";

    #[test]
    fn a_zip_holding_only_a_disc_is_unpacked_even_for_cores_that_take_zips() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("Game.zip");
        zip_of(
            &archive,
            &[("Game.cue", CUE), ("Game (Track 01).bin", b"track")],
        );

        let mut said = Vec::new();
        let rom = open_rom(
            &archive,
            &format!("test-disc-zip-{}", std::process::id()),
            None,
            true,
            "cue|ccd|chd|toc|m3u|zip",
            true,
            &mut |percent| said.push(percent),
        )
        .unwrap();
        assert_eq!(said.first(), Some(&0));
        assert_eq!(said.last(), Some(&100));
        assert!(said.is_sorted());
        assert_eq!(rom.effective_path.file_name().unwrap(), "Game.cue");
        assert!(rom
            .effective_path
            .with_file_name("Game (Track 01).bin")
            .is_file());
        std::fs::remove_dir_all(scratch_dir(&format!(
            "test-disc-zip-{}",
            std::process::id()
        )))
        .unwrap();
    }

    fn disc_7z(dir: &Path, files: &[(&str, &[u8])]) -> PathBuf {
        let src = dir.join("src");
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir(&src).unwrap();
        for (name, data) in files {
            std::fs::write(src.join(name), data).unwrap();
        }
        let archive = dir.join("Game.7z");
        sevenz_rust2::compress_to_path(&src, &archive).unwrap();
        archive
    }

    fn launch(archive: &Path, cache: &Path) -> (PathBuf, Vec<u8>) {
        let mut said = Vec::new();
        let rom = open_rom(
            archive,
            "test-kept",
            Some(cache),
            true,
            "cue|iso|chd",
            false,
            &mut |percent| said.push(percent),
        )
        .unwrap();
        (rom.effective_path, said)
    }

    #[test]
    fn a_kept_disc_is_unpacked_once_and_then_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("kept");
        std::fs::create_dir(&cache).unwrap();
        let disc: Vec<u8> = (0..2_000_000u32).map(|i| (i % 251) as u8).collect();
        let archive = disc_7z(tmp.path(), &[("Game.iso", &disc)]);

        let (first, said) = launch(&archive, &cache);
        assert!(first.starts_with(dunce::canonicalize(&cache).unwrap()));
        assert_eq!(std::fs::read(&first).unwrap(), disc);
        assert_eq!(said.last(), Some(&100));

        std::fs::write(&first, b"left as it was").unwrap();
        let (second, said) = launch(&archive, &cache);
        assert_eq!(second, first);
        assert!(said.is_empty(), "{said:?}");
        assert_eq!(std::fs::read(&second).unwrap(), b"left as it was");
    }

    #[test]
    fn a_changed_archive_is_unpacked_again_without_the_old_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("kept");
        std::fs::create_dir(&cache).unwrap();
        let archive = disc_7z(
            tmp.path(),
            &[("Game.cue", CUE), ("Game (Track 01).bin", b"track")],
        );
        let (first, _) = launch(&archive, &cache);
        assert_eq!(first.file_name().unwrap(), "Game.cue");

        let archive = disc_7z(tmp.path(), &[("Game.iso", b"a bigger disc than before")]);
        let (second, said) = launch(&archive, &cache);
        assert_eq!(second.file_name().unwrap(), "Game.iso");
        assert!(!said.is_empty());
        assert!(!first.exists());
        assert!(!first.with_file_name("Game (Track 01).bin").exists());

        std::fs::write(&second, b"edited").unwrap();
        let later = std::fs::metadata(&archive).unwrap().modified().unwrap()
            + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let (third, said) = launch(&archive, &cache);
        assert!(!said.is_empty());
        assert_eq!(std::fs::read(&third).unwrap(), b"a bigger disc than before");
    }

    /// A zip whose `name` holds `body` but says it is `size` bytes long.
    fn understating_zip(path: &Path, name: &str, body: &[u8], size: u32) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut zip, body).unwrap();
        zip.finish().unwrap();
        let mut bytes = std::fs::read(path).unwrap();
        assert!(bytes.len() < body.len() / 100, "it inflates");
        let real = (body.len() as u32).to_le_bytes();
        let mut changed = 0;
        for (header, at) in [(b"PK\x03\x04", 22), (b"PK\x01\x02", 24)] {
            let starts: Vec<usize> = bytes
                .windows(4)
                .enumerate()
                .filter(|(_, w)| w == header)
                .map(|(i, _)| i + at)
                .collect();
            for start in starts {
                let field = &mut bytes[start..start + 4];
                if field == real {
                    field.copy_from_slice(&size.to_le_bytes());
                    changed += 1;
                }
            }
        }
        assert_eq!(changed, 2, "a size in each header");
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn an_archive_that_holds_more_than_it_says_is_not_unpacked_and_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let body = vec![0; 3_000_000];
        for (name, whole_path) in [("Game.iso", true), ("Game.sfc", true), ("Game.sfc", false)] {
            let archive = tmp.path().join("Game.zip");
            understating_zip(&archive, name, &body, 1000);
            let session = format!("test-bomb-{}-{name}-{whole_path}", std::process::id());
            let opened = open_rom(
                &archive,
                &session,
                None,
                whole_path,
                "iso|sfc",
                false,
                &mut |_| {},
            );
            let error = format!("{:#}", opened.err().expect(name));
            assert!(error.contains("declared"), "{error}");
            assert!(!scratch_dir(&session).exists(), "{name}");
        }
        let archive = tmp.path().join("Game.zip");
        understating_zip(&archive, "Game/play.scummvm", &body, 1000);
        let session = format!("test-bomb-scummvm-{}", std::process::id());
        assert!(open_scummvm(&archive, &session, &mut |_| {}).is_err());
        assert!(!scratch_dir(&session).exists());

        understating_zip(&archive, "Game.iso", &body, 1000);
        let cache = tmp.path().join("kept");
        std::fs::create_dir(&cache).unwrap();
        let kept = open_rom(
            &archive,
            "test-bomb-kept",
            Some(&cache),
            true,
            "iso",
            false,
            &mut |_| {},
        );
        assert!(kept.is_err());
        assert!(!cache.join(".romp-disc").exists());
    }

    #[test]
    fn a_kept_disc_without_its_marker_is_unpacked_again() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("kept");
        std::fs::create_dir_all(cache.join("half")).unwrap();
        std::fs::write(cache.join("Game.iso"), b"cut short").unwrap();
        std::fs::write(cache.join("half/left.bin"), b"over").unwrap();
        let archive = disc_7z(tmp.path(), &[("Game.iso", b"the whole disc")]);

        let (rom, said) = launch(&archive, &cache);
        assert!(!said.is_empty());
        assert_eq!(std::fs::read(&rom).unwrap(), b"the whole disc");
        assert_eq!(std::fs::read(cache.join("half/left.bin")).unwrap(), b"over");
        assert!(tmp.path().join("src/Game.iso").exists());
    }

    #[test]
    fn a_zip_with_more_than_a_disc_goes_whole_to_cores_that_take_zips() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("Doom.zip");
        zip_of(
            &archive,
            &[
                ("DOOM.EXE", b"exe"),
                ("cd/doom.cue", CUE),
                ("cd/Game (Track 01).bin", b"track"),
            ],
        );

        let rom = open_rom(
            &archive,
            "test-dos-zip",
            None,
            true,
            "zip|dosz|exe|cue|iso",
            true,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rom.effective_path, archive);
    }

    #[test]
    fn a_core_that_lists_zips_but_cant_boot_from_one_gets_the_game_unpacked() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("Game.zip");
        zip_of(
            &archive,
            &[
                ("Game - Disk 1.atr", b"disk one"),
                ("Game - Disk 2.atr", b"disk 2"),
            ],
        );

        let rom = open_rom(
            &archive,
            &format!("test-atari-zip-{}", std::process::id()),
            None,
            true,
            "xfd|atr|zip|xex",
            false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(rom.effective_path.file_name().unwrap(), "Game - Disk 1.atr");
        assert_eq!(std::fs::read(&rom.effective_path).unwrap(), b"disk one");
        std::fs::remove_dir_all(scratch_dir(&format!(
            "test-atari-zip-{}",
            std::process::id()
        )))
        .unwrap();
    }

    #[test]
    fn a_core_plays_the_files_it_lists_and_romps_own_playlists() {
        let jaguar = "j64|jag|rom|abs|cof|bin|prg|cue|cdi|chd";
        assert!(plays(jaguar, Path::new("/g/Game.CUE")));
        assert!(!plays(jaguar, Path::new("/g/Battle Morph.bigpimg")));
        assert!(!plays(jaguar, Path::new("/g/no-extension")));
        assert!(plays(jaguar, Path::new("/g/Game.m3u")));
        assert!(plays("", Path::new("/g/anything.xyz")));
    }

    #[test]
    fn only_cores_known_to_boot_from_zips_get_them_whole() {
        for core in [
            "fbneo_libretro.dylib",
            "dosbox_pure_libretro.so",
            "puae_libretro.dll",
            "vice_x64sc_libretro.dylib",
            "vice_xvic_libretro.so",
        ] {
            assert!(
                opens_zips(Path::new("/cores/x").join(core).as_path()),
                "{core}"
            );
        }
        for core in [
            "atari800_libretro.dylib",
            "cap32_libretro.so",
            "fuse_libretro.dll",
            "snes9x_libretro.dylib",
        ] {
            assert!(
                !opens_zips(Path::new("/cores/x").join(core).as_path()),
                "{core}"
            );
        }
    }
}
