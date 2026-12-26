use super::{hash, is_old_thumb, names_in, Thumb, IMAGE_EXTENSIONS};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const DISK_LIMIT: u64 = 1024 * 1024 * 1024;
const TEMP_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default)]
struct Visible {
    server: u64,
    grid: HashSet<i64>,
    page: HashSet<i64>,
}

#[derive(Default)]
struct Disk {
    bytes: u64,
    files: HashMap<PathBuf, (u64, SystemTime)>,
    oldest: BTreeSet<(SystemTime, PathBuf)>,
}

impl Disk {
    fn forget(&mut self, path: &Path) {
        if let Some((size, used)) = self.files.remove(path) {
            self.oldest.remove(&(used, path.to_owned()));
            self.bytes -= size;
        }
    }

    fn record(&mut self, path: PathBuf, size: u64, used: SystemTime) {
        self.forget(&path);
        self.oldest.insert((used, path.clone()));
        self.files.insert(path, (size, used));
        self.bytes += size;
    }
}

pub(super) struct Cache {
    dir: PathBuf,
    pub(super) thumbs: Mutex<HashMap<(u64, i64), Thumb>>,
    visible: Mutex<Visible>,
    // Only blocking workers take this lock. It serializes replacement with removal.
    disk: Mutex<Disk>,
    over_limit: AtomicBool,
}

fn parts(path: &Path) -> Option<(u64, &str)> {
    let (server, name) = path.file_name()?.to_str()?.split_once('_')?;
    if server.len() != 16 {
        return None;
    }
    Some((u64::from_str_radix(server, 16).ok()?, name))
}

fn legacy(name: &str) -> bool {
    is_old_thumb(name).is_some()
        || Thumb::parse(name).is_some()
        || ((name.starts_with("large-") || name.starts_with("shot-"))
            && IMAGE_EXTENSIONS
                .iter()
                .any(|ext| name.ends_with(&format!(".{ext}"))))
        || (name.starts_with("platform-") && (name.ends_with(".svg") || name.ends_with(".png")))
}

impl Cache {
    pub(super) fn new(dir: PathBuf) -> Self {
        let mut thumbs: HashMap<(u64, i64), Thumb> = HashMap::new();
        for name in names_in(&dir) {
            let Some((server, name)) = parts(Path::new(&name)) else {
                continue;
            };
            let Some(thumb) = Thumb::parse(name) else {
                continue;
            };
            let key = (server, thumb.id);
            if thumbs.get(&key).is_none_or(|t| t.room < thumb.room) {
                thumbs.insert(key, thumb);
            }
        }
        Self {
            dir,
            thumbs: Mutex::new(thumbs),
            visible: Mutex::default(),
            disk: Mutex::default(),
            over_limit: AtomicBool::new(false),
        }
    }

    pub(super) fn path(&self, server: u64, name: &str) -> PathBuf {
        self.dir.join(format!("{server:016x}_{name}"))
    }

    pub(super) fn grid(&self, server: &str, grid: HashSet<i64>) {
        let mut visible = self.visible.lock().unwrap();
        visible.server = hash(server);
        visible.grid = grid;
    }

    pub(super) fn page(&self, ids: HashSet<i64>) {
        self.visible.lock().unwrap().page = ids;
    }

    pub(super) fn wanted(&self, server: &str, id: i64) -> bool {
        let visible = self.visible.lock().unwrap();
        visible.server == hash(server) && visible.grid.contains(&id)
    }

    fn protected(&self, server: u64, name: &str) -> bool {
        let visible = self.visible.lock().unwrap();
        if visible.server != server {
            return false;
        }
        if name.starts_with("platform-") {
            return true;
        }
        name.split('-')
            .nth(1)
            .and_then(|id| id.parse::<i64>().ok())
            .is_some_and(|id| visible.grid.contains(&id) || visible.page.contains(&id))
    }

    pub(super) fn clear(&self) {
        let mut disk = self.disk.lock().unwrap();
        self.thumbs.lock().unwrap().clear();
        crate::storage::clear_dir(&self.dir);
        *disk = Disk::default();
    }

    pub(super) fn prune(&self, library: Option<(u64, &HashSet<i64>)>) {
        self.prune_files(library, names_in(&self.dir));
    }

