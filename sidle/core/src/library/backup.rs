//! Library backup & restore — a single `.sidlebak` archive (a zip) of the whole
//! library, restorable on this or another machine.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::library::{db, import, relocate};

/// `Manifest::format` of every archive `create_archive` writes.
const FORMAT_TAG: &str = "sidle-library-backup";
/// Archive layout version, separate from `Manifest::db_user_version`.
/// `stage_archive` refuses an archive with a newer one.
const FORMAT_VERSION: u32 = 3;

/// The archive's `manifest.json`: enough to validate integrity, gate the schema
/// version on restore, and report what's inside without unzipping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub format_version: u32,
    pub created_at: String,
    pub app_version: String,
    /// `PRAGMA user_version` at backup time; `stage_archive` refuses one above
    /// the running app's.
    pub db_user_version: i64,
    /// Absolute library root at backup time. Informational.
    pub source_root: String,
    pub counts: Counts,
    /// SHA-256 of the archived `library.db` bytes; verified on restore.
    pub db_sha256: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Counts {
    pub books: i64,
    pub annotations: i64,
    /// `books/<sha>/` directories archived; a `books` row without one on disk
    /// adds none.
    pub book_dirs: i64,
    /// `notebooks/<uuid>/` directories archived. A v1 manifest lacks the field
    /// and reads 0.
    #[serde(default)]
    pub notebooks: i64,
}

/// What `restore` does with the library it replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousLibrary {
    /// Leave it at `<root>.bak-<ts>`, on disk until deleted by hand.
    Keep,
    /// Delete it after the restored library is in place, irreversibly.
    Discard,
}

/// What `restore` brought in, and where the replaced library sits.
#[derive(Debug, Clone)]
pub struct RestoreOutcome {
    pub books: i64,
    pub annotations: i64,
    /// The set-aside library's directory, or `None` once removed. A
    /// [`PreviousLibrary::Discard`] whose removal fails leaves it `Some`.
    pub safety_copy: Option<PathBuf>,
}

/// Take the consistent DB snapshot — the only step that needs the live
/// `Connection` (`VACUUM INTO`).
pub fn snapshot(conn: &Connection) -> Result<TempSnapshot> {
    let tmp = TempSnapshot::new()?;
    relocate::snapshot_db(conn, &tmp.path)?;
    Ok(tmp)
}

/// Build the `.sidlebak` at `dest_zip` from `snapshot` and the files under
/// `books_dir` and `source_root`, without a `Connection`. `db_user_version` is
/// the live DB's, read under the same lock as `snapshot`.
pub fn create_archive(
    snapshot: &TempSnapshot,
    books_dir: &Path,
    source_root: &Path,
    app_version: &str,
    db_user_version: i64,
    dest_zip: &Path,
) -> Result<Manifest> {
    create_archive_with_progress(
        snapshot,
        books_dir,
        source_root,
        app_version,
        db_user_version,
        dest_zip,
        &|_, _| {},
    )
}

