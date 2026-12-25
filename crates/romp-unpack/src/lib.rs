mod space;
mod stage;

use anyhow::{Context, Result};
use space::Room;
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};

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
    let mut count = |name: &str, size: u64| -> io::Result<()> {
        if select(name)?.is_some() {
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
        if rel.as_os_str().is_empty()
            || !rel.components().all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(io::Error::other(format!("unsafe path {name}")));
        }
        let path = dir.join(rel);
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
