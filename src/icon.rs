//! Key icons: resolve an `Icon=` value (theme name or absolute path) to a
//! file, read it with limits, and encode it for `OpenDeck`'s `setImage`.
//!
//! Lookups go through `freedesktop-icons` (an Icon Theme spec lookup that
//! probes the theme's directories instead of walking every icon file), run
//! on the blocking pool, and are cached per icon for the life of the
//! process, so a profile load resolves each distinct icon once.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "macos"))]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Largest icon file read. Real app icons are well under this; the cap
/// stops a bad `icon_override` (`/dev/zero`, a huge file) from exhausting
/// memory or stalling the plugin.
pub const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;

/// Pixel size asked of the icon theme (Stream Deck keys render at up to
/// 144 px on the XL/+ models); the theme picks the closest it has.
const ICON_SIZE: u16 = 144;

#[derive(Debug, Error)]
pub enum IconError {
    #[error("no icon named {0:?} in the icon theme")]
    NotFound(String),
    #[error("{0} is not a regular file")]
    NotAFile(PathBuf),
    #[error("{0} is not a supported image type (png, svg, jpg, bmp, gif, webp, ico)")]
    UnsupportedType(PathBuf),
    #[error("{0} is larger than {MAX_ICON_BYTES} bytes")]
    TooLarge(PathBuf),
    #[error("could not read {0}: {1}")]
    Read(PathBuf, std::io::Error),
    /// macOS: `sips` could not turn an app's `.icns` into a PNG.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    #[error("could not convert {0} to PNG: {1}")]
    Convert(PathBuf, String),
    /// The blocking lookup task panicked or was cancelled.
    #[error("the icon lookup task failed: {0}")]
    Task(String),
}

/// MIME type for the image formats `OpenDeck` can render, by extension.
fn mime_for(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "jpg" | "jpeg" => "image/jpeg",
        "bmp" => "image/bmp",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

/// Builds the `image` string `OpenDeck`'s `setImage` expects: always a base64
/// data URI. `OpenDeck` only treats `image` as inline data when it starts with
/// `data:`; anything else is taken as a file name inside the plugin bundle,
/// so SVG must be encoded too. Only regular files of a known image type up
/// to `MAX_ICON_BYTES` are read.
pub fn build_image_payload(path: &Path) -> Result<String, IconError> {
    let mime = mime_for(path).ok_or_else(|| IconError::UnsupportedType(path.to_path_buf()))?;
    let metadata = std::fs::metadata(path).map_err(|e| IconError::Read(path.to_path_buf(), e))?;
    if !metadata.is_file() {
        return Err(IconError::NotAFile(path.to_path_buf()));
    }
    if metadata.len() > MAX_ICON_BYTES {
        return Err(IconError::TooLarge(path.to_path_buf()));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_ICON_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| IconError::Read(path.to_path_buf(), e))?;
    if bytes.len() as u64 > MAX_ICON_BYTES {
        return Err(IconError::TooLarge(path.to_path_buf()));
    }
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(&bytes)))
}

#[cfg(not(target_os = "macos"))]
/// Reads `[Icons] Theme=` from a kdeglobals file's contents.
fn kde_icon_theme(kdeglobals: &str) -> Option<String> {
    let mut in_icons = false;
    for line in kdeglobals.lines().map(str::trim) {
        if line.starts_with('[') {
            in_icons = line == "[Icons]";
        } else if in_icons && let Some(theme) = line.strip_prefix("Theme=") {
            let theme = theme.trim();
            if !theme.is_empty() {
                return Some(theme.to_string());
            }
        }
    }
    None
}

/// How long `gsettings` may take. It runs inside the icon theme's
/// `OnceLock` initialiser, so a hang would block every later icon lookup.
#[cfg(not(target_os = "macos"))]
const GSETTINGS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs `cmd` with stdout and stderr piped and returns its output, or `None`
/// if it can't be spawned or hasn't exited within `limit` (it is then
/// killed and reaped). Blocking: polls every 20 ms. Output is read only
/// after exit, so this is for commands that print a line or two, not
/// enough to fill a pipe buffer.
#[cfg(not(target_os = "macos"))]
fn output_within(
    cmd: &mut std::process::Command,
    limit: std::time::Duration,
) -> Option<std::process::Output> {
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn gsettings_icon_theme() -> Option<String> {
    let output = output_within(
        &mut crate::host::std_command(
            "gsettings",
            &["get", "org.gnome.desktop.interface", "icon-theme"],
        ),
        GSETTINGS_TIMEOUT,
    )?;
    gsettings_theme(&output)
}

/// The theme name in `gsettings get ... icon-theme` output (`'Breeze'`),
/// or `None` when it failed or printed nothing.
#[cfg(not(target_os = "macos"))]
fn gsettings_theme(output: &std::process::Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }
    let theme = std::str::from_utf8(&output.stdout).ok()?;
    let theme = theme.trim().trim_matches('\'');
    (!theme.is_empty()).then(|| theme.to_string())
}

