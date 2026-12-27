//! Pictures are decoded on background threads; the window only uploads them.
//!
//! Each photo is read and decoded once for every size wanted from it: requests for
//! several sizes of one photo join one job, the source is decoded once at the largest
//! size asked for, smaller sizes are shrunk from that image, and a set of kept previews
//! (360, 720 and 1800) is written to disk from that one decode. A kept preview answers
//! every size it covers without reading the photo at all. Files on a network share
//! (`remote::is_remote`) are read once in chunks by a bounded pool (the two workers) and a
//! read stops between chunks as soon as nobody wants its photo any more, writing nothing.
use bridgecraft_core::clock::Instant;
use bridgecraft_core::entry::{self, ext_of, Entry, Kind, Stamp};
use bridgecraft_core::icons::Session;
use bridgecraft_core::kept::{self, Kept};
use bridgecraft_core::meta;
use bridgecraft_core::pictures::{self, Ours};
#[cfg(target_arch = "wasm32")]
use bridgecraft_core::background;
use bridgecraft_core::{files, remote};
use eframe::egui::{self, ColorImage, Rect, TextureFilter, TextureHandle, TextureOptions};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

pub use bridgecraft_core::kept::{PREVIEW, SHARP, THUMB};
const KEEP_THUMBS: usize = 400;
const KEEP_SHARP: usize = 100;
const KEEP_PREVIEWS: usize = 12;
pub use bridgecraft_core::pictures::OWN_SIZE;
/// Graphics cards have a largest size, so a full-size picture comes in pieces.
const PIECE: usize = 2048;
/// The size system icons are fetched at.
const ICON: u32 = 256;
const KEEP_ICONS: usize = 200;
/// How many bytes a read from a network share takes at a time. The job's token is checked
/// between pieces, so a folder change or a scrolled-away photo stops the transfer quickly.
pub const REMOTE_CHUNK: usize = 1 << 20;
/// How many network reads can be in flight at once: the two workers below. (A dedicated
/// pool of four streams is the next step once measured on a real SMB share.)
pub const REMOTE_STREAMS: usize = 2;
/// Both workers; at most one large file is decoded at a time per worker, keeping memory bounded.
const WORKERS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Want {
    Icon,
    /// The file's contents, no wider or higher than this.
    Picture(u32),
}
/// An icon that a whole file type shares has a relative name, `*.txt`, which no
/// real path here has.
type Key = (PathBuf, Want);
/// Part of a picture, and where in it that begins. Small ones are one piece.
type Piece = ([usize; 2], ColorImage);
/// What came of a request, and which request it answers.
type Made = (Key, u64, Option<Vec<Piece>>);

/// What the folder listing already knows about a photo: its stamp, its sidecar's stamp and
/// whether it is online only. With this, asking for a picture never stats the photo first,
/// and a kept preview answers without opening the photo at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Known {
    pub stamp: Stamp,
    pub sidecar: Option<Stamp>,
    pub online_only: bool,
}

impl Known {
    pub fn of(e: &Entry) -> Known { Known { stamp: e.stamp(), sidecar: e.sidecar, online_only: e.online_only } }
}

/// Two decoders keep memory in check: one large photo can need over 100 MB. Only one of
/// them asks the system for pictures; our own decoders go on in the other. Network reads
/// run on these same two workers, which bounds concurrent remote streams to two.
#[derive(Clone, Copy, PartialEq)]
enum Worker { Quick, AsksSystem }

#[derive(Clone, Debug)]
struct Ask { side: u32, request: u64 }

/// One photo to read once, for every size asked of it.
#[derive(Clone)]
struct PhotoJob {
    id: u64,
    path: PathBuf,
    known: Option<Known>,
    asks: Vec<Ask>,
    token: u64,
    /// Our decoders could not draw it; the system worker should.
    system_only: bool,
    /// Picked up by a worker (kept in the list so new sizes can join it).
    running: bool,
    /// The newest request number among its sizes, for newest-first ordering with icons.
    newest: u64,
}

#[derive(Clone)]
struct IconJob { key: Key, path: PathBuf, request: u64 }

enum Taken { Photo(PhotoJob), Icon(IconJob) }

#[derive(Default)]
struct State {
    /// Bumped when everything is dropped (the place changed): any work from before is stale.
    generation: u64,
    next_token: u64,
    next_job: u64,
    /// The newest token for each path. A job whose token no longer matches is stale: a
    /// chunked read stops, nothing is decoded further, and nothing is written or sent.
    tokens: HashMap<PathBuf, u64>,
    jobs: Vec<PhotoJob>,
    icons: VecDeque<IconJob>,
}

#[cfg(test)]
#[derive(Default)]
struct Hooks {
    /// Tests can pretend a path is on a network share, to exercise the chunked reader
    /// without a mount. `None` asks the real `remote::is_remote`.
    force_remote: Option<bool>,
    /// Pause between chunks so a test can cancel mid-read.
    chunk_pause: Duration,
    chunks: usize,
    bytes_read: u64,
    decodes: usize,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    results: mpsc::Sender<Made>,
    ctx: egui::Context,
    kept: Option<Arc<Kept>>,
    #[cfg(test)]
    hooks: Mutex<Hooks>,
}

impl Shared {
    fn is_current(&self, path: &Path, token: u64, generation: u64) -> bool {
        let state = self.state.lock().unwrap();
        state.generation == generation && state.tokens.get(path) == Some(&token)
    }

    fn remote(&self, path: &Path) -> bool { self.forced_remote().unwrap_or_else(|| remote::is_remote(path)) }

