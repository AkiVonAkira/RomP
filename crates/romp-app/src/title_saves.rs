//! In-game saves made up of several files inside a game’s private storage.
use crate::azahar_saves::{is_save_folder, linked, name_inside, pack_changed, read_named, Files};
use crate::swap::{New, Target, ANY_CASE};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub struct Layout {
    pub folder: &'static str,
    // None for a dedicated save folder without per-title subdirectories.
    titles: Option<&'static str>,
    user_only: bool,
}

pub const SCUMMVM: Layout = Layout {
    folder: "scummvm",
    titles: None,
    user_only: false,
};
pub const VITA: Layout = Layout {
    folder: "vita3k",
    titles: Some("ux0/user/00/savedata"),
    user_only: false,
};
// 00050000 holds application saves. System accounts, installed titles, DLC,
// updates, and the per-title meta folder never travel with a Wii U save.
pub const CEMU: Layout = Layout {
    folder: "Cemu",
    titles: Some("mlc01/usr/save/00050000"),
    user_only: true,
};

pub fn layout(core: &str) -> Option<Layout> {
    match core {
        "scummvm" => Some(SCUMMVM),
        "vita3k" => Some(VITA),
        "cemu" => Some(CEMU),
        _ => None,
    }
}

impl Layout {
    fn valid_title(self, id: &str) -> bool {
        !self.user_only || (id.len() == 8 && id.bytes().all(|c| c.is_ascii_hexdigit()))
    }

    fn is_save_file(self, name: &str) -> bool {
        if name
            .split('/')
            .any(|p| matches!(p, "" | "." | "..") || p.contains(['\\', ':']))
        {
            return false;
        }
        let Some(titles) = self.titles else {
            return true;
        };
        let Some((id, file)) = name
            .strip_prefix(titles)
            .and_then(|s| s.strip_prefix('/'))
            .and_then(|s| s.split_once('/'))
        else {
            return false;
        };
        self.valid_title(id) && (!self.user_only || file.starts_with("user/"))
    }

    fn title_folders(self, root: &Path) -> io::Result<Vec<PathBuf>> {
        let titles = match self.titles {
            None => vec![root.to_owned()],
            Some(titles) => crate::azahar_saves::dirs(&root.join(titles))?
                .into_iter()
                .filter(|path| {
                    path.file_name()
                        .is_some_and(|id| self.valid_title(&id.to_string_lossy()))
                })
                .collect(),
        };
        let mut found = Vec::new();
        for title in titles {
            if !is_save_folder(&title)? {
                continue;
            }
            if !self.user_only {
                found.push(title);
                continue;
            }
            let user = title.join("user");
            if is_save_folder(&user)? {
                found.push(user);
            }
        }
        Ok(found)
    }

    /// The game's save files, by their names in a zip, sorted.
    fn save_files(self, root: &Path) -> io::Result<Files> {
        let mut files = Vec::new();
        for folder in self.title_folders(root)? {
            crate::azahar_saves::files_in(&folder, &mut files)?;
        }
        read_named(files.into_iter().map(|path| {
            let name = name_inside(root, &path).filter(|name| self.is_save_file(name));
            (name, path)
        }))
    }

    /// The game's saves as a zip that comes out the same whenever they haven't changed.
    /// `None` when there are none.
    pub fn pack(self, root: &Path) -> io::Result<Option<Vec<u8>>> {
        crate::azahar_saves::zip_files(&self.save_files(root)?)
    }

    /// Packs the game's saves into `zip`, writing it only when they changed, as Azahar's are.
    pub fn pack_into(self, root: &Path, zip: &Path) -> io::Result<()> {
        pack_changed(zip, &self.save_files(root)?, |bytes| self.read_zip(bytes))
    }

