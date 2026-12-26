//! A 3DS game's saves, kept by Azahar as folders, travel to RomM as one zip.

use crate::swap::{told_apart_by, Target, ANY_CASE};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The folder in a game's save folder that Azahar keeps everything in.
pub const FOLDER: &str = "Azahar";
const TITLES: [&str; 2] = ["sdmc", "Nintendo 3DS"];

/// Whether a `/`-separated path, relative to Azahar's folder, is a file in a game's save data
/// or extra data: `sdmc/Nintendo 3DS/<a>/<b>/title/<hi>/<lo>/data/…` or `…/<b>/extdata/…`.
fn is_save_file(name: &str) -> bool {
    let parts: Vec<&str> = name.split('/').collect();
    let plain = |p: &&str| !p.is_empty() && *p != "." && *p != ".." && !p.contains('\\');
    if !parts.iter().all(plain) || parts.len() < 5 || parts[..2] != TITLES {
        return false;
    }
    match parts[4] {
        "title" => parts.len() > 8 && parts[7] == "data",
        "extdata" => parts.len() > 5,
        _ => false,
    }
}

/// A link where a game's saves are. RomP doesn't follow it: the saves of other games may be
/// behind it, and a save that came down would replace those too.
#[derive(Debug, thiserror::Error)]
#[error("{} is a link", .0.display())]
pub(crate) struct Linked(pub PathBuf);

pub(crate) fn linked(path: PathBuf) -> io::Error {
    io::Error::other(Linked(path))
}

/// The folders in a folder and the links in it, or none when it isn't there. One that can't be
/// read is an error, or the saves in it would pass for deleted.
pub(crate) fn dirs(path: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        if (kind.is_dir() || kind.is_symlink()) && !crate::swap::is_leftover(&entry.file_name()) {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// Whether a save folder is there. A link is an error.
pub(crate) fn is_save_folder(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_symlink() => Err(linked(path.to_path_buf())),
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Every `title/<hi>/<lo>/<leaf>` and `extdata` folder in Azahar's folder; `leaf` picks
/// `data` (saves) or `content` (installed games, where links are passed over).
fn title_folders(azahar: &Path, leaf: &str) -> io::Result<Vec<PathBuf>> {
    let saves = leaf == "data";
    let folder =
        |path: &PathBuf| is_save_folder(path).or_else(|e| if saves { Err(e) } else { Ok(false) });
    let inside = |path: &Path| -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for path in dirs(path)? {
            if folder(&path)? {
                found.push(path);
            }
        }
        Ok(found)
    };
    let ids = azahar.join(TITLES[0]).join(TITLES[1]);
    let mut wanted = Vec::new();
    for a in inside(&ids)? {
        for b in inside(&a)? {
            for hi in inside(&b.join("title"))? {
                for lo in inside(&hi)? {
                    wanted.push(lo.join(leaf));
                }
            }
            if saves {
                wanted.push(b.join("extdata"));
            }
        }
    }
    let mut found = Vec::new();
    for path in wanted {
        if folder(&path)? {
            found.push(path);
        }
    }
    Ok(found)
}

pub(crate) fn files_in(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files_in(&entry.path(), out)?;
        } else if kind.is_symlink() {
            return Err(linked(entry.path()));
        } else if kind.is_file() {
            out.push(entry.path());
        }
    }
    Ok(())
}

/// The game's save files, by their names in a zip, sorted.
fn save_files(azahar: &Path) -> io::Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    for folder in title_folders(azahar, "data")? {
        files_in(&folder, &mut files)?;
    }
    read_named(files.into_iter().map(|path| {
        let name = name_inside(azahar, &path).filter(|name| is_save_file(name));
        (name, path)
    }))
}

/// A file's path inside a folder as a zip names it, or None when a zip can't on every computer.
pub(crate) fn name_inside(root: &Path, path: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = path
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect();
    Some(parts?.join("/"))
}

/// The files with their names in a zip, sorted. One that can't go in is an error: without it the
/// zip would be sent, and come back, as the whole save.
pub(crate) fn read_named(
    files: impl IntoIterator<Item = (Option<String>, PathBuf)>,
) -> io::Result<Files> {
    let mut named = files
        .into_iter()
        .map(|(name, path)| match name {
            Some(name) => Ok((name, path)),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} has a name RomP can't sync", path.display()),
            )),
        })
        .collect::<io::Result<Vec<_>>>()?;
    named.sort();
    named
        .into_iter()
        .map(|(name, path)| Ok((name, std::fs::read(path)?)))
        .collect()
}