#[cfg(not(target_os = "macos"))]
/// The icon theme directory name to look icons up in: KDE's own setting,
/// then the GNOME/GTK one (Plasma mirrors its theme there too), then
/// `breeze` on Plasma, then `hicolor`. Never panics when a tool is missing.
fn detect_icon_theme() -> String {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let kdeglobals =
        config_home.and_then(|dir| std::fs::read_to_string(dir.join("kdeglobals")).ok());
    choose_icon_theme(
        kdeglobals.as_deref(),
        gsettings_icon_theme,
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
    )
}

/// `detect_icon_theme`'s choice from the kdeglobals contents, the GNOME
/// setting (asked only when kdeglobals names no theme) and
/// `XDG_CURRENT_DESKTOP`.
#[cfg(not(target_os = "macos"))]
fn choose_icon_theme(
    kdeglobals: Option<&str>,
    gsettings: impl FnOnce() -> Option<String>,
    current_desktop: Option<&str>,
) -> String {
    if let Some(theme) = kdeglobals.and_then(kde_icon_theme) {
        return theme;
    }
    if let Some(theme) = gsettings() {
        return theme;
    }
    let on_kde = crate::backend::select::desktop_is(current_desktop, "kde");
    if on_kde { "breeze" } else { "hicolor" }.to_string()
}

#[cfg(not(target_os = "macos"))]
fn icon_theme() -> &'static str {
    static THEME: OnceLock<String> = OnceLock::new();
    THEME.get_or_init(detect_icon_theme)
}

/// Resolves an `Icon=` value to a file: an absolute path is used as-is, a
/// name is looked up in the icon theme (with `hicolor` and pixmaps as
/// fallbacks, per the spec).
fn resolve_icon_path(icon: &str) -> Result<PathBuf, IconError> {
    let as_path = Path::new(icon);
    if as_path.is_absolute() {
        // macOS app icons are .icns, which a key can't show: convert.
        #[cfg(target_os = "macos")]
        if as_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("icns"))
        {
            return icns_to_png(as_path);
        }
        return Ok(as_path.to_path_buf());
    }
    #[cfg(not(target_os = "macos"))]
    return freedesktop_icons::lookup(icon)
        .with_size(ICON_SIZE)
        .with_theme(icon_theme())
        .with_cache()
        .find()
        .ok_or_else(|| IconError::NotFound(icon.to_string()));
    #[cfg(target_os = "macos")]
    Err(IconError::NotFound(icon.to_string()))
}

/// `sips` arguments turning an `.icns` into a PNG of the key size (`sips`
/// ships with macOS).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn sips_argv(icns: &Path, png: &Path) -> Vec<std::ffi::OsString> {
    let size = ICON_SIZE.to_string();
    let mut argv: Vec<std::ffi::OsString> = ["-s", "format", "png", "-Z", size.as_str()]
        .into_iter()
        .map(Into::into)
        .collect();
    argv.extend([
        icns.as_os_str().to_owned(),
        "--out".into(),
        png.as_os_str().to_owned(),
    ]);
    argv
}

/// Where the PNG for `icns` is cached: one file per source path. The hash
/// only has to be stable on this machine; a different one just converts
/// again.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn cached_png(cache_dir: &Path, icns: &Path) -> PathBuf {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    icns.hash(&mut h);
    cache_dir.join(format!("{:016x}.png", h.finish()))
}

/// The cached PNG exists and is no older than its `.icns` (an app update
/// replaces the icon).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_fresh(png: &Path, icns: &Path) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match (modified(png), modified(icns)) {
        (Some(png), Some(icns)) => png >= icns,
        _ => false,
    }
}

/// An app icon as a PNG: converted once with `sips`, then served from
/// `~/Library/Caches/opendeck-focus-launcher/icons`.
#[cfg(target_os = "macos")]
pub(crate) fn icns_to_png(icns: &Path) -> Result<PathBuf, IconError> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let dir = home.join("Library/Caches/opendeck-focus-launcher/icons");
    let png = cached_png(&dir, icns);
    if is_fresh(&png, icns) {
        return Ok(png);
    }
    std::fs::create_dir_all(&dir).map_err(|e| IconError::Read(dir.clone(), e))?;
    let output = std::process::Command::new("/usr/bin/sips")
        .args(sips_argv(icns, &png))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| IconError::Convert(icns.to_path_buf(), e.to_string()))?;
    if !output.status.success() || !png.is_file() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(IconError::Convert(icns.to_path_buf(), err));
    }
    Ok(png)
}