    #[cfg(test)]
    fn forced_remote(&self) -> Option<bool> { self.hooks.lock().unwrap().force_remote }
    #[cfg(not(test))]
    fn forced_remote(&self) -> Option<bool> { None }

    #[cfg(test)]
    fn count_decode(&self) { self.hooks.lock().unwrap().decodes += 1; }
    #[cfg(not(test))]
    fn count_decode(&self) {}

    #[cfg(test)]
    fn on_chunk(&self, read: usize) {
        let pause = {
            let mut hooks = self.hooks.lock().unwrap();
            hooks.chunks += 1;
            hooks.bytes_read += read as u64;
            hooks.chunk_pause
        };
        if !pause.is_zero() { std::thread::sleep(pause) }
    }
    /// A remote read asks the window to draw again after each chunk, so a photo scrolled away
    /// is noticed (and its read stopped) within a frame or two.
    #[cfg(not(test))]
    fn on_chunk(&self, _: usize) { self.ctx.request_repaint(); }

    fn send(&self, made: Made) { let _ = self.results.send(made); self.ctx.request_repaint(); }
}

#[derive(Clone)]
pub enum Pic { Loading, Failed, Ready(TextureHandle), /** One in its own size, which is the first of these. */ Pieces(egui::Vec2, Arc<Vec<(Rect, TextureHandle)>>) }

/// In the thread that decodes, since a large one takes a moment.
fn cut(img: ColorImage, want: Want) -> Vec<Piece> {
    let [w, h] = img.resolution();
    if want != Want::Picture(OWN_SIZE) { return vec![([0, 0], img)] }
    let all = (0..h).step_by(PIECE).flat_map(|y| (0..w).step_by(PIECE).map(move |x| [x, y]));
    all.map(|[x, y]| {
        let (wide, high) = (PIECE.min(w - x), PIECE.min(h - y));
        ([x, y], ColorImage::new([wide, high], (y..y + high).flat_map(|row| img.pixels()[row * w + x..][..wide].iter().copied()).collect()))
    }).collect()
}

fn to_color(img: image::RgbaImage) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw())
}

struct Slot { pic: Pic, used: u64, request: u64, known: Option<Known> }

pub struct Thumbs {
    shared: Arc<Shared>,
    pub kept: Option<Arc<Kept>>,
    results: mpsc::Receiver<Made>,
    slots: HashMap<Key, Slot>,
    clock: u64,
    requests: u64,
}

/// Programs, shortcuts and folders each have their own icon. So may files with
/// no ending. Everything else shares one with its type.
fn has_own_icon(path: &Path, kind: Kind) -> bool {
    kind == Kind::Folder || matches!(ext_of(path).as_str(), "" | "app" | "cur" | "exe" | "ico" | "lnk" | "msi" | "scr" | "url")
}

impl Thumbs {
    /// Thumbnails that took a while are `kept` for the next time, if there is a place for them.
    pub fn new(ctx: &egui::Context, kept: Option<Kept>) -> Self {
        let thumbs = Thumbs::idle(ctx, kept);
        start_workers(&thumbs.shared);
        thumbs
    }

