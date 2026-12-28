//! What was read and drawn of heavy pages, kept in files for the next time a document is opened.
//!
//! Reading a heavy drawing takes seconds and gives the same result every time, and so does drawing the
//! whole of it. The app names a folder ([`keep_drawings_in`]); without one nothing is kept. A page is
//! known by its content ([`ContentKey`]), not by its file: a renamed or saved-again document finds it,
//! a changed page doesn't. Nothing of an encrypted document is kept, as the files are not encrypted.
//! A file that is damaged, or from another build, counts as missing.

use super::recordings::{ContentKey, PictureOf, Warnings};
use super::shared_raster::{ContentPicture, Layer};
use super::{Arc, Mutex, lock};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Changes when a page is drawn or read differently: pictures and recordings made before no longer count.
const VERSION: u32 = 1;
const MAGIC: [u8; 8] = *b"PCkept\x00\x01";
const DRAWING: &str = "drawing";
const PICTURE: &str = "picture";
const NOTES: &str = "notes";

/// Where drawings are kept, and how much they may take.
struct Folder {
    path: PathBuf,
    max_bytes: u64,
    /// What decides how a page looks besides its content and this build.
    machine: u64,
}

static FOLDER: Mutex<Option<Arc<Folder>>> = Mutex::new(None);
/// Files are written one at a time, and none while they are cleared.
static WRITING: Mutex<()> = Mutex::new(());

/// Whether drawings are kept at all.
pub(super) fn any() -> bool {
    lock(&FOLDER).is_some()
}

fn folder() -> Option<Arc<Folder>> {
    lock(&FOLDER).clone()
}

/// Keep what is read and drawn of heavy pages in `path`, at most `max_bytes` of it, or nothing with
/// `None`. Files kept there before are used. The folder holds nothing else: its files are deleted.
pub fn keep_drawings_in(path: Option<PathBuf>, max_bytes: u64) {
    let folder = path.map(|path| Arc::new(Folder { path, max_bytes, machine: fonts_of_machine() }));
    *lock(&FOLDER) = folder;
}

/// The bytes the drawings kept in `path` take.
pub fn kept_drawings_size(path: &Path) -> u64 {
    files(path).iter().map(|f| f.bytes).sum()
}

/// Delete the drawings kept in `path`.
pub fn clear_kept_drawings(path: &Path) -> std::io::Result<()> {
    let _alone = lock(&WRITING);
    let mut result = Ok(());
    for file in files(path) {
        if let Err(e) = std::fs::remove_file(&file.path) {
            result = Err(e);
        }
    }
    result
}

struct Kept {
    path: PathBuf,
    bytes: u64,
    used: SystemTime,
}

/// The files of ours in `path`; nothing else there is touched.
fn files(path: &Path) -> Vec<Kept> {
    let Ok(entries) = std::fs::read_dir(path) else { return Vec::new() };
    let ours = |p: &Path| p.extension().is_some_and(|e| e == DRAWING || e == PICTURE || e == NOTES || e == "part");
    entries
        .flatten()
        .filter(|e| ours(&e.path()))
        .filter_map(|e| e.metadata().ok().filter(std::fs::Metadata::is_file).map(|m| (e.path(), m)))
        .map(|(path, m)| Kept { path, bytes: m.len(), used: m.modified().unwrap_or(SystemTime::UNIX_EPOCH) })
        .collect()
}

/// The content a page was read as.
pub(super) fn drawing(key: &ContentKey) -> Option<(Layer, Warnings)> {
    let folder = folder()?;
    let bytes = read(&folder, &folder.path.join(name(key, DRAWING)))?;
    let (warnings, layer) = bytes.split_at_checked(Warnings::BYTES)?;
    Some((Layer::from_bytes(layer)?, Warnings::from_bytes(warnings.try_into().ok()?)))
}

/// Keep the content of a page, on a thread of its own.
pub(super) fn keep_drawing(key: &ContentKey, layer: &Arc<Layer>, warnings: &Warnings) {
    let Some(folder) = folder() else { return };
    // One this large would push out most others.
    if layer.bytes() as u64 > folder.max_bytes / 4 {
        return;
    }
    let (path, layer, warnings) = (folder.path.join(name(key, DRAWING)), layer.clone(), warnings.to_bytes());
    write_later(folder, path, move || Some(vec![warnings.to_vec(), layer.to_bytes()?]));
}

/// A picture of a whole page's content.
pub(super) fn picture(of: &PictureOf) -> Option<ContentPicture> {
    let folder = folder()?;
    ContentPicture::from_bytes(&read(&folder, &folder.path.join(picture_name(of)))?)
}

pub(super) fn keep_picture(of: &PictureOf, picture: &Arc<ContentPicture>) {
    let Some(folder) = folder() else { return };
    let (path, picture) = (folder.path.join(picture_name(of)), picture.clone());
    write_later(folder, path, move || Some(vec![picture.to_bytes()]));
}

/// What [`keep_notes`] kept as `about` a document.
pub fn kept_notes(document: &[u8], about: &str) -> Option<Vec<u8>> {
    let folder = folder()?;
    read(&folder, &folder.path.join(notes_name(document, about)))
}

/// Keep `notes`, which say `about` a document what took long to find out, with the drawings: for a document
/// without a password, as they are.
pub fn keep_notes(document: &[u8], about: &str, notes: Vec<u8>) {
    if let Some(folder) = folder() {
        let path = folder.path.join(notes_name(document, about));
        write_later(folder, path, move || Some(vec![notes]));
    }
}

