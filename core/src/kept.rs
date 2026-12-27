//! Finished pictures, kept on this computer so that a folder seen before is quick to show.
//! They are small JPEGs that only this user can read. Their names don't say what they show,
//! and a photo that changes gets a new one. The oldest go when there are too many.
//!
//! Three sizes are kept: the grid's thumbnail (360), the sharper tile (720) and the full-window
//! preview (1800). A cache lookup from the stamp a listing already carries touches only this
//! computer: the photo itself, and its sidecar, are never asked about. Every size has a share
//! of the budget, so large previews cannot push out the small grid pictures.
use crate::disk as fs;
use crate::entry::{stamp, Stamp};
use crate::{files, fsutil, library, meta, pictures};
use image::{ImageFormat, RgbaImage};
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

/// About 10,000 large thumbnails.
pub const MOST: u64 = 500 << 20;
/// The three sizes kept on disk. Smaller sizes are derived from one of these when needed.
pub const THUMB: u32 = 360;
pub const SHARP: u32 = 720;
pub const PREVIEW: u32 = 1800;
/// From the smallest to the largest; a larger cached one can serve a smaller request.
pub const TIERS: [u32; 3] = [THUMB, SHARP, PREVIEW];
/// How often to look whether there are too many.
const EVERY: u32 = 300;
const LARGEST: u64 = 4 << 20;
/// Goes up when pictures are made another way, so that old ones aren't used any more.
const VERSION: u32 = 3;
/// The share of the budget each size class may take, out of 100: small grid pictures, sharp
/// tiles, and previews. Preview writing stops at its share before the small ones are touched.
const SHARES: [u64; 3] = [30, 25, 45];

pub struct Kept { dir: PathBuf, most: u64, made: AtomicU32 }

fn hash(what: &impl Hash) -> u64 { let mut h = DefaultHasher::new(); what.hash(&mut h); h.finish() }
/// All those of a photo begin the same, also when it was changed in between.
fn start(path: &Path) -> String { format!("{:016x}", hash(&(VERSION, path))) }

/// Which budget class a kept size belongs to: 0 grid pictures, 1 sharp tiles, 2 previews.
fn class_of(side: u32) -> usize {
    if side >= PREVIEW { 2 } else if side >= SHARP { 1 } else { 0 }
}

/// The side a kept file was made at, read from its name: 32 hex digits, a dash, the side in
/// digits, `.jpg`. Old-style names (32 hex digits alone) count as the smallest class.
fn side_of(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".jpg")?;
    if stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit()) { return Some(0) }
    let (hashed, digits) = stem.split_once('-')?;
    if hashed.len() != 32 || !hashed.bytes().all(|b| b.is_ascii_hexdigit()) { return None }
    if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|b| b.is_ascii_digit()) { return None }
    digits.parse().ok()
}

struct KeptFile { when: SystemTime, len: u64, path: PathBuf, side: u32 }

impl Kept {
    pub fn new(dir: PathBuf, most: u64) -> Kept { Kept { dir, most, made: AtomicU32::new(0) } }

    /// Where the kept picture of a photo at this size and these stamps lives. Pure arithmetic:
    /// no file, photo or sidecar is looked at.
    fn file_with(&self, path: &Path, stamp: Stamp, sidecar: Option<Stamp>, side: u32) -> PathBuf {
        let what = (VERSION, path, stamp, sidecar, side);
        self.dir.join(format!("{}{:016x}-{side:04}.jpg", start(path), hash(&what)))
    }

    /// A kept picture, when the caller already knows the photo's stamp and its sidecar's stamp
    /// (from its listing `Entry`). Reads only this folder of kept pictures: no call touches the
    /// photo or its sidecar, so a cache hit makes zero source requests.
    pub fn get_with(&self, path: &Path, stamp: Stamp, sidecar: Option<Stamp>, side: u32) -> Option<RgbaImage> {
        self.read_file(&self.file_with(path, stamp, sidecar, side))
    }