/// The game's saves as a zip that comes out the same whenever they haven't changed: sorted,
/// with fixed times and permissions. `None` when there are none.
pub fn pack(azahar: &Path) -> io::Result<Option<Vec<u8>>> {
    zip_files(&save_files(azahar)?)
}

pub(crate) fn zip_files(files: &[(String, Vec<u8>)]) -> io::Result<Option<Vec<u8>>> {
    if files.is_empty() {
        return Ok(None);
    }
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644);
    let mut out = io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut out);
    for (name, body) in files {
        zip.start_file(name.as_str(), options)
            .map_err(io::Error::other)?;
        zip.write_all(body)?;
    }
    zip.finish().map_err(io::Error::other)?;
    Ok(Some(out.into_inner()))
}

/// Packs the game's saves into `zip`, writing it only when they changed. With no saves, any
/// zip there is left as it is.
/// The zip there is kept whenever it holds the same files, however it was packed, so a
/// save downloaded from RomM stays as it came and nothing is compressed for nothing.
pub fn pack_into(azahar: &Path, zip: &Path) -> io::Result<()> {
    pack_changed(zip, &save_files(azahar)?, read_zip)
}

pub(crate) type Files = Vec<(String, Vec<u8>)>;

pub(crate) fn pack_changed(
    zip: &Path,
    files: &[(String, Vec<u8>)],
    read: impl Fn(&[u8]) -> io::Result<Files>,
) -> io::Result<()> {
    let unchanged = std::fs::read(zip)
        .ok()
        .and_then(|bytes| read(&bytes).ok())
        .is_some_and(|there| same_files(&there, files, ANY_CASE));
    if unchanged {
        return Ok(());
    }
    match zip_files(files)? {
        Some(bytes) => {
            crate::saves::replace_file(zip, &bytes)?;
            crate::accounts::remember(zip, false)
        }
        None => Ok(()),
    }
}

/// Whether two lists are of the same files. A folder keeps the letter case it was made with,
/// which where case makes no difference may not be the zip's, and is no change to the save.
fn same_files(a: &[(String, Vec<u8>)], b: &[(String, Vec<u8>)], any_case: bool) -> bool {
    fn by_name(files: &[(String, Vec<u8>)], any_case: bool) -> BTreeMap<String, &[u8]> {
        let named = files.iter();
        named
            .map(|(name, body)| (told_apart_by(name, any_case), &body[..]))
            .collect()
    }
    a.len() == b.len() && by_name(a, any_case) == by_name(b, any_case)
}

/// The files of a save zip, refused whole if any entry lies outside a game's saves.
pub fn read_zip(bytes: &[u8]) -> io::Result<Files> {
    let bad = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    let mut archive =
        zip::ZipArchive::new(io::Cursor::new(bytes)).map_err(|e| bad(e.to_string()))?;
    let mut files = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| bad(e.to_string()))?;
        let name = entry.name().map_err(|e| bad(e.to_string()))?.to_string();
        if entry.is_dir() {
            continue;
        }
        if !is_save_file(&name) {
            return Err(bad(format!("{name} isn't a 3DS save")));
        }
        let mut body = Vec::new();
        entry.read_to_end(&mut body)?;
        files.push((name, body));
    }
    Ok(files)
}

/// What a save zip's files replace: the game's saves, all of them. Installed games stay.
pub fn targets(azahar: &Path, files: Vec<(String, Vec<u8>)>) -> io::Result<Vec<Target>> {
    let live = title_folders(azahar, "data")?;
    let depth = |name: &str| match name.split('/').nth(4) {
        Some("extdata") => 5,
        _ => 8,
    };
    crate::swap::folders(azahar, live, files, depth, ANY_CASE)
}

/// Removes the games Azahar installed from CIAs, keeping their saves.
pub fn remove_installed(azahar: &Path) -> io::Result<()> {
    for folder in title_folders(azahar, "content")? {
        std::fs::remove_dir_all(folder)?;
    }
    Ok(())
}

