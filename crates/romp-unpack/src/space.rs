use std::io::{self, Read, Write};
use std::path::Path;

const KEPT_FREE: u64 = 256 << 20;
const CHUNK: usize = 1 << 20;

pub(crate) struct Room {
    unit: u64,
    free: Box<dyn Fn() -> Option<u64>>,
}

impl Room {
    pub(crate) fn new(dir: &Path) -> Self {
        let dir = dir.to_owned();
        Self {
            unit: allocation_unit(&dir).unwrap_or(4096).max(1),
            free: Box::new(move || free_space(&dir)),
        }
    }

    pub(crate) fn allocated(&self, bytes: u64) -> u64 {
        bytes.div_ceil(self.unit).saturating_mul(self.unit)
    }

    pub(crate) fn check(&self, bytes: u64) -> io::Result<()> {
        let needed = bytes.saturating_add(KEPT_FREE);
        if let Some(free) = (self.free)().filter(|free| *free < needed) {
            return Err(io::Error::other(format!(
                "not enough free disk space to unpack the game: it needs {} MB and {} MB is free",
                needed.div_ceil(1 << 20),
                free >> 20
            )));
        }
        Ok(())
    }

    pub(crate) fn copy(
        &self,
        from: &mut dyn Read,
        to: &mut dyn Write,
        buffer: &mut [u8],
        mut progress: impl FnMut(u64) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut written = 0u64;
        loop {
            let n = from.read(buffer)?;
            if n == 0 {
                return Ok(());
            }
            let end = written.saturating_add(n as u64);
            self.check(self.allocated(end) - self.allocated(written))?;
            to.write_all(&buffer[..n])?;
            written = end;
            progress(n as u64)?;
        }
    }
}

pub(crate) fn buffer() -> Vec<u8> {
    vec![0; CHUNK]
}

pub fn write(path: &Path, mut bytes: &[u8]) -> io::Result<()> {
    let room = Room::new(path.parent().ok_or(io::ErrorKind::InvalidInput)?);
    room.check(room.allocated(bytes.len() as u64))?;
    let mut out = std::fs::File::create_new(path)?;
    room.copy(&mut bytes, &mut out, &mut buffer(), |_| Ok(()))?;
    out.sync_all()?;
    room.check(0)
}

#[cfg(unix)]
fn volume(dir: &Path) -> Option<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: the path is terminated and a successful call initializes stat.
    unsafe { (libc::statvfs(dir.as_ptr(), stat.as_mut_ptr()) == 0).then(|| stat.assume_init()) }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn allocation_unit(dir: &Path) -> Option<u64> {
    Some(volume(dir)?.f_frsize as u64).filter(|unit| *unit != 0)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn free_space(dir: &Path) -> Option<u64> {
    let stat = volume(dir)?;
    (stat.f_frsize != 0).then(|| (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(windows)]
fn wide(dir: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    dir.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(windows)]
fn allocation_unit(dir: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceW, GetVolumePathNameW};
    let mut root = vec![0; 32768];
    let (mut sectors, mut bytes, mut free, mut total) = (0, 0, 0, 0);
    // SAFETY: both paths are terminated, the buffer length is in UTF-16 units.
    unsafe {
        if GetVolumePathNameW(wide(dir).as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0
            || GetDiskFreeSpaceW(
                root.as_ptr(),
                &mut sectors,
                &mut bytes,
                &mut free,
                &mut total,
            ) == 0
        {
            return None;
        }
    }
    Some(u64::from(sectors) * u64::from(bytes))
}

#[cfg(windows)]
fn free_space(dir: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut free = 0;
    let none = std::ptr::null_mut();
    // SAFETY: the path is terminated and free lives through the call.
    let read = unsafe { GetDiskFreeSpaceExW(wide(dir).as_ptr(), &mut free, none, none) };
    (read != 0).then_some(free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_counts_whole_clusters_for_every_file() {
        let room = Room {
            unit: 4096,
            free: Box::new(|| Some(257 << 20)),
        };
        use zip::write::SimpleFileOptions;
        let tmp = tempfile::tempdir().unwrap();
        let mut zip = zip::ZipWriter::new_stream(Vec::new());
        for i in 0..1024 {
            zip.start_file(
                format!("part{i}.iso"),
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
            zip.write_all(&[1]).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let result = crate::extract_with(
            io::Cursor::new(&bytes),
            "zip",
            tmp.path(),
            crate::all,
            |_, _| Ok(()),
            &room,
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("needs 260 MB and 257 MB"));
        assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
        let selected = crate::extract_with(
            io::Cursor::new(bytes),
            "zip",
            tmp.path(),
            |name| Ok((name == "part0.iso").then(|| name.into())),
            |_, _| Ok(()),
            &room,
        )
        .unwrap();
        assert_eq!(std::fs::read(&selected[0].1).unwrap(), [1]);
        assert!(room.check(room.allocated(1 << 20)).is_ok());
        assert!(room.check(room.allocated(u64::MAX)).is_err());
        assert!(free_space(&std::env::temp_dir()).unwrap() > 0);
    }

    #[test]
    fn another_writer_can_take_space_between_two_small_writes() {
        let free = std::cell::Cell::new(KEPT_FREE + 4096);
        let room = Room {
            unit: 4096,
            free: Box::new(move || Some(free.replace(KEPT_FREE))),
        };
        let mut out = Vec::new();
        let data = [1; 4097];
        assert!(room
            .copy(&mut &data[..], &mut out, &mut [0; 4096], |_| Ok(()))
            .is_err());
        assert_eq!(out.len(), 4096);
    }

    #[test]
    fn unknown_space_still_allows_writes_and_reports_real_errors() {
        let room = Room {
            unit: 4096,
            free: Box::new(|| None),
        };
        let mut out = [0; 1];
        let error = room
            .copy(&mut &b"ab"[..], &mut &mut out[..], &mut [0; 2], |_| Ok(()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(out, [b'a']);
    }
}
