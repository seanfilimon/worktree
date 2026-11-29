//! Working-directory scanning, the stat-cache index, and materializing
//! manifests into the working directory.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::ignore_rules::{is_reserved_name, IgnoreStack};
use super::trees::TreeRecord;
use super::{fsutil, names, Repository, TREE_MARKER_DIR};
use crate::error::{Result, SdkError};
use crate::model::{
    is_shared_tree_config_path, validate_manifest_path, validate_symlink_target, Manifest,
    ManifestEntry,
};
use crate::scan::SecretFinding;
use crate::store::{hash_bytes, ObjectHash};

/// Version 2 added `chunked` (large files hash to a chunk list).
const INDEX_VERSION: u32 = 2;

/// Entries whose mtime falls within this window before the index was saved
/// are re-hashed: a write in the same timestamp tick (2 s on FAT) as our
/// read would otherwise go unnoticed ("racy" entries, as in Git).
const RACY_WINDOW_NS: u64 = 2_000_000_000;

/// Below this many files with I/O to do, scans and checkouts stay on the
/// calling thread (starting the worker pool costs more than it saves).
const PARALLEL_MIN_FILES: usize = 64;

/// The same for the `lstat` of every file found by a walk, which is a few
/// microseconds per file.
const PARALLEL_MIN_STATS: usize = 1024;

/// And for parsing the stat cache next to the walk: about 200 bytes per
/// file, so this is a tree of roughly a thousand files.
const PARALLEL_MIN_INDEX_BYTES: u64 = 200 * 1024;

/// Stat cache: lets `status` skip re-hashing files whose size and mtime are
/// unchanged since they were last hashed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Index {
    version: u32,
    saved_at_ns: u64,
    entries: BTreeMap<String, IndexEntry>,
    /// Set by a scan that found exactly the loaded entries, all of them
    /// already trusted: saving would only bump `saved_at_ns`, which changes
    /// nothing, so [`Repository::save_index`] skips the write.
    #[serde(skip)]
    unchanged: bool,
}

/// Borrowed view of an [`Index`] for saving (no copy of the entries).
#[derive(Serialize)]
struct IndexRef<'a> {
    version: u32,
    saved_at_ns: u64,
    entries: &'a BTreeMap<String, IndexEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IndexEntry {
    size: u64,
    mtime_ns: u64,
    hash: ObjectHash,
    executable: bool,
    /// `hash` names a chunk list (ENGINEERING_PLAN §13.2).
    #[serde(default)]
    chunked: bool,
    /// The entry is a symbolic link and `hash` is its target's blob. Where
    /// links cannot be created the working copy is a regular file holding
    /// the target text, and this flag is what keeps the entry a symlink.
    #[serde(default)]
    symlink: bool,
}

impl Index {
    /// The cached entry for `path` if it is still trustworthy for a file
    /// (or, with `symlink`, a link) with this size and mtime.
    fn fresh(&self, path: &str, size: u64, mtime_ns: u64, symlink: bool) -> Option<&IndexEntry> {
        self.entries.get(path).filter(|e| {
            e.size == size
                && e.mtime_ns == mtime_ns
                && e.symlink == symlink
                && mtime_ns.saturating_add(RACY_WINDOW_NS) < self.saved_at_ns
        })
    }

    pub(crate) fn remove(&mut self, path: &str) {
        self.unchanged = false;
        self.entries.remove(path);
    }

    pub(crate) fn insert(&mut self, path: String, entry: IndexEntry) {
        self.unchanged = false;
        self.entries.insert(path, entry);
    }
}

/// Result of scanning a tree's working directory.
pub(crate) struct WorkingState {
    /// Every tracked-able file (not ignored, outside nested trees).
    pub(crate) manifest: Manifest,
    /// Refreshed stat cache covering exactly `manifest`'s files.
    pub(crate) index: Index,
    /// Secret-scan findings (only when scanning was requested).
    pub(crate) findings: Vec<SecretFinding>,
}

/// A file found by the walker, before hashing.
struct FoundFile {
    path: String,
    abs: PathBuf,
    size: u64,
    mtime_ns: u64,
    exec_bit: Option<bool>,
    /// The path is a symbolic link on disk (`size`/`mtime_ns` are the
    /// link's own).
    symlink: bool,
}