    pub(super) fn prune_files(
        &self,
        library: Option<(u64, &HashSet<i64>)>,
        names: impl Iterator<Item = String>,
    ) {
        let mut disk = self.disk.lock().unwrap();
        *disk = Disk::default();
        for file in names {
            let path = self.dir.join(&file);
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if file.ends_with(".tmp") {
                if meta
                    .modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= TEMP_MAX_AGE)
                {
                    let _ = std::fs::remove_file(path);
                }
                continue;
            }
            let Some((server, name)) = parts(&path) else {
                if legacy(&file) {
                    let _ = std::fs::remove_file(path);
                }
                continue;
            };
            if let Some(thumb) = Thumb::parse(name) {
                let gone =
                    library.is_some_and(|(s, games)| server == s && !games.contains(&thumb.id));
                let known_here =
                    || self.thumbs.lock().unwrap().get(&(server, thumb.id)) == Some(&thumb);
                if gone
                    && known_here()
                    && !self.protected(server, name)
                    && self.remove(&mut disk, &path)
                {
                    continue;
                }
            }
            disk.record(
                path,
                meta.len(),
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            );
        }
        self.trim(&mut disk, DISK_LIMIT);
    }

    fn remove(&self, disk: &mut Disk, path: &Path) -> bool {
        if let Err(e) = std::fs::remove_file(path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return false;
            }
        }
        disk.forget(path);
        if let Some((server, name)) = parts(path) {
            if let Some(thumb) = Thumb::parse(name) {
                let mut thumbs = self.thumbs.lock().unwrap();
                let key = (server, thumb.id);
                if thumbs.get(&key) == Some(&thumb) {
                    thumbs.remove(&key);
                }
            }
        }
        true
    }

    pub(super) fn discard(&self, path: &Path) {
        self.remove(&mut self.disk.lock().unwrap(), path);
    }

    pub(super) fn retry_trim(self: &Arc<Self>, worker: &tokio::runtime::Handle) {
        if self.over_limit.swap(false, Ordering::Relaxed) {
            let cache = self.clone();
            worker.spawn_blocking(move || cache.trim(&mut cache.disk.lock().unwrap(), DISK_LIMIT));
        }
    }

    fn trim(&self, disk: &mut Disk, limit: u64) {
        if disk.bytes <= limit {
            return;
        }
        let mut kept = Vec::new();
        while disk.bytes > limit {
            let Some((used, path)) = disk.oldest.pop_first() else {
                break;
            };
            if parts(&path).is_none_or(|(server, name)| self.protected(server, name))
                || !self.remove(disk, &path)
            {
                kept.push((used, path));
            }
        }
        disk.oldest.extend(kept);
        self.over_limit.store(disk.bytes > limit, Ordering::Relaxed);
    }

    pub(super) fn touch(&self, path: &Path) {
        let Ok(mut disk) = self.disk.try_lock() else {
            return;
        };
        if let Some(&(size, _)) = disk.files.get(path) {
            let used = SystemTime::now();
            disk.record(path.to_owned(), size, used);
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
                let _ = file.set_modified(used);
            }
        }
    }

    pub(super) async fn write(
        self: &Arc<Self>,
        path: PathBuf,
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.store(path, &bytes))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    fn store(&self, path: PathBuf, bytes: &[u8]) -> std::io::Result<()> {
        let mut disk = self.disk.lock().unwrap();
        let (server, name) = parts(&path).unwrap();
        let thumb = Thumb::parse(name);
        if let Some(t) = &thumb {
            if self
                .thumbs
                .lock()
                .unwrap()
                .get(&(server, t.id))
                .is_some_and(|old| old.cover == t.cover && old.room > t.room)
            {
                return Ok(());
            }
        }
        std::fs::create_dir_all(&self.dir)?;
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(tmp);
            return Err(e);
        }
        if let Some(t) = thumb {
            let old = self.thumbs.lock().unwrap().insert((server, t.id), t);
            if let Some(old) = old {
                let previous = self.path(server, &old.name());
                if previous != path {
                    self.remove(&mut disk, &previous);
                }
            }
        }
        disk.record(path, bytes.len() as u64, SystemTime::now());
        self.trim(&mut disk, DISK_LIMIT);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_a_cached_picture_never_waits_for_the_disk_scan() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let path = cache.path(hash("one"), "thumb-1-0000000000000001-172-12x23.png");
        cache.store(path.clone(), b"1234").unwrap();
        std::thread::scope(|scope| {
            let scan = cache.disk.lock().unwrap();
            let (done, result) = std::sync::mpsc::channel();
            let reader = &cache;
            scope.spawn(move || {
                reader.touch(&path);
                let _ = done.send(());
            });
            let ready = result.recv_timeout(std::time::Duration::from_secs(2));
            drop(scan);
            assert!(
                ready.is_ok(),
                "showing the picture waited for the disk scan"
            );
        });
    }

    #[test]
    fn review_another_windows_new_thumbnails_survive_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let first = Cache::new(dir.path().into());
        let server = hash("one");
        let old = first.path(server, "thumb-1-0000000000000001-172-12x23.png");
        first.store(old, b"1234").unwrap();
        let second = Cache::new(dir.path().into());
        let sharper = first.path(server, "thumb-1-0000000000000001-344-24x46.png");
        let new = first.path(server, "thumb-2-0000000000000002-172-12x23.png");
        first.store(sharper.clone(), b"sharp").unwrap();
        first.store(new.clone(), b"new").unwrap();
        second.prune(Some((server, &HashSet::from([1]))));
        assert!(sharper.exists() && new.exists());
        assert_eq!(second.disk.lock().unwrap().bytes, 8);
    }

    #[test]
    fn review_only_abandoned_temporary_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let path = cache.path(hash("one"), "thumb-1-0000000000000001-172-12x23.png");
        let fresh = path.with_extension("4321.tmp");
        let old = path.with_extension("1234.tmp");
        let legacy = dir.path().join("large-2-0000000000000002.1234-1.tmp");
        std::fs::write(&fresh, b"writing").unwrap();
        for file in [&old, &legacy] {
            std::fs::File::create(file)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        cache.prune(None);
        assert!(fresh.exists());
        assert!(!old.exists() && !legacy.exists());
    }

    #[test]
    fn least_recently_used_files_go_first_across_servers_except_visible_games() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let server = hash("one");
        let grid = cache.path(server, "thumb-1-0000000000000001-172-12x23.png");
        let page = cache.path(server, "large-2-2.jpg");
        let similar = cache.path(server, "thumb-3-0000000000000003-172-12x23.png");
        let reused = cache.path(server, "large-4-4.jpg");
        let other = cache.path(hash("two"), "large-1-1.jpg");
        for (i, path) in [&grid, &page, &similar, &reused, &other]
            .into_iter()
            .enumerate()
        {
            cache.store(path.clone(), b"1234").unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i as u64 + 1))
                .unwrap();
        }
        cache.grid("one", HashSet::from([1]));
        cache.page(HashSet::from([2, 3]));
        cache.prune(None);
        cache.touch(&reused);
        cache.prune(None);
        cache.trim(&mut cache.disk.lock().unwrap(), 16);
        assert!(grid.exists() && page.exists() && similar.exists() && reused.exists());
        assert!(!other.exists());
        cache.grid("one", HashSet::new());
        cache.trim(&mut cache.disk.lock().unwrap(), 12);
        assert!(!grid.exists());
        assert!(!cache.thumbs.lock().unwrap().contains_key(&(server, 1)));
        assert_eq!(crate::storage::dir_size(dir.path()), 12);
    }

    #[test]
    fn a_cover_that_became_visible_during_pruning_survives() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().into());
        let server = hash("one");
        let path = cache.path(server, "thumb-1-0000000000000001-172-12x23.png");
        cache.store(path.clone(), b"1234").unwrap();
        let names = std::iter::once_with(|| {
            cache.grid("one", HashSet::from([1]));
            path.file_name().unwrap().to_str().unwrap().to_owned()
        });
        cache.prune_files(Some((server, &HashSet::new())), names);
        assert!(path.exists());
        cache.grid("one", HashSet::new());
        cache.prune(Some((server, &HashSet::new())));
        assert!(!path.exists());
    }
}
