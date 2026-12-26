use crate::romm::client::{Client, Error};
use image::ImageDecoder;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;

mod cache;

const PARALLEL_DOWNLOADS: usize = 6;
const PARALLEL_DECODES: usize = 4;
const MAX_INPUT: usize = 16 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;
const MAX_DECODED: u64 = 64 * 1024 * 1024;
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
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    read(&bytes)
}

fn read(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    if bytes.len() > MAX_INPUT {
        return Err("the picture is too large".into());
    }
    let format = image::guess_format(bytes).map_err(|e| e.to_string())?;
    if !matches!(
        format,
        image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::WebP
            | image::ImageFormat::Ico
    ) {
        return Err("unsupported picture format".into());
    }
    if format == image::ImageFormat::Jpeg && !is_whole_jpeg(bytes) {
        return Err("the picture is cut short".to_string());
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions();
    let rgba_bytes = u64::from(width) * u64::from(height) * 4;
    if rgba_bytes == 0 || rgba_bytes.max(decoder.total_bytes()) > MAX_DECODED {
        return Err("invalid or oversized picture".into());
    }
    image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())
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
        Error::Decode(_) => false,
        Error::Status(code) => *code >= 500 || matches!(*code, 408 | 425 | 429),
        _ => true,
    }
}

const IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpg", "webp", "gif"];

fn names_in(dir: &Path) -> impl Iterator<Item = String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
}

enum Input {
    File(PathBuf, Arc<cache::Cache>),
    Download(Vec<u8>),
}

pub struct Covers {
    cache: Arc<cache::Cache>,
    worker: tokio::runtime::Handle,
    downloads: Semaphore,
    decodes: Semaphore,
}

impl Covers {
    pub fn new(dir: PathBuf, worker: tokio::runtime::Handle) -> Self {
        Self {
            worker,
            cache: Arc::new(cache::Cache::new(dir)),
            downloads: Semaphore::new(PARALLEL_DOWNLOADS),
            decodes: Semaphore::new(PARALLEL_DECODES),
        }
    }

    pub fn aspect(&self, server: &str, id: i64) -> Option<f32> {
        let (width, height) = self
            .cache
            .thumbs
            .lock()
            .unwrap()
            .get(&(hash(server), id))?
            .size;
        Some(width as f32 / height as f32)
    }

    pub fn grid(&self, server: &str, ids: HashSet<i64>) {
        self.cache.grid(server, ids);
        self.cache.retry_trim(&self.worker);
    }

    pub fn showing_page(&self, ids: HashSet<i64>) {
        self.cache.page(ids);
        self.cache.retry_trim(&self.worker);
    }

    pub fn wanted(&self, server: &str, id: i64) -> bool {
        self.cache.wanted(server, id)
    }

    pub fn clear(&self) {
        self.cache.clear();
    }

    pub fn prune(&self, server: &str, games: &HashSet<i64>) {
        self.cache.prune(Some((hash(server), games)));
    }

    pub fn maintain(&self) {
        self.cache.prune(None);
    }