/// `lstat` every path found by a walk, on all cores for a large tree. The
/// result keeps the order of `paths`; a file deleted since the walk saw it
/// is left out.
fn stat_found(paths: Vec<(String, PathBuf)>) -> Result<Vec<FoundFile>> {
    let stat = |(path, abs): (String, PathBuf)| -> Result<Option<FoundFile>> {
        // A link is never followed: it is recorded with its own metadata.
        let Some(meta) = fsutil::symlink_meta(&abs)? else {
            return Ok(None);
        };
        Ok(Some(FoundFile {
            path,
            size: meta.len(),
            mtime_ns: fsutil::mtime_ns(&meta),
            exec_bit: exec_bit(&meta),
            symlink: meta.file_type().is_symlink(),
            abs,
        }))
    };
    let found: Vec<Result<Option<FoundFile>>> = if paths.len() >= PARALLEL_MIN_STATS {
        paths.into_par_iter().with_min_len(128).map(stat).collect()
    } else {
        paths.into_iter().map(stat).collect()
    };
    let mut out = Vec::with_capacity(found.len());
    for file in found {
        out.extend(file?);
    }
    Ok(out)
}

/// What scanning a path that is (or is recorded as) a symlink found.
enum LinkScan {
    /// A symlink with this target blob and target length.
    Link(ObjectHash, u64),
    /// A link whose target cannot be recorded; the path is left out.
    Skip,
    /// A regular file after all (a link placeholder that was overwritten
    /// with ordinary content).
    Regular,
}

/// Shared, read-only inputs of [`Repository::scan_found_file`].
#[derive(Clone, Copy)]
struct ScanCtx<'a> {
    rec: &'a TreeRecord,
    head: &'a Manifest,
    old_index: &'a Index,
    scanner: Option<&'a crate::scan::SecretScanner>,
    store: bool,
    scan: bool,
}

/// One hashed file (`entry.path` is unset; the path is `path`).
struct ScannedFile {
    path: String,
    mtime_ns: u64,
    entry: ManifestEntry,
    /// Blocking secret findings (the blob was not stored).
    findings: Vec<SecretFinding>,
    /// Non-blocking findings, printed in walk order by the caller.
    warnings: Vec<SecretFinding>,
}

#[cfg(unix)]
fn exec_bit(meta: &fs::Metadata) -> Option<bool> {
    Some(fsutil::is_executable(meta))
}

#[cfg(not(unix))]
fn exec_bit(_meta: &fs::Metadata) -> Option<bool> {
    None
}

impl Repository {
    /// Build a manifest of the current working directory, storing blobs.
    pub fn manifest_from_working(&self, tree: &str) -> Result<Manifest> {
        let rec = self.load_tree(tree)?;
        let head = self.manifest_of_tip(self.head_tip(tree)?.1.as_deref())?;
        let working = self.build_working(&rec, &head, true, false)?;
        self.save_index(tree, &working.index)?;
        Ok(working.manifest)
    }

    /// Walk files under the root-relative directory `start` (""= root),
    /// applying ignore rules, skipping `skip_dirs` (root-relative) and, if
    /// `skip_marked`, any directory containing a `.wt-tree/` marker.
    /// `visit` receives (root-relative path, absolute path), in path order
    /// within each directory. Symbolic links are never followed: a link —
    /// to a file, to a directory, or dangling — is visited as itself, and
    /// nothing below it is walked.
    /// With `skip_marked` (a tree scan), the shared files of the tree's own
    /// `<start>/.wt-tree/` are visited too (hardening §15.10).
    pub(crate) fn walk_files(
        &self,
        start: &str,
        skip_dirs: &[String],
        skip_marked: bool,
        visit: &mut dyn FnMut(&str, &Path) -> Result<()>,
    ) -> Result<()> {
        let mut stack = IgnoreStack::for_root(&self.root)?;
        if !start.is_empty() {
            let parts: Vec<&str> = start.split('/').collect();
            for i in 1..parts.len() {
                stack.push_dir(&self.root, &parts[..i].join("/"))?;
            }
        }
        let walker = Walker {
            root: &self.root,
            skip_dirs,
            skip_marked,
            marker_root: skip_marked.then_some(start),
        };
        walker.walk_dir(&mut stack, start, visit)
    }