/// [`create_archive`], ticking `on_progress(done, total)` after each archived
/// directory and root entry.
pub fn create_archive_with_progress(
    snapshot: &TempSnapshot,
    books_dir: &Path,
    source_root: &Path,
    app_version: &str,
    db_user_version: i64,
    dest_zip: &Path,
    on_progress: &dyn Fn(u64, u64),
) -> Result<Manifest> {
    // `inv` reads the snapshot, the same bytes `db_sha256` hashes.
    let inv = read_snapshot_inventory(&snapshot.path)?;
    let book_dirs = inv
        .shas
        .iter()
        .filter(|s| books_dir.join(s).is_dir())
        .count() as i64;
    let notebooks_dir = source_root.join("notebooks");
    let notebook_dirs = inv
        .notebook_uuids
        .iter()
        .filter(|u| notebooks_dir.join(u).is_dir())
        .count() as i64;

    let db_sha256 = import::sha256_of_file(&snapshot.path)
        .with_context(|| format!("hash snapshot {}", snapshot.path.display()))?;

    let manifest = Manifest {
        format: FORMAT_TAG.to_string(),
        format_version: FORMAT_VERSION,
        created_at: Utc::now().to_rfc3339(),
        app_version: app_version.to_string(),
        db_user_version,
        source_root: source_root.to_string_lossy().into_owned(),
        counts: Counts {
            books: inv.books,
            annotations: inv.annotations,
            book_dirs,
            notebooks: notebook_dirs,
        },
        db_sha256,
    };

    // Entry order: `manifest.json`, `library.db` (deflated), `books/` and
    // `notebooks/` (stored), then the root extras (deflated).
    let file = File::create(dest_zip).with_context(|| format!("create {}", dest_zip.display()))?;
    let mut zw = ZipWriter::new(file);
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let manifest_json = serde_json::to_vec_pretty(&manifest).context("serialize manifest")?;
    zw.start_file("manifest.json", deflated)
        .context("zip manifest.json")?;
    zw.write_all(&manifest_json)
        .context("write manifest.json")?;

    add_file(&mut zw, "library.db", &snapshot.path, deflated)?;

    // `total_dirs` counts each archived directory and root entry once.
    let extras = root_extras(source_root)?;
    let total_dirs = (book_dirs + notebook_dirs).max(0) as u64 + extras.len() as u64;
    let mut done_dirs = 0u64;
    for sha in &inv.shas {
        let dir = books_dir.join(sha);
        if dir.is_dir() {
            add_dir(&mut zw, &format!("books/{sha}"), &dir, stored)?;
            done_dirs += 1;
            on_progress(done_dirs, total_dirs);
        }
    }

    for uuid in &inv.notebook_uuids {
        let dir = notebooks_dir.join(uuid);
        if dir.is_dir() {
            add_dir(&mut zw, &format!("notebooks/{uuid}"), &dir, stored)?;
            done_dirs += 1;
            on_progress(done_dirs, total_dirs);
        }
    }

    // Each of `extras` at its own name.
    for path in &extras {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if path.is_dir() {
            add_dir(&mut zw, &name, path, deflated)?;
        } else if path.is_file() {
            add_file(&mut zw, &name, path, deflated)?;
        }
        done_dirs += 1;
        on_progress(done_dirs, total_dirs);
    }

    zw.finish().context("finalize backup zip")?;
    Ok(manifest)
}

/// [`snapshot`] then [`create_archive`], holding `conn` throughout.
pub fn create(
    conn: &Connection,
    books_dir: &Path,
    source_root: &Path,
    app_version: &str,
    dest_zip: &Path,
) -> Result<Manifest> {
    let snap = snapshot(conn)?;
    let db_user_version = db::user_version(conn).context("read user_version")?;
    create_archive(
        &snap,
        books_dir,
        source_root,
        app_version,
        db_user_version,
        dest_zip,
    )
}

/// Validate `src_zip`'s manifest before writing anything, extract the archive
/// into `staging`, and verify the extracted `library.db` against `db_sha256`.
pub(crate) fn stage_archive(
    src_zip: &Path,
    staging: &Path,
    app_user_version: i64,
    on_progress: &dyn Fn(u64, u64),
) -> Result<Manifest> {
    let file = File::open(src_zip).with_context(|| format!("open {}", src_zip.display()))?;
    let mut archive =
        ZipArchive::new(file).with_context(|| format!("{} is not a zip", src_zip.display()))?;

    let manifest = read_manifest(&mut archive)?;
    if manifest.format != FORMAT_TAG {
        bail!(
            "not a sidle library backup (format = {:?})",
            manifest.format
        );
    }
    if manifest.format_version > FORMAT_VERSION {
        bail!(
            "backup archive format v{} is newer than this app supports (v{}) — update sidle",
            manifest.format_version,
            FORMAT_VERSION
        );
    }
    if manifest.db_user_version > app_user_version {
        bail!(
            "backup's library schema (v{}) is newer than this app's (v{}) — update sidle before restoring",
            manifest.db_user_version,
            app_user_version
        );
    }

    // Extract into the (freshly cleared) staging dir.
    if staging.exists() {
        fs::remove_dir_all(staging)
            .with_context(|| format!("clear stale staging {}", staging.display()))?;
    }
    extract_all(&mut archive, staging, on_progress)?;

    // Integrity: the extracted DB's bytes must match the manifest's hash.
    let staged_db = staging.join("library.db");
    let got = import::sha256_of_file(&staged_db)
        .with_context(|| format!("hash extracted {}", staged_db.display()))?;
    if got != manifest.db_sha256 {
        let _ = fs::remove_dir_all(staging);
        bail!("backup is corrupt: library.db checksum mismatch");
    }

    Ok(manifest)
}

