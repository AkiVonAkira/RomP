use crate::romm::client::{Client, Error};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use tokio::sync::Semaphore;

const PARALLEL_DOWNLOADS: usize = 6;
const PARALLEL_DECODES: usize = 4;
/// Small enough to blur in no time, large enough to look smooth once stretched over a card.
const BACKDROP: (u32, u32) = (36, 48);
const BACKDROP_BLUR: f32 = 2.5;

/// The room a cover is fitted into, in the screen's own pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    pub width: u32,
    pub height: u32,
}

impl Room {
    pub fn new((width, height): (f32, f32), scale: f32) -> Self {
        let pixels = |length: f32| (length * scale).round().max(1.0) as u32;
        Self {
            width: pixels(width),
            height: pixels(height),
        }
    }

    /// The size an image has when it fits whole, never larger than it is.
    fn fit(self, (width, height): (u32, u32)) -> (u32, u32) {
        let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
        let shrink = (f64::from(self.width) / w)
            .min(f64::from(self.height) / h)
            .min(1.0);
        let side = |length: f64, room: u32| ((length * shrink).round() as u32).clamp(1, room);
        (side(w, self.width), side(h, self.height))
    }
}

/// Where RomM keeps a game's cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    id: i64,
    /// The one thumbnails are made from: the large cover, or the small one when it's all there is.
    best: String,
    small: Option<String>,
}

impl Source {
    pub fn new(id: i64, small: Option<&str>, large: Option<&str>) -> Option<Self> {
        Some(Self {
            id,
            best: large.or(small)?.to_string(),
            small: small.map(String::from),
        })
    }

    pub fn id(&self) -> i64 {
        self.id
    }

    /// The name of the thumbnail RomP made before it made them from the large cover.
    fn old_thumb(&self) -> Option<String> {
        let small = self.small.as_deref()?;
        Some(format!("{}-{:016x}.png", self.id, hash(small)))
    }
}

/// A cover ready to draw, and the blurred copy that stands behind it.
pub struct Art {
    pub cover: SharedPixelBuffer<Rgba8Pixel>,
    pub backdrop: SharedPixelBuffer<Rgba8Pixel>,
}

impl Art {
    fn new(image: image::DynamicImage, room: Room) -> Self {
        let cover = shrink(image, room).into_rgba8();
        let (width, height) = BACKDROP;
        let backdrop = image::DynamicImage::ImageRgba8(cover.clone())
            .resize_to_fill(width, height, image::imageops::FilterType::Triangle)
            .blur(BACKDROP_BLUR)
            .into_rgba8();
        Self {
            cover: pixels(&cover),
            backdrop: pixels(&backdrop),
        }
    }

    pub fn aspect(&self) -> f32 {
        self.cover.width() as f32 / self.cover.height() as f32
    }

    pub fn bytes(&self) -> usize {
        self.cover.as_bytes().len() + self.backdrop.as_bytes().len()
    }
}

/// The colour a picture has most of, or `None` for one that's all but grey.
pub fn tint(picture: &SharedPixelBuffer<Rgba8Pixel>) -> Option<slint::Color> {
    // Colours a twelfth of the wheel wide each, so red and blue don't average to a grey.
    let mut hues = [([0.0_f32; 3], 0.0_f32); 12];
    let mut seen = 0.0;
    for p in picture.as_slice() {
        let color = slint::Color::from_rgb_u8(p.r, p.g, p.b);
        let vivid = f32::from(p.r.max(p.g).max(p.b) - p.r.min(p.g).min(p.b)) / 255.0;
        let opaque = f32::from(p.a) / 255.0;
        seen += opaque;
        let weight = opaque * vivid * vivid;
        let (sum, total) = &mut hues[(color.to_hsva().hue / 30.0) as usize % 12];
        *total += weight;
        for (sum, channel) in sum.iter_mut().zip([p.r, p.g, p.b]) {
            *sum += weight * f32::from(channel);
        }
    }
    let (sum, total) = hues.into_iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
    let [r, g, b] = sum.map(|c| (c / total).round() as u8);
    (total > 0.01 * seen && total > 0.0).then(|| slint::Color::from_rgb_u8(r, g, b))
}

fn pixels(image: &image::RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
    SharedPixelBuffer::clone_from_slice(image.as_raw(), image.width(), image.height())
}

fn shrink(image: image::DynamicImage, room: Room) -> image::DynamicImage {
    let size = (image.width(), image.height());
    let (width, height) = room.fit(size);
    if (width, height) == size {
        return image;
    }
    image.resize_exact(width, height, image::imageops::FilterType::Lanczos3)
}

fn open(path: &Path) -> Result<image::DynamicImage, String> {
    read(&std::fs::read(path).map_err(|e| e.to_string())?)
}