    /// Scan the working directory of `rec`, hashing files (using the stat
    /// cache where possible). With `store`, blobs are written to the object
    /// store; with `scan`, files added or modified relative to `head` are
    /// secret-scanned and files with findings are not stored.
    pub(crate) fn build_working(
        &self,
        rec: &TreeRecord,
        head: &Manifest,
        store: bool,
        scan: bool,
    ) -> Result<WorkingState> {
        // local-config (§13.9): the effective `[secret_scanning]` of the tree.
        let scanner = if scan {
            Some(self.secret_scanner(&rec.name)?).filter(|s| s.enabled())
        } else {
            None
        };
        let scan = scanner.is_some();
        // hardening (§15.10): move legacy identity lines out of the shared
        // `.wt-tree/config.toml` before it is scanned.
        self.migrate_tree_marker(rec)?;
        let nested = self.nested_tree_paths(rec)?;
        // sparse (§15.4): files outside the sparse set are not scanned.
        let sparse = self.sparse_matcher(&rec.name)?;
        let walk = || -> Result<Vec<(String, PathBuf)>> {
            let mut paths = Vec::new();
            self.walk_files(&rec.path, &nested, true, &mut |rel, abs| {
                let path = tree_relative(&rec.path, rel).to_string();
                if sparse.as_ref().is_none_or(|s| s.includes(&path)) {
                    paths.push((path, abs.to_path_buf()));
                }
                Ok(())
            })?;
            Ok(paths)
        };
        // A large stat cache is parsed while the directory walk runs.
        let large_index = fs::metadata(self.index_path(&rec.name))
            .is_ok_and(|m| m.len() >= PARALLEL_MIN_INDEX_BYTES);
        let (old_index, paths) = if large_index {
            rayon::join(|| self.load_index(&rec.name), walk)
        } else {
            (self.load_index(&rec.name), walk())
        };
        let found = stat_found(paths?)?;

        // Files are read, hashed, scanned and stored in parallel (each one is
        // independent and the store is safe for concurrent writers); the
        // results are then folded in walk order, so the manifest, index and
        // findings are exactly what a sequential pass produces.
        let ctx = ScanCtx {
            rec,
            head,
            old_index: &old_index,
            scanner: scanner.as_ref(),
            store,
            scan,
        };
        // Threads only pay off with real I/O to overlap: files to read, or
        // (when storing) an object check per cached file. A clean `status`
        // is a few map lookups per file and stays on this thread.
        let io_files = if store {
            found.len()
        } else {
            found
                .iter()
                .filter(|f| {
                    old_index
                        .fresh(&f.path, f.size, f.mtime_ns, f.symlink)
                        .is_none()
                })
                .count()
        };
        let results: Vec<Result<Option<ScannedFile>>> = if io_files >= PARALLEL_MIN_FILES {
            found
                .into_par_iter()
                .map(|file| self.scan_found_file(&ctx, file))
                .collect()
        } else {
            found
                .into_iter()
                .map(|file| self.scan_found_file(&ctx, file))
                .collect()
        };

        let mut entries = Vec::with_capacity(results.len());
        let mut index = Index {
            version: INDEX_VERSION,
            saved_at_ns: 0,
            entries: BTreeMap::new(),
            unchanged: false,
        };
        let mut findings = Vec::new();
        for result in results {
            let Some(file) = result? else { continue };
            crate::scan::warn_findings(&file.warnings);
            findings.extend(file.findings);
            let entry = file.entry;
            index.entries.insert(
                file.path.clone(),
                IndexEntry {
                    size: entry.size,
                    mtime_ns: file.mtime_ns,
                    hash: entry.hash,
                    executable: entry.executable,
                    chunked: entry.chunked,
                    symlink: entry.symlink,
                },
            );
            entries.push(ManifestEntry {
                path: file.path,
                ..entry
            });
        }
        if old_index.version == INDEX_VERSION
            && index.entries == old_index.entries
            && index
                .entries
                .values()
                .all(|e| e.mtime_ns.saturating_add(RACY_WINDOW_NS) < old_index.saved_at_ns)
        {
            index.saved_at_ns = old_index.saved_at_ns;
            index.unchanged = true;
        }
        // sparse (§15.4): head files outside the sparse set keep their head
        // entries — never reported as deleted, kept by the next snapshot.
        if let Some(sparse) = &sparse {
            entries.extend(
                head.entries
                    .iter()
                    .filter(|e| !sparse.includes(&e.path))
                    .cloned(),
            );
        }
        // Restricted ("stubbed") files are never written to the working
        // directory (ENGINEERING_PLAN §13.2); while absent and unreadable
        // they keep their head entry, so they neither show as deleted nor
        // disappear from the next snapshot.
        let stubbed = self.stubbed_paths(&rec.name)?;
        if !stubbed.is_empty() {
            let present: HashSet<String> = entries.iter().map(|e| e.path.clone()).collect();
            for path in &stubbed {
                if let Some(e) = head.get(path) {
                    if !present.contains(path) && !self.store.has_entry(e) {
                        entries.push(e.clone());
                    }
                }
            }
        }
        Ok(WorkingState {
            manifest: Manifest::from_entries(entries),
            index,
            findings,
        })
    }