fn load_icon(icon: &str) -> Result<String, IconError> {
    build_image_payload(&resolve_icon_path(icon)?)
}

/// Per-process cache of encoded icons, keyed by the `Icon=` value. Failures
/// are cached too (and logged once), so a missing icon isn't looked up
/// again on every key appearance.
pub struct IconCache {
    entries: Mutex<HashMap<String, Option<Arc<str>>>>,
    loader: fn(&str) -> Result<String, IconError>,
}

impl IconCache {
    pub fn new() -> Self {
        Self::with_loader(load_icon)
    }

    pub(crate) fn with_loader(loader: fn(&str) -> Result<String, IconError>) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            loader,
        }
    }

    /// The data URI for `icon`, resolving and reading it on the blocking
    /// pool the first time.
    pub async fn data_uri(&self, icon: &str) -> Option<Arc<str>> {
        if let Some(cached) = self.lock().get(icon) {
            return cached.clone();
        }
        let loader = self.loader;
        let name = icon.to_string();
        let result = tokio::task::spawn_blocking(move || loader(&name))
            .await
            .unwrap_or_else(|e| Err(IconError::Task(e.to_string())));
        let value = match result {
            Ok(uri) => Some(Arc::<str>::from(uri)),
            Err(e) => {
                log::warn!("no icon for {icon:?}: {e}");
                None
            }
        };
        self.lock().insert(icon.to_string(), value.clone());
        value
    }

    /// Forgets every cached result, hits and misses, so the next lookup of
    /// each icon resolves it again.
    pub fn forget_all(&self) {
        self.lock().clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Option<Arc<str>>>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sips_converts_to_a_144px_png() {
        let argv = sips_argv(
            Path::new("/A.app/Contents/Resources/AppIcon.icns"),
            Path::new("/c/x.png"),
        );
        assert_eq!(
            argv,
            [
                "-s",
                "format",
                "png",
                "-Z",
                "144",
                "/A.app/Contents/Resources/AppIcon.icns",
                "--out",
                "/c/x.png",
            ]
            .map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn each_icns_gets_its_own_stable_cache_file() {
        let dir = Path::new("/cache");
        let a = cached_png(dir, Path::new("/A.app/Contents/Resources/AppIcon.icns"));
        let b = cached_png(dir, Path::new("/B.app/Contents/Resources/AppIcon.icns"));
        assert_ne!(a, b);
        assert_eq!(
            a,
            cached_png(dir, Path::new("/A.app/Contents/Resources/AppIcon.icns"))
        );
        assert_eq!(a.parent(), Some(dir));
        assert_eq!(a.extension().and_then(|e| e.to_str()), Some("png"));
    }

    #[test]
    fn a_cached_png_is_reused_until_the_icns_changes() {
        use std::time::{Duration, SystemTime};
        let tmp = tempfile::tempdir().unwrap();
        let icns = tmp.path().join("a.icns");
        let png = tmp.path().join("a.png");
        std::fs::write(&icns, b"icns").unwrap();
        assert!(!is_fresh(&png, &icns), "no png yet");
        std::fs::write(&png, b"png").unwrap();
        let t0 = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&icns)
            .unwrap()
            .set_modified(t0)
            .unwrap();
        assert!(is_fresh(&png, &icns));
        let later = SystemTime::now() + Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&icns)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(!is_fresh(&png, &icns), "the app was updated");
    }
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A minimal valid 1x1 transparent PNG (67 bytes).
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn decode(payload: &str, prefix: &str) -> Vec<u8> {
        assert!(payload.starts_with(prefix), "got: {payload}");
        STANDARD.decode(&payload[prefix.len()..]).unwrap()
    }

    #[test]
    fn encodes_a_raster_icon_as_a_base64_data_uri() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.png");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(TINY_PNG)
            .unwrap();
        let payload = build_image_payload(&path).unwrap();
        assert_eq!(decode(&payload, "data:image/png;base64,"), TINY_PNG);
    }

    #[test]
    fn encodes_an_svg_icon_as_a_base64_data_uri() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.svg");
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
        std::fs::write(&path, svg).unwrap();
        let payload = build_image_payload(&path).unwrap();
        assert_eq!(
            decode(&payload, "data:image/svg+xml;base64,"),
            svg.as_bytes()
        );
    }

    #[test]
    fn labels_each_supported_format_correctly() {
        for (name, mime) in [
            ("a.jpg", "image/jpeg"),
            ("a.JPEG", "image/jpeg"),
            ("a.bmp", "image/bmp"),
            ("a.gif", "image/gif"),
            ("a.webp", "image/webp"),
            ("a.ico", "image/x-icon"),
        ] {
            assert_eq!(mime_for(Path::new(name)), Some(mime), "{name}");
        }
        assert_eq!(mime_for(Path::new("a.xpm")), None);
        assert_eq!(mime_for(Path::new("noext")), None);
    }

    #[test]
    fn refuses_unsupported_types_instead_of_mislabelling_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.xpm");
        std::fs::write(&path, "/* XPM */").unwrap();
        assert!(matches!(
            build_image_payload(&path),
            Err(IconError::UnsupportedType(_))
        ));
    }

    #[test]
    fn refuses_non_regular_files() {
        // A directory named like an image stands in for /dev/zero or a FIFO.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("looks-like.png");
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            build_image_payload(&path),
            Err(IconError::NotAFile(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_character_device() {
        // /dev/zero would never finish reading without the file-type check.
        let link_dir = tempfile::tempdir().unwrap();
        let link = link_dir.path().join("zero.png");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        assert!(matches!(
            build_image_payload(&link),
            Err(IconError::NotAFile(_))
        ));
    }

    #[test]
    fn refuses_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_ICON_BYTES + 1).unwrap();
        assert!(matches!(
            build_image_payload(&path),
            Err(IconError::TooLarge(_))
        ));
    }

    #[test]
    fn accepts_a_file_of_exactly_the_cap_and_reads_all_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge.png");
        let file = std::fs::File::create(&path).unwrap();
        let two_mib = 2 * 1024 * 1024;
        file.set_len(two_mib).unwrap();
        assert_eq!(MAX_ICON_BYTES, two_mib);
        let expected = format!(
            "data:image/png;base64,{}",
            STANDARD.encode(vec![0u8; two_mib as usize])
        );
        assert_eq!(build_image_payload(&path).unwrap(), expected);
    }

    #[test]
    fn reports_a_missing_file() {
        let result = build_image_payload(Path::new("/nonexistent/icon.png"));
        assert!(matches!(result, Err(IconError::Read(_, _))));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn reads_the_kde_icon_theme_setting() {
        let kdeglobals = "[General]\nTheme=ignored\n\n[Icons]\nTheme=breeze-dark\n";
        assert_eq!(kde_icon_theme(kdeglobals).as_deref(), Some("breeze-dark"));
        assert_eq!(kde_icon_theme("[General]\nTheme=x\n"), None);
    }

    #[test]
    fn absolute_icon_paths_skip_the_theme_lookup() {
        assert_eq!(
            resolve_icon_path("/opt/app/icon.png").unwrap(),
            PathBuf::from("/opt/app/icon.png")
        );
    }

    static LOADS: AtomicUsize = AtomicUsize::new(0);

    fn counting_loader(icon: &str) -> Result<String, IconError> {
        LOADS.fetch_add(1, Ordering::SeqCst);
        if icon == "missing" {
            Err(IconError::NotFound(icon.to_string()))
        } else {
            Ok(format!("data:image/png;base64,{icon}"))
        }
    }

    #[tokio::test]
    async fn cache_resolves_each_icon_once_including_misses() {
        let cache = IconCache::with_loader(counting_loader);
        let before = LOADS.load(Ordering::SeqCst);
        assert_eq!(
            cache.data_uri("firefox").await.as_deref(),
            Some("data:image/png;base64,firefox")
        );
        assert_eq!(
            cache.data_uri("firefox").await.as_deref(),
            Some("data:image/png;base64,firefox")
        );
        assert_eq!(cache.data_uri("missing").await, None);
        assert_eq!(cache.data_uri("missing").await, None);
        assert_eq!(LOADS.load(Ordering::SeqCst) - before, 2);
    }

    // Its own counter: LOADS is asserted by exact delta in the test above,
    // which runs in parallel with this one.
    static FORGET_LOADS: AtomicUsize = AtomicUsize::new(0);

    fn always_missing_loader(icon: &str) -> Result<String, IconError> {
        FORGET_LOADS.fetch_add(1, Ordering::SeqCst);
        Err(IconError::NotFound(icon.to_string()))
    }

    #[tokio::test]
    async fn forget_all_lets_a_miss_be_looked_up_again() {
        let cache = IconCache::with_loader(always_missing_loader);
        assert_eq!(cache.data_uri("missing").await, None);
        assert_eq!(cache.data_uri("missing").await, None);
        assert_eq!(FORGET_LOADS.load(Ordering::SeqCst), 1);
        cache.forget_all();
        assert_eq!(cache.data_uri("missing").await, None);
        assert_eq!(FORGET_LOADS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failed_lookup_task_says_so() {
        assert_eq!(
            IconError::Task("panicked".to_string()).to_string(),
            "the icon lookup task failed: panicked"
        );
    }
}

/// Run by hand with `cargo test -- --ignored --nocapture`: resolves every
/// installed app's icon against the real icon theme and reports timings.
#[cfg(all(test, not(target_os = "macos")))]
mod live_tests {
    use super::*;

    #[test]
    #[ignore = "reads the real icon theme and installed apps"]
    fn resolves_installed_app_icons() {
        let started = std::time::Instant::now();
        let apps = crate::apps::list_installed_apps();
        let scanned = started.elapsed();
        let started = std::time::Instant::now();
        let mut resolved = 0;
        let mut failed = Vec::new();
        for app in &apps {
            let Some(icon) = app.icon.as_deref() else {
                continue;
            };
            match load_icon(icon) {
                Ok(_) => resolved += 1,
                Err(e) => failed.push(format!("{}: {e}", app.id)),
            }
        }
        println!(
            "theme {:?}: {} apps scanned in {scanned:?}; {resolved} icons resolved and encoded in {:?}; {} failed",
            icon_theme(),
            apps.len(),
            started.elapsed(),
            failed.len()
        );
        for f in &failed {
            println!("  {f}");
        }
        assert!(resolved > 0);
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod gsettings_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn output_within_kills_a_hung_child() {
        let started = Instant::now();
        let output = output_within(
            std::process::Command::new("sleep").arg("30"),
            Duration::from_millis(100),
        );
        assert!(output.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn output_within_returns_a_prompt_childs_output() {
        let output = output_within(
            std::process::Command::new("sh").args(["-c", "echo \\'Breeze\\'"]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"'Breeze'\n");
    }

    #[test]
    fn output_within_is_none_for_a_missing_binary() {
        assert!(
            output_within(
                &mut std::process::Command::new("opendeck-focus-launcher-no-such-tool"),
                Duration::from_secs(5),
            )
            .is_none()
        );
    }

    fn exited(code: i32, stdout: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn the_gsettings_theme_is_unquoted_and_only_from_a_clean_exit() {
        assert_eq!(
            gsettings_theme(&exited(0, "'Breeze'\n")),
            Some("Breeze".into())
        );
        assert_eq!(gsettings_theme(&exited(0, "''\n")), None);
        assert_eq!(gsettings_theme(&exited(1, "'Breeze'\n")), None);
    }

    #[test]
    fn kdes_theme_wins_without_asking_gnome() {
        let theme = choose_icon_theme(
            Some("[Icons]\nTheme=Papirus\n"),
            || panic!("gsettings must not run"),
            Some("KDE"),
        );
        assert_eq!(theme, "Papirus");
    }

    #[test]
    fn gnomes_theme_is_next() {
        let theme = choose_icon_theme(
            Some("[General]\nfoo=bar\n"),
            || Some("Adwaita".into()),
            Some("KDE"),
        );
        assert_eq!(theme, "Adwaita");
        assert_eq!(
            choose_icon_theme(None, || Some("Yaru".into()), None),
            "Yaru"
        );
    }

    #[test]
    fn with_no_setting_plasma_gets_breeze_and_others_hicolor() {
        assert_eq!(choose_icon_theme(None, || None, Some("KDE")), "breeze");
        assert_eq!(choose_icon_theme(None, || None, Some("GNOME")), "hicolor");
        assert_eq!(choose_icon_theme(None, || None, None), "hicolor");
    }

    #[test]
    fn an_unknown_icon_name_is_not_found() {
        let err = resolve_icon_path("opendeck-focus-launcher-no-such-icon-x7q").unwrap_err();
        assert!(matches!(err, IconError::NotFound(_)), "{err:?}");
    }

    #[test]
    fn an_absolute_icon_path_loads_as_a_data_uri() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("icon.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").unwrap();
        let uri = load_icon(png.to_str().unwrap()).unwrap();
        assert!(uri.starts_with("data:image/png;base64,"), "{uri}");
        assert!(matches!(
            load_icon("/opendeck-focus-launcher/no/such/icon.png"),
            Err(IconError::Read(..))
        ));
    }
}