    fn idle(ctx: &egui::Context, kept: Option<Kept>) -> Self {
        let kept = kept.map(Arc::new);
        let (results_out, results) = mpsc::channel();
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()), wake: Condvar::new(), results: results_out, ctx: ctx.clone(), kept: kept.clone(),
            #[cfg(test)]
            hooks: Mutex::new(Hooks::default()),
        });
        Thumbs { shared, kept, results, slots: HashMap::new(), clock: 0, requests: 0 }
    }

    /// A picture of a listed file: the listing's stamp and sidecar stamp go with the request,
    /// so no extra metadata is asked for and a kept preview can answer without opening it.
    pub fn get_entry(&mut self, e: &Entry, size: u32) -> &Pic { self.photo(&e.path, Some(Known::of(e)), size) }

    /// The same for a path whose listing entry isn't at hand (the map's cover, tests): the
    /// worker looks up its stamps once instead.
    pub fn get(&mut self, path: &Path, size: u32) -> &Pic { self.photo(path, None, size) }

    /// Whether a kept picture of this photo at `side` (or a larger kept size) is already on this
    /// computer. A local check only: nothing is asked of the photo or of any network share.
    pub fn has_cached(&self, e: &Entry, side: u32) -> bool {
        let known = Known::of(e);
        self.kept.as_ref().is_some_and(|kept| kept.has_any_with(&e.path, known.stamp, known.sidecar, side))
    }

    /// A picture that was made before. Asks for nothing.
    pub fn had(&mut self, path: &Path) -> Option<&TextureHandle> {
        let clock = self.clock;
        let sizes = [PREVIEW, SHARP, THUMB].map(|s| (path.to_path_buf(), Want::Picture(s)));
        let key = sizes.into_iter().find(|k| self.slots.get(k).is_some_and(|s| matches!(s.pic, Pic::Ready(_))))?;
        let slot = self.slots.get_mut(&key)?;
        slot.used = clock;
        if let Pic::Ready(t) = &slot.pic { Some(t) } else { None }
    }

    /// The icon the system uses for a file.
    pub fn icon(&mut self, path: &Path, kind: Kind) -> Option<egui::TextureId> {
        let name = if has_own_icon(path, kind) { path.to_path_buf() } else { format!("*.{}", ext_of(path)).into() };
        let key = (name, Want::Icon);
        let clock = self.clock;
        if !self.slots.contains_key(&key) {
            self.requests += 1;
            let request = self.requests;
            self.slots.insert(key.clone(), Slot { pic: Pic::Loading, used: clock, request, known: None });
            self.shared.state.lock().unwrap().icons.push_back(IconJob { key: key.clone(), path: path.to_path_buf(), request });
            self.shared.wake.notify_all();
        } else if let Some(slot) = self.slots.get_mut(&key) {
            slot.used = clock;
        }
        match &self.slots[&key].pic { Pic::Ready(t) => Some(t.id()), _ => None }
    }
    /// None for a file that is online only, since asking for it could download the file,
    /// and for a drive, which might not answer.
    pub fn icon_of(&mut self, e: &Entry) -> Option<egui::TextureId> { if e.online_only || e.drive.is_some() { None } else { self.icon(&e.path, e.kind) } }

    fn photo(&mut self, path: &Path, known: Option<Known>, side: u32) -> &Pic {
        let key = (path.to_path_buf(), Want::Picture(side));
        let clock = self.clock;
        if let Some(slot) = self.slots.get(&key) {
            // Same photo: nothing to do. A path-only request carries no stamp and takes the
            // slot as it is; a refresh already making the picture is taken over by this
            // listing's stamp.
            if slot.known == known || known.is_none() || slot.known.is_none() {
                let slot = self.slots.get_mut(&key).unwrap();
                if slot.known.is_none() { slot.known = known; }
                slot.used = clock;
                return &self.slots[&key].pic;
            }
        } else {
            self.requests += 1;
            let request = self.requests;
            self.slots.insert(key.clone(), Slot { pic: Pic::Loading, used: clock, request, known });
            self.enqueue(path, known, side, request);
            return &self.slots[&key].pic;
        }
        // The photo changed under this slot: ask again with the new stamp, and keep showing
        // the old picture until the new one is ready (a picture that can't be made is better old).
        self.requests += 1;
        let request = self.requests;
        let slot = self.slots.get_mut(&key).unwrap();
        slot.request = request;
        slot.used = clock;
        slot.known = known;
        self.enqueue(path, known, side, request);
        &self.slots[&key].pic
    }

    /// Asks for one size of a photo. A job for the same photo and stamp that is still waiting
    /// or running takes the request in; otherwise a new job is made, and any older job for the
    /// same path becomes stale (it stops at the next chunk or size check).
    fn enqueue(&self, path: &Path, known: Option<Known>, side: u32, request: u64) {
        let mut state = self.shared.state.lock().unwrap();
        // A path-only request carries no stamp of its own, so it may join a job the listing started.
        if let Some(job) = state.jobs.iter_mut().find(|job| job.path == path && (known.is_none() || job.known == known)) {
            if let Some(ask) = job.asks.iter_mut().find(|ask| ask.side == side) { ask.request = request; }
            else { job.asks.push(Ask { side, request }); }
            job.newest = job.newest.max(request);
            drop(state);
            self.shared.wake.notify_all();
            return;
        }
        state.next_token += 1;
        let token = state.next_token;
        state.tokens.insert(path.to_path_buf(), token);
        state.next_job += 1;
        let id = state.next_job;
        state.jobs.push(PhotoJob { id, path: path.to_path_buf(), known, asks: vec![Ask { side, request }], token, system_only: false, running: false, newest: request });
        drop(state);
        self.shared.wake.notify_all();
    }

    /// The file has changed: its pictures are made again with fresh stamps, while the old ones
    /// stay on screen until the new are ready. Work already running for it stops at the next
    /// check and writes nothing.
    pub fn refresh(&mut self, path: &Path) {
        self.invalidate(path);
        let clock = self.clock;
        let keys: Vec<Key> = self.slots.keys().filter(|(p, want)| p == path && matches!(want, Want::Picture(_))).cloned().collect();
        for key in keys {
            self.requests += 1;
            let request = self.requests;
            let Want::Picture(side) = key.1 else { continue };
            if let Some(slot) = self.slots.get_mut(&key) {
                slot.request = request;
                slot.used = clock;
                slot.known = None;
            }
            self.enqueue(path, None, side, request);
        }
    }

    /// Drops the pictures of photos that are no longer listed, or whose stamp or sidecar stamp
    /// changed; the rest stay as they are (a refresh of the same folder keeps its previews).
    /// Work for what was dropped or changed is stopped.
    pub fn retain_known(&mut self, entries: &[Entry]) {
        let current: HashMap<&Path, Known> = entries.iter().filter(|e| e.kind != Kind::Folder).map(|e| (e.path.as_path(), Known::of(e))).collect();
        let (mut gone, mut changed): (Vec<PathBuf>, Vec<(Key, Known)>) = (Vec::new(), Vec::new());
        self.slots.retain(|(path, want), slot| {
            if *want == Want::Icon { return true }
            let Some(now) = current.get(path.as_path()) else { gone.push(path.clone()); return false };
            match slot.known {
                Some(old) if old == *now => true,
                // The photo changed: its old picture stays until the new one is ready.
                Some(_) => { changed.push(((path.clone(), *want), *now)); true }
                // Asked for by path only: nothing is known to compare, so it stays.
                None => true,
            }
        });
        for path in &gone { self.invalidate(path) }
        let clock = self.clock;
        let mut invalidated: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for (key, now) in changed {
            // One invalidation per path, before its new requests below: any job from before stops.
            if invalidated.insert(key.0.clone()) { self.invalidate(&key.0); }
            self.requests += 1;
            let request = self.requests;
            let Want::Picture(side) = key.1 else { continue };
            if let Some(slot) = self.slots.get_mut(&key) {
                slot.request = request;
                slot.used = clock;
                slot.known = Some(now);
            }
            self.enqueue(&key.0, Some(now), side, request);
        }
    }

    fn invalidate(&mut self, path: &Path) {
        let mut state = self.shared.state.lock().unwrap();
        state.next_token += 1;
        let token = state.next_token;
        state.tokens.insert(path.to_path_buf(), token);
        state.jobs.retain(|job| job.path != path);
        drop(state);
        self.shared.wake.notify_all();
    }

    /// Removes failed pictures so the next request tries them again (an explicit Refresh).
    pub fn retry_failed(&mut self) {
        self.slots.retain(|_, slot| !matches!(slot.pic, Pic::Failed));
    }

    /// Whether any picture work is still waiting or running (icons aside).
    #[cfg(test)]
    pub fn busy(&self) -> bool { !self.shared.state.lock().unwrap().jobs.is_empty() }

    /// True once pictures have been asked for and all of them are finished: when a remote
    /// folder's remaining tags may be read without crowding the first screen of previews.
    pub fn previews_settled(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.jobs.is_empty() && self.slots.keys().any(|(_, want)| matches!(want, Want::Picture(_)))
    }

    /// Call once a frame.
    pub fn update(&mut self, ctx: &egui::Context) {
        self.clock += 1;
        while let Ok((key, request, img)) = self.results.try_recv() {
            let Some(slot) = self.slots.get_mut(&key).filter(|s| s.request == request) else { continue };
            // A picture that can't be made again is better old than missing.
            if img.is_none() && matches!(slot.pic, Pic::Ready(_) | Pic::Pieces(..)) { continue }
            // Icons are often drawn far smaller than they are; mipmaps keep them smooth.
            let how = if key.1 == Want::Icon { TextureOptions::LINEAR.with_mipmap_mode(Some(TextureFilter::Linear)) } else { TextureOptions::LINEAR };
            slot.pic = match img {
                None => Pic::Failed,
                Some(all) if key.1 == Want::Picture(OWN_SIZE) => {
                    // Enlarged, each pixel shows as it is.
                    let how = TextureOptions { magnification: TextureFilter::Nearest, ..TextureOptions::LINEAR };
                    let mut size = egui::Vec2::ZERO;
                    let pieces = all.into_iter().map(|([x, y], i)| {
                        let r = Rect::from_min_size(egui::pos2(x as f32, y as f32), egui::vec2(i.resolution()[0] as f32, i.resolution()[1] as f32));
                        size = size.max(r.max.to_vec2());
                        (r, ctx.load_texture("part of a picture", i, how))
                    }).collect();
                    Pic::Pieces(size, Arc::new(pieces))
                }
                Some(mut all) => all.pop().map_or(Pic::Failed, |(_, i)| Pic::Ready(ctx.load_texture("picture", i, how))),
            };
        }
        for (want, keep) in [(Want::Picture(THUMB), KEEP_THUMBS), (Want::Picture(SHARP), KEEP_SHARP), (Want::Icon, KEEP_ICONS), (Want::Picture(PREVIEW), KEEP_PREVIEWS), (Want::Picture(OWN_SIZE), 1)] { self.evict(want, keep) }
        self.let_go_unseen();
    }

    /// A picture that is still loading but that nobody has asked for in a while was scrolled
    /// away or hidden: its slot is dropped and its work (a network read, a decode) is stopped.
    /// Visible tiles ask every frame, which keeps them fresh; leaving a folder clears everything.
    fn let_go_unseen(&mut self) {
        const UNSEEN: u64 = 45;
        let stale: Vec<PathBuf> = self.slots.iter()
            .filter(|(key, slot)| matches!(key.1, Want::Picture(_)) && matches!(slot.pic, Pic::Loading) && slot.used + UNSEEN < self.clock)
            .map(|(key, _)| key.0.clone()).collect();
        if stale.is_empty() { return }
        for path in &stale { self.slots.retain(|(p, _), _| p != path); }
        for path in stale { self.invalidate(&path) }
    }

    /// Lets go of the ones not seen for longest, but never of what is on screen.
    fn evict(&mut self, want: Want, keep: usize) {
        let mut ready: Vec<(u64, Key)> = self.slots.iter()
            .filter(|(k, s)| k.1 == want && matches!(s.pic, Pic::Ready(_) | Pic::Pieces(..)))
            .map(|(k, s)| (s.used, k.clone())).collect();
        ready.sort_by_key(|(used, _)| *used);
        let extra = ready.len().saturating_sub(keep);
        for (used, k) in ready.into_iter().take(extra) {
            if used + 1 < self.clock { self.slots.remove(&k); }
        }
    }

    pub fn drop_whole(&mut self) { self.slots.retain(|k, _| k.1 != Want::Picture(OWN_SIZE)) }

    /// Drops every picture and stops all work under way (the place changed). Ready icons stay.
    #[cfg(test)]
    pub fn clear(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        state.generation += 1;
        state.tokens.clear();
        state.jobs.clear();
        state.icons.clear();
        drop(state);
        self.shared.wake.notify_all();
        self.slots.retain(|k, s| k.1 == Want::Icon && !matches!(s.pic, Pic::Loading));
    }

}