    /// Hash (and, per `ctx`, scan and store) one walked file. `None` when
    /// the file disappeared during the scan. Runs on a worker thread.
    fn scan_found_file(&self, ctx: &ScanCtx<'_>, file: FoundFile) -> Result<Option<ScannedFile>> {
        let ScanCtx {
            rec,
            head,
            old_index,
            scanner,
            store,
            scan,
        } = *ctx;
        let head_entry = head.get(&file.path);
        let fallback_exec = old_index
            .entries
            .get(&file.path)
            .map(|e| e.executable)
            .or(head_entry.map(|e| e.executable))
            .unwrap_or(false);
        // hardening (§15.10): without an exec bit (Windows), new shared
        // hook scripts are recorded executable so they run elsewhere.
        let fallback_exec = fallback_exec
            || (!old_index.entries.contains_key(&file.path)
                && head_entry.is_none()
                && crate::model::is_shared_tree_hook_path(&file.path));
        // Shared hook scripts exist to be run by everyone who checks the
        // tree out, so they are executable whatever the mode of the file
        // they were first written as.
        let executable = file.exec_bit.unwrap_or(fallback_exec)
            || crate::model::is_shared_tree_hook_path(&file.path);
        // Where links cannot always be created (not Unix), a link is
        // checked out as a regular file holding its target; the index
        // (or, without one, head) keeps such a file a symlink — the
        // same way the executable bit is carried above.
        let recorded_link = old_index
            .entries
            .get(&file.path)
            .map(|e| e.symlink)
            .or(head_entry.map(|e| e.symlink))
            .unwrap_or(false);
        let expect_link = file.symlink || (cfg!(not(unix)) && recorded_link);
        // When storing, a cached hash is only good if its object exists.
        // The object of an entry that head already has is not looked up:
        // the parent snapshot depends on it just the same.
        let cached = old_index
            .fresh(&file.path, file.size, file.mtime_ns, expect_link)
            .map(|e| (e.hash, e.chunked))
            .filter(|(h, _)| {
                !store || head_entry.is_some_and(|e| e.hash == *h) || self.store.has(h)
            });
        if expect_link {
            match self.scan_link(&file, cached.map(|(h, _)| h), store)? {
                // `size` is the target's length: a cache hit needs the
                // link's own size to equal it (always on Unix; elsewhere
                // the link is simply re-read).
                LinkScan::Link(hash, size) => {
                    return Ok(Some(ScannedFile {
                        entry: ManifestEntry::symlink(String::new(), hash, size),
                        path: file.path,
                        mtime_ns: file.mtime_ns,
                        findings: Vec::new(),
                        warnings: Vec::new(),
                    }));
                }
                LinkScan::Skip => return Ok(None),
                LinkScan::Regular => {}
            }
        }
        // A cache hit for a link placeholder never reaches this point.
        let cached = cached.filter(|_| !expect_link);
        let needs_read = match cached {
            None => true,
            // A changed file is re-read for the secret scan, and when its
            // cached form no longer matches `[storage] chunk_threshold`.
            Some((h, chunked)) => {
                head_entry.is_none_or(|e| e.hash != h)
                    && (scan || chunked != self.store.stores_chunked(file.size))
            }
        };
        let mut findings = Vec::new();
        let mut warnings = Vec::new();
        let (hash, size, chunked) = match (cached, needs_read) {
            (Some((h, chunked)), false) => (h, file.size, chunked),
            _ => {
                let data = match fs::read(&file.abs) {
                    Ok(d) => d,
                    // Deleted while we were scanning.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(e.into()),
                };
                // Large files hash to a chunk list (ENGINEERING_PLAN
                // §13.2). Unchanged content keeps its head entry's form
                // (chunked or one blob) whatever the threshold says now.
                let prepared = self.store.prepare_entry(&data, head_entry);
                let (hash, chunked) = (prepared.hash, prepared.chunked);
                let changed = head_entry.is_none_or(|e| e.hash != hash);
                let mut clean = true;
                if let Some(scanner) = scanner.filter(|_| changed) {
                    let root_rel = if rec.path.is_empty() {
                        file.path.clone()
                    } else {
                        format!("{}/{}", rec.path, file.path)
                    };
                    if !scanner.is_excluded(&[&file.path, &root_rel]) {
                        let hits = scanner.scan(&file.path, &data);
                        if scanner.blocks() {
                            clean = hits.is_empty();
                            findings = hits;
                        } else {
                            warnings = hits;
                        }
                    }
                }
                if store && clean {
                    self.store.put_prepared(&prepared, &data)?;
                }
                (hash, data.len() as u64, chunked)
            }
        };
        Ok(Some(ScannedFile {
            entry: ManifestEntry {
                path: String::new(),
                hash,
                size,
                executable,
                chunked,
                symlink: false,
            },
            path: file.path,
            mtime_ns: file.mtime_ns,
            findings,
            warnings,
        }))
    }

