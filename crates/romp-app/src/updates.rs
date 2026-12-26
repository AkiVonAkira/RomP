//! Whether a newer RomP is out on this fork's own release feed, and which download suits this
//! computer. Upstream's releases are never asked for: installing one would replace this version.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

const FEED: &str = "https://releases.kayzel.com/romp";
/// Not `updates`, where RomP up to 0.25.1-private.2 kept the upstream release it last saw.
pub const STATE_KEY: &str = "own_updates";
const CHECK_EVERY: i64 = 24 * 60 * 60;
/// How long the feed's whole answer may take, and how large it may be: it is a few kilobytes.
const FEED_TIME: Duration = Duration::from_secs(20);
const MAX_FEED: usize = 1 << 20;
/// The largest file RomP downloads as an update, whatever the feed says. Releases are about 50 MB.
const MAX_FILE: u64 = 512 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Windows,
    AppImage,
    Deb,
    Rpm,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else if running_appimage().is_some() {
            Self::AppImage
        } else {
            let marker = std::env::current_exe()
                .ok()
                .and_then(|exe| std::fs::read_to_string(exe.with_file_name("package")).ok());
            Self::installed_by(marker.as_deref()).unwrap_or(Self::Linux)
        }
    }

    /// The .deb and .rpm put a file named `package` beside the program, saying which they are.
    fn installed_by(marker: Option<&str>) -> Option<Self> {
        match marker?.trim() {
            "deb" => Some(Self::Deb),
            "rpm" => Some(Self::Rpm),
            _ => None,
        }
    }

    pub fn asset_name(self, version: &str) -> String {
        match self {
            Self::MacOs => format!("RomP-{version}-macos-arm64.zip"),
            Self::Windows => format!("RomP-{version}-windows-x86_64.zip"),
            Self::AppImage => format!("RomP-{version}-x86_64.AppImage"),
            Self::Deb => format!("RomP-{version}-x86_64.deb"),
            Self::Rpm => format!("RomP-{version}-x86_64.rpm"),
            Self::Linux => format!("RomP-{version}-linux-x86_64.tar.gz"),
        }
    }

    /// The `platform` and `kind` the feed gives this computer's file.
    pub fn feed_key(self) -> (&'static str, &'static str) {
        match self {
            Self::MacOs => ("darwin-aarch64", "portable"),
            Self::Windows => ("windows-x86_64", "portable"),
            Self::AppImage => ("linux-x86_64", "appimage"),
            Self::Deb => ("linux-x86_64", "deb"),
            Self::Rpm => ("linux-x86_64", "rpm"),
            Self::Linux => ("linux-x86_64", "portable"),
        }
    }
}

/// The AppImage this program runs from. `APPIMAGE` alone isn't enough: programs started
/// from inside another AppImage, such as a terminal in an editor, inherit it.
pub fn running_appimage() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let image = std::env::var_os("APPIMAGE").map(PathBuf::from);
    let dir = std::env::var_os("APPDIR").map(PathBuf::from);
    appimage_of(&exe, image.as_deref(), dir.as_deref())
}

fn appimage_of(exe: &Path, image: Option<&Path>, dir: Option<&Path>) -> Option<PathBuf> {
    let dir = dir?;
    let name = dir.file_name()?.to_string_lossy();
    let unpacked = name.starts_with(".mount_") || name.starts_with("appimage_extracted_");
    (unpacked && exe.starts_with(dir)).then(|| image.map(Path::to_path_buf))?
}

/// The newest release that has a file for this computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub file: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub checked_at: i64,
    pub latest: Option<Release>,
    pub skipped: Option<String>,
}

impl State {
    pub fn from_json(text: Option<&str>) -> Self {
        text.and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_default()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("update state serializes")
    }

    pub fn due(&self, now: i64) -> bool {
        now < self.checked_at || now - self.checked_at >= CHECK_EVERY
    }

    /// The newest release, when it's newer than this one.
    pub fn available(&self, current: &str) -> Option<&Release> {
        self.latest
            .as_ref()
            .filter(|latest| newer(&latest.version, current))
    }

    /// The release to tell about: newer than this one, and not skipped.
    pub fn offer(&self, current: &str) -> Option<&Release> {
        self.available(current)
            .filter(|latest| self.skipped.as_deref() != Some(&latest.version))
    }
}

/// The upstream version a build is made from, then this fork's count of builds on it:
/// `0.25.1-kayzel.3`. The first two were named `private`. Upstream's own `0.25.1` counts as 0,
/// since every build of the fork comes after the version it is made from.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    upstream: [u64; 3],
    build: u64,
}