    /// The files of a save zip, refused whole if any entry lies outside a game's saves.
    pub fn read_zip(self, bytes: &[u8]) -> io::Result<Files> {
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
            if !self.is_save_file(&name) {
                return Err(bad(format!("{name} is outside the game save folder")));
            }
            let mut body = Vec::new();
            entry.read_to_end(&mut body)?;
            files.push((name, body));
        }
        if files.is_empty() {
            return Err(bad("no save files in archive".into()));
        }
        Ok(files)
    }

    /// What a save zip's files replace: the game's saves, all of them. Other system files stay.
    pub fn targets(self, root: &Path, files: Files) -> io::Result<Vec<Target>> {
        let live = self.title_folders(root)?;
        let depth = self.titles.map_or(0, |titles| {
            titles.split('/').count() + if self.user_only { 2 } else { 1 }
        });
        crate::swap::folders(root, live, files, |_| depth, ANY_CASE)
    }
}

/// What is at a path, or None when nothing is.
fn meta_of(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Saves kept by a program outside RomP, such as Lichii's NAND or a native port's own folder,
/// synced as one zip. Each entry names where a file or folder goes in the zip and where it is
/// here, so the zip is the same on every computer however the paths differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub(crate) port: Option<PathBuf>,
    entries: Vec<(String, PathBuf)>,
}

#[cfg(test)]
thread_local! { static TEST_REPARSE: std::cell::Cell<u32> = const {std::cell::Cell::new(0)}; }

#[cfg(windows)]
fn reparse_tag(path: &Path, meta: &std::fs::Metadata) -> io::Result<u32> {
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Ok(0);
    }
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // The handle stays open and FileAttributeTagInfo writes exactly this structure.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.ReparseTag)
}

fn redirects(_path: &Path, _meta: &std::fs::Metadata) -> io::Result<bool> {
    #[cfg(windows)]
    let tag = reparse_tag(_path, _meta)?;
    #[cfg(not(windows))]
    let tag = 0u32;
    #[cfg(test)]
    let tag = if TEST_REPARSE.get() != 0 {
        TEST_REPARSE.get()
    } else {
        tag
    };
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xa000000c;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa0000003;
    Ok(matches!(
        tag,
        IO_REPARSE_TAG_SYMLINK | IO_REPARSE_TAG_MOUNT_POINT
    ))
}

impl Folder {
    pub fn new(entries: Vec<(String, PathBuf)>) -> Option<Folder> {
        (!entries.is_empty() && entries.iter().all(|(name, _)| safe_name(name))).then_some(Folder {
            entries,
            port: None,
        })
    }

    pub fn port(root: &Path, entries: Vec<(String, PathBuf)>) -> Option<Self> {
        let mut folder = Self::new(entries)?;
        folder.port = Some(root.to_owned());
        Some(folder)
    }