    /// Make the working directory of `rec` match `target`: delete files in
    /// `tracked` that `target` lacks (only if they are currently present in
    /// `current`, i.e. not ignored and outside nested trees), then write
    /// every target entry whose working copy differs. Updates `index`.
    pub(crate) fn apply_manifest(
        &self,
        rec: &TreeRecord,
        target: &Manifest,
        tracked: &HashSet<String>,
        current: &Manifest,
        index: &mut Index,
    ) -> Result<()> {
        let tree_dir = self.tree_dir_of(rec);
        let nested = self.nested_tree_rel_paths(rec)?;
        let stubbed = self.stubbed_paths(&rec.name)?;
        // sparse (§15.4): paths outside the sparse set are never touched.
        let sparse = self.sparse_matcher(&rec.name)?;
        let outside = |path: &str| sparse.as_ref().is_some_and(|s| !s.includes(path));
        for entry in &current.entries {
            if target.get(&entry.path).is_none()
                && tracked.contains(&entry.path)
                && !outside(&entry.path)
            {
                self.remove_working_file(&tree_dir, &entry.path)?;
                index.remove(&entry.path);
            }
        }
        let mut to_write = Vec::new();
        for entry in &target.entries {
            if nested
                .iter()
                .any(|n| names::path_has_prefix(&entry.path, n))
            {
                continue;
            }
            if outside(&entry.path) || current.get(&entry.path) == Some(entry) {
                continue;
            }
            // Restricted files whose content the server withheld are not
            // written (ENGINEERING_PLAN §13.2).
            if stubbed.contains(&entry.path) && !self.store.has_entry(entry) {
                self.remove_working_file(&tree_dir, &entry.path)?;
                index.remove(&entry.path);
                continue;
            }
            to_write.push(entry);
        }
        // sparse (§15.4): one batched download for a partial clone.
        self.store.prefetch_entries(to_write.iter().copied())?;
        // Each entry writes a distinct path; temp names are unique per
        // writer and directory creation tolerates races, so files are
        // written in parallel and the index updated in order afterwards.
        let written: Vec<Result<IndexEntry>> = if to_write.len() >= PARALLEL_MIN_FILES {
            to_write
                .par_iter()
                .map(|entry| self.materialize(&tree_dir, entry))
                .collect()
        } else {
            to_write
                .iter()
                .map(|entry| self.materialize(&tree_dir, entry))
                .collect()
        };
        for (entry, cached) in to_write.into_iter().zip(written) {
            index.insert(entry.path.clone(), cached?);
        }
        Ok(())
    }

    /// Paths of trees nested inside `rec`, relative to `rec`'s directory.
    pub(crate) fn nested_tree_rel_paths(&self, rec: &TreeRecord) -> Result<Vec<String>> {
        Ok(self
            .nested_tree_paths(rec)?
            .iter()
            .map(|p| tree_relative(&rec.path, p).to_string())
            .collect())
    }

    /// Scan one path that is a symlink on disk or is recorded as one
    /// (`cached` = its target blob when the stat cache is fresh). The link
    /// is read, never followed; its target is stored as a plain blob.
    fn scan_link(
        &self,
        file: &FoundFile,
        cached: Option<ObjectHash>,
        store: bool,
    ) -> Result<LinkScan> {
        if let Some(hash) = cached {
            return Ok(LinkScan::Link(hash, file.size));
        }
        let read = if file.symlink {
            fsutil::read_link_target(&file.abs)
        } else {
            fs::read(&file.abs)
        };
        let target = match read {
            Ok(t) => t,
            // Deleted or replaced while we were scanning.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(LinkScan::Skip),
            Err(e) => return Err(e.into()),
        };
        if let Err(err) = validate_symlink_target(&file.path, &target) {
            if file.symlink {
                tracing::warn!(path = %file.path, %err, "skipping symbolic link");
                return Ok(LinkScan::Skip);
            }
            // Not link text any more: an ordinary file took its place.
            return Ok(LinkScan::Regular);
        }
        let hash = hash_bytes(&target);
        if store {
            self.store.put(&target)?;
        }
        Ok(LinkScan::Link(hash, target.len() as u64))
    }

