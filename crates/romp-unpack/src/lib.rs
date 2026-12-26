mod names;
mod space;
mod stage;

use anyhow::{Context, Result};
use space::Room;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};

pub use space::write;
pub use stage::Stage;

pub fn all(name: &str) -> io::Result<Option<PathBuf>> {
    Ok(Some(PathBuf::from(name)))
}

/// Solid 7z blocks must be decoded in one pass. Plan the selected entries from
/// metadata first, then consume each entry in archive order.
pub fn extract(
    reader: impl Read + Seek,
    ext: &str,
    dir: &Path,
    select: impl Fn(&str) -> io::Result<Option<PathBuf>>,
    progress: impl FnMut(u64, u64) -> io::Result<()>,
) -> Result<Vec<(String, PathBuf)>> {
    extract_with(reader, ext, dir, select, progress, &Room::new(dir))
}

fn extract_with(
    reader: impl Read + Seek,
    ext: &str,
    dir: &Path,
    select: impl Fn(&str) -> io::Result<Option<PathBuf>>,
    mut progress: impl FnMut(u64, u64) -> io::Result<()>,
    room: &Room,
) -> Result<Vec<(String, PathBuf)>> {
    let mut total = 0u64;
    let mut needed = 0u64;
    // Every name is looked at before the first file is written.
    let mut names = HashMap::new();
    let mut count = |name: &str, size: u64| -> io::Result<()> {
        if let Some(rel) = select(name)? {
            let rel = names::place(name, &rel, cfg!(windows))?;
            let one = names::told_apart_by(&rel, names::ANY_CASE);
            if let Some(other) = names.insert(one, name.to_owned()) {
                let why = format!("it would replace \"{other}\", which has the same name here");
                return Err(names::refusal(name, &why));
            }
            total = total.saturating_add(size);
            needed = needed.saturating_add(room.allocated(size));
        }
        Ok(())
    };
    let mut extracted = Vec::new();
    let mut done = 0u64;
    let mut buf = space::buffer();
    let mut entry = |name: &str, data: &mut dyn Read, total: u64| -> io::Result<()> {
        let Some(rel) = select(name)? else {
            return Ok(());
        };
        let path = dir.join(names::place(name, &rel, cfg!(windows))?);
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        let mut out = File::create_new(&path)?;
        room.copy(data, &mut out, &mut buf, |n| {
            done = done.saturating_add(n);
            progress(done, total)
        })?;
        out.sync_all()?;
        if parent != dir {
            stage::sync_dir(parent)?;
        }
        extracted.push((name.to_owned(), path));
        Ok(())
    };
    match ext {
        "zip" => {
            let mut archive = zip::ZipArchive::new(reader)?;
            for i in 0..archive.len() {
                let file = archive.by_index_raw(i)?;
                if !file.is_dir() {
                    count(&file.name()?, file.size())?;
                }
            }
            room.check(needed)?;
            for i in 0..archive.len() {
                let mut file = archive.by_index(i)?;
                if !file.is_dir() {
                    let name = file.name()?.to_string();
                    entry(&name, &mut file, total)
                        .with_context(|| format!("decompress zip entry {name}"))?;
                }
            }
        }
        "7z" => {
            let mut archive =
                sevenz_rust2::ArchiveReader::new(reader, sevenz_rust2::Password::empty())?;
            for file in &archive.archive().files {
                if file.is_anti_item() {
                    let why = "it only says that a file is to be deleted";
                    if select(file.name())?.is_some() {
                        return Err(names::refusal(file.name(), why).into());
                    }
                }
                if !file.is_directory() {
                    count(file.name(), file.size())?;
                }
            }
            room.check(needed)?;
            archive.for_each_entries(|file, data| {
                if !file.is_directory() {
                    entry(file.name(), data, total)?;
                }
                Ok(true)
            })?;
        }
        _ => anyhow::bail!("unsupported archive ext: {ext}"),
    }
    room.check(0)?;
    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn unpack(bytes: Vec<u8>, ext: &str) -> (tempfile::TempDir, Result<Vec<(String, PathBuf)>>) {
        let dir = tempfile::tempdir().unwrap();
        let files = extract(io::Cursor::new(bytes), ext, dir.path(), all, |_, _| Ok(()));
        (dir, files)
    }

    fn zip_of(names: &[&str]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for name in names {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(name.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn an_archive_with_a_refused_name_writes_nothing_and_says_which() {
        for name in [
            "disc/CON.bin",
            "a\\b.bin",
            "C:b.bin",
            "Vol./a.bin",
            "../a.bin",
        ] {
            let (dir, files) = unpack(zip_of(&["good.bin", name]), "zip");
            let error = format!("{:#}", files.unwrap_err());
            assert!(error.contains(&format!("\"{name}\"")), "{error}");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "{name}");
        }
    }

    #[test]
    fn names_that_differ_only_in_case_are_both_kept_where_they_are_two_files() {
        let (dir, files) = unpack(zip_of(&["Track.bin", "track.bin"]), "zip");
        if names::ANY_CASE {
            let error = format!("{:#}", files.unwrap_err());
            assert!(
                error.contains("Track.bin") && error.contains("track.bin"),
                "{error}"
            );
        } else {
            files.unwrap();
            for name in ["Track.bin", "track.bin"] {
                assert_eq!(fs::read(dir.path().join(name)).unwrap(), name.as_bytes());
            }
        }
        let upper = names::told_apart_by(Path::new("Track.bin"), true);
        assert_eq!(upper, names::told_apart_by(Path::new("track.bin"), true));
    }

    #[test]
    fn a_7z_entry_that_only_deletes_a_file_is_refused() {
        let mut seven = sevenz_rust2::ArchiveWriter::new(io::Cursor::new(Vec::new())).unwrap();
        let mut entry = sevenz_rust2::ArchiveEntry::new_file("save.bin");
        entry.is_anti_item = true;
        seven.push_archive_entry::<&[u8]>(entry, None).unwrap();
        let (dir, files) = unpack(seven.finish().unwrap().into_inner(), "7z");
        let error = format!("{:#}", files.unwrap_err());
        assert!(error.contains("\"save.bin\""), "{error}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
