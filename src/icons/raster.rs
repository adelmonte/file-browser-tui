use std::{path::{Path, PathBuf}, process::{Command, Stdio}};

use image::DynamicImage;

/// Load an icon image, rasterizing SVG via rsvg-convert if needed.
/// Rasterized SVGs are cached persistently so each icon converts once per size.
/// Rasterized theme icons by (file, size): files of one type share an icon,
/// so a folder full of PDFs rasterizes the PDF icon once.
type SharedIcons = lru::LruCache<(std::path::PathBuf, u32), std::sync::Arc<DynamicImage>>;
static SHARED: std::sync::Mutex<Option<SharedIcons>> = std::sync::Mutex::new(None);

/// Icons being loaded, each with the lock its loader holds.
type Loading = std::collections::HashMap<(PathBuf, u32), std::sync::Arc<std::sync::Mutex<()>>>;
static LOADING: std::sync::LazyLock<std::sync::Mutex<Loading>> = std::sync::LazyLock::new(Default::default);

pub fn load_icon_shared(path: &Path, is_svg: bool, target_px: u32) -> anyhow::Result<std::sync::Arc<DynamicImage>> {
    let key = (path.to_path_buf(), target_px);
    if let Some(img) = SHARED.lock().ok().and_then(|mut c| c.as_mut()?.get(&key).cloned()) {
        return Ok(img);
    }
    // One conversion per icon: the others asking for it wait for that one
    let loading = {
        let mut l = LOADING.lock().unwrap_or_else(|e| e.into_inner());
        l.entry(key.clone()).or_default().clone()
    };
    let _turn = loading.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(img) = SHARED.lock().ok().and_then(|mut c| c.as_mut()?.get(&key).cloned()) {
        return Ok(img);
    }
    let loaded = load_icon(path, is_svg, target_px);
    LOADING.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
    let img = std::sync::Arc::new(loaded?);
    if let Ok(mut c) = SHARED.lock() {
        c.get_or_insert_with(|| lru::LruCache::new(std::num::NonZeroUsize::new(400).unwrap()))
            .put(key, img.clone());
    }
    Ok(img)
}

pub fn load_icon(path: &Path, is_svg: bool, target_px: u32) -> anyhow::Result<DynamicImage> {
    if !is_svg {
        let img = image::open(path)?;
        return Ok(img.resize(target_px, target_px, image::imageops::FilterType::Lanczos3));
    }

    load_svg(path, target_px, &raster_cache_path(path, target_px))
}

fn load_svg(path: &Path, target_px: u32, cached: &Path) -> anyhow::Result<DynamicImage> {
    if cached.exists() {
        return Ok(image::open(cached)?);
    }
    if let Some(parent) = cached.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // A name of its own for each conversion: a folder's items ask for the
    // same icon at once, and another instance may too
    static CONVERSIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = CONVERSIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = cached.with_extension(format!("{}-{n}.tmp.png", std::process::id()));
    rasterize_svg(path, target_px, &tmp, false)?;
    std::fs::rename(&tmp, cached)?;
    Ok(image::open(cached)?)
}

/// Render an SVG to a PNG at `out` with rsvg-convert: `px` square (an
/// icon), or with `keep_aspect` its own shape within that (a drawing).
pub fn rasterize_svg(path: &Path, px: u32, out: &Path, keep_aspect: bool) -> anyhow::Result<()> {
    let status = Command::new("rsvg-convert")
        .args(if keep_aspect { &["-a"][..] } else { &[] })
        .args(["-w", &px.to_string(), "-h", &px.to_string(), "-o"])
        .arg(out)
        .arg(path)
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        let _ = std::fs::remove_file(out);
        anyhow::bail!("rsvg-convert failed for {:?}", path);
    }
    Ok(())
}

fn raster_cache_path(svg_path: &Path, target_px: u32) -> PathBuf {
    let stem = svg_path.file_stem().and_then(|s| s.to_str()).unwrap_or("icon");
    let hash = hash_path(svg_path);
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("file-browser-tui/icons")
        .join(format!("{stem}-{target_px}-{hash:016x}.png"))
}

fn hash_path(path: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    use std::collections::hash_map::DefaultHasher;
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_icon_many_times_at_once() {
        if std::process::Command::new("rsvg-convert").arg("--version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("file-browser-tui-raster-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg = dir.join("folder.svg");
        std::fs::write(&svg, r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="#fff"/></svg>"##).unwrap();
        let cached = dir.join("cache/folder.png");
        let ok = std::thread::scope(|s| {
            let jobs: Vec<_> = (0..8).map(|_| s.spawn(|| super::load_svg(&svg, 64, &cached).is_ok())).collect();
            jobs.into_iter().map(|j| j.join().unwrap()).filter(|ok| *ok).count()
        });
        let left = std::fs::read_dir(dir.join("cache")).unwrap().count();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!((ok, left), (8, 1));
    }
}