    /// The smallest kept picture at least `side` large, with the size it was kept at, from the
    /// stamps the caller knows. A cached 1800 preview can serve a 360 or 720 request (shrink it
    /// with `pictures::shrink`); a smaller one never stands in for a larger. No source access.
    pub fn get_any_with(&self, path: &Path, stamp: Stamp, sidecar: Option<Stamp>, side: u32) -> Option<(u32, RgbaImage)> {
        if let Some(exact) = self.get_with(path, stamp, sidecar, side) { return Some((side, exact)) }
        for tier in TIERS.into_iter().filter(|tier| *tier > side) {
            if let Some(img) = self.get_with(path, stamp, sidecar, tier) { return Some((tier, img)) }
        }
        None
    }

    /// Whether a kept picture at `side` (or a larger kept size) is already there, from the
    /// stamps the caller knows. Looks only at names in the kept folder; never touches the photo.
    pub fn has_any_with(&self, path: &Path, stamp: Stamp, sidecar: Option<Stamp>, side: u32) -> bool {
        std::iter::once(side).chain(TIERS.into_iter().filter(|tier| *tier > side)).any(|at| fs::is_file(&self.file_with(path, stamp, sidecar, at)))
    }

    fn read_file(&self, file: &Path) -> Option<RgbaImage> {
        let b = files::read(file, LARGEST).ok()?;
        image::load_from_memory_with_format(&b, ImageFormat::Jpeg).ok().map(|i| i.into_rgba8())
    }

    /// Keeps a picture under the stamps the caller already knows. Nothing is asked of the photo.
    pub fn put_with(&self, path: &Path, stamp: Stamp, sidecar: Option<Stamp>, side: u32, img: &RgbaImage) {
        // Not one with see-through parts, which a JPEG can't have.
        if img.pixels().any(|p| p.0[3] < 255) { return }
        let file = self.file_with(path, stamp, sidecar, side);
        let Ok(b) = pictures::jpeg(img.clone(), LARGEST as usize) else { return };
        if library::make_home(&file).is_err() { return }
        // Without room on the disk, it is made again next time.
        let _ = fsutil::replace_private(&file, &b);
        if self.made.fetch_add(1, Ordering::Relaxed).is_multiple_of(EVERY) { self.tidy() }
    }

    /// The picture of a photo whose stamp is not at hand; asks the photo for its size and date.
    /// Callers with a listing `Entry` should use `get_with`, which does not.
    pub fn get(&self, path: &Path, side: u32) -> Option<RgbaImage> {
        let stamp = stamp(path)?;
        self.get_with(path, stamp, sidecar_stamp(path), side)
    }

    /// The same as `put_with`, asking the photo for its stamps first.
    pub fn put(&self, path: &Path, side: u32, img: &RgbaImage) {
        let Some(stamp) = stamp(path) else { return };
        self.put_with(path, stamp, sidecar_stamp(path), side, img);
    }

    /// Only files of ours, whatever else is in the folder.
    fn all(&self) -> Vec<KeptFile> {
        fs::read_dir(&self.dir).into_iter().flatten().flatten().filter_map(|entry| {
            let name = entry.file_name();
            let side = side_of(name.to_str()?)?;
            let path = entry.path();
            let (len, when) = stamp(&path)?;
            Some(KeptFile { when: when?, len, path, side })
        }).collect()
    }

    /// Makes room when the kept pictures take more than the budget. Each size class first gives
    /// back down to its own share (oldest first), then, if the whole is still too large, the
    /// oldest go whatever their size. Both stop at nine tenths of what they are trimming to.
    fn tidy(&self) {
        let mut all = self.all();
        let total: u64 = all.iter().map(|f| f.len).sum();
        if total <= self.most { return }
        all.sort_by(|a, b| a.when.cmp(&b.when).then_with(|| a.path.cmp(&b.path)));
        for (class, &percent) in SHARES.iter().enumerate() {
            let share = (self.most / 100) * percent;
            let mut sum: u64 = all.iter().filter(|f| class_of(f.side) == class && fs::is_file(&f.path)).map(|f| f.len).sum();
            if sum <= share { continue }
            for f in all.iter().filter(|f| class_of(f.side) == class) {
                if sum <= share / 10 * 9 { break }
                if fs::remove_file(&f.path).is_ok() { sum -= f.len; }
            }
        }
        let mut left: u64 = all.iter().filter(|f| fs::is_file(&f.path)).map(|f| f.len).sum();
        if left <= self.most { return }
        for f in &all {
            if left <= self.most / 10 * 9 { break }
            if fs::remove_file(&f.path).is_ok() { left -= f.len; }
        }
    }