    async fn decode<T: Send + 'static>(
        &self,
        wanted: &impl Fn() -> bool,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<Option<T>, String> {
        let _permit = self.decodes.acquire().await;
        if !wanted() {
            return Ok(None);
        }
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|e| e.to_string())?
            .map(Some)
    }

    async fn open(
        &self,
        path: PathBuf,
        room: Room,
        wanted: &impl Fn() -> bool,
    ) -> Result<Option<Art>, String> {
        let cache = self.cache.clone();
        self.decode(wanted, move || {
            let image = open(&path)?;
            cache.touch(&path);
            Ok(Art::new(image, room))
        })
        .await
    }

    pub async fn card(
        &self,
        client: &Client,
        source: &Source,
        room: Room,
        kept: Room,
        wanted: impl Fn() -> bool,
    ) -> Result<Option<Art>, String> {
        if !wanted() {
            return Ok(None);
        }
        let base = client.base().as_str();
        let server = hash(base);
        let id = source.id;
        let known = self
            .cache
            .thumbs
            .lock()
            .unwrap()
            .get(&(server, id))
            .cloned();
        let made_from = |url: &str| {
            known
                .as_ref()
                .filter(|t| t.cover == hash(url) && t.room >= kept.width)
                .map(|t| self.cache.path(server, &t.name()))
        };
        if let Some(path) = made_from(&source.best) {
            if let Ok(art) = self.open(path, room, &wanted).await {
                return Ok(art);
            }
        }
        let make = |url: &str, input| {
            let cover = hash(url);
            self.decode(&wanted, move || {
                let image = match input {
                    Input::File(path, cache) => {
                        let image = open(&path)?;
                        cache.touch(&path);
                        image
                    }
                    Input::Download(bytes) => read(&bytes)?,
                };
                Thumb::make(id, cover, image, room, kept)
            })
        };
        if !wanted() {
            return Ok(None);
        }
        if let Some(path) = self.cached_large(base, id, &source.best) {
            if let Ok(made) = make(&source.best, Input::File(path, self.cache.clone())).await {
                return self.keep(server, made, &wanted).await;
            }
        }
        let _permit = self.downloads.acquire().await;
        if !wanted() {
            return Ok(None);
        }
        let error = match client.fetch_image(&source.best, MAX_INPUT).await {
            Ok(bytes) => match make(&source.best, Input::Download(bytes)).await {
                Ok(made) => return self.keep(server, made, &wanted).await,
                Err(e) => e,
            },
            Err(e) if passing(&e) => {
                if let Some(known) = known.as_ref() {
                    return self
                        .open(self.cache.path(server, &known.name()), room, &wanted)
                        .await;
                }
                return Err(e.to_string());
            }
            Err(e) => e.to_string(),
        };
        if !wanted() {
            return Ok(None);
        }
        let Some(small) = source.small.as_ref().filter(|s| **s != source.best) else {
            return Err(error);
        };
        if let Some(path) = made_from(small) {
            if let Ok(art) = self.open(path, room, &wanted).await {
                return Ok(art);
            }
        }
        if !wanted() {
            return Ok(None);
        }
        let bytes = client
            .fetch_image(small, MAX_INPUT)
            .await
            .map_err(|e| e.to_string())?;
        let made = make(small, Input::Download(bytes)).await?;
        self.keep(server, made, &wanted).await
    }

    async fn keep(
        &self,
        server: u64,
        made: Option<Made>,
        wanted: &impl Fn() -> bool,
    ) -> Result<Option<Art>, String> {
        let Some(Made { thumb, png, art }) = made.filter(|_| wanted()) else {
            return Ok(None);
        };
        self.cache
            .write(self.cache.path(server, &thumb.name()), png)
            .await?;
        Ok(Some(art))
    }

    pub async fn page(&self, client: &Client, source: &Source, room: Room) -> Result<Art, String> {
        let path = self.ensure_large(client, source.id, &source.best).await?;
        let art = self.open(path.clone(), room, &|| true).await;
        if art.is_err() {
            let cache = self.cache.clone();
            let _ = self
                .worker
                .spawn_blocking(move || cache.discard(&path))
                .await;
        }
        art?.ok_or_else(|| "cancelled".into())
    }

    fn original_base(&self, server: &str, kind: &str, game_id: i64, url: &str) -> PathBuf {
        self.cache.path(
            hash(server),
            &format!("{kind}-{game_id}-{:016x}", hash(url)),
        )
    }

    fn used(&self, path: &Path) {
        let path = path.to_owned();
        let cache = self.cache.clone();
        self.worker.spawn_blocking(move || cache.touch(&path));
    }

    pub fn cached_icon(&self, server: &str, slug: &str) -> Option<PathBuf> {
        ["svg", "png"]
            .iter()
            .map(|ext| {
                self.cache
                    .path(hash(server), &format!("platform-{slug}.{ext}"))
            })
            .find(|p| p.exists())
            .inspect(|path| self.used(path))
    }

    pub async fn ensure_icon(&self, client: &Client, slug: &str) -> Result<PathBuf, String> {
        if !crate::layout::safe_component(slug) {
            return Err(format!("invalid platform slug: {slug}"));
        }
        if let Some(path) = self.cached_icon(client.base().as_str(), slug) {
            return Ok(path);
        }
        let _permit = self.downloads.acquire().await;
        match client
            .fetch_image(&format!("/assets/platforms/{slug}.svg"), MAX_INPUT)
            .await
        {
            Ok(bytes) => {
                let path = self.cache.path(
                    hash(client.base().as_str()),
                    &format!("platform-{slug}.svg"),
                );
                self.cache.write(path.clone(), bytes).await?;
                Ok(path)
            }
            Err(Error::Status(404)) => {
                let ico = client
                    .fetch_image(&format!("/assets/platforms/{slug}.ico"), MAX_INPUT)
                    .await
                    .map_err(|e| e.to_string())?;
                let png = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
                    let image = read(&ico)?;
                    let mut out = std::io::Cursor::new(Vec::new());
                    image
                        .write_to(&mut out, image::ImageFormat::Png)
                        .map_err(|e| e.to_string())?;
                    Ok(out.into_inner())
                })
                .await
                .map_err(|e| e.to_string())??;
                let path = self.cache.path(
                    hash(client.base().as_str()),
                    &format!("platform-{slug}.png"),
                );
                self.cache.write(path.clone(), png).await?;
                Ok(path)
            }
            Err(e) => Err(e.to_string()),
        }
    }

    fn cached_original(
        &self,
        server: &str,
        kind: &str,
        game_id: i64,
        url: &str,
    ) -> Option<PathBuf> {
        let base = self.original_base(server, kind, game_id, url);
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
        if let Some(path) = self.cached_original(client.base().as_str(), kind, game_id, url) {
            self.used(&path);
            return Ok(path);
        }
        let _permit = self.downloads.acquire().await;
        let bytes = client
            .fetch_image(url, MAX_INPUT)
            .await
            .map_err(|e| e.to_string())?;
        let ext = match image::guess_format(&bytes) {
            Ok(image::ImageFormat::Jpeg) => "jpg",
            Ok(image::ImageFormat::WebP) => "webp",
            Ok(image::ImageFormat::Png) => "png",
            _ => return Err(format!("{url} is not an image")),
        };
        let path = self
            .original_base(client.base().as_str(), kind, game_id, url)
            .with_extension(ext);
        self.cache.write(path.clone(), bytes).await?;
        Ok(path)
    }

    pub fn cached_large(&self, server: &str, game_id: i64, cover: &str) -> Option<PathBuf> {
        self.cached_original(server, "large", game_id, cover)
    }

    pub async fn ensure_large(
        &self,
        client: &Client,
        game_id: i64,
        cover: &str,
    ) -> Result<PathBuf, String> {
        self.ensure_original(client, "large", game_id, cover).await
    }

    pub fn cached_screenshot(&self, server: &str, game_id: i64, url: &str) -> Option<PathBuf> {
        self.cached_original(server, "shot", game_id, url)
            .inspect(|path| self.used(path))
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

    #[tokio::test]
    async fn regression_aspects_are_available_while_prune_lists_files() {
        let dir = tempfile::tempdir().unwrap();
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        let names = std::iter::once_with(|| {
            assert!(
                covers.cache.thumbs.try_lock().is_ok(),
                "listing blocks the grid"
            );
            String::from("unknown")
        });
        covers.cache.prune_files(None, names);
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        let restarted = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        let old = covers.ensure_large(&client, 1, LARGE).await.unwrap();
        let file = std::fs::File::options().write(true).open(&old).unwrap();
        file.set_len(1 << 30).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        drop(file);
        let new = covers.ensure_large(&client, 2, LARGE).await.unwrap();
        covers.prune(client.base().as_str(), &HashSet::from([1, 2]));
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

    #[tokio::test]
    async fn image_downloads_stop_at_the_byte_limit() {
        let server = MockServer::start().await;
        serve(
            &server,
            "/big.png",
            ResponseTemplate::new(200).set_body_bytes(png(32, 32)),
        )
        .await;
        let client = Client::new(base_of(&server, "/"));
        assert!(matches!(
            client.fetch_image(LARGE, 8).await,
            Err(Error::Decode(_))
        ));
        assert_eq!(
            client.fetch_image(LARGE, MAX_INPUT).await.unwrap(),
            png(32, 32)
        );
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        let old = format!("7-{:016x}.png", hash(SMALL));
        std::fs::write(dir.path().join(&old), png(162, 216)).unwrap();
        assert_eq!(covers.aspect(client.base().as_str(), 7), None);
        let art = card(&covers, &client, &source(7), ROOM).await.unwrap();
        assert_eq!(size(&art), (172, 229));
        assert_eq!(
            covers.aspect(client.base().as_str(), 7),
            Some(172.0 / 229.0)
        );
        covers.maintain();
        assert_eq!(files(dir.path()).len(), 1, "the old small one is gone");

        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        assert_eq!(
            covers.aspect(client.base().as_str(), 7),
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        assert!(card(&covers, &away, &source(7), ROOM).await.is_none());
        let unscoped = format!("large-9-{:016x}.png", hash(LARGE));
        std::fs::write(dir.path().join(&unscoped), png(20, 20)).unwrap();
        assert!(card(&covers, &away, &source(9), ROOM).await.is_none());
        covers.maintain();
        assert!(files(dir.path()).is_empty());
        let kept = covers.cache.path(hash(away.base().as_str()), &unscoped);
        std::fs::write(kept, png(810, 1080)).unwrap();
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        covers.prune(client.base().as_str(), &HashSet::from([1, 3]));
        let left = files(dir.path());
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].contains("_thumb-1-"));
        assert_eq!(covers.aspect(client.base().as_str(), 2), None);
        covers.clear();
        assert!(files(dir.path()).is_empty() && covers.aspect(client.base().as_str(), 1).is_none());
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
            .contains("_large-7-"));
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        let client = Client::new(base_of(&server, "/"));
        let (a, b) = tokio::join!(
            covers.ensure_large(&client, 9, "/cover"),
            covers.ensure_large(&client, 9, "/cover")
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a, b);
        assert_eq!(a.extension().unwrap(), "jpg");
        assert_eq!(
            covers.cached_large(client.base().as_str(), 9, "/cover"),
            Some(a)
        );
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        assert_eq!(
            covers.cached_screenshot(client.base().as_str(), 3, "/shot.jpg"),
            Some(shot)
        );
        assert_eq!(
            covers.cached_large(client.base().as_str(), 3, "/shot.jpg"),
            None
        );
        assert!(covers
            .ensure_screenshot(&client, 3, "/missing.jpg")
            .await
            .is_err());
        assert_eq!(
            covers.cached_screenshot(client.base().as_str(), 3, "/missing.jpg"),
            None
        );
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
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
        let covers = Covers::new(dir.path().into(), tokio::runtime::Handle::current());
        let client = Client::new(base_of(&server, "/"));
        let icon = covers.ensure_icon(&client, "sms").await.unwrap();
        assert_eq!(icon.extension().unwrap(), "png");
        assert_eq!(
            covers.cached_icon(client.base().as_str(), "sms"),
            Some(icon.clone())
        );
        assert_eq!(image::open(icon).unwrap().width(), 16);
    }
}