    fn entry_of(&self, name: &str) -> Option<&(String, PathBuf)> {
        if !safe_name(name) {
            return None;
        }
        self.entries.iter().find(|(prefix, _)| {
            name == prefix
                || name
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    pub(crate) fn check_paths(&self) -> io::Result<()> {
        let Some(root) = &self.port else {
            return Ok(());
        };
        let check = |part: &Path| -> io::Result<()> {
            if let Some(meta) = meta_of(part)? {
                if meta.is_symlink() || redirects(part, &meta)? {
                    return Err(linked(part.to_owned()));
                }
            }
            Ok(())
        };
        check(root)?;
        for (_, path) in &self.entries {
            let mut part = root.clone();
            for component in path.strip_prefix(root).map_err(io::Error::other)? {
                part.push(component);
                check(&part)?;
            }
        }
        Ok(())
    }

    pub(crate) fn save_files(&self) -> io::Result<Files> {
        self.check_paths()?;
        let mut found = Vec::new();
        for (prefix, path) in &self.entries {
            let Some(meta) = meta_of(path)? else {
                continue;
            };
            if meta.is_symlink() {
                return Err(linked(path.clone()));
            }
            if meta.is_file() {
                found.push((Some(prefix.clone()), path.clone()));
                continue;
            }
            if !meta.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            crate::azahar_saves::files_in(path, &mut files)?;
            found.extend(files.into_iter().map(|file| {
                let name = name_inside(path, &file).map(|name| format!("{prefix}/{name}"));
                (name.filter(|name| safe_name(name)), file)
            }));
        }
        read_named(found)
    }

    /// Packs the saves into `zip`, writing it only when they changed. With no saves, any zip
    /// there is left as it is.
    pub fn pack_into(&self, zip: &Path) -> io::Result<()> {
        pack_changed(zip, &self.save_files()?, |bytes| self.read_zip(bytes))
    }

    /// The files of a save zip, refused whole if any entry lies outside these saves.
    pub fn read_zip(&self, bytes: &[u8]) -> io::Result<Files> {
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
            if self.entry_of(&name).is_none() {
                return Err(bad(format!("{name} is outside the game save folder")));
            }
            let mut body = Vec::new();
            entry.read_to_end(&mut body)?;
            files.push((name, body));
        }
        if files.is_empty() {
            return Err(bad("no save files in archive".into()));
        }
        Ok(files)
    }

    /// Port downloads change players. Entries missing from the new save must not
    /// leave the last player’s files behind.
    pub fn targets(&self, files: Files) -> io::Result<Vec<Target>> {
        self.check_paths()?;
        crate::swap::no_clash(&files, ANY_CASE)?;
        let mut targets: Vec<Target> = Vec::new();
        for (name, body) in files {
            let (prefix, path) = self.entry_of(&name).expect("read_zip checked every entry");
            let at = targets.iter().position(|t| t.path == *path);
            let new = match name[prefix.len()..].strip_prefix('/') {
                None => New::File(body),
                Some(rest) => New::Folder(vec![(rest.split('/').collect(), body)]),
            };
            match (at.map(|i| &mut targets[i].new), new) {
                (None, new) => targets.push(Target {
                    path: path.clone(),
                    new,
                }),
                (Some(New::Folder(files)), New::Folder(more)) => files.extend(more),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{name} is there twice"),
                    ))
                }
            }
        }
        if self.port.is_some() {
            for (_, path) in &self.entries {
                if !targets.iter().any(|t| t.path == *path) && meta_of(path)?.is_some() {
                    targets.push(Target {
                        path: path.clone(),
                        new: New::Nothing,
                    });
                }
            }
        }
        Ok(targets)
    }
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .split('/')
            .all(|p| !matches!(p, "" | "." | "..") && !p.contains(['\\', ':']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn port_reparse_tags_allow_cloud_and_compressed_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, "slot", b"data");
        let folder = Folder::port(root, vec![("slot".into(), root.join("slot"))]).unwrap();
        for (tag, allowed) in [
            (0xa000000c, false),
            (0xa0000003, false),
            (0x9000001a, true),
            (0x80000017, true),
        ] {
            TEST_REPARSE.set(tag);
            let result = folder.save_files();
            TEST_REPARSE.set(0);
            assert_eq!(result.is_ok(), allowed, "tag {tag:#x}: {result:?}");
        }
    }

    const SAVE: &str = "ux0/user/00/savedata/PCSE00286/MainData.bin";
    const TROPHY: &str = "ux0/user/00/trophy/data/NPWR04600_00/TROPUSR.DAT";
    const REGISTRY: &str = "vd0/registry/system.dreg";

    fn unpack(layout: Layout, root: &Path, zip: &[u8]) -> io::Result<()> {
        crate::swap::replace(root, &layout.targets(root, layout.read_zip(zip)?)?)
    }

    fn put(root: &Path, name: &str, body: &[u8]) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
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
    fn cemu_syncs_all_users_but_no_system_data_or_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let user = "mlc01/usr/save/00050000/1010ed00/user/80000001/userdata.dat";
        let common = "mlc01/usr/save/00050000/1010ed00/user/common/data";
        let meta = "mlc01/usr/save/00050000/1010ed00/meta/meta.xml";
        let system = "mlc01/usr/save/00050010/1004a200/user/common/db/FFL_HDB.dat";
        for name in [meta, system] {
            put(root, name, b"local");
        }
        assert!(CEMU.pack(root).unwrap().is_none());
        for name in [user, common] {
            put(root, name, b"progress");
        }
        let zip = CEMU.pack(root).unwrap().unwrap();
        assert_eq!(CEMU.read_zip(&zip).unwrap().len(), 2);
        for bad in [
            system,
            meta,
            "mlc01/usr/save/00050000/1010ed00/user/../bad",
            "mlc01/usr/save/00050000/invalid/user/data",
        ] {
            assert!(unpack(CEMU, root, &zip_of(&[(bad, b"bad")])).is_err());
        }
        put(root, user, b"new");
        unpack(CEMU, root, &zip).unwrap();
        assert_eq!(std::fs::read(root.join(user)).unwrap(), b"progress");
        assert_eq!(std::fs::read(root.join(meta)).unwrap(), b"local");
        assert_eq!(CEMU.pack(root).unwrap().unwrap(), zip);
    }

    #[test]
    fn only_savedata_counts() {
        assert!(VITA.is_save_file(SAVE));
        for name in [
            TROPHY,
            REGISTRY,
            "ux0/user/00/savedata/PCSE00286",
            "ux0/user/00/savedata/../x/y",
            "ux0/user/00/savedata/PCSE00286/../../../../vd0/x",
            "ux0/app/PCSE00286/eboot.bin",
        ] {
            assert!(!VITA.is_save_file(name), "{name}");
        }
    }

    #[test]
    fn saves_round_trip_and_leave_the_rest_alone() {
        let here = tempfile::tempdir().unwrap();
        put(here.path(), SAVE, b"progress");
        put(here.path(), TROPHY, b"mine");
        put(here.path(), REGISTRY, b"settings");
        let zip = VITA.pack(here.path()).unwrap().unwrap();
        let files = VITA.read_zip(&zip).unwrap();
        assert_eq!(files, [(SAVE.to_string(), b"progress".to_vec())]);

        let there = tempfile::tempdir().unwrap();
        put(there.path(), TROPHY, b"theirs");
        put(
            there.path(),
            "ux0/user/00/savedata/PCSE00286/Old.bin",
            b"stale",
        );
        unpack(VITA, there.path(), &zip).unwrap();
        assert_eq!(std::fs::read(there.path().join(SAVE)).unwrap(), b"progress");
        assert_eq!(std::fs::read(there.path().join(TROPHY)).unwrap(), b"theirs");
        assert!(!there.path().join(REGISTRY).exists());
        assert!(!there
            .path()
            .join("ux0/user/00/savedata/PCSE00286/Old.bin")
            .exists());

        let empty = tempfile::tempdir().unwrap();
        assert!(VITA.pack(empty.path()).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_save_with_a_file_that_cannot_go_in_a_zip_is_refused_whole() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SAVE, b"progress");
        let odd = "ux0/user/00/savedata/PCSE00286/12:30.bin";
        put(dir.path(), odd, b"ONLY");
        assert!(VITA.pack(dir.path()).is_err());
        assert!(VITA
            .pack_into(dir.path(), &dir.path().join("save.zip"))
            .is_err());

        let path = dir.path().join("ux0/user/00/savedata/PCSE00286");
        let outside = Folder::new(vec![("save".into(), path)]).unwrap();
        assert!(outside.save_files().is_err());
        std::fs::remove_file(dir.path().join(odd)).unwrap();
        assert_eq!(outside.save_files().unwrap().len(), 1);
        assert!(VITA.pack(dir.path()).unwrap().is_some());
    }

    #[test]
    fn a_zip_reaching_outside_savedata_is_refused() {
        for name in [REGISTRY, "../x", TROPHY] {
            let zip = zip_of(&[(SAVE, b"progress"), (name, b"bad")]);
            assert!(VITA.read_zip(&zip).is_err(), "{name}");
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SAVE, b"kept");
            assert!(unpack(VITA, dir.path(), &zip).is_err());
            assert_eq!(std::fs::read(dir.path().join(SAVE)).unwrap(), b"kept");
        }
    }
}