/// Picks the next job for a worker from the shared state without waiting. Pictures and icons
/// share one newest-first order (what was on screen last matters most). The system worker takes
/// what only it can draw before anything else; otherwise it helps with the same queue.
fn pick_work(worker: Worker, state: &mut State) -> Option<Taken> {
    if worker == Worker::AsksSystem {
        if let Some(at) = state.jobs.iter().rposition(|job| !job.running && job.system_only) {
            state.jobs[at].running = true;
            return Some(Taken::Photo(state.jobs[at].clone()));
        }
    }
    let photo = state.jobs.iter().rposition(|job| !job.running && !job.system_only);
    let newest_photo = photo.map_or(0, |at| state.jobs[at].newest);
    let newest_icon = state.icons.back().map_or(0, |icon| icon.request);
    if newest_icon > newest_photo {
        if let Some(icon) = state.icons.pop_back() { return Some(Taken::Icon(icon)) }
    }
    let at = photo?;
    state.jobs[at].running = true;
    Some(Taken::Photo(state.jobs[at].clone()))
}

/// What a worker took: a photo job, or an icon. On a computer the worker waits for work; on the
/// web the page's loop asks and rests instead.
#[cfg(not(target_arch = "wasm32"))]
fn take(worker: Worker, shared: &Arc<Shared>, block: bool) -> Option<Taken> {
    let mut state = shared.state.lock().unwrap();
    loop {
        if let Some(taken) = pick_work(worker, &mut state) { return Some(taken) }
        if !block { return None }
        state = shared.wake.wait(state).unwrap();
    }
}