/// Restore a `.sidlebak` into `dest_root` (the current library root), replacing
/// its contents. `app_user_version` is the running app's [`db::SCHEMA_VERSION`].
pub fn restore(
    src_zip: &Path,
    dest_root: &Path,
    app_user_version: i64,
    previous: PreviousLibrary,
) -> Result<RestoreOutcome> {
    restore_with_progress(src_zip, dest_root, app_user_version, previous, &|_, _| {})
}

/// [`restore`], ticking `on_progress(entries_done, entries_total)` per archive
/// entry extracted.
pub fn restore_with_progress(
    src_zip: &Path,
    dest_root: &Path,
    app_user_version: i64,
    previous: PreviousLibrary,
    on_progress: &dyn Fn(u64, u64),
) -> Result<RestoreOutcome> {
    // `staging` sits beside `dest_root`, on the same volume.
    let staging = sibling(dest_root, "restoring")?;
    let manifest = stage_archive(src_zip, &staging, app_user_version, on_progress)?;

    // The staged `library.db` must open with `manifest.counts.books` books.
    let staged_books = match relocate::validate_existing(&staging) {
        Ok(n) => n,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e.context("extracted library.db is not a usable sidle library"));
        }
    };
    if staged_books != manifest.counts.books {
        let _ = fs::remove_dir_all(&staging);
        bail!(
            "backup inconsistent: manifest says {} books, db has {}",
            manifest.counts.books,
            staged_books
        );
    }

    // `dest_root`'s payload moves to `safety` before `staging`'s moves in.
    let safety = sibling(
        dest_root,
        &format!("bak-{}", Utc::now().format("%Y%m%d-%H%M%S")),
    )?;
    fs::create_dir_all(&safety).with_context(|| format!("create {}", safety.display()))?;
    move_payload(dest_root, &safety).context("set current library aside")?;
    fs::create_dir_all(dest_root).with_context(|| format!("recreate {}", dest_root.display()))?;
    move_payload(&staging, dest_root).context("move restored library into place")?;
    let _ = fs::remove_dir(&staging); // emptied by `move_payload`

    // A failed removal of `safety` returns it as `safety_copy`.
    let safety_copy = match previous {
        PreviousLibrary::Keep => Some(safety),
        PreviousLibrary::Discard => match fs::remove_dir_all(&safety) {
            Ok(()) => None,
            Err(_) => Some(safety),
        },
    };

    Ok(RestoreOutcome {
        books: manifest.counts.books,
        annotations: manifest.counts.annotations,
        safety_copy,
    })
}

// ---------------------------------------------------------------------------
// internals
// ---------------------------------------------------------------------------

/// A temp file holding the `VACUUM INTO` snapshot, removed on drop. Produced by
/// [`snapshot`], consumed by [`create_archive`].
pub struct TempSnapshot {
    path: PathBuf,
}

impl TempSnapshot {
    fn new() -> Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        // `seq` keeps two snapshots started in one clock tick from sharing a path.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("sidle-backup-{}-{nanos}-{seq}.db", std::process::id());
        Ok(Self {
            path: std::env::temp_dir().join(name),
        })
    }
}

impl Drop for TempSnapshot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        // The snapshot's `-wal` and `-shm` sidecars, if any.
        for suffix in ["-wal", "-shm"] {
            let mut s = self.path.clone().into_os_string();
            s.push(suffix);
            let _ = fs::remove_file(PathBuf::from(s));
        }
    }
}

/// Whether the root entry `name` stays out of [`root_extras`].
fn excluded_from_archive(name: &str) -> bool {
    matches!(
        name,
        // Archived from `read_snapshot_inventory`.
        "books" | "notebooks"
        // Archived as the snapshot.
        | "library.db" | "library.db-wal" | "library.db-shm"
        // The root pointer, specific to this machine.
        | "config.json"
        // `server.pid`, its log and its pulse files: one process's runtime state.
        | "server.pid" | "server.log" | ".sync-pulse.json" | ".book-pulse.json"
        // Staged out of the app bundle whenever a device needs it.
        | "device-dist"
        // Finder metadata.
        | ".DS_Store"
    )
}