const OURS: &str = "kayzel.";

fn version(text: &str) -> Option<Version> {
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())?
    };
    let (upstream, build) = match text.split_once('-') {
        Some((upstream, suffix)) => {
            let count = suffix
                .strip_prefix(OURS)
                .or_else(|| suffix.strip_prefix("private."))?;
            (upstream, number(count).filter(|&n| n > 0)?)
        }
        None => (text, 0),
    };
    let mut parts = upstream.split('.').map(number);
    let upstream = [parts.next()??, parts.next()??, parts.next()??];
    parts
        .next()
        .is_none()
        .then_some(Version { upstream, build })
}

/// The version of one of this fork's releases; upstream's give `None`.
fn own_version(text: &str) -> Option<Version> {
    text.split_once('-')?.1.starts_with(OURS).then_some(())?;
    version(text)
}

fn newer(candidate: &str, current: &str) -> bool {
    matches!((own_version(candidate), version(current)), (Some(a), Some(b)) if a > b)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Record {
    version: String,
    notes: String,
    artifacts: Vec<Artifact>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Artifact {
    platform: String,
    kind: String,
    file: String,
    url: String,
    size: u64,
    sha256: String,
}

/// The release in `record`, when it has a file for this computer. The file has to be on the
/// feed itself, so it comes over HTTPS as the feed does.
fn release_from(record: Record, feed: &str, platform: Platform) -> Result<Option<Release>, String> {
    if record.version.is_empty() || record.artifacts.is_empty() {
        return Ok(None);
    }
    let version = record.version;
    if own_version(&version).is_none() {
        return Err(format!("{version} isn't one of this fork's versions"));
    }
    let key = platform.feed_key();
    let Some(found) = record
        .artifacts
        .into_iter()
        .find(|a| (a.platform.as_str(), a.kind.as_str()) == key)
    else {
        return Ok(None);
    };
    let file = platform.asset_name(&version);
    let hex = found.sha256.len() == 64 && found.sha256.bytes().all(|b| b.is_ascii_hexdigit());
    if found.file != file || found.url != format!("{feed}/{version}/{file}") {
        return Err(format!("{} isn't where {file} should be", found.url));
    }
    if !hex || found.size == 0 {
        return Err(format!("{file} has no checksum or size"));
    }
    if found.size > MAX_FILE {
        return Err(format!("{file} is said to be {} bytes", found.size));
    }
    Ok(Some(Release {
        version,
        notes: record.notes,
        file,
        url: found.url,
        size: found.size,
        sha256: found.sha256,
    }))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Unreachable(String),
    Unreadable(String),
}

/// Asks the feed for the newest release. `None` when it has none for this computer.
pub async fn latest(feed: &str, platform: Platform) -> Result<Option<Release>, Problem> {
    latest_within(FEED_TIME, feed, platform).await
}

async fn latest_within(
    time: Duration,
    feed: &str,
    platform: Platform,
) -> Result<Option<Release>, Problem> {
    let unreachable = |e: reqwest::Error| Problem::Unreachable(e.to_string());
    let mut response = client(feed)
        .map_err(unreachable)?
        .get(format!("{feed}/stable/release.json"))
        .timeout(time)
        .send()
        .await
        .map_err(unreachable)?;
    match response.status().as_u16() {
        200 => {}
        204 | 404 => return Ok(None),
        other => return Err(Problem::Unreachable(format!("HTTP {other}"))),
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
        if body.len() + chunk.len() > MAX_FEED {
            return Err(Problem::Unreadable("the answer is too large".into()));
        }
        body.extend_from_slice(&chunk);
    }
    if body.trim_ascii().is_empty() {
        return Ok(None);
    }
    let record: Option<Record> =
        serde_json::from_slice(&body).map_err(|e| Problem::Unreadable(e.to_string()))?;
    release_from(record.unwrap_or_default(), feed, platform).map_err(Problem::Unreadable)
}

/// For the feed and its files: HTTPS only, and never sent on to another address.
pub fn client(url: &str) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("Romp/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .https_only(!(cfg!(debug_assertions) && url.starts_with("http://")))
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

#[cfg(test)]
thread_local! {
    /// The feed of the test running on this thread; without one, nothing answers.
    pub static TEST_FEED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Where releases come from. Development builds can use another feed, to try an update.
pub fn feed() -> String {
    #[cfg(test)]
    return TEST_FEED.with_borrow(|feed| match feed.as_str() {
        "" => "http://localhost:9".into(),
        feed => feed.into(),
    });
    #[cfg(all(debug_assertions, not(test)))]
    if let Ok(feed) = std::env::var("ROMP_UPDATE_FEED") {
        return feed;
    }
    #[cfg(not(test))]
    FEED.into()
}

/// This build's version. Development builds can pretend to be another, to try the update check.
pub fn current_version() -> String {
    #[cfg(debug_assertions)]
    if let Ok(pretend) = std::env::var("ROMP_PRETEND_VERSION") {
        return pretend;
    }
    env!("CARGO_PKG_VERSION").to_string()
}

/// Whether Homebrew installed RomP, which then updates it with `brew upgrade`.
pub fn homebrew() -> bool {
    cfg!(target_os = "macos")
        && ["/opt/homebrew/Caskroom/romp", "/usr/local/Caskroom/romp"]
            .iter()
            .any(|dir| std::path::Path::new(dir).is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

    const DAY: i64 = 24 * 60 * 60;
    const NEXT: &str = "0.25.1-kayzel.4";

    fn release(version: &str) -> Release {
        let file = Platform::Windows.asset_name(version);
        Release {
            version: version.into(),
            notes: "- New".into(),
            url: format!("{FEED}/{version}/{file}"),
            file,
            size: 9,
            sha256: "ab".repeat(32),
        }
    }

    /// The shape `stable/release.json` has on the release server.
    fn record(feed: &str, version: &str) -> serde_json::Value {
        let artifact = |platform: Platform| {
            let file = platform.asset_name(version);
            let (key, kind) = platform.feed_key();
            json!({"platform": key, "kind": kind, "file": file, "size": 9,
                "sha256": "ab".repeat(32), "url": format!("{feed}/{version}/{file}")})
        };
        json!({
            "version": version, "date": "2026-12-26T20:25:22.795Z", "notes": "- New",
            "artifacts": [
                artifact(Platform::Windows), artifact(Platform::Linux), artifact(Platform::AppImage),
                artifact(Platform::Deb), artifact(Platform::Rpm), artifact(Platform::MacOs),
            ],
        })
    }

    fn read(value: serde_json::Value, platform: Platform) -> Result<Option<Release>, String> {
        release_from(serde_json::from_value(value).unwrap(), FEED, platform)
    }

    #[test]
    fn updates_come_from_this_forks_https_feed() {
        assert_eq!(FEED, "https://releases.kayzel.com/romp");
        let source = include_str!("updates.rs");
        let upstream = ["Romp", "Emu"].concat();
        assert!(!source.contains(&upstream) && !source.contains(&["api.git", "hub"].concat()));
    }

    #[test]
    fn versions_name_the_upstream_version_and_the_forks_build() {
        let is =
            |text, upstream, build| assert_eq!(version(text), Some(Version { upstream, build }));
        is("0.25.1-kayzel.3", [0, 25, 1], 3);
        is("0.25.1-private.2", [0, 25, 1], 2);
        is("0.25.1", [0, 25, 1], 0);
        for bad in [
            "",
            "0.25",
            "0.25.1.2",
            "v0.25.1",
            "0.25.1-kayzel",
            "0.25.1-kayzel.",
            "0.25.1-kayzel.0",
            "0.25.1-kayzel.3.1",
            "0.25.1-kayzel.+3",
            "0.25.1-beta.1",
            "0.25.-kayzel.1",
            "nightly",
        ] {
            assert_eq!(version(bad), None, "{bad}");
        }
    }

    #[test]
    fn versions_sort_by_upstream_then_build() {
        let order = [
            "0.25.1",
            "0.25.1-private.1",
            "0.25.1-private.2",
            "0.25.1-kayzel.3",
            "0.25.1-kayzel.9",
            "0.25.1-kayzel.10",
            "0.25.2-kayzel.1",
            "0.26.0-kayzel.1",
            "1.0.0-kayzel.1",
        ];
        for (i, a) in order.iter().enumerate() {
            for (j, b) in order.iter().enumerate() {
                assert_eq!(newer(a, b), i > j && a.contains("kayzel"), "{a} over {b}");
            }
        }
    }

    #[test]
    fn an_upstream_release_is_never_an_update() {
        assert!(!newer("99.0.0", "0.25.1-kayzel.3"));
        assert!(!newer("99.0.0", "0.25.0"));
        assert!(!newer("garbage", "0.25.0"));
        assert!(read(record(FEED, "99.0.0"), Platform::Windows).is_err());
    }

    #[test]
    fn a_saved_upstream_release_is_forgotten() {
        let saved = r#"{"checked_at":1,"latest":{"version":"99.0.0","page":"p","download":"d"}}"#;
        assert!(State::from_json(Some(saved)).available("0.25.1").is_none());
        assert_ne!(STATE_KEY, "updates");
    }

    #[test]
    fn each_platform_gets_its_own_file() {
        for (platform, end) in [
            (Platform::MacOs, "macos-arm64.zip"),
            (Platform::Windows, "windows-x86_64.zip"),
            (Platform::AppImage, "x86_64.AppImage"),
            (Platform::Linux, "linux-x86_64.tar.gz"),
            (Platform::Deb, "x86_64.deb"),
            (Platform::Rpm, "x86_64.rpm"),
        ] {
            let found = read(record(FEED, NEXT), platform).unwrap().unwrap();
            assert_eq!(found.file, format!("RomP-{NEXT}-{end}"));
            assert_eq!(found.url, format!("{FEED}/{NEXT}/{}", found.file));
        }
        let mut windows_only = record(FEED, NEXT);
        windows_only["artifacts"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        assert_eq!(read(windows_only, Platform::Linux), Ok(None));
    }

    #[test]
    fn a_file_without_a_checksum_or_away_from_the_feed_is_refused() {
        for (field, bad) in [
            (
                "url",
                json!(format!(
                    "http://releases.kayzel.com/romp/{NEXT}/RomP-{NEXT}-windows-x86_64.zip"
                )),
            ),
            (
                "url",
                json!(format!(
                    "https://example.com/{NEXT}/RomP-{NEXT}-windows-x86_64.zip"
                )),
            ),
            (
                "url",
                json!(format!("{FEED}/../other/RomP-{NEXT}-windows-x86_64.zip")),
            ),
            ("file", json!("../romp.exe")),
            ("sha256", json!("ab")),
            ("sha256", json!("zz".repeat(32))),
            ("sha256", serde_json::Value::String(String::new())),
            ("size", json!(0)),
        ] {
            let mut value = record(FEED, NEXT);
            value["artifacts"][0][field] = bad.clone();
            assert!(read(value, Platform::Windows).is_err(), "{field} {bad}");
        }
    }

    #[test]
    fn an_appimage_is_ours_only_when_this_program_runs_from_it() {
        let image = Path::new("/home/a/RomP.AppImage");
        let mounted = Path::new("/tmp/.mount_RomPab12");
        assert_eq!(
            appimage_of(
                Path::new("/tmp/.mount_RomPab12/usr/bin/romp"),
                Some(image),
                Some(mounted)
            ),
            Some(image.to_path_buf())
        );
        assert_eq!(
            appimage_of(
                Path::new("/tmp/appimage_extracted_9f/usr/bin/romp"),
                Some(image),
                Some(Path::new("/tmp/appimage_extracted_9f"))
            ),
            Some(image.to_path_buf())
        );
        // Started from a terminal inside another AppImage, which passed its variables on.
        assert_eq!(
            appimage_of(
                Path::new("/home/a/RomP/romp"),
                Some(Path::new("/home/a/Editor.AppImage")),
                Some(Path::new("/tmp/.mount_Editor1"))
            ),
            None
        );
        assert_eq!(
            appimage_of(
                Path::new("/opt/x/usr/bin/romp"),
                Some(image),
                Some(Path::new("/opt/x"))
            ),
            None
        );
        assert_eq!(appimage_of(Path::new("/usr/bin/romp"), None, None), None);
    }

    #[test]
    fn a_package_says_which_kind_it_is() {
        assert_eq!(Platform::installed_by(Some("deb\n")), Some(Platform::Deb));
        assert_eq!(Platform::installed_by(Some("rpm\n")), Some(Platform::Rpm));
        assert_eq!(Platform::installed_by(Some("snap\n")), None);
        assert_eq!(Platform::installed_by(None), None);
    }

    #[test]
    fn checks_at_most_once_a_day() {
        let state = State {
            checked_at: 1_000_000,
            ..State::default()
        };
        assert!(State::default().due(1_000_000));
        assert!(!state.due(1_000_000 + DAY - 1));
        assert!(state.due(1_000_000 + DAY));
        assert!(state.due(1_000_000 - 1), "a clock set back checks again");
    }

    #[test]
    fn offers_only_a_newer_release_that_wasnt_skipped() {
        let mut state = State {
            latest: Some(release(NEXT)),
            ..State::default()
        };
        assert_eq!(state.offer("0.25.1-kayzel.3"), Some(&release(NEXT)));
        assert_eq!(state.offer("0.25.1-private.2"), Some(&release(NEXT)));
        assert_eq!(state.offer(NEXT), None);
        assert_eq!(state.offer("0.26.0-kayzel.1"), None);
        state.skipped = Some(NEXT.into());
        assert_eq!(state.offer("0.25.1-kayzel.3"), None);
        assert_eq!(state.available("0.25.1-kayzel.3"), Some(&release(NEXT)));
        state.latest = Some(release("0.25.1-kayzel.5"));
        assert!(state.offer("0.25.1-kayzel.3").is_some());
    }

    #[test]
    fn state_round_trips_and_bad_json_starts_over() {
        let state = State {
            checked_at: 42,
            latest: Some(release(NEXT)),
            skipped: Some("0.25.1-kayzel.3".into()),
        };
        assert_eq!(State::from_json(Some(&state.to_json())), state);
        assert_eq!(State::from_json(Some("{oops")), State::default());
        assert_eq!(State::from_json(None), State::default());
    }

    #[test]
    fn this_build_is_one_of_the_forks_versions() {
        assert_eq!(current_version(), env!("CARGO_PKG_VERSION"));
        assert!(own_version(&current_version()).is_some());
    }

    async fn answer(template: ResponseTemplate) -> (MockServer, Result<Option<Release>, Problem>) {
        let server = MockServer::start().await;
        Mock::given(path("/stable/release.json"))
            .respond_with(template)
            .mount(&server)
            .await;
        let found = latest(&server.uri(), Platform::Windows).await;
        (server, found)
    }

    #[tokio::test]
    async fn reads_the_feeds_newest_release() {
        let server = MockServer::start().await;
        Mock::given(path("/stable/release.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(record(&server.uri(), NEXT)))
            .mount(&server)
            .await;
        let found = latest(&server.uri(), Platform::Windows)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.version, NEXT);
        assert_eq!(found.notes, "- New");
        assert_eq!(found.size, 9);
    }

    #[tokio::test]
    async fn a_feed_with_nothing_in_it_has_no_release() {
        let ok = || ResponseTemplate::new(200);
        for (what, template) in [
            (
                "404",
                ResponseTemplate::new(404).set_body_string("Not found"),
            ),
            ("204", ResponseTemplate::new(204)),
            ("no body", ok()),
            ("null", ok().set_body_string("null")),
            ("{}", ok().set_body_string("{}")),
            (
                "no files",
                ok().set_body_json(json!({"version": NEXT, "artifacts": []})),
            ),
        ] {
            assert_eq!(answer(template).await.1, Ok(None), "{what}");
        }
    }

    #[tokio::test]
    async fn a_broken_answer_and_no_answer_are_told_apart() {
        let html = ResponseTemplate::new(200).set_body_string("<html>");
        assert!(matches!(answer(html).await.1, Err(Problem::Unreadable(_))));
        let down = ResponseTemplate::new(503);
        assert!(matches!(answer(down).await.1, Err(Problem::Unreachable(_))));
        let gone = latest("http://localhost:9", Platform::Windows).await;
        assert!(matches!(gone, Err(Problem::Unreachable(_))));
    }

    #[tokio::test]
    async fn an_answer_that_never_ends_is_given_up_on() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let feed = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n");
            for _ in 0..100 {
                if stream.write_all(b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let began = std::time::Instant::now();
        let found = latest_within(Duration::from_millis(300), &feed, Platform::Windows).await;
        assert!(matches!(found, Err(Problem::Unreachable(_))), "{found:?}");
        assert!(began.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_feed_or_a_file_that_is_too_large_is_refused() {
        let text = record("http://localhost", NEXT).to_string();
        let long = format!("{text}{}", " ".repeat(MAX_FEED));
        let long = ResponseTemplate::new(200).set_body_string(long);
        let too_large = Problem::Unreadable("the answer is too large".into());
        assert_eq!(answer(long).await.1, Err(too_large));
        for (size, taken) in [(MAX_FILE, true), (MAX_FILE + 1, false)] {
            let mut record = record(FEED, NEXT);
            record["artifacts"][0]["size"] = size.into();
            let record = serde_json::from_value(record).unwrap();
            let found = release_from(record, FEED, Platform::Windows);
            assert_eq!(found.is_ok(), taken, "{size}");
        }
    }

    #[tokio::test]
    async fn the_feed_cannot_send_romp_elsewhere() {
        let other = MockServer::start().await;
        let away = ResponseTemplate::new(302).insert_header("location", other.uri().as_str());
        assert!(answer(away).await.1.is_err());
        assert!(other.received_requests().await.unwrap().is_empty());
    }
}