#[cfg(target_arch = "wasm32")]
fn take(worker: Worker, shared: &Arc<Shared>) -> Option<Taken> {
    pick_work(worker, &mut shared.state.lock().unwrap())
}

#[cfg(not(target_arch = "wasm32"))]
fn start_workers(shared: &Arc<Shared>) {
    debug_assert_eq!([Worker::Quick, Worker::AsksSystem].len(), WORKERS);
    debug_assert_eq!(WORKERS, REMOTE_STREAMS);
    for worker in [Worker::Quick, Worker::AsksSystem] {
        let shared = shared.clone();
        std::thread::spawn(move || {
            let mut session: Option<Session> = None;
            loop {
                if let Some(taken) = take(worker, &shared, true) { handle(&shared, taken, &mut session) }
            }
        });
    }
}

fn handle(shared: &Arc<Shared>, taken: Taken, session: &mut Option<Session>) {
    match taken {
        Taken::Icon(job) => {
            let session = session.get_or_insert_with(Session::start);
            // A strange file can make a decoder panic. That costs only its own picture.
            let icon = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session.icon(&job.path, ICON))).unwrap_or(None);
            let img = icon.map(|i| ColorImage::from_rgba_unmultiplied([i.width() as usize, i.height() as usize], i.as_raw()));
            shared.send((job.key, job.request, img.map(|i| cut(i, Want::Icon))));
        }
        Taken::Photo(job) => run_photo(shared, job, session),
    }
}

fn catch_decode(work: impl FnOnce() -> Ours) -> Ours {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or(Ours::Done(None))
}

enum Remote { Bytes(Vec<u8>), Cancelled, Failed }

/// Reads a file on a network share once, in chunks, checking the job's token between chunks so
/// that a folder change, a refresh or a newer request stops the transfer and drops the buffer.
fn read_remote(shared: &Shared, path: &Path, online_only: Option<bool>, token: u64, generation: u64) -> Remote {
    let mut file = match online_only {
        Some(false) => files::open_known(path, false),
        _ => files::open(path),
    };
    let Ok(file) = file.as_mut() else { return Remote::Failed };
    if file.metadata().is_ok_and(|m| m.len() > pictures::MOST_BYTES) { return Remote::Failed }
    let mut bytes: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; REMOTE_CHUNK];
    loop {
        if !shared.is_current(path, token, generation) { return Remote::Cancelled }
        match std::io::Read::read(file, &mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                bytes.extend_from_slice(&chunk[..read]);
                if bytes.len() as u64 > pictures::MOST_BYTES { return Remote::Failed }
                shared.on_chunk(read);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Remote::Failed,
        }
    }
    if !shared.is_current(path, token, generation) { return Remote::Cancelled }
    Remote::Bytes(bytes)
}

fn finish_stale(shared: &Shared, id: u64) {
    shared.state.lock().unwrap().jobs.retain(|job| job.id != id);
    shared.wake.notify_all();
}