    /// Write one manifest entry into the working directory: a file with the
    /// entry's content, or — for a symlink entry — a symbolic link with the
    /// stored target.
    ///
    /// Nothing is ever written *through* a link: the call fails if a parent
    /// directory of the path is a symbolic link, and a link already at the
    /// path is replaced, not followed. A symlink's target is recreated
    /// verbatim (it may be absolute or lead outside the tree — it is only
    /// stored, never dereferenced here). Where the link cannot be created
    /// (Windows without the privilege) a regular file holding the target
    /// text is written instead and the index keeps the entry a symlink.
    pub(crate) fn materialize(&self, tree_dir: &Path, entry: &ManifestEntry) -> Result<IndexEntry> {
        validate_manifest_path(&entry.path)?;
        fsutil::ensure_no_symlink_parents(tree_dir, &entry.path)?;
        let data = self.store.read_entry(entry)?;
        let abs = tree_dir.join(&entry.path);
        let existing = fsutil::symlink_meta(&abs)?;
        if existing.as_ref().is_some_and(|m| m.is_dir()) {
            return Err(SdkError::InvalidArgument(format!(
                "cannot write {}: a directory is in the way",
                entry.path
            )));
        }
        if entry.symlink {
            if entry.executable || entry.chunked || is_in_tree_marker(&entry.path) {
                return Err(SdkError::InvalidArgument(format!(
                    "invalid symbolic link entry {}",
                    entry.path
                )));
            }
            validate_symlink_target(&entry.path, &data)?;
            if !fsutil::write_symlink(&abs, &data)? {
                tracing::warn!(
                    path = %entry.path,
                    "cannot create a symbolic link here; wrote its target as a regular file"
                );
                fsutil::remove_file_or_link(&abs)?;
                fsutil::write_atomic_volatile(&abs, &data)?;
            }
            let meta = fs::symlink_metadata(&abs)?;
            return Ok(IndexEntry {
                size: data.len() as u64,
                mtime_ns: fsutil::mtime_ns(&meta),
                hash: entry.hash,
                executable: false,
                chunked: false,
                symlink: true,
            });
        }
        self.write_regular(&abs, existing.as_ref(), &data)?;
        fsutil::set_executable(&abs, entry.executable)?;
        let meta = fs::metadata(&abs)?;
        Ok(IndexEntry {
            size: data.len() as u64,
            mtime_ns: fsutil::mtime_ns(&meta),
            hash: entry.hash,
            executable: entry.executable,
            chunked: entry.chunked,
            symlink: false,
        })
    }

    /// Atomically write a regular file at `abs`; a symlink already there
    /// (`existing` = the path's own metadata) is removed first so the write
    /// replaces the link instead of landing on its target.
    fn write_regular(
        &self,
        abs: &Path,
        existing: Option<&fs::Metadata>,
        data: &[u8],
    ) -> Result<()> {
        if existing.is_some_and(|m| m.file_type().is_symlink()) {
            fsutil::remove_file_or_link(abs)?;
        }
        // Working files are not synced (see fsutil's durability notes).
        fsutil::write_atomic_volatile(abs, data)
    }

    /// Write `data` as a regular file at the tree-relative `path` (conflict
    /// markers, resolved content). Like [`Repository::materialize`] it
    /// never writes through a symbolic link.
    pub(crate) fn write_working_file(
        &self,
        tree_dir: &Path,
        path: &str,
        data: &[u8],
    ) -> Result<()> {
        validate_manifest_path(path)?;
        fsutil::ensure_no_symlink_parents(tree_dir, path)?;
        let abs = tree_dir.join(path);
        let existing = fsutil::symlink_meta(&abs)?;
        self.write_regular(&abs, existing.as_ref(), data)
    }

    /// Delete a working file (or the link itself, for a symlink) and prune
    /// directories it leaves empty. Fails, deleting nothing, if a parent
    /// directory of the path is a symbolic link.
    pub(crate) fn remove_working_file(&self, tree_dir: &Path, path: &str) -> Result<()> {
        validate_manifest_path(path)?;
        fsutil::ensure_no_symlink_parents(tree_dir, path)?;
        let abs = tree_dir.join(path);
        fsutil::remove_file_or_link(&abs)?;
        if let Some(parent) = abs.parent() {
            fsutil::prune_empty_dirs(parent, tree_dir);
        }
        Ok(())
    }

    fn index_path(&self, tree: &str) -> PathBuf {
        self.tree_meta_dir(tree).join("index.json")
    }

    /// Load the stat cache; a missing, outdated or corrupt index is treated
    /// as empty (it is only a cache).
    pub(crate) fn load_index(&self, tree: &str) -> Index {
        match fsutil::read_json_opt::<Index>(&self.index_path(tree)) {
            Ok(Some(index)) if index.version == INDEX_VERSION => index,
            Ok(_) => Index::default(),
            Err(err) => {
                tracing::warn!(tree, %err, "discarding unreadable index");
                Index::default()
            }
        }
    }

    pub(crate) fn save_index(&self, tree: &str, index: &Index) -> Result<()> {
        if index.unchanged {
            return Ok(());
        }
        // Compact JSON: the index is a cache read by every command and can
        // hold hundreds of thousands of entries.
        let data = serde_json::to_vec(&IndexRef {
            version: INDEX_VERSION,
            saved_at_ns: fsutil::now_ns(),
            entries: &index.entries,
        })?;
        fsutil::write_atomic_volatile(&self.index_path(tree), &data)
    }
}