    /// Removes all of these photos', which left their place.
    pub fn forget(&self, photos: &[PathBuf]) {
        if photos.is_empty() { return }
        let gone: HashSet<String> = photos.iter().map(|p| start(p)).collect();
        for f in self.all() { if f.path.file_name().and_then(|n| n.to_str()?.get(..16)).is_some_and(|n| gone.contains(n)) { let _ = fs::remove_file(&f.path); } }
    }

    /// Removes all of them, and says how many bytes that was.
    pub fn clear(&self) -> u64 { self.all().into_iter().filter(|f| fs::remove_file(&f.path).is_ok()).map(|f| f.len).sum() }
}

/// The sidecar's stamp, if there is one beside the photo.
fn sidecar_stamp(path: &Path) -> Option<Stamp> { stamp(&meta::sidecar(path)) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn photo(p: &Path, shade: u8) -> RgbaImage { let i = RgbaImage::from_pixel(90, 60, image::Rgba([shade, 0, 0, 255])); image::DynamicImage::from(i.clone()).to_rgb8().save(p).unwrap(); i }

    fn known(p: &Path) -> (Stamp, Option<Stamp>) { (stamp(p).unwrap(), sidecar_stamp(p)) }

    fn set_mtime(p: &Path, secs: u64) {
        std::fs::File::options().write(true).open(p).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn a_thumbnail_is_there_again_until_the_photo_changes() {
        let d = tempfile::tempdir().unwrap();
        let (p, k) = (d.path().join("a.png"), Kept::new(d.path().join("kept"), MOST));
        let i = photo(&p, 200);
        assert!(k.get(&p, 90).is_none());
        k.put(&p, 90, &i);
        let again = Kept::new(d.path().join("kept"), MOST);
        assert!(again.get(&p, 90).unwrap().get_pixel(5, 5).0[0].abs_diff(200) < 4);
        assert!(again.get(&p, 360).is_none() && again.get(&d.path().join("b.png"), 90).is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(&d.path().join("kept")), mode(&k.all()[0].path)), (0o700, 0o600));
        }
        // One from before it was changed, and one of another photo.
        std::fs::write(&p, [std::fs::read(&p).unwrap(), vec![0, 0]].concat()).unwrap();
        k.put(&p, 90, &i);
        let other = d.path().join("other.png");
        k.put(&other, 90, &photo(&other, 9));
        assert_eq!(k.all().len(), 3);
        std::fs::remove_file(&p).unwrap();
        again.forget(std::slice::from_ref(&p));
        assert!(k.all().len() == 1 && k.get(&other, 90).is_some(), "nothing of a photo that is gone");
        std::fs::remove_file(&other).unwrap();
        again.forget(&[other]);
        photo(&p, 200);
        std::fs::write(&p, [std::fs::read(&p).unwrap(), vec![0]].concat()).unwrap();
        assert!(again.get(&p, 90).is_none());
        k.put(&p, 90, &RgbaImage::new(9, 9));
        assert!(k.get(&p, 90).is_none(), "a see-through one isn't kept");
    }

    #[test]
    fn a_cache_hit_from_a_known_stamp_never_touches_the_photo() {
        let d = tempfile::tempdir().unwrap();
        let k = Kept::new(d.path().join("kept"), MOST);
        let p = d.path().join("a.png");
        let img = photo(&p, 180);
        let (stamp, _) = known(&p);
        // The sidecar counts too: its stamp is part of the key, as it is for a rotated RAW.
        let side = d.path().join("a.png.xmp");
        std::fs::write(&side, b"<xmp/>").unwrap();
        let sidecar = crate::entry::stamp(&side);
        k.put_with(&p, stamp, sidecar, PREVIEW, &img);
        // Remove every source file and its sidecar: a lookup from the known stamps still answers.
        std::fs::remove_file(&p).unwrap();
        std::fs::remove_file(&side).unwrap();
        assert!(k.get(&p, PREVIEW).is_none(), "the fallback without stamps asks the photo, and it is gone");
        let got = k.get_with(&p, stamp, sidecar, PREVIEW).expect("served from the kept file alone");
        assert!(got.get_pixel(5, 5).0[0].abs_diff(180) < 4);
        // A different sidecar stamp is a different picture: nothing to show.
        assert!(k.get_with(&p, stamp, None, PREVIEW).is_none());
    }

    #[test]
    fn a_cached_preview_serves_smaller_sizes_but_not_larger() {
        let d = tempfile::tempdir().unwrap();
        let k = Kept::new(d.path().join("kept"), MOST);
        let p = d.path().join("a.png");
        photo(&p, 1);
        let big = RgbaImage::from_pixel(1800, 1200, image::Rgba([60, 120, 90, 255]));
        let (stamp, sidecar) = known(&p);
        k.put_with(&p, stamp, sidecar, PREVIEW, &big);
        // A 360 request is served by the kept 1800 preview; the caller shrinks it.
        let (from, img) = k.get_any_with(&p, stamp, sidecar, THUMB).expect("preview serves the smaller size");
        assert_eq!((from, img.width(), img.height()), (PREVIEW, 1800, 1200));
        assert_eq!(pictures::shrink(&img, THUMB).width(), THUMB);
        // With a thumbnail kept too, the exact one is preferred.
        let small = pictures::shrink(&big, THUMB);
        k.put_with(&p, stamp, sidecar, THUMB, &small);
        assert_eq!(k.get_any_with(&p, stamp, sidecar, THUMB).unwrap().0, THUMB);
        // A 1800 request is not answered by a kept 360.
        let q = d.path().join("b.png");
        photo(&q, 30);
        let tiny = RgbaImage::from_pixel(360, 240, image::Rgba([1, 2, 3, 255]));
        let (stamp_q, sidecar_q) = known(&q);
        k.put_with(&q, stamp_q, sidecar_q, THUMB, &tiny);
        assert!(k.get_any_with(&q, stamp_q, sidecar_q, PREVIEW).is_none());
    }

    #[test]
    fn the_oldest_go_first_and_nothing_else_does() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kept");
        let k = Kept::new(dir.clone(), 4000);
        std::fs::create_dir(&dir).unwrap();
        for n in ["mine.jpg", "0123456789abcdef0123456789abcdef.txt"] { std::fs::write(dir.join(n), vec![0; 9000]).unwrap() }
        // Six small kept pictures; the budget holds thirty percent of it for them (1,200 bytes).
        for n in 0..6u64 {
            let f = dir.join(format!("{n:032x}-0360.jpg"));
            std::fs::write(&f, vec![0; 1000]).unwrap();
            set_mtime(&f, 1000 + n);
        }
        k.tidy();
        let mut left: Vec<String> = k.all().iter().map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        left.sort();
        // Share for the smallest class is 30% of 4000 = 1200; down to nine tenths of that (1080) leaves one file.
        assert_eq!(left, ["00000000000000000000000000000005-0360.jpg"]);
        assert_eq!((k.clear(), k.all().len(), std::fs::read_dir(&dir).unwrap().count()), (1000, 0, 2));
    }

    #[test]
    fn previews_are_trimmed_before_small_grid_pictures_when_over_budget() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kept");
        let k = Kept::new(dir.clone(), 10_000);
        std::fs::create_dir(&dir).unwrap();
        // Small grid pictures within their 30% share: 3 x 1000 = 3000.
        for n in 0..3u64 {
            let f = dir.join(format!("{n:032x}-0360.jpg"));
            std::fs::write(&f, vec![0; 1000]).unwrap();
            set_mtime(&f, 100 + n);
        }
        // Previews far over their 45% share (4500): 8 x 1000 = 8000, newer than the small ones.
        for n in 0..8u64 {
            let f = dir.join(format!("{:032x}-1800.jpg", 10 + n));
            std::fs::write(&f, vec![0; 1000]).unwrap();
            set_mtime(&f, 200 + n);
        }
        k.tidy();
        let names: Vec<String> = k.all().iter().map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names.iter().filter(|n| n.ends_with("-0360.jpg")).count(), 3, "the small grid pictures all stay: {names:?}");
        // Preview share 4500, down to 4050: the four newest previews remain, the four oldest went.
        let previews: Vec<&String> = names.iter().filter(|n| n.ends_with("-1800.jpg")).collect();
        assert_eq!(previews.len(), 4, "{names:?}");
        assert!(previews.iter().all(|n| n.as_str() >= "0000000000000000000000000000000e-1800.jpg"), "{previews:?}");
    }
}