fn run_photo(shared: &Arc<Shared>, job: PhotoJob, session: &mut Option<Session>) {
    /// What is made faster than this isn't worth keeping (a slow read or decode is).
    const SLOW: Duration = Duration::from_millis(40);
    let started = Instant::now();
    let PhotoJob { id, path, known, asks, token, system_only, .. } = job;
    let generation = shared.state.lock().unwrap().generation;
    let online_only = known.map(|k| k.online_only);
    // The stamps the listing already gave us; for a path-only request they are looked up here
    // once, in the worker, never on the window's thread.
    let (stamp, sidecar) = match known {
        Some(k) => (Some(k.stamp), k.sidecar),
        None => (entry::stamp(&path), entry::stamp(&meta::sidecar(&path))),
    };
    let cache = shared.kept.clone().zip(stamp).map(|(kept, stamp)| (kept, stamp, sidecar));
    let initial = asks.clone();

    // 1) Kept pictures on this computer answer first; a hit or a larger kept size asks nothing of the source.
    let mut hits: Vec<(u32, u64, image::RgbaImage)> = Vec::new();
    let mut remaining: Vec<Ask> = asks;
    if let Some((kept, stamp, sidecar)) = &cache {
        let mut left = Vec::with_capacity(remaining.len());
        for ask in remaining {
            if let Some(img) = kept.get_with(&path, *stamp, *sidecar, ask.side) {
                hits.push((ask.side, ask.request, img));
            } else if let Some((_, big)) = kept.get_any_with(&path, *stamp, *sidecar, ask.side) {
                hits.push((ask.side, ask.request, pictures::shrink(&big, ask.side)));
            } else {
                left.push(ask);
            }
        }
        remaining = left;
    }

    if remaining.is_empty() {
        finalize(shared, id, &path, token, generation, &initial, None, false, hits);
        return;
    }
    if !shared.is_current(&path, token, generation) { finish_stale(shared, id); return }

    let largest = remaining.iter().map(|ask| ask.side).max().unwrap_or(0);
    let raw_preview = Kind::of(&path) == Kind::Raw && largest != OWN_SIZE;
    let on_share = !raw_preview && shared.remote(&path);
    // Only a job handed to the system worker uses the system's decoder: the system worker also
    // helps with ordinary jobs when its own queue is empty, and those still use our decoders.
    let system_worker = system_only;
    let mut decoded: Option<(image::RgbaImage, u32)> = None;
    let mut failed = false;

    if online_only == Some(true) && known.is_some() {
        failed = true;
    } else if on_share {
        // 2a) A network share: one sequential read in chunks, cancelled between them if the token moved on.
        match read_remote(shared, &path, online_only, token, generation) {
            Remote::Cancelled => { finish_stale(shared, id); return }
            Remote::Failed => failed = true,
            Remote::Bytes(bytes) => {
                if !shared.is_current(&path, token, generation) { finish_stale(shared, id); return }
                shared.count_decode();
                match catch_decode(|| pictures::decode_from_bytes(&bytes, largest)) {
                    Ours::Done(Some(img)) => decoded = Some((img, largest)),
                    Ours::Done(None) => failed = true,
                    // A kind our decoders don't know: let the system worker try it from the path.
                    Ours::AskSystem if !system_worker => { hand_to_system(shared, id); return }
                    Ours::AskSystem => failed = true,
                }
            }
        }
    } else if system_worker {
        let session = session.get_or_insert_with(Session::start);
        shared.count_decode();
        match catch_decode(|| Ours::Done(pictures::decode_by_system(session, &path, largest))) {
            Ours::Done(Some(img)) => decoded = Some((img, largest)),
            _ => failed = true,
        }
    } else {
        // 2b) A local file (or a RAW photo's finished picture): one open, one decode, every size from it.
        shared.count_decode();
        match catch_decode(|| pictures::decode_ourselves_with(&path, largest, online_only)) {
            Ours::Done(Some(img)) => decoded = Some((img, largest)),
            Ours::Done(None) => failed = true,
            Ours::AskSystem => { hand_to_system(shared, id); return }
        }
    }

    if let Some((img, largest)) = &decoded {
        if !shared.is_current(&path, token, generation) { finish_stale(shared, id); return }
        // A slow local decode or a network read keeps the whole preview set: every kept size up to
        // the one decoded, shrunk from this one image. The token is checked before each write.
        if (started.elapsed() > SLOW || on_share) && *largest != OWN_SIZE {
            if let Some((kept, stamp, sidecar)) = &cache {
                for tier in kept::TIERS.into_iter().filter(|tier| *tier <= *largest) {
                    if !shared.is_current(&path, token, generation) { break }
                    let image = if tier == *largest { img.clone() } else { pictures::shrink(img, tier) };
                    kept.put_with(&path, *stamp, *sidecar, tier, &image);
                }
            }
        }
    }
    finalize(shared, id, &path, token, generation, &initial, decoded, failed, hits);
}

/// Hands a photo to the system-decoder worker once; it stays in the job list with its asks.
fn hand_to_system(shared: &Shared, id: u64) {
    let mut state = shared.state.lock().unwrap();
    if let Some(job) = state.jobs.iter_mut().find(|job| job.id == id) {
        job.system_only = true;
        job.running = false;
    }
    drop(state);
    shared.wake.notify_all();
}

/// Publishes a job's pictures, picks up sizes that were asked for while it ran (derived from
/// the same decode when they fit, or queued for one upgrade read when larger), and removes the
/// job when nothing is left waiting. A stale job sends nothing.
#[allow(clippy::too_many_arguments)]
fn finalize(shared: &Arc<Shared>, id: u64, path: &Path, token: u64, generation: u64, initial: &[Ask], decoded: Option<(image::RgbaImage, u32)>, failed: bool, hits: Vec<(u32, u64, image::RgbaImage)>) {
    if !shared.is_current(path, token, generation) {
        shared.state.lock().unwrap().jobs.retain(|job| job.id != id);
        shared.wake.notify_all();
        return;
    }
    let picture = |img: image::RgbaImage, side: u32| Some(cut(to_color(img), Want::Picture(side)));
    let mut sends: Vec<(Key, u64, Option<Vec<Piece>>)> = Vec::new();
    let mut sent: Vec<(u32, u64)> = Vec::new();
    for (side, request, img) in hits {
        sends.push(((path.to_path_buf(), Want::Picture(side)), request, picture(img, side)));
        sent.push((side, request));
    }
    let mut state = shared.state.lock().unwrap();
    let Some(at) = state.jobs.iter().position(|job| job.id == id) else {
        drop(state);
        for made in sends { shared.send(made) }
        return;
    };
    let asked = state.jobs[at].asks.clone();
    let mut requeue: Vec<Ask> = Vec::new();
    for ask in asked {
        if sent.iter().any(|(side, request)| *side == ask.side && *request == ask.request) { continue }
        let was_initial = initial.iter().any(|a| a.side == ask.side && a.request == ask.request);
        match &decoded {
            Some((img, largest)) if ask.side <= *largest => {
                let image = if ask.side == *largest { img.clone() } else { pictures::shrink(img, ask.side) };
                sends.push(((path.to_path_buf(), Want::Picture(ask.side)), ask.request, picture(image, ask.side)));
            }
            // A larger size than was decoded: one more read, at that size.
            Some(_) if !was_initial => requeue.push(ask),
            Some(_) => {}
            None if failed || was_initial => sends.push(((path.to_path_buf(), Want::Picture(ask.side)), ask.request, None)),
            None => requeue.push(ask),
        }
    }
    if requeue.is_empty() {
        state.jobs.remove(at);
    } else {
        let job = &mut state.jobs[at];
        job.asks = requeue;
        job.running = false;
    }
    drop(state);
    for made in sends { shared.send(made) }
    shared.wake.notify_all();
}