/// Whether a tree-relative path is the tree's `.wt-tree/` marker or inside it.
fn is_in_tree_marker(path: &str) -> bool {
    path.split('/').next() == Some(TREE_MARKER_DIR)
}

/// Strip a tree's root-relative directory prefix from a root-relative path.
fn tree_relative<'a>(tree_path: &str, rel: &'a str) -> &'a str {
    if tree_path.is_empty() {
        rel
    } else {
        rel.strip_prefix(tree_path)
            .and_then(|r| r.strip_prefix('/'))
            .unwrap_or(rel)
    }
}

/// The entries of directory `abs` with their names, sorted by name (none
/// if the directory is gone).
fn sorted_entries(abs: &Path) -> Result<Vec<(std::ffi::OsString, fs::DirEntry)>> {
    let read = match fs::read_dir(abs) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    // Each name is fetched once (it is a copy), not once per comparison.
    let mut entries = read
        .map(|entry| entry.map(|e| (e.file_name(), e)))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

struct Walker<'a> {
    root: &'a Path,
    skip_dirs: &'a [String],
    skip_marked: bool,
    /// Root-relative directory whose own `.wt-tree/` shared files are
    /// visited (hardening §15.10); `None` = `.wt-tree/` is never entered.
    marker_root: Option<&'a str>,
}