fn read(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    let format = image::guess_format(bytes).map_err(|e| e.to_string())?;
    if format == image::ImageFormat::Jpeg && !is_whole_jpeg(bytes) {
        return Err("the picture is cut short".to_string());
    }
    image::load_from_memory_with_format(bytes, format).map_err(|e| e.to_string())
}

/// Whether a JPEG's last scan has an end. The decoder fills in the rest of one that doesn't with
/// grey instead of failing.
fn is_whole_jpeg(bytes: &[u8]) -> bool {
    let last = |marker: [u8; 2]| bytes.windows(2).rposition(|pair| pair == marker);
    last([0xFF, 0xD9]) > last([0xFF, 0xDA])
}

/// A thumbnail on disk. Its name says which cover it's from, how large it is, and how wide a room
/// it was made for, so none has to be opened to know a cover's shape or whether it's sharp enough.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Thumb {
    id: i64,
    cover: u64,
    /// `u32::MAX` when the thumbnail is as large as the cover itself, so no room asks for more.
    room: u32,
    size: (u32, u32),
}

impl Thumb {
    fn name(&self) -> String {
        let (width, height) = self.size;
        format!(
            "thumb-{}-{:016x}-{}-{width}x{height}.png",
            self.id, self.cover, self.room
        )
    }

    fn parse(name: &str) -> Option<Self> {
        let mut parts = name
            .strip_prefix("thumb-")?
            .strip_suffix(".png")?
            .splitn(4, '-');
        let thumb = Self {
            id: parts.next()?.parse().ok()?,
            cover: u64::from_str_radix(parts.next()?, 16).ok()?,
            room: parts.next()?.parse().ok()?,
            size: {
                let (width, height) = parts.next()?.split_once('x')?;
                (width.parse().ok()?, height.parse().ok()?)
            },
        };
        (thumb.size.0 > 0 && thumb.size.1 > 0).then_some(thumb)
    }

    fn make(
        id: i64,
        cover: u64,
        image: image::DynamicImage,
        room: Room,
        kept: Room,
    ) -> Result<Made, String> {
        let full = (image.width(), image.height());
        let image = shrink(image, kept);
        let size = (image.width(), image.height());
        let mut png = std::io::Cursor::new(Vec::new());
        image
            .to_rgba8()
            .write_to(&mut png, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(Made {
            thumb: Self {
                id,
                cover,
                room: if size == full { u32::MAX } else { kept.width },
                size,
            },
            png: png.into_inner(),
            art: Art::new(image, room),
        })
    }
}

struct Made {
    thumb: Thumb,
    png: Vec<u8>,
    art: Art,
}

/// Covers from before thumbnails were made from the large one: `<game>-<hash>.png`.
fn is_old_thumb(name: &str) -> Option<i64> {
    let (id, hash) = name.strip_suffix(".png")?.split_once('-')?;
    let hashed = hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    hashed.then(|| id.parse().ok()).flatten()
}

fn hash(url: &str) -> u64 {
    crate::paths::fnv1a(url.as_bytes())
}

/// Whether asking again later could go better: the server is away or busy.
fn passing(error: &Error) -> bool {
    match error {
        Error::Status(code) => *code >= 500 || matches!(*code, 408 | 425 | 429),
        _ => true,
    }
}

const IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpg", "webp", "gif"];

async fn write_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|e| e.to_string())
}

fn names_in(dir: &Path) -> impl Iterator<Item = String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
}

pub struct Covers {
    dir: PathBuf,
    /// The thumbnail of each game that has one on disk.
    thumbs: Mutex<HashMap<i64, Thumb>>,
    downloads: Semaphore,
    decodes: Semaphore,
}

impl Covers {
    pub fn new(dir: PathBuf) -> Self {
        let mut thumbs: HashMap<i64, Thumb> = HashMap::new();
        for thumb in names_in(&dir).filter_map(|name| Thumb::parse(&name)) {
            match thumbs.get(&thumb.id) {
                Some(other) if other.room >= thumb.room => {}
                _ => {
                    thumbs.insert(thumb.id, thumb);
                }
            }
        }
        Self {
            dir,
            thumbs: Mutex::new(thumbs),
            downloads: Semaphore::new(PARALLEL_DOWNLOADS),
            decodes: Semaphore::new(PARALLEL_DECODES),
        }
    }

    /// A cover's width over its height, once it has been seen.
    pub fn aspect(&self, id: i64) -> Option<f32> {
        let (width, height) = self.thumbs.lock().unwrap().get(&id)?.size;
        Some(width as f32 / height as f32)
    }

    /// Deletes every image, the ones known by name included.
    pub fn clear(&self) {
        self.thumbs.lock().unwrap().clear();
        crate::storage::clear_dir(&self.dir);
    }