/// A page has a program beside it that decodes. This passes it the jobs, a few at a time.
#[cfg(target_arch = "wasm32")]
fn start_workers(shared: &Arc<Shared>) {
    use bridgecraft_core::background::Next;
    let _ = (WORKERS, REMOTE_STREAMS);
    let shared = shared.clone();
    background::keep(move || {
        if !crate::web::decoder::is_free() { return Next::Rest }
        let Some(taken) = take(Worker::Quick, &shared) else { return Next::Rest };
        match taken {
            Taken::Icon(job) => shared.send((job.key, job.request, None)),
            Taken::Photo(job) => {
                // No network shares in a browser: decode each asked size with the page's decoder.
                shared.state.lock().unwrap().jobs.retain(|j| j.id != job.id);
                for ask in job.asks {
                    let (shared, path, request) = (shared.clone(), job.path.clone(), ask.request);
                    let key_path = path.clone();
                    crate::web::decoder::decode(&path, ask.side, move |img| {
                        shared.send(((key_path, Want::Picture(ask.side)), request, img.map(|i| cut(i, Want::Picture(ask.side)))));
                    });
                }
            }
        }
        Next::Again
    });
}

#[cfg(test)]
impl Thumbs {
    /// A Thumbs with no worker threads: the test drives jobs itself, step by step.
    pub fn for_tests(ctx: &egui::Context, kept: Option<Kept>) -> Thumbs { Thumbs::idle(ctx, kept) }
    pub fn test_set_remote(&self, on: Option<bool>, pause: Duration) {
        let mut hooks = self.shared.hooks.lock().unwrap();
        hooks.force_remote = on;
        hooks.chunk_pause = pause;
    }
    pub fn test_decodes(&self) -> usize { self.shared.hooks.lock().unwrap().decodes }
    pub fn test_chunks(&self) -> usize { self.shared.hooks.lock().unwrap().chunks }
    pub fn test_bytes_read(&self) -> u64 { self.shared.hooks.lock().unwrap().bytes_read }
    /// Runs one waiting job (if any) on this thread, as a worker would.
    pub fn test_step(&self) -> bool {
        let Some(taken) = take(Worker::Quick, &self.shared, false) else { return false };
        let mut session = None;
        handle(&self.shared, taken, &mut session);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridgecraft_core::kept::MOST;

    fn photo(p: &Path) -> image::RgbaImage {
        let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8 * 3, y as u8 * 4, 90]));
        img.save(p).unwrap();
        image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 20, 30, 255]))
    }

    fn entry(p: &Path) -> Entry { bridgecraft_core::entry::load(p).expect("listed") }

    #[test]
    fn two_size_requests_for_one_photo_decode_it_once() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.png");
        photo(&p);
        let e = entry(&p);
        let ctx = egui::Context::default();
        let mut t = Thumbs::for_tests(&ctx, None);
        let _ = t.get_entry(&e, THUMB);
        let _ = t.get_entry(&e, SHARP);
        let _ = t.get_entry(&e, PREVIEW);
        // Both requests joined one job, so one step decodes the photo once for all three sizes.
        while t.test_step() {}
        t.update(&ctx);
        assert_eq!(t.test_decodes(), 1, "three sizes, one decode");
        for side in [THUMB, SHARP, PREVIEW] {
            assert!(matches!(t.get_entry(&e, side), Pic::Ready(_)), "{side} is ready");
        }
    }

    #[test]
    fn a_kept_set_serves_every_size_without_reading_the_photo_again() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.png");
        photo(&p);
        let known = Known::of(&entry(&p));
        let kept_dir = d.path().join("kept");
        let ctx = egui::Context::default();
        {
            let mut t = Thumbs::for_tests(&ctx, Some(Kept::new(kept_dir.clone(), MOST)));
            // Pretend the decode was slow (or the photo is on a share): the kept set is written.
            t.test_set_remote(Some(true), Duration::ZERO);
            let e = entry(&p);
            let _ = t.get_entry(&e, PREVIEW);
            while t.test_step() {}
            t.update(&ctx);
            assert!(matches!(t.get_entry(&e, PREVIEW), Pic::Ready(_)));
        }
        // The kept folder now holds the whole set: 360, 720 and 1800.
        let kept = Kept::new(kept_dir.clone(), MOST);
        for side in [THUMB, SHARP, PREVIEW] {
            assert!(kept.get_with(&p, known.stamp, known.sidecar, side).is_some(), "kept {side}");
        }
        // A brand new Thumbs (the app restarted) asks only for the small size: served from disk,
        // with no decode and no open of the photo. Deleting the photo proves it is not touched.
        std::fs::remove_file(&p).unwrap();
        let mut t = Thumbs::for_tests(&ctx, Some(Kept::new(kept_dir, MOST)));
        t.test_set_remote(Some(false), Duration::ZERO);
        let _ = t.photo(&p, Some(known), THUMB);
        while t.test_step() {}
        t.update(&ctx);
        assert_eq!(t.test_decodes(), 0, "no decode at all: the kept preview answered");
        assert!(matches!(t.photo(&p, Some(known), THUMB), Pic::Ready(_)), "the 360 request was shrunk from the kept 1800 preview");
    }

    #[test]
    fn a_remote_read_runs_in_chunks_and_a_cancel_stops_it_without_keeping_anything() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("big.png");
        // Four chunks of bytes (not a valid picture: the read is cancelled before decoding matters).
        let total = 4 * REMOTE_CHUNK;
        std::fs::write(&p, vec![7u8; total]).unwrap();
        let e = entry(&p);
        let kept_dir = d.path().join("kept");
        let ctx = egui::Context::default();
        let mut t = Thumbs::for_tests(&ctx, Some(Kept::new(kept_dir.clone(), MOST)));
        // 30 ms between chunks, so the cancel below lands in the middle of the read.
        t.test_set_remote(Some(true), Duration::from_millis(30));
        let _ = t.get_entry(&e, THUMB);
        let taken = take(Worker::Quick, &t.shared, false).expect("a job");
        let shared = t.shared.clone();
        let reading = std::thread::spawn(move || {
            let mut session = None;
            handle(&shared, taken, &mut session);
        });
        std::thread::sleep(Duration::from_millis(45));
        // The folder changes (or the photo changes): all work is cancelled.
        t.clear();
        reading.join().unwrap();
        t.update(&ctx);
        assert!(t.test_chunks() >= 1, "the read had started");
        assert!(t.test_chunks() <= 2, "the read stopped early: {} of 4 chunks", t.test_chunks());
        assert!(t.test_bytes_read() < total as u64, "the whole file was read: {} bytes", t.test_bytes_read());
        assert_eq!(t.test_decodes(), 0, "the buffer was dropped before decoding");
        assert!(t.slots.is_empty(), "no picture was delivered");
        assert!(std::fs::read_dir(&kept_dir).into_iter().flatten().flatten().next().is_none(), "nothing was written to kept");
    }

    #[test]
    fn a_remote_photo_is_read_once_for_all_sizes_and_a_never_requested_size_is_one_upgrade_read() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.png");
        photo(&p);
        let e = entry(&p);
        let ctx = egui::Context::default();
        let mut t = Thumbs::for_tests(&ctx, None);
        t.test_set_remote(Some(true), Duration::ZERO);
        let _ = t.get_entry(&e, THUMB);
        let _ = t.get_entry(&e, PREVIEW);
        while t.test_step() {}
        t.update(&ctx);
        assert_eq!((t.test_decodes(), t.test_chunks(), t.test_bytes_read()), (1, 1, std::fs::metadata(&p).unwrap().len()), "one read, one decode");
        // A larger size than was decoded before (only 360 was asked, then 1800): one upgrade read.
        let q = d.path().join("b.png");
        photo(&q);
        let eq = entry(&q);
        let _ = t.get_entry(&eq, THUMB);
        while t.test_step() {}
        t.update(&ctx);
        assert_eq!(t.test_decodes(), 2);
        let _ = t.get_entry(&eq, PREVIEW);
        while t.test_step() {}
        t.update(&ctx);
        assert_eq!(t.test_decodes(), 3, "one more read for the larger size");
    }

    #[test]
    fn a_larger_size_asked_while_decoding_is_derived_from_the_same_decode() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.png");
        photo(&p);
        let e = entry(&p);
        let ctx = egui::Context::default();
        let mut t = Thumbs::for_tests(&ctx, None);
        let _ = t.photo(&p, Some(Known::of(&e)), THUMB);
        // The worker picks the job (decodes at 360)...
        let taken = take(Worker::Quick, &t.shared, false).expect("a job");
        // ...and while it runs, a larger size is asked: it joins the job.
        let _ = t.photo(&p, Some(Known::of(&e)), SHARP);
        let mut session = None;
        handle(&t.shared, taken, &mut session);
        // The new size is larger than what was decoded, so the job stays queued for one upgrade read.
        assert!(t.busy(), "the upgrade read is queued");
        assert_eq!(t.test_decodes(), 1);
    }

    #[test]
    fn the_workers_take_newest_first_and_system_jobs_first() {
        let ctx = egui::Context::default();
        let t = Thumbs::for_tests(&ctx, None);
        for n in 0..3u32 {
            let path = PathBuf::from(format!("/photos/{n}.png"));
            t.enqueue(&path, None, THUMB, n as u64 + 1);
        }
        let name = |taken: Taken| match taken { Taken::Photo(job) => job.path.file_name().unwrap().to_string_lossy().into_owned(), Taken::Icon(job) => job.key.0.to_string_lossy().into_owned() };
        // Newest first: the last photo asked for is shown first.
        assert_eq!(name(take(Worker::Quick, &t.shared, false).unwrap()), "2.png");
        assert_eq!(name(take(Worker::Quick, &t.shared, false).unwrap()), "1.png");
        assert_eq!(name(take(Worker::Quick, &t.shared, false).unwrap()), "0.png");
        assert!(take(Worker::Quick, &t.shared, false).is_none());
        // A job handed to the system worker goes before the normal ones for that worker.
        let path = PathBuf::from("/photos/sys.png");
        t.enqueue(&path, None, THUMB, 9);
        {
            let mut state = t.shared.state.lock().unwrap();
            let job = state.jobs.iter_mut().find(|j| j.path == path).unwrap();
            job.system_only = true;
        }
        let path2 = PathBuf::from("/photos/normal.png");
        t.enqueue(&path2, None, THUMB, 10);
        assert_eq!(name(take(Worker::AsksSystem, &t.shared, false).unwrap()), "sys.png");
        assert_eq!(name(take(Worker::AsksSystem, &t.shared, false).unwrap()), "normal.png");
    }
}