impl Walker<'_> {
    fn walk_dir(
        &self,
        stack: &mut IgnoreStack,
        dir_rel: &str,
        visit: &mut dyn FnMut(&str, &Path) -> Result<()>,
    ) -> Result<()> {
        let abs = if dir_rel.is_empty() {
            self.root.to_path_buf()
        } else {
            self.root.join(dir_rel)
        };
        let pushed = !dir_rel.is_empty() && stack.push_dir(self.root, dir_rel)?;
        let result = self.walk_entries(stack, dir_rel, &abs, visit);
        stack.pop(pushed);
        result
    }

    fn walk_entries(
        &self,
        stack: &mut IgnoreStack,
        dir_rel: &str,
        abs: &Path,
        visit: &mut dyn FnMut(&str, &Path) -> Result<()>,
    ) -> Result<()> {
        for (file_name, entry) in sorted_entries(abs)? {
            // Manifest paths are '/'-separated UTF-8; names that cannot be
            // represented portably are skipped rather than corrupting a
            // manifest.
            let Some(name) = file_name.to_str().filter(|n| !n.contains('\\')) else {
                tracing::warn!(path = %entry.path().display(), "skipping unrepresentable file name");
                continue;
            };
            // hardening (§15.10): the tree's own `.wt-tree/` is shared.
            if name == TREE_MARKER_DIR && self.marker_root == Some(dir_rel) {
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    let rel = if dir_rel.is_empty() {
                        name.to_string()
                    } else {
                        format!("{dir_rel}/{name}")
                    };
                    self.walk_marker(&rel, "", &entry.path(), visit)?;
                }
                continue;
            }
            // In-flight temp files from atomic writes are never content.
            if is_reserved_name(name) || name.starts_with(fsutil::TEMP_PREFIX) {
                continue;
            }
            let rel = if dir_rel.is_empty() {
                name.to_string()
            } else {
                format!("{dir_rel}/{name}")
            };
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            // A symlink is a leaf whatever it points at: it is recorded as
            // a link and never followed.
            let is_dir = if ft.is_symlink() || ft.is_file() {
                false
            } else if ft.is_dir() {
                true
            } else {
                continue;
            };
            if stack.is_ignored(&rel, is_dir) {
                continue;
            }
            let path = entry.path();
            if is_dir {
                if self.skip_dirs.iter().any(|d| d == &rel)
                    || (self.skip_marked && path.join(TREE_MARKER_DIR).is_dir())
                {
                    continue;
                }
                self.walk_dir(stack, &rel, visit)?;
            } else {
                visit(&rel, &path)?;
            }
        }
        Ok(())
    }

    /// Visit the shared files below a tree's `.wt-tree/` directory
    /// (`marker_rel`, root-relative): `config.toml`, `ignore` and every
    /// regular file below `hooks/` and `access/`
    /// ([`is_shared_tree_config_path`]). `sub` is the path of `abs` below
    /// `.wt-tree/` ("" for the marker itself). Ignore rules do not apply
    /// here. Shared files are always regular files: symbolic links in
    /// `.wt-tree/` are neither followed nor recorded.
    fn walk_marker(
        &self,
        marker_rel: &str,
        sub: &str,
        abs: &Path,
        visit: &mut dyn FnMut(&str, &Path) -> Result<()>,
    ) -> Result<()> {
        for (file_name, entry) in sorted_entries(abs)? {
            let Some(name) = file_name.to_str().filter(|n| !n.contains('\\')) else {
                continue;
            };
            if is_reserved_name(name) || name.starts_with(fsutil::TEMP_PREFIX) {
                continue;
            }
            let child = if sub.is_empty() {
                name.to_string()
            } else {
                format!("{sub}/{name}")
            };
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let path = entry.path();
            if ft.is_dir() {
                // Only hooks/ and access/ hold shared content below them.
                let top = child.split('/').next().unwrap_or_default();
                if top == "hooks" || top == "access" {
                    self.walk_marker(marker_rel, &child, &path, visit)?;
                }
                continue;
            }
            if !is_shared_tree_config_path(&format!("{TREE_MARKER_DIR}/{child}")) {
                continue;
            }
            if ft.is_symlink() {
                tracing::warn!(
                    path = %path.display(),
                    "symbolic links in .wt-tree/ are not shared; skipping"
                );
                continue;
            }
            match fs::metadata(&path) {
                Ok(m) if m.is_file() => {}
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
            visit(&format!("{marker_rel}/{child}"), &path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_relative_paths() {
        assert_eq!(tree_relative("", "a/b"), "a/b");
        assert_eq!(tree_relative("sub", "sub/a"), "a");
        assert_eq!(tree_relative("sub", "subx/a"), "subx/a");
    }

    #[test]
    fn stat_found_keeps_order_and_drops_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        // Enough files for the parallel path, and a few that are gone.
        let total = PARALLEL_MIN_STATS + 300;
        let mut paths = Vec::new();
        for i in 0..total {
            let abs = dir.path().join(format!("f{i:05}"));
            if i % 97 != 0 {
                fs::write(&abs, vec![b'x'; i % 7]).unwrap();
            }
            paths.push((format!("f{i:05}"), abs));
        }
        for input in [paths.clone(), paths[..10].to_vec()] {
            let expected: Vec<(String, u64)> = input
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 97 != 0)
                .map(|(i, (path, _))| (path.clone(), (i % 7) as u64))
                .collect();
            let found: Vec<(String, u64)> = stat_found(input)
                .unwrap()
                .into_iter()
                .map(|f| (f.path, f.size))
                .collect();
            assert_eq!(found, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn stat_found_does_not_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("target"), b"twelve bytes").unwrap();
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", dir.path().join("dangling")).unwrap();
        let found = stat_found(
            ["link", "dangling", "target"]
                .map(|n| (n.to_string(), dir.path().join(n)))
                .to_vec(),
        )
        .unwrap();
        let seen: Vec<(&str, bool, u64)> = found
            .iter()
            .map(|f| (f.path.as_str(), f.symlink, f.size))
            .collect();
        assert_eq!(
            seen,
            [
                ("link", true, 6),
                ("dangling", true, 7),
                ("target", false, 12)
            ]
        );
    }

    #[test]
    fn sorted_entries_are_in_name_order() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b", "a.txt", "a", "Z", "a-1", "10", "9"] {
            fs::write(dir.path().join(name), b"").unwrap();
        }
        let names: Vec<String> = sorted_entries(dir.path())
            .unwrap()
            .into_iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["10", "9", "Z", "a", "a-1", "a.txt", "b"]);
        assert!(sorted_entries(&dir.path().join("gone")).unwrap().is_empty());
    }

    #[test]
    fn fresh_respects_racy_window() {
        let h = hash_bytes(b"x");
        let mut index = Index {
            version: INDEX_VERSION,
            saved_at_ns: 10 * RACY_WINDOW_NS,
            entries: BTreeMap::new(),
            unchanged: false,
        };
        index.entries.insert(
            "old".into(),
            IndexEntry {
                size: 1,
                mtime_ns: RACY_WINDOW_NS,
                hash: h,
                executable: false,
                chunked: false,
                symlink: false,
            },
        );
        index.entries.insert(
            "racy".into(),
            IndexEntry {
                size: 1,
                mtime_ns: 9 * RACY_WINDOW_NS + 1,
                hash: h,
                executable: false,
                chunked: false,
                symlink: false,
            },
        );
        assert!(index.fresh("old", 1, RACY_WINDOW_NS, false).is_some());
        assert!(
            index.fresh("old", 2, RACY_WINDOW_NS, false).is_none(),
            "size changed"
        );
        assert!(
            index.fresh("old", 1, RACY_WINDOW_NS + 1, false).is_none(),
            "mtime changed"
        );
        assert!(
            index.fresh("old", 1, RACY_WINDOW_NS, true).is_none(),
            "a file became a link"
        );
        assert!(index
            .fresh("racy", 1, 9 * RACY_WINDOW_NS + 1, false)
            .is_none());
        assert!(index.fresh("missing", 1, 0, false).is_none());
    }
}