/// Every root entry [`excluded_from_archive`] does not name, sorted. A missing
/// `root` yields none; an unlistable one is an error.
fn root_extras(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("list {}", root.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", root.display()))?;
        if !excluded_from_archive(&entry.file_name().to_string_lossy()) {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// Read the counts, book shas and notebook uuids from the snapshot at `db_path`.
fn read_snapshot_inventory(db_path: &Path) -> Result<SnapshotInventory> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open snapshot {}", db_path.display()))?;
    let books: i64 = conn
        .query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))
        .context("count books")?;
    let annotations: i64 = conn
        .query_row("SELECT COUNT(*) FROM annotations", [], |r| r.get(0))
        .context("count annotations")?;
    let mut stmt = conn
        .prepare("SELECT sha256 FROM books")
        .context("prepare sha select")?;
    let shas = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .context("query shas")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("collect shas")?;
    // A snapshot without a `notebooks` table has no notebook uuids.
    let notebook_uuids = match conn.prepare("SELECT uuid FROM notebooks") {
        Ok(mut stmt) => stmt
            .query_map([], |r| r.get::<_, String>(0))
            .context("query notebook uuids")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect notebook uuids")?,
        Err(_) => Vec::new(),
    };
    Ok(SnapshotInventory {
        books,
        annotations,
        shas,
        notebook_uuids,
    })
}

/// What [`read_snapshot_inventory`] returns: the counts plus the on-disk
/// directory keys (book shas, notebook uuids) to archive.
struct SnapshotInventory {
    books: i64,
    annotations: i64,
    shas: Vec<String>,
    notebook_uuids: Vec<String>,
}

/// Stream a single file into the zip under `name`.
fn add_file(
    zw: &mut ZipWriter<File>,
    name: &str,
    path: &Path,
    opts: SimpleFileOptions,
) -> Result<()> {
    zw.start_file(name, opts)
        .with_context(|| format!("zip entry {name}"))?;
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    io::copy(&mut f, zw).with_context(|| format!("write {name} into zip"))?;
    Ok(())
}

/// Recursively add the contents of `dir` to the zip under `prefix`, in name order.
fn add_dir(
    zw: &mut ZipWriter<File>,
    prefix: &str,
    dir: &Path,
    opts: SimpleFileOptions,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()
        .with_context(|| format!("list {}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let child = format!("{prefix}/{name}");
        let ft = entry.file_type()?;
        if ft.is_dir() {
            add_dir(zw, &child, &entry.path(), opts)?;
        } else if ft.is_file() {
            add_file(zw, &child, &entry.path(), opts)?;
        }
        // Symlinks and special files are skipped.
    }
    Ok(())
}

fn read_manifest(archive: &mut ZipArchive<File>) -> Result<Manifest> {
    let mut entry = archive
        .by_name("manifest.json")
        .context("archive has no manifest.json — not a sidle backup")?;
    let mut buf = String::new();
    entry
        .read_to_string(&mut buf)
        .context("read manifest.json")?;
    serde_json::from_str(&buf).context("parse manifest.json")
}

/// Extract every entry into `dest`, sanitizing names against zip-slip via
/// `enclosed_name` (anything that escapes is skipped).
fn extract_all(
    archive: &mut ZipArchive<File>,
    dest: &Path,
    on_progress: &dyn Fn(u64, u64),
) -> Result<()> {
    fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    let total = archive.len() as u64;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .with_context(|| format!("zip entry {i}"))?;
        // `enclosed_name()` is `None` for `../` and absolute paths; `on_progress`
        // counts those entries too.
        if let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) {
            let out = dest.join(&rel);
            if entry.is_dir() {
                fs::create_dir_all(&out).with_context(|| format!("create {}", out.display()))?;
            } else {
                if let Some(parent) = out.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("create {}", parent.display()))?;
                }
                let mut f =
                    File::create(&out).with_context(|| format!("create {}", out.display()))?;
                io::copy(&mut entry, &mut f)
                    .with_context(|| format!("extract {}", out.display()))?;
            }
        }
        on_progress(i as u64 + 1, total);
    }
    Ok(())
}

/// A sibling path of `root` named `<root_name>.<suffix>`, on the same volume.
pub(crate) fn sibling(root: &Path, suffix: &str) -> Result<PathBuf> {
    let parent = root
        .parent()
        .ok_or_else(|| anyhow!("root {} has no parent", root.display()))?;
    let base = root
        .file_name()
        .ok_or_else(|| anyhow!("root {} has no name", root.display()))?;
    let mut name = base.to_os_string();
    name.push(".");
    name.push(suffix);
    Ok(parent.join(name))
}