/// Frees the space a deleted game's CIA installs took, for the game and each file it was
/// started with. Its saves stay.
pub fn remove_installed_for_game(save_dir: &Path) {
    let variants = std::fs::read_dir(save_dir.join(crate::saves::VARIANTS))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path());
    for game in std::iter::once(save_dir.to_path_buf()).chain(variants) {
        if let Err(e) = remove_installed(&game.join(FOLDER)) {
            tracing::warn!("removing installed 3DS games in {}: {e}", game.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const SAVE: &str = "sdmc/Nintendo 3DS/0000/0000/title/00040000/00055d00/data/00000001/main";
    const EXTDATA: &str = "sdmc/Nintendo 3DS/0000/0000/extdata/00000000/0000055d/00000000/00000001";
    const INSTALLED: &str =
        "sdmc/Nintendo 3DS/0000/0000/title/00040000/00055d00/content/00000000.app";

    fn unpack(azahar: &Path, zip: &[u8]) -> io::Result<()> {
        crate::swap::replace(azahar, &targets(azahar, read_zip(zip)?)?)
    }

    fn put(root: &Path, name: &str, body: &[u8]) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn names(zip: &[u8]) -> Vec<String> {
        let archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
        archive
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect()
    }

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut out);
        for (name, body) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
        out.into_inner()
    }

    #[test]
    fn no_saves_means_no_zip() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(pack(dir.path()).unwrap(), None);
        assert_eq!(pack(&dir.path().join("missing")).unwrap(), None);
        put(dir.path(), INSTALLED, b"game");
        put(dir.path(), "shaders/vulkan/cache", b"x");
        assert_eq!(pack(dir.path()).unwrap(), None);
    }

    #[test]
    fn packing_twice_gives_the_same_bytes() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SAVE, b"save");
        put(dir.path(), EXTDATA, b"extra");
        let first = pack(dir.path()).unwrap().unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        for name in [SAVE, EXTDATA] {
            let file = std::fs::File::options()
                .write(true)
                .open(dir.path().join(name))
                .unwrap();
            file.set_modified(later).unwrap();
        }
        assert_eq!(pack(dir.path()).unwrap().unwrap(), first);
    }

    #[test]
    fn only_saves_go_in() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SAVE, b"save");
        put(dir.path(), EXTDATA, b"extra");
        put(dir.path(), INSTALLED, b"game");
        put(dir.path(), "config/qt-config.ini", b"x");
        put(dir.path(), "log/azahar_log.txt", b"x");
        let zip = pack(dir.path()).unwrap().unwrap();
        assert_eq!(names(&zip), [EXTDATA, SAVE]);
    }

    #[test]
    fn saves_round_trip() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(a.path(), SAVE, b"save");
        put(a.path(), EXTDATA, b"extra");
        let zip = pack(a.path()).unwrap().unwrap();
        unpack(&b.path().join("Azahar"), &zip).unwrap();
        assert_eq!(pack(&b.path().join("Azahar")).unwrap().unwrap(), zip);
    }

    #[test]
    fn unpacking_replaces_saves_and_leaves_installed_content() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(a.path(), SAVE, b"new");
        put(b.path(), SAVE, b"old");
        let stale = SAVE.replace("/main", "/stale");
        put(b.path(), &stale, b"stale");
        put(b.path(), EXTDATA, b"old extra");
        put(b.path(), INSTALLED, b"game");
        unpack(b.path(), &pack(a.path()).unwrap().unwrap()).unwrap();
        assert_eq!(std::fs::read(b.path().join(SAVE)).unwrap(), b"new");
        assert!(!b.path().join(stale).exists());
        assert!(!b.path().join(EXTDATA).exists());
        assert_eq!(std::fs::read(b.path().join(INSTALLED)).unwrap(), b"game");
    }

    #[test]
    fn unsafe_entries_are_refused_and_nothing_changes() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SAVE, b"mine");
        let escape = format!("{SAVE}/../../../../../../../../../../escaped");
        for bad in [
            "../x",
            "/abs",
            "config/qt-config.ini",
            INSTALLED,
            escape.as_str(),
            "sdmc/Nintendo 3DS/0000/0000/title/00040000/00055d00/data",
        ] {
            let zip = zip_of(&[(SAVE, b"theirs"), (bad, b"x")]);
            assert!(unpack(dir.path(), &zip).is_err(), "{bad}");
            assert_eq!(std::fs::read(dir.path().join(SAVE)).unwrap(), b"mine");
        }
        assert!(unpack(dir.path(), b"not a zip").is_err());
        assert_eq!(std::fs::read(dir.path().join(SAVE)).unwrap(), b"mine");
    }

    #[test]
    fn pack_into_leaves_an_unchanged_zip_alone() {
        let dir = tempfile::tempdir().unwrap();
        let azahar = dir.path().join(FOLDER);
        let zip = dir.path().join("azahar-saves.zip");
        pack_into(&azahar, &zip).unwrap();
        assert!(!zip.exists(), "no saves, no zip");
        put(&azahar, SAVE, b"save");
        pack_into(&azahar, &zip).unwrap();
        let past = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&zip)
            .unwrap()
            .set_modified(past)
            .unwrap();
        pack_into(&azahar, &zip).unwrap();
        assert_eq!(std::fs::metadata(&zip).unwrap().modified().unwrap(), past);
        put(&azahar, SAVE, b"played");
        pack_into(&azahar, &zip).unwrap();
        assert_ne!(std::fs::metadata(&zip).unwrap().modified().unwrap(), past);
    }

    #[test]
    fn a_folder_that_kept_its_letter_case_is_no_change_where_case_makes_none() {
        let file = |name: &str, body: &[u8]| (name.to_string(), body.to_vec());
        let zip = [file("t/PCSE00286/b", b"2"), file("t/PCSE00286/a", b"1")];
        let here = [file("t/pcse00286/a", b"1"), file("t/pcse00286/b", b"2")];
        assert!(same_files(&zip, &here, true));
        assert!(!same_files(&zip, &here, false));
        let played = [file("t/pcse00286/a", b"9"), file("t/pcse00286/b", b"2")];
        assert!(!same_files(&zip, &played, true));
        assert!(!same_files(&zip, &here[..1], true));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_title_is_passed_over_when_freeing_installed_games() {
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        put(dir.path(), INSTALLED, b"game");
        put(elsewhere.path(), "000aaa00/content/00000000.app", b"mine");
        let titles = dir
            .path()
            .join("sdmc/Nintendo 3DS/0000/0000/title/00040000");
        let link = titles.join("000aaa00");
        std::os::unix::fs::symlink(elsewhere.path().join("000aaa00"), &link).unwrap();
        remove_installed(dir.path()).unwrap();
        assert!(!dir.path().join(INSTALLED).exists());
        assert!(link.join("content/00000000.app").exists());
    }

    #[test]
    fn deleting_a_game_frees_every_installed_copy_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let variant = dir.path().join(crate::saves::VARIANTS).join("Disc");
        for game in [dir.path(), variant.as_path()] {
            put(&game.join(FOLDER), SAVE, b"save");
            put(&game.join(FOLDER), INSTALLED, b"game");
        }
        remove_installed_for_game(dir.path());
        for game in [dir.path(), variant.as_path()] {
            assert!(game.join(FOLDER).join(SAVE).exists());
            assert!(!game.join(FOLDER).join(INSTALLED).exists());
        }
        remove_installed_for_game(&dir.path().join("never played"));
    }

    #[test]
    fn pack_into_leaves_a_zip_with_the_same_saves_alone_however_it_was_packed() {
        let dir = tempfile::tempdir().unwrap();
        let azahar = dir.path().join(FOLDER);
        put(&azahar, SAVE, b"save");
        let zip = dir.path().join("azahar-saves.zip");
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut out);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file(SAVE, options).unwrap();
        writer.write_all(b"save").unwrap();
        writer.finish().unwrap();
        let stored = out.into_inner();
        std::fs::write(&zip, &stored).unwrap();
        pack_into(&azahar, &zip).unwrap();
        assert_eq!(std::fs::read(&zip).unwrap(), stored);
    }

    #[test]
    fn removing_installed_content_keeps_saves() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SAVE, b"save");
        put(dir.path(), INSTALLED, b"game");
        remove_installed(dir.path()).unwrap();
        remove_installed(&dir.path().join("missing")).unwrap();
        assert!(dir.path().join(SAVE).exists());
        assert!(!dir.path().join(INSTALLED).parent().unwrap().exists());
    }
}