    /// Deletes the thumbnails of games that are gone, and any a better one has replaced.
    pub fn prune(&self, games: &HashSet<i64>) {
        self.prune_files(games, names_in(&self.dir));
    }

    fn prune_files(&self, games: &HashSet<i64>, names: impl Iterator<Item = String>) {
        let mut thumbs = self.thumbs.lock().unwrap();
        thumbs.retain(|id, _| games.contains(id));
        for name in names {
            let needed = if let Some(thumb) = Thumb::parse(&name) {
                thumbs.get(&thumb.id) == Some(&thumb)
            } else if let Some(id) = is_old_thumb(&name) {
                games.contains(&id) && !thumbs.contains_key(&id)
            } else {
                true
            };
            if !needed {
                let _ = std::fs::remove_file(self.dir.join(name));
            }
        }
    }

    /// Runs image work off the async threads, a few at a time.
    async fn decode<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let _permit = self.decodes.acquire().await;
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|e| e.to_string())?
    }

    async fn open(&self, path: PathBuf, room: Room) -> Result<Art, String> {
        self.decode(move || Ok(Art::new(open(&path)?, room))).await
    }

    /// A game's cover for a card, from this computer or the server; `None` when it's no longer
    /// `wanted` by the time its turn comes. The thumbnail made on the way is large enough for
    /// `kept`, the most room a card can have.
    pub async fn card(
        &self,
        client: &Client,
        source: &Source,
        room: Room,
        kept: Room,
        wanted: impl Fn() -> bool,
    ) -> Result<Option<Art>, String> {
        let known = self.thumbs.lock().unwrap().get(&source.id).cloned();
        let made_from = |url: &str| {
            let sharp = |t: &&Thumb| t.cover == hash(url) && t.room >= kept.width;
            known.as_ref().filter(sharp).map(Thumb::name)
        };
        if let Some(thumb) = made_from(&source.best) {
            drop(self.decodes.acquire().await);
            if !wanted() {
                return Ok(None);
            }
            if let Ok(art) = self.open(self.dir.join(thumb), room).await {
                return Ok(Some(art));
            }
        }
        if let Some(path) = self.cached_large(source.id, &source.best) {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                if let Ok(art) = self.keep(source, &source.best, bytes, room, kept).await {
                    return Ok(Some(art));
                }
            }
        }
        let _permit = self.downloads.acquire().await;
        if !wanted() {
            return Ok(None);
        }
        let error = match client.fetch_bytes(&source.best).await {
            Ok(bytes) => match self.keep(source, &source.best, bytes, room, kept).await {
                Ok(art) => return Ok(Some(art)),
                Err(e) => e,
            },
            Err(e) if passing(&e) => {
                return match self.older(source, known, room).await {
                    Some(art) => Ok(Some(art)),
                    None => Err(e.to_string()),
                };
            }
            Err(e) => e.to_string(),
        };
        // Kept as the small one's, so the large one gets another chance next time.
        let Some(small) = source.small.as_ref().filter(|s| **s != source.best) else {
            return Err(error);
        };
        if let Some(thumb) = made_from(small) {
            if let Ok(art) = self.open(self.dir.join(thumb), room).await {
                return Ok(Some(art));
            }
        }
        let bytes = client.fetch_bytes(small).await.map_err(|e| e.to_string())?;
        self.keep(source, small, bytes, room, kept).await.map(Some)
    }

    /// What this computer still has of a cover the server can't send now.
    async fn older(&self, source: &Source, known: Option<Thumb>, room: Room) -> Option<Art> {
        if let Some(thumb) = known {
            if let Ok(art) = self.open(self.dir.join(thumb.name()), room).await {
                return Some(art);
            }
        }
        let old = self.dir.join(source.old_thumb()?);
        self.open(old, room).await.ok()
    }

    /// Makes a thumbnail from a cover and puts it in place of the ones the game had.
    async fn keep(
        &self,
        source: &Source,
        url: &str,
        bytes: Vec<u8>,
        room: Room,
        kept: Room,
    ) -> Result<Art, String> {
        let (id, cover) = (source.id, hash(url));
        let Made { thumb, png, art } = self
            .decode(move || Thumb::make(id, cover, read(&bytes)?, room, kept))
            .await?;
        // Listed before it's written: `prune` deletes the ones that aren't.
        let path = self.dir.join(thumb.name());
        let replaced = self
            .thumbs
            .lock()
            .unwrap()
            .insert(id, thumb.clone())
            .filter(|old| *old != thumb);
        write_atomic(&self.dir, &path, &png).await?;
        let old = replaced.map(|t| t.name()).into_iter();
        for name in old.chain(source.old_thumb()) {
            let _ = tokio::fs::remove_file(self.dir.join(name)).await;
        }
        Ok(art)
    }

    /// A game's cover for its page: the large one, kept as RomM has it unless it's broken.
    pub async fn page(&self, client: &Client, source: &Source, room: Room) -> Result<Art, String> {
        let path = self.ensure_large(client, source.id, &source.best).await?;
        let art = self.open(path.clone(), room).await;
        if art.is_err() {
            let _ = tokio::fs::remove_file(path).await;
        }
        art
    }

    fn original_base(&self, kind: &str, game_id: i64, url: &str) -> PathBuf {
        self.dir
            .join(format!("{kind}-{game_id}-{:016x}", hash(url)))
    }

    pub fn cached_icon(&self, slug: &str) -> Option<PathBuf> {
        ["svg", "png"]
            .iter()
            .map(|ext| self.dir.join(format!("platform-{slug}.{ext}")))
            .find(|p| p.exists())
    }

    pub async fn ensure_icon(&self, client: &Client, slug: &str) -> Result<PathBuf, String> {
        if !crate::layout::safe_component(slug) {
            return Err(format!("invalid platform slug: {slug}"));
        }
        if let Some(path) = self.cached_icon(slug) {
            return Ok(path);
        }
        match client
            .fetch_bytes(&format!("/assets/platforms/{slug}.svg"))
            .await
        {
            Ok(bytes) => {
                let path = self.dir.join(format!("platform-{slug}.svg"));
                write_atomic(&self.dir, &path, &bytes).await?;
                Ok(path)
            }
            Err(Error::Status(404)) => {
                let ico = client
                    .fetch_bytes(&format!("/assets/platforms/{slug}.ico"))
                    .await
                    .map_err(|e| e.to_string())?;
                let png = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
                    let image = image::load_from_memory(&ico).map_err(|e| e.to_string())?;
                    let mut out = std::io::Cursor::new(Vec::new());
                    image
                        .write_to(&mut out, image::ImageFormat::Png)
                        .map_err(|e| e.to_string())?;
                    Ok(out.into_inner())
                })
                .await
                .map_err(|e| e.to_string())??;
                let path = self.dir.join(format!("platform-{slug}.png"));
                write_atomic(&self.dir, &path, &png).await?;
                Ok(path)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    fn cached_original(&self, kind: &str, game_id: i64, url: &str) -> Option<PathBuf> {
        let base = self.original_base(kind, game_id, url);
        IMAGE_EXTENSIONS
            .iter()
            .map(|ext| base.with_extension(ext))
            .find(|p| p.exists())
    }

    async fn ensure_original(
        &self,
        client: &Client,
        kind: &str,
        game_id: i64,
        url: &str,
    ) -> Result<PathBuf, String> {
        if let Some(path) = self.cached_original(kind, game_id, url) {
            return Ok(path);
        }
        let bytes = client.fetch_bytes(url).await.map_err(|e| e.to_string())?;
        let ext = match image::guess_format(&bytes) {
            Ok(image::ImageFormat::Jpeg) => "jpg",
            Ok(image::ImageFormat::WebP) => "webp",
            Ok(image::ImageFormat::Gif) => "gif",
            Ok(image::ImageFormat::Png) => "png",
            _ => return Err(format!("{url} is not an image")),
        };
        let path = self.original_base(kind, game_id, url).with_extension(ext);
        write_atomic(&self.dir, &path, &bytes).await?;
        Ok(path)
    }

    pub fn cached_large(&self, game_id: i64, cover: &str) -> Option<PathBuf> {
        self.cached_original("large", game_id, cover)
    }

    pub async fn ensure_large(
        &self,
        client: &Client,
        game_id: i64,
        cover: &str,
    ) -> Result<PathBuf, String> {
        self.ensure_original(client, "large", game_id, cover).await
    }

    pub fn cached_screenshot(&self, game_id: i64, url: &str) -> Option<PathBuf> {
        self.cached_original("shot", game_id, url)
    }

    pub async fn ensure_screenshot(
        &self,
        client: &Client,
        game_id: i64,
        url: &str,
    ) -> Result<PathBuf, String> {
        self.ensure_original(client, "shot", game_id, url).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::romm::client::tests::base_of;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([200, 10, 10, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    const ROOM: Room = Room {
        width: 172,
        height: 230,
    };
    const SMALL: &str = "/small.png?ts=1";
    const LARGE: &str = "/big.png?ts=1";

    fn source(id: i64) -> Source {
        Source::new(id, Some(SMALL), Some(LARGE)).unwrap()
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = names_in(dir).collect();
        names.sort();
        names
    }

    async fn serve(server: &MockServer, at: &str, answer: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(answer)
            .mount(server)
            .await;
    }

    async fn card(covers: &Covers, client: &Client, source: &Source, room: Room) -> Option<Art> {
        covers
            .card(client, source, room, room, || true)
            .await
            .ok()?
    }

    #[test]
    fn regression_aspects_are_available_while_prune_lists_files() {
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().into());
        let names = std::iter::once_with(|| {
            assert!(covers.thumbs.try_lock().is_ok(), "listing blocks the grid");
            String::from("unknown")
        });
        covers.prune_files(&HashSet::new(), names);
    }

    #[tokio::test]
    async fn regression_cancelled_original_is_never_thumbnailed() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/big.png",
            ResponseTemplate::new(200).set_body_bytes(png(32, 32)),
        )
        .await;
        let client = Client::new(base_of(&server, "/"));
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().into());
        covers.ensure_large(&client, 7, LARGE).await.unwrap();
        let source = source(7);
        let wanted = std::cell::Cell::new(true);
        let permits = covers
            .decodes
            .acquire_many(PARALLEL_DECODES as u32)
            .await
            .unwrap();
        let request = covers.card(&client, &source, ROOM, ROOM, || wanted.get());
        tokio::pin!(request);
        assert!(futures_util::poll!(&mut request).is_pending());
        wanted.set(false);
        drop(permits);
        assert!(request.await.unwrap().is_none());
        assert!(covers
            .card(&client, &source, ROOM, ROOM, || false)
            .await
            .unwrap()
            .is_none());
        assert_eq!(files(dir.path()).len(), 1);
    }

    #[tokio::test]
    async fn regression_servers_never_share_art() {
        let a = MockServer::start().await;
        let b = MockServer::start().await;
        serve(
            &a,
            "/big.png",
            ResponseTemplate::new(200).set_body_bytes(png(32, 32)),
        )
        .await;
        serve(
            &b,
            "/big.png",
            ResponseTemplate::new(200).set_body_bytes(png(18, 30)),
        )
        .await;
        let a = Client::new(base_of(&a, "/"));
        let b = Client::new(base_of(&b, "/"));
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().into());
        let original = covers.ensure_large(&a, 7, LARGE).await.unwrap();
        assert_eq!(
            size(&card(&covers, &a, &source(7), ROOM).await.unwrap()),
            (32, 32)
        );
        assert_eq!(
            size(&card(&covers, &b, &source(7), ROOM).await.unwrap()),
            (18, 30)
        );
        assert_ne!(original, covers.ensure_large(&b, 7, LARGE).await.unwrap());
        let restarted = Covers::new(dir.path().into());
        assert_eq!(
            size(&card(&restarted, &a, &source(7), ROOM).await.unwrap()),
            (32, 32)
        );
    }

    #[tokio::test]
    async fn regression_pruning_limits_originals_too() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/big.png",
            ResponseTemplate::new(200).set_body_bytes(png(32, 32)),
        )
        .await;
        let client = Client::new(base_of(&server, "/"));
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().into());
        let old = covers.ensure_large(&client, 1, LARGE).await.unwrap();
        let file = std::fs::File::options().write(true).open(&old).unwrap();
        file.set_len(1 << 30).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        drop(file);
        let new = covers.ensure_large(&client, 2, LARGE).await.unwrap();
        covers.prune(&HashSet::from([1, 2]));
        assert!(!old.exists() && new.exists());
    }

    #[test]
    fn regression_bound_raster_decoding() {
        for bytes in [
            include_bytes!("covers/cmyk.jpg").as_slice(),
            include_bytes!("covers/animated.webp").as_slice(),
        ] {
            let picture = read(bytes).unwrap().to_rgba8();
            assert_eq!(picture.dimensions(), (2, 3));
            assert!(picture.get_pixel(0, 0)[0] > 220);
        }
        for bytes in [
            include_bytes!("covers/animated.gif").as_slice(),
            include_bytes!("covers/zero.png").as_slice(),
            include_bytes!("covers/huge.png").as_slice(),
            include_bytes!("covers/bomb.png").as_slice(),
        ] {
            assert!(
                read(bytes).is_err(),
                "accepted an invalid or oversized image of {} bytes",
                bytes.len()
            );
        }
    }

    fn size(art: &Art) -> (u32, u32) {
        (art.cover.width(), art.cover.height())
    }

    #[test]
    fn covers_fit_whole_in_their_room_at_every_scale() {
        for (scale, poster, square, wide, tall) in [
            (1.0, (172, 229), (172, 172), (172, 155), (138, 230)),
            (1.5, (258, 344), (258, 258), (258, 232), (207, 345)),
            (2.0, (344, 459), (344, 344), (344, 310), (276, 460)),
        ] {
            let room = Room::new((172.0, 230.0), scale);
            assert_eq!(room.fit((810, 1080)), poster);
            assert_eq!(room.fit((1080, 1080)), square);
            assert_eq!(room.fit((1200, 1080)), wide);
            assert_eq!(room.fit((648, 1080)), tall);
            assert_eq!(room.fit((100, 140)), (100, 140), "none is made larger");
            assert!(room.fit((9000, 1)).1 == 1);
        }
    }

    #[test]
    fn a_shrunk_cover_keeps_all_four_edges() {
        let red = image::Rgba([255, 0, 0, 255]);
        let picture = image::RgbaImage::from_fn(1200, 1080, |x, y| {
            let edge = x < 40 || y < 40 || x >= 1160 || y >= 1040;
            if edge {
                red
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        let art = Art::new(image::DynamicImage::ImageRgba8(picture), ROOM);
        let (width, height) = size(&art);
        let at = |x: u32, y: u32| art.cover.as_slice()[(y * width + x) as usize];
        for (x, y) in [
            (width / 2, 0),
            (width / 2, height - 1),
            (0, height / 2),
            (width - 1, height / 2),
        ] {
            assert!(at(x, y).r > 200 && at(x, y).b < 60, "{x},{y}");
        }
        assert_eq!((art.backdrop.width(), art.backdrop.height()), BACKDROP);
    }

    #[test]
    fn thumbnails_say_what_they_are_in_their_name() {
        let thumb = Thumb {
            id: 7,
            cover: 0xab,
            room: 344,
            size: (344, 459),
        };
        assert_eq!(Thumb::parse(&thumb.name()), Some(thumb));
        for other in [
            "7-00000000000000ab.png",
            "large-7-00000000000000ab.png",
            "platform-snes.svg",
            "thumb-7-ab-344-0x9.png",
        ] {
            assert_eq!(Thumb::parse(other), None, "{other}");
        }
        assert_eq!(is_old_thumb("7-00000000000000ab.png"), Some(7));
        assert_eq!(is_old_thumb("large-7-00000000000000ab.png"), None);
        assert_eq!(is_old_thumb("platform-3ds.png"), None);
    }

    #[test]
    fn icons_give_the_colour_they_have_most_of() {
        let icon = image::RgbaImage::from_fn(20, 20, |x, _| match x {
            0..=9 => image::Rgba([200, 200, 200, 255]),
            10..=15 => image::Rgba([90, 60, 200, 255]),
            16..=17 => image::Rgba([200, 40, 40, 255]),
            _ => image::Rgba([0, 0, 0, 0]),
        });
        assert_eq!(
            tint(&pixels(&icon)),
            Some(slint::Color::from_rgb_u8(90, 60, 200))
        );
        let grey = image::RgbaImage::from_pixel(4, 4, image::Rgba([90, 90, 90, 255]));
        assert_eq!(tint(&pixels(&grey)), None);
        assert_eq!(tint(&pixels(&image::RgbaImage::new(4, 4))), None);
    }

    #[tokio::test]
    async fn cards_are_made_from_the_large_cover_once_and_again_for_a_sharper_screen() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/big.png"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(png(810, 1080)))
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let client = Client::new(base_of(&server, "/"));
        let covers = Covers::new(dir.path().to_path_buf());
        let old = format!("7-{:016x}.png", hash(SMALL));
        std::fs::write(dir.path().join(&old), png(162, 216)).unwrap();
        assert_eq!(covers.aspect(7), None);
        let art = card(&covers, &client, &source(7), ROOM).await.unwrap();
        assert_eq!(size(&art), (172, 229));
        assert_eq!(covers.aspect(7), Some(172.0 / 229.0));
        assert_eq!(files(dir.path()).len(), 1, "the old small one is gone");

        let covers = Covers::new(dir.path().to_path_buf());
        assert_eq!(
            covers.aspect(7),
            Some(172.0 / 229.0),
            "known after a restart"
        );
        card(&covers, &client, &source(7), ROOM).await.unwrap();
        let sharper = Room::new((172.0, 230.0), 2.0);
        let art = card(&covers, &client, &source(7), sharper).await.unwrap();
        assert_eq!(size(&art), (344, 459));
        assert_eq!(files(dir.path()).len(), 1, "the smaller one is gone");
        let art = card(&covers, &client, &source(7), ROOM).await.unwrap();
        assert_eq!(size(&art).0, 172, "shrunk from the sharper one");
    }

    #[tokio::test]
    async fn the_small_cover_stands_in_for_a_large_one_that_is_missing_or_broken() {
        let server = MockServer::start().await;
        let small = || ResponseTemplate::new(200).set_body_bytes(png(162, 216));
        serve(&server, "/small.png", small()).await;
        serve(
            &server,
            "/broken.png",
            ResponseTemplate::new(200).set_body_string("<html>"),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let client = Client::new(base_of(&server, "/"));
        let covers = Covers::new(dir.path().to_path_buf());
        for (id, large) in [(1, Some("/gone.png")), (2, Some("/broken.png")), (3, None)] {
            let source = Source::new(id, Some(SMALL), large).unwrap();
            let art = card(&covers, &client, &source, ROOM).await.unwrap();
            assert_eq!(size(&art), (162, 216), "{large:?}");
        }
        assert_eq!(files(dir.path()).len(), 3);
        server.reset().await;
        let whole = ResponseTemplate::new(200).set_body_bytes(png(810, 1080));
        serve(&server, "/broken.png", whole).await;
        let repaired = Source::new(2, Some(SMALL), Some("/broken.png")).unwrap();
        let art = card(&covers, &client, &repaired, ROOM).await.unwrap();
        assert_eq!(size(&art), (172, 229), "the large one is asked for again");
        server.reset().await;
        let jpeg = jpeg();
        let cut = ResponseTemplate::new(200).set_body_bytes(&jpeg[..jpeg.len() - 9]);
        serve(&server, "/broken.png", cut).await;
        let broken = Source::new(4, Some("/broken.png"), Some("/broken.png")).unwrap();
        assert!(card(&covers, &client, &broken, ROOM).await.is_none());
        assert!(covers.page(&client, &broken, ROOM).await.is_err());
        assert_eq!(files(dir.path()).len(), 3, "nothing of it is kept");
        assert_eq!(Source::new(5, None, None), None);
    }

    #[test]
    fn a_jpeg_that_was_cut_short_is_broken() {
        let whole = jpeg();
        assert!(read(&whole).is_ok());
        assert!(read(&whole[..whole.len() - 2]).is_err());
        assert!(read(&[whole, vec![0; 9]].concat()).is_ok(), "padded");
    }

    #[tokio::test]
    async fn away_from_the_server_what_is_here_already_shows() {
        let dir = tempfile::tempdir().unwrap();
        let away = Client::new("http://127.0.0.1:1/".parse().unwrap());
        let old = format!("7-{:016x}.png", hash(SMALL));
        std::fs::write(dir.path().join(&old), png(162, 216)).unwrap();
        let covers = Covers::new(dir.path().to_path_buf());
        let art = card(&covers, &away, &source(7), ROOM).await.unwrap();
        assert_eq!(size(&art), (162, 216));
        assert_eq!(files(dir.path()), [old], "kept until a better one comes");
        assert!(card(&covers, &away, &source(8), ROOM).await.is_none());

        let kept = format!("large-9-{:016x}.png", hash(LARGE));
        std::fs::write(dir.path().join(kept), png(810, 1080)).unwrap();
        let art = card(&covers, &away, &source(9), ROOM).await.unwrap();
        assert_eq!(
            size(&art),
            (172, 229),
            "a downloaded game has its large cover"
        );
        let sharper = Room::new((172.0, 230.0), 2.0);
        let changed = Source::new(9, Some(SMALL), Some("/big.png?ts=2")).unwrap();
        let art = card(&covers, &away, &changed, sharper).await.unwrap();
        assert_eq!(size(&art), (172, 229), "an earlier cover beats none");
    }

    #[tokio::test]
    async fn one_thumbnail_serves_every_width_a_card_can_have() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(png(810, 1080)))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let client = Client::new(base_of(&server, "/"));
        let covers = Covers::new(dir.path().to_path_buf());
        let widest = Room::new(crate::details::WIDEST_CARD_COVER, 1.0);
        for width in [172, 186, 199, 220] {
            let height = width * 230 / 172;
            let room = Room { width, height };
            let source = source(7);
            let art = covers.card(&client, &source, room, widest, || true).await;
            let (w, h) = size(&art.unwrap().unwrap());
            assert!(w.abs_diff(width) <= 1 && h <= height, "{w}x{h}");
        }
    }

    #[tokio::test]
    async fn covers_nobody_waits_for_are_not_fetched() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let client = Client::new(base_of(&server, "/"));
        let covers = Covers::new(dir.path().to_path_buf());
        let art = covers.card(&client, &source(7), ROOM, ROOM, || false).await;
        assert!(matches!(art, Ok(None)));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pruning_leaves_only_what_games_still_need() {
        let server = MockServer::start().await;
        let big = ResponseTemplate::new(200).set_body_bytes(png(810, 1080));
        serve(&server, "/big.png", big).await;
        let dir = tempfile::tempdir().unwrap();
        let client = Client::new(base_of(&server, "/"));
        let covers = Covers::new(dir.path().to_path_buf());
        for id in [1, 2] {
            card(&covers, &client, &source(id), ROOM).await.unwrap();
        }
        let old = |id: i64| format!("{id}-{:016x}.png", hash(SMALL));
        let stray = format!("thumb-1-{:016x}-90-90x120.png", hash("/older.png"));
        for name in [
            &old(1),
            &old(3),
            &old(4),
            &stray,
            "large-2-x.png",
            "platform-gba.svg",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        covers.prune(&HashSet::from([1, 3]));
        let left = files(dir.path());
        assert_eq!(left.len(), 4, "{left:?}");
        assert!(left[0] == old(3) && left[1] == "large-2-x.png");
        assert!(left[2] == "platform-gba.svg" && left[3].starts_with("thumb-1-"));
        assert_eq!(covers.aspect(2), None);
        covers.clear();
        assert!(files(dir.path()).is_empty() && covers.aspect(1).is_none());
        card(&covers, &client, &source(1), ROOM).await.unwrap();
    }

    #[tokio::test]
    async fn ensure_large_keeps_original_bytes_once() {
        let server = MockServer::start().await;
        let original = png(600, 800);
        Mock::given(method("GET"))
            .and(path("/assets/romm/resources/roms/1/7/cover/big.png"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(original.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().to_path_buf());
        let client = Client::new(base_of(&server, "/"));
        let cover = "/assets/romm/resources/roms/1/7/cover/big.png?ts=1";
        let first = covers.ensure_large(&client, 7, cover).await.unwrap();
        assert_eq!(covers.ensure_large(&client, 7, cover).await.unwrap(), first);
        assert_eq!(std::fs::read(&first).unwrap(), original);
        assert!(first
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("large-7-"));
        assert_eq!(first.extension().unwrap(), "png");
    }

    fn jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    #[tokio::test]
    async fn large_cover_extension_follows_the_image_and_parallel_calls_agree() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cover"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(jpeg()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().to_path_buf());
        let client = Client::new(base_of(&server, "/"));
        let (a, b) = tokio::join!(
            covers.ensure_large(&client, 9, "/cover"),
            covers.ensure_large(&client, 9, "/cover")
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a, b);
        assert_eq!(a.extension().unwrap(), "jpg");
        assert_eq!(covers.cached_large(9, "/cover"), Some(a));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn screenshots_are_cached_apart_from_covers_and_html_is_rejected() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/shot.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(jpeg()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/missing.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<!doctype html>"))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().to_path_buf());
        let client = Client::new(base_of(&server, "/"));
        let shot = covers
            .ensure_screenshot(&client, 3, "/shot.jpg")
            .await
            .unwrap();
        assert_eq!(
            covers
                .ensure_screenshot(&client, 3, "/shot.jpg")
                .await
                .unwrap(),
            shot
        );
        assert_eq!(covers.cached_screenshot(3, "/shot.jpg"), Some(shot));
        assert_eq!(covers.cached_large(3, "/shot.jpg"), None);
        assert!(covers
            .ensure_screenshot(&client, 3, "/missing.jpg")
            .await
            .is_err());
        assert_eq!(covers.cached_screenshot(3, "/missing.jpg"), None);
    }

    #[tokio::test]
    async fn platform_icons_are_fetched_once_and_slugs_are_checked() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/assets/platforms/snes.svg"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<svg/>"))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().to_path_buf());
        let client = Client::new(base_of(&server, "/"));
        let icon = covers.ensure_icon(&client, "snes").await.unwrap();
        assert_eq!(covers.ensure_icon(&client, "snes").await.unwrap(), icon);
        assert_eq!(std::fs::read_to_string(icon).unwrap(), "<svg/>");
        assert!(covers.ensure_icon(&client, "../x").await.is_err());
    }

    #[test]
    fn svg_icons_with_css_classes_load() {
        let dir = tempfile::tempdir().unwrap();
        let icon = dir.path().join("platform-x.svg");
        std::fs::write(
            &icon,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><defs><style>.a{fill:#a7a1cf;}</style></defs><rect class="a" width="10" height="10"/></svg>"#,
        )
        .unwrap();
        let image = slint::Image::load_from_path(&icon).unwrap();
        assert_eq!(image.size().width, 10);
    }

    #[tokio::test]
    async fn missing_svg_icons_fall_back_to_ico_converted_to_png() {
        let server = MockServer::start().await;
        let mut ico = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(16, 16, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut ico, image::ImageFormat::Ico)
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/assets/platforms/sms.ico"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(ico.into_inner()))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().to_path_buf());
        let client = Client::new(base_of(&server, "/"));
        let icon = covers.ensure_icon(&client, "sms").await.unwrap();
        assert_eq!(icon.extension().unwrap(), "png");
        assert_eq!(covers.cached_icon("sms"), Some(icon.clone()));
        assert_eq!(image::open(icon).unwrap().width(), 16);
    }
}