/// Rename every entry of `from` but `config.json`, the root pointer, into `to`.
fn move_payload(from: &Path, to: &Path) -> Result<()> {
    let entries = match fs::read_dir(from) {
        Ok(entries) => entries,
        // A missing `from` holds nothing to move.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("list {}", from.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", from.display()))?;
        let name = entry.file_name();
        if name == "config.json" {
            continue;
        }
        let src = entry.path();
        let dst = to.join(&name);
        fs::rename(&src, &dst)
            .with_context(|| format!("move {} -> {}", src.display(), dst.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a 2-book library under `root`, which must be canonical. Returns the
    /// open connection and the `books/` dir.
    fn seed_library(root: &Path) -> (Connection, PathBuf) {
        let conn = db::open(&root.join("library.db")).unwrap();
        let books = root.join("books");
        for (sha, title) in [("aaa", "One"), ("bbb", "Two")] {
            let dir = books.join(sha);
            fs::create_dir_all(&dir).unwrap();
            let epub = dir.join("book.epub");
            fs::write(&epub, format!("epub-bytes-{sha}")).unwrap();
            let cover = dir.join("cover.jpg");
            fs::write(&cover, format!("cover-bytes-{sha}")).unwrap();
            let epub_s = epub.to_string_lossy().into_owned();
            let cover_s = cover.to_string_lossy().into_owned();
            let id = db::insert_book(
                &conn,
                &db::NewBook {
                    sha256: sha,
                    title,
                    credits: &crate::library::credits::from_author_line("Author"),
                    language: "en",
                    ppd: None,
                    epub_path: Some(&epub_s),
                    cover_path: Some(&cover_s),
                    kfx_path: None,
                    kfx_sha256: None,
                    pdf_path: None,
                    file_size: 0,
                    imported_at: "t",
                    asin: None,
                    amazon_asin: None,
                    publisher: None,
                    published_at: None,
                    series_name: None,
                    series_index: None,
                    tags: &["fav".to_string()],
                    title_romaji: "",
                    author_romaji: "",
                    source_format: None,
                },
            )
            .unwrap();
            // one precious annotation + a sidle reading position per book.
            db::insert_annotation(
                &conn,
                &db::NewAnnotation {
                    dedup_hash: &format!("h-{sha}"),
                    book_id: Some(id),
                    kind: "highlight",
                    eid_start: Some(1),
                    off_start: Some(0),
                    eid_end: Some(1),
                    off_end: Some(5),
                    loc_start: None,
                    loc_end: None,
                    linear_pos: Some(10),
                    text: "precious",
                    note_body: None,
                    color: None,
                    clip_title: None,
                    clip_author: None,
                    added_at: None,
                    added_raw: None,
                    imported_at: "t",
                    source: "sidle",
                },
            )
            .unwrap();
            db::set_reading_position(&conn, id, Some(2), Some(7), Some(42), "sidle", "").unwrap();
        }
        // One notebook, `nb-1`, with a rendered page under `notebooks/`.
        let pages = root.join("notebooks").join("nb-1").join("pages");
        fs::create_dir_all(&pages).unwrap();
        fs::write(pages.join("page-0.svg"), "svg-nb-1").unwrap();
        db::upsert_notebook(
            &conn,
            "nb-1",
            1,
            "nbk-sha",
            "t",
            "2026-02-02T00:00:00+00:00",
        )
        .unwrap();
        // Root entries no `books` or `notebooks` row names.
        let shots = root.join("device-backup").join("G000").join("screenshots");
        fs::create_dir_all(&shots).unwrap();
        fs::write(shots.join("screenshot_1.png"), "png-bytes").unwrap();
        fs::write(root.join("cover-thumb.fmt"), "j").unwrap();
        // Two root entries `excluded_from_archive` names.
        fs::write(root.join("server.pid"), "4242").unwrap();
        fs::write(root.join(".DS_Store"), "finder").unwrap();
        (conn, books)
    }

    #[test]
    fn create_then_restore_roundtrips() {
        // Source library on a canonicalized root.
        let src = tempfile::tempdir().unwrap();
        let src_root = src.path().canonicalize().unwrap();
        let (conn, books_dir) = seed_library(&src_root);

        let out = tempfile::tempdir().unwrap();
        let zip = out.path().join("library.sidlebak");
        let manifest = create(&conn, &books_dir, &src_root, "test-1.0", &zip).unwrap();
        assert_eq!(manifest.counts.books, 2);
        assert_eq!(manifest.counts.annotations, 2);
        assert_eq!(manifest.counts.book_dirs, 2);
        assert_eq!(
            manifest.counts.notebooks, 1,
            "notebook tree archived (format v2)"
        );
        drop(conn);

        // Restore into a fresh root with a DIFFERENT absolute path.
        let dst = tempfile::tempdir().unwrap();
        let dst_root = dst.path().join("Relocated");
        fs::create_dir_all(&dst_root).unwrap();
        let dst_root = dst_root.canonicalize().unwrap();
        let outcome = restore(&zip, &dst_root, db::SCHEMA_VERSION, PreviousLibrary::Keep).unwrap();
        assert_eq!(outcome.books, 2);
        assert!(
            outcome.safety_copy.as_ref().expect("kept").exists(),
            "safety copy kept as undo"
        );

        // Restored DB opens, counts + precious rows survive, files byte-identical.
        let rconn = db::open(&dst_root.join("library.db")).unwrap();
        let rows = db::list_books(&rconn).unwrap();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.tags, vec!["fav".to_string()], "user tag carried");
            let epub = row.epub_path.as_ref().expect("epub path");
            // Resolved to absolute UNDER the new root — cross-root portability.
            assert!(
                Path::new(epub).starts_with(&dst_root),
                "{epub} under {dst_root:?}"
            );
            assert_eq!(
                fs::read_to_string(epub).unwrap(),
                format!("epub-bytes-{}", row.sha256),
                "epub bytes identical"
            );
            let cover = row.cover_path.as_ref().expect("cover path");
            assert_eq!(
                fs::read_to_string(cover).unwrap(),
                format!("cover-bytes-{}", row.sha256)
            );
            let anns = db::list_annotations_for_book(&rconn, row.id).unwrap();
            assert_eq!(anns.len(), 1, "annotation carried");
            assert_eq!(anns[0].text, "precious");
            let pos = db::list_reading_positions(&rconn, row.id).unwrap();
            assert_eq!(pos.len(), 1, "reading position carried");
            assert_eq!(pos[0].eid, Some(2));
        }

        // The notebook row and its rendered page both survive.
        let nb = db::get_notebook_by_uuid(&rconn, "nb-1")
            .unwrap()
            .expect("notebook row carried");
        assert_eq!(nb.page_count, 1);
        assert_eq!(
            fs::read_to_string(dst_root.join("notebooks/nb-1/pages/page-0.svg")).unwrap(),
            "svg-nb-1",
            "notebook page bytes identical after roundtrip"
        );

        // Root entries no row names survive.
        assert_eq!(
            fs::read_to_string(dst_root.join("device-backup/G000/screenshots/screenshot_1.png"))
                .unwrap(),
            "png-bytes",
            "device-backup carried, bytes identical"
        );
        assert_eq!(
            fs::read_to_string(dst_root.join("cover-thumb.fmt")).unwrap(),
            "j"
        );

        // Entries `excluded_from_archive` names do not.
        assert!(!dst_root.join("server.pid").exists(), "server.pid excluded");
        assert!(!dst_root.join(".DS_Store").exists(), ".DS_Store excluded");

        // Stored paths stay root-relative through the roundtrip.
        let raw = Connection::open_with_flags(
            dst_root.join("library.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut stmt = raw.prepare("SELECT epub_path FROM books").unwrap();
        let stored: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            stored.iter().all(|p| !p.starts_with('/')),
            "stored paths stay relative: {stored:?}"
        );
    }

    #[test]
    fn restore_over_existing_library_moves_old_aside() {
        // Source: the standard 2-book library, backed up.
        let src = tempfile::tempdir().unwrap();
        let src_root = src.path().canonicalize().unwrap();
        let (conn, books_dir) = seed_library(&src_root);
        let out = tempfile::tempdir().unwrap();
        let zip = out.path().join("library.sidlebak");
        create(&conn, &books_dir, &src_root, "test-1.0", &zip).unwrap();
        drop(conn);

        // Destination: a DIFFERENT, populated library (one book "zzz").
        let dst = tempfile::tempdir().unwrap();
        let dst_root = dst.path().join("Live");
        fs::create_dir_all(&dst_root).unwrap();
        let dst_root = dst_root.canonicalize().unwrap();
        {
            let dconn = db::open(&dst_root.join("library.db")).unwrap();
            let dir = dst_root.join("books/zzz");
            fs::create_dir_all(&dir).unwrap();
            let epub = dir.join("book.epub");
            fs::write(&epub, "OLD-zzz").unwrap();
            let epub_s = epub.to_string_lossy().into_owned();
            db::insert_book(
                &dconn,
                &db::NewBook {
                    sha256: "zzz",
                    title: "Old",
                    credits: &[],
                    language: "",
                    ppd: None,
                    epub_path: Some(&epub_s),
                    cover_path: None,
                    kfx_path: None,
                    kfx_sha256: None,
                    pdf_path: None,
                    file_size: 0,
                    imported_at: "t",
                    asin: None,
                    amazon_asin: None,
                    publisher: None,
                    published_at: None,
                    series_name: None,
                    series_index: None,
                    tags: &[],
                    title_romaji: "",
                    author_romaji: "",
                    source_format: None,
                },
            )
            .unwrap();
        }
        // A `device-backup/` on both sides of the swap.
        let dst_shots = dst_root.join("device-backup/G999/screenshots");
        fs::create_dir_all(&dst_shots).unwrap();
        fs::write(dst_shots.join("old.png"), "OLD-png").unwrap();
        // And its own root pointer, which is the machine's and must survive.
        fs::write(dst_root.join("config.json"), "{}").unwrap();

        let outcome = restore(&zip, &dst_root, db::SCHEMA_VERSION, PreviousLibrary::Keep).unwrap();
        assert_eq!(outcome.books, 2);

        // The archive's device-backup replaced the destination's, and the root
        // pointer stayed where it was.
        assert!(
            dst_root
                .join("device-backup/G000/screenshots/screenshot_1.png")
                .is_file()
        );
        assert!(
            !dst_root.join("device-backup/G999").exists(),
            "old device-backup replaced, not merged into"
        );
        assert_eq!(
            fs::read_to_string(dst_root.join("config.json")).unwrap(),
            "{}",
            "root pointer belongs to the machine and is left alone"
        );

        // The restored library is live; the old book is gone from the root.
        let rconn = db::open(&dst_root.join("library.db")).unwrap();
        let shas: Vec<String> = db::list_books(&rconn)
            .unwrap()
            .into_iter()
            .map(|b| b.sha256)
            .collect();
        assert!(shas.contains(&"aaa".to_string()) && shas.contains(&"bbb".to_string()));
        assert!(!shas.contains(&"zzz".to_string()), "old book replaced");
        assert!(dst_root.join("books/aaa/book.epub").is_file());
        assert!(
            !dst_root.join("books/zzz").exists(),
            "old book dir gone from live root"
        );

        // The safety copy holds the whole pre-restore library.
        let safety = outcome.safety_copy.expect("kept");
        assert!(safety.join("library.db").is_file());
        assert_eq!(
            fs::read_to_string(safety.join("books/zzz/book.epub")).unwrap(),
            "OLD-zzz"
        );
        assert_eq!(
            fs::read_to_string(safety.join("device-backup/G999/screenshots/old.png")).unwrap(),
            "OLD-png",
            "the undo holds the screenshots it replaced too"
        );
    }

    /// `PreviousLibrary::Discard` leaves no set-aside library behind.
    #[test]
    fn restore_discarding_previous_removes_the_old_library() {
        let src = tempfile::tempdir().unwrap();
        let src_root = src.path().canonicalize().unwrap();
        let (conn, books_dir) = seed_library(&src_root);
        let out = tempfile::tempdir().unwrap();
        let zip = out.path().join("library.sidlebak");
        create(&conn, &books_dir, &src_root, "test-1.0", &zip).unwrap();
        drop(conn);

        // Destination: a different, populated library.
        let dst = tempfile::tempdir().unwrap();
        let dst_root = dst.path().join("Live");
        fs::create_dir_all(dst_root.join("books/zzz")).unwrap();
        let dst_root = dst_root.canonicalize().unwrap();
        db::open(&dst_root.join("library.db")).unwrap();
        fs::write(dst_root.join("books/zzz/book.epub"), "OLD-zzz").unwrap();

        let outcome = restore(
            &zip,
            &dst_root,
            db::SCHEMA_VERSION,
            PreviousLibrary::Discard,
        )
        .unwrap();
        assert_eq!(outcome.books, 2);
        assert!(
            outcome.safety_copy.is_none(),
            "nothing set aside once discarded"
        );

        // The restored library is live and the old payload is gone from disk —
        // no `<root>.bak-*` sibling left holding it.
        assert!(dst_root.join("books/aaa/book.epub").is_file());
        assert!(!dst_root.join("books/zzz").exists());
        let leftovers: Vec<_> = fs::read_dir(dst_root.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("Live.bak-"))
            .collect();
        assert!(leftovers.is_empty(), "set-aside dirs left: {leftovers:?}");
    }

    #[test]
    fn restore_refuses_newer_schema() {
        let src = tempfile::tempdir().unwrap();
        let src_root = src.path().canonicalize().unwrap();
        let (conn, books_dir) = seed_library(&src_root);
        let out = tempfile::tempdir().unwrap();
        let zip = out.path().join("library.sidlebak");
        let manifest = create(&conn, &books_dir, &src_root, "test-1.0", &zip).unwrap();

        let dst = tempfile::tempdir().unwrap();
        let dst_root = dst.path().join("Relocated");
        fs::create_dir_all(&dst_root).unwrap();
        // Pretend the app is one schema version behind the backup.
        let err = restore(
            &zip,
            &dst_root,
            manifest.db_user_version - 1,
            PreviousLibrary::Keep,
        )
        .unwrap_err();
        assert!(err.to_string().contains("schema"), "got: {err}");
        // Gate runs before any disk mutation → target untouched, no staging left.
        assert!(!dst_root.join("library.db").exists(), "target untouched");
        assert!(
            !sibling(&dst_root, "restoring").unwrap().exists(),
            "no staging left"
        );
    }

    #[test]
    fn restore_rejects_corrupt_db_checksum() {
        let src = tempfile::tempdir().unwrap();
        let src_root = src.path().canonicalize().unwrap();
        let (conn, books_dir) = seed_library(&src_root);
        let out = tempfile::tempdir().unwrap();
        let good = out.path().join("good.sidlebak");
        create(&conn, &books_dir, &src_root, "test-1.0", &good).unwrap();
        drop(conn);

        // Repackage with a wrong `db_sha256` and every other manifest field intact.
        let tampered = out.path().join("tampered.sidlebak");
        {
            let mut ar = ZipArchive::new(File::open(&good).unwrap()).unwrap();
            let mut manifest: Manifest = {
                let mut s = String::new();
                ar.by_name("manifest.json")
                    .unwrap()
                    .read_to_string(&mut s)
                    .unwrap();
                serde_json::from_str(&s).unwrap()
            };
            manifest.db_sha256 = "0".repeat(64); // not the real hash
            let mut zw = ZipWriter::new(File::create(&tampered).unwrap());
            let opts = SimpleFileOptions::default();
            zw.start_file("manifest.json", opts).unwrap();
            zw.write_all(&serde_json::to_vec_pretty(&manifest).unwrap())
                .unwrap();
            for i in 0..ar.len() {
                let mut e = ar.by_index(i).unwrap();
                let name = e.name().to_string();
                if name == "manifest.json" {
                    continue;
                }
                zw.start_file(name, opts).unwrap();
                io::copy(&mut e, &mut zw).unwrap();
            }
            zw.finish().unwrap();
        }

        let dst = tempfile::tempdir().unwrap();
        let dst_root = dst.path().join("Relocated");
        fs::create_dir_all(&dst_root).unwrap();
        let err = restore(
            &tampered,
            &dst_root,
            db::SCHEMA_VERSION,
            PreviousLibrary::Keep,
        )
        .unwrap_err();
        assert!(err.to_string().contains("checksum"), "got: {err}");
        // The checksum fails after extraction: target untouched, staging removed.
        assert!(!dst_root.join("library.db").exists(), "target untouched");
        assert!(
            !sibling(&dst_root, "restoring").unwrap().exists(),
            "staging cleaned up"
        );
    }

    #[test]
    fn restore_rejects_foreign_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let zpath = tmp.path().join("foreign.zip");
        {
            let f = File::create(&zpath).unwrap();
            let mut zw = ZipWriter::new(f);
            zw.start_file("hello.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"not a backup").unwrap();
            zw.finish().unwrap();
        }
        let dst = tempfile::tempdir().unwrap();
        let dst_root = dst.path().join("Relocated");
        fs::create_dir_all(&dst_root).unwrap();
        assert!(restore(&zpath, &dst_root, db::SCHEMA_VERSION, PreviousLibrary::Keep).is_err());
        assert!(!dst_root.join("library.db").exists(), "target untouched");
    }
}