fn notes_name(document: &[u8], about: &str) -> String {
    let mut rest = Fnv::new();
    rest.write(about.as_bytes());
    format!("{:016x}{:08x}-{:016x}.{NOTES}", document.len(), crc32fast::hash(document), rest.0)
}

fn name(key: &ContentKey, kind: &str) -> String {
    let mut rest = Fnv::new();
    key.settings(&mut |bytes| rest.write(bytes));
    format!("{:032x}-{:016x}.{kind}", key.page(), rest.0)
}

fn picture_name(of: &PictureOf) -> String {
    let mut rest = Fnv::new();
    of.settings(&mut |bytes| rest.write(bytes));
    format!("{:032x}-{:016x}.{PICTURE}", of.page(), rest.0)
}

/// FNV-1a: the same on every run, which the standard library doesn't promise of its hasher.
struct Fnv(u64);

impl Fnv {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// What a file starts with: whose it is, and what its content adds up to.
fn header(folder: &Folder, sum: u32) -> Vec<u8> {
    let mut version = Fnv::new();
    version.write(env!("CARGO_PKG_VERSION").as_bytes());
    let mut head = MAGIC.to_vec();
    head.extend(VERSION.to_le_bytes());
    head.extend(Layer::FORMAT.to_le_bytes());
    head.extend(version.0.to_le_bytes());
    head.extend(folder.machine.to_le_bytes());
    head.extend(sum.to_le_bytes());
    head
}

fn read(folder: &Folder, path: &Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = vec![0; header(folder, 0).len()];
    let mut content = Vec::new();
    let whole = file.read_exact(&mut head).is_ok() && file.read_to_end(&mut content).is_ok();
    drop(file);
    if !whole || head != header(folder, crc32fast::hash(&content)) {
        // Of another build, or damaged: it would only take room.
        let _ = std::fs::remove_file(path);
        return None;
    }
    // Used now: the longest unused go first.
    let _ = std::fs::File::options().append(true).open(path).and_then(|f| f.set_modified(SystemTime::now()));
    Some(content)
}

/// Write what `parts` gives to `path` on a thread of its own: nothing waits for it, and a disk that is
/// full or slow costs no more than the next opening being slower.
fn write_later(folder: Arc<Folder>, path: PathBuf, parts: impl FnOnce() -> Option<Vec<Vec<u8>>> + Send + 'static) {
    if path.exists() {
        return;
    }
    let write = move || {
        let _alone = lock(&WRITING);
        // Turned off or moved while this waited.
        let current = lock(&FOLDER).as_ref().is_some_and(|f| Arc::ptr_eq(f, &folder));
        if !current || path.exists() {
            return;
        }
        let Some(parts) = parts() else { return };
        if let Err(e) = write(&folder, &path, &parts) {
            log::debug!("a drawing was not kept for next time: {e}");
        }
    };
    if let Err(e) = std::thread::Builder::new().name("pdfcraft-keep".into()).spawn(write) {
        log::debug!("a drawing was not kept for next time: {e}");
    }
}

fn write(folder: &Folder, path: &Path, parts: &[Vec<u8>]) -> std::io::Result<()> {
    std::fs::create_dir_all(&folder.path)?;
    let bytes = parts.iter().map(|p| p.len() as u64).sum::<u64>();
    make_room(folder, bytes);
    // Another PdfCraft can be writing the same one.
    let part = path.with_extension(format!("{}.part", std::process::id()));
    let mut sum = crc32fast::Hasher::new();
    parts.iter().for_each(|p| sum.update(p));
    let written = std::fs::File::create(&part).and_then(|mut file| {
        file.write_all(&header(folder, sum.finalize()))?;
        parts.iter().try_for_each(|p| file.write_all(p))
    });
    // Whole or not at all: a file is only ever seen under its name once it is complete.
    let result = written.and_then(|()| std::fs::rename(&part, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// Delete the files unused longest until `bytes` more fit.
fn make_room(folder: &Folder, bytes: u64) {
    let mut kept = files(&folder.path);
    kept.sort_by_key(|f| f.used);
    let mut total = kept.iter().map(|f| f.bytes).sum::<u64>().saturating_add(bytes);
    for file in kept {
        if total <= folder.max_bytes {
            break;
        }
        if std::fs::remove_file(&file.path).is_ok() {
            total = total.saturating_sub(file.bytes);
        }
    }
}

/// Tells the machine's installed fonts apart, by when their folders last changed: text whose font a
/// document leaves out can be drawn with one of them.
fn fonts_of_machine() -> u64 {
    let mut hash = Fnv::new();
    let under = |var: &str, rest: &str| std::env::var_os(var).map(|dir| PathBuf::from(dir).join(rest));
    let folders = [
        under("WINDIR", "Fonts"),
        under("LOCALAPPDATA", "Microsoft/Windows/Fonts"),
        under("HOME", "Library/Fonts"),
        under("HOME", ".local/share/fonts"),
        Some("/Library/Fonts".into()),
        Some("/usr/share/fonts".into()),
    ];
    for folder in folders.into_iter().flatten() {
        let changed = std::fs::metadata(folder).and_then(|m| m.modified()).ok();
        let since = changed.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        hash.write(&since.to_le_bytes());
    }
    hash.0
}
