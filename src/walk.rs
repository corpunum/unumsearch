// SPDX-License-Identifier: Apache-2.0
//! The corpus: which files under a directory are searchable.
//!
//! Built on the `ignore` crate (ripgrep's own walker), so .gitignore/.ignore
//! handling, hidden-file rules and size limits mean exactly what they mean to
//! ripgrep. Excludes are applied on top as gitignore-syntax patterns.

use crate::config::Config;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkBuilder;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

#[derive(Clone, Debug)]
pub struct FileEntry {
    /// Path relative to the walk root, '/'-separated.
    pub rel: String,
    pub size: u64,
    /// Change stamp: the later of the modification and (Unix) status-change
    /// times. Tools that put an old mtime back (`cp -p`, `touch -d`, archive
    /// extraction) still move the ctime, so a rewritten file never keeps its
    /// stamp.
    pub mtime_ns: i64,
}

/// Compile the exclude matcher anchored at `root` (patterns with a slash are
/// relative to it), without the cache.
pub fn exclude_matcher_uncached(cfg: &Config, root: &Path) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    for line in cfg.exclude_lines() {
        let _ = b.add_line(None, &line);
    }
    b.build().unwrap_or_else(|_| Gitignore::empty())
}

/// The exclude matcher for one unit root. The compiled pattern set is
/// shared by every root (it does not depend on the root: the `ignore` crate
/// uses a gitignore's root only to strip it off the path before matching);
/// each matcher just remembers its own root, strips it itself and hands the
/// relative path to the shared set, which is exactly what a matcher built
/// for that root would have done.
#[derive(Clone)]
pub struct ExcludeMatcher {
    set: Arc<Gitignore>,
    root: PathBuf,
}

impl ExcludeMatcher {
    /// Is `path` (a path outside the root is matched as given, as before) ignored?
    /// Same answer as `Gitignore::matched(..).is_ignore()` on a matcher
    /// built with [`exclude_matcher_uncached`] for this root.
    pub fn matched_ignore(&self, path: &Path, is_dir: bool) -> bool {
        match path.strip_prefix(&self.root) {
            Ok(rel) => self.set.matched(rel, is_dir).is_ignore(),
            // Outside the root a root-anchored matcher left the path as it
            // was; the shared set (anchored at ".") does the same.
            Err(_) => self.set.matched(path, is_dir).is_ignore(),
        }
    }

    /// Like [`ExcludeMatcher::matched_ignore`], also checking every parent
    /// below the root.
    pub fn matched_or_parent_ignore(&self, path: &Path, is_dir: bool) -> bool {
        match path.strip_prefix(&self.root) {
            Ok(rel) => self
                .set
                .matched_path_or_any_parents(rel, is_dir)
                .is_ignore(),
            // The `ignore` crate asserts on this in debug builds; callers
            // guard with `starts_with`, so say "not excluded".
            Err(_) => false,
        }
    }
}

type SharedSet = Mutex<Option<(Vec<String>, Arc<Gitignore>)>>;

/// Exclude matcher anchored at `root`. The pattern set is compiled once and
/// shared; it is recompiled only if the exclude lines change.
pub fn exclude_matcher(cfg: &Config, root: &Path) -> ExcludeMatcher {
    static SET: OnceLock<SharedSet> = OnceLock::new();
    let lines = cfg.exclude_lines();
    let mut g = SET
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let set = match &*g {
        Some((l, s)) if *l == lines => s.clone(),
        _ => {
            let s = Arc::new(exclude_matcher_uncached(cfg, Path::new(".")));
            *g = Some((lines, s.clone()));
            s
        }
    };
    ExcludeMatcher {
        set,
        root: root.to_path_buf(),
    }
}

/// Is `path` (absolute, under `root`) excluded by configuration? Checks the
/// path and every parent below root, as a walk would have pruned them.
pub fn is_excluded(m: &ExcludeMatcher, root: &Path, path: &Path, is_dir: bool) -> bool {
    if !path.starts_with(root) {
        return false;
    }
    m.matched_or_parent_ignore(path, is_dir)
}

pub fn rel_string(root: &Path, p: &Path) -> Option<String> {
    let rel = p.strip_prefix(root).ok()?;
    let mut s = String::new();
    for (i, c) in rel.components().enumerate() {
        if i > 0 {
            s.push('/');
        }
        s.push_str(&c.as_os_str().to_string_lossy());
    }
    Some(s)
}

pub fn mtime_ns(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// The change stamp of [`FileEntry::mtime_ns`].
pub fn stamp_ns(md: &std::fs::Metadata) -> i64 {
    let m = mtime_ns(md);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let c = md
            .ctime()
            .saturating_mul(1_000_000_000)
            .saturating_add(md.ctime_nsec());
        m.max(c)
    }
    #[cfg(not(unix))]
    {
        m
    }
}

/// List the corpus under `root`, sorted by relative path.
pub fn list(cfg: &Config, root: &Path) -> Vec<FileEntry> {
    list_depth(cfg, root, None)
}

/// [`list`], descending at most `max_depth` levels (`Some(1)`: only the
/// files directly inside `root`).
pub fn list_depth(cfg: &Config, root: &Path, max_depth: Option<usize>) -> Vec<FileEntry> {
    list_full(cfg, root, max_depth, false).0
}

/// [`list_depth`], plus (when `with_dirs`) every directory the walk entered,
/// `root` included, unsorted. A watcher needs those: a directory that holds
/// no corpus file yet is still where the next one may appear.
pub fn list_full(
    cfg: &Config,
    root: &Path,
    max_depth: Option<usize>,
    with_dirs: bool,
) -> (Vec<FileEntry>, Vec<PathBuf>) {
    list_full_hinted(cfg, root, max_depth, with_dirs, None)
}

/// Units whose previous listing held fewer files than this are walked on the
/// calling thread: starting walker threads costs more than the walk itself.
pub const SERIAL_BELOW: usize = 2000;

/// [`list_full`] with a hint: the file count of the unit's previous listing.
/// A small previous listing (`< SERIAL_BELOW`) selects the serial walker;
/// the result is the same either way.
pub fn list_full_hinted(
    cfg: &Config,
    root: &Path,
    max_depth: Option<usize>,
    with_dirs: bool,
    prev_files: Option<usize>,
) -> (Vec<FileEntry>, Vec<PathBuf>) {
    list_impl(
        cfg,
        root,
        max_depth,
        with_dirs,
        prev_files.is_some_and(|n| n < SERIAL_BELOW),
    )
}

fn list_impl(
    cfg: &Config,
    root: &Path,
    max_depth: Option<usize>,
    with_dirs: bool,
    serial: bool,
) -> (Vec<FileEntry>, Vec<PathBuf>) {
    let excl = exclude_matcher(cfg, root);
    let mut wb = WalkBuilder::new(root);
    wb.max_depth(max_depth);
    wb.hidden(!cfg.hidden)
        .git_ignore(cfg.gitignore_for(root))
        .git_global(cfg.gitignore_for(root))
        .git_exclude(cfg.gitignore_for(root))
        .ignore(cfg.gitignore_for(root))
        .parents(cfg.gitignore_for(root))
        .follow_links(false)
        .max_filesize(Some(cfg.max_file_size))
        .threads(cfg.thread_count().min(4));
    let root_owned: PathBuf = root.to_path_buf();
    let file_excl = excl.clone();
    wb.filter_entry(move |e| {
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        // The walk prunes top-down, so the entry itself is all we must check.
        e.path() == root_owned || !excl.matched_ignore(e.path(), is_dir)
    });
    let visit = |e: &ignore::DirEntry| -> (Option<FileEntry>, Option<PathBuf>) {
        if with_dirs && e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            (None, Some(e.path().to_path_buf()))
        } else if e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            let fe = e.metadata().ok().and_then(|md| {
                rel_string(root, e.path()).map(|rel| FileEntry {
                    rel,
                    size: md.len(),
                    mtime_ns: stamp_ns(&md),
                })
            });
            (fe, None)
        } else {
            (None, None)
        }
    };
    let (mut v, d) = if serial {
        let (mut v, mut d) = (Vec::new(), Vec::new());
        for e in wb.build().flatten() {
            // The serial walker skips `filter_entry` for a file once the size
            // cap passes it (ignore's `Walk::skip_entry` returns early), so
            // the excludes (secrets among them) are applied here again.
            if e.file_type().is_some_and(|t| !t.is_dir())
                && e.depth() > 0
                && file_excl.matched_ignore(e.path(), false)
            {
                continue;
            }
            let (f, p) = visit(&e);
            v.extend(f);
            d.extend(p);
        }
        (v, d)
    } else {
        let out: Mutex<Vec<FileEntry>> = Mutex::new(Vec::new());
        let dirs: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        wb.build_parallel().run(|| {
            let (out, dirs, visit) = (&out, &dirs, &visit);
            Box::new(move |res| {
                if let Ok(e) = res {
                    let (f, p) = visit(&e);
                    if let Some(f) = f {
                        out.lock().unwrap().push(f);
                    }
                    if let Some(p) = p {
                        dirs.lock().unwrap().push(p);
                    }
                }
                ignore::WalkState::Continue
            })
        });
        (out.into_inner().unwrap(), dirs.into_inner().unwrap())
    };
    v.sort_by(|a, b| a.rel.cmp(&b.rel));
    (v, d)
}

/// Test/bench hook: [`list_full`] forced onto the serial (`true`) or the
/// parallel (`false`) walker.
#[doc(hidden)]
pub fn list_full_forced(
    cfg: &Config,
    root: &Path,
    max_depth: Option<usize>,
    with_dirs: bool,
    serial: bool,
) -> (Vec<FileEntry>, Vec<PathBuf>) {
    list_impl(cfg, root, max_depth, with_dirs, serial)
}

/// Does the corpus walk of `unit` reach `target` (a path below `unit`)? It
/// does unless `target` or a directory between them is pruned by the walk's
/// rules: ignore files, hidden-file rules, excludes (secrets included),
/// symlinks (never followed) or, for a file, the size cap. Only the
/// directories on the way to `target` are read.
pub fn reaches(cfg: &Config, unit: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(unit) else {
        return false;
    };
    let depth = rel.components().count();
    if depth == 0 {
        return true;
    }
    let excl = exclude_matcher(cfg, unit);
    let mut wb = WalkBuilder::new(unit);
    wb.max_depth(Some(depth))
        .hidden(!cfg.hidden)
        .git_ignore(cfg.gitignore_for(unit))
        .git_global(cfg.gitignore_for(unit))
        .git_exclude(cfg.gitignore_for(unit))
        .ignore(cfg.gitignore_for(unit))
        .parents(cfg.gitignore_for(unit))
        .follow_links(false);
    let (unit_owned, target_owned) = (unit.to_path_buf(), target.to_path_buf());
    // Same pruning as `list`, restricted to the path towards `target`.
    wb.filter_entry(move |e| {
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        e.path() == unit_owned
            || (target_owned.starts_with(e.path()) && !excl.matched_ignore(e.path(), is_dir))
    });
    for e in wb.build().flatten() {
        if e.path() == target {
            // A directory is walked; a file is indexed within the size cap; a
            // symlink (or anything else) never is.
            return match e.file_type() {
                Some(t) if t.is_dir() => true,
                Some(t) if t.is_file() => e.metadata().is_ok_and(|m| m.len() <= cfg.max_file_size),
                _ => false,
            };
        }
    }
    false
}

/// Directories directly inside the split root `root` that its corpus walk
/// would descend into but that are not units of their own (hidden names):
/// a split root's index does not cover them.
pub fn non_unit_children(cfg: &Config, root: &Path) -> Vec<String> {
    let excl = exclude_matcher(cfg, root);
    let mut wb = WalkBuilder::new(root);
    wb.max_depth(Some(1))
        .hidden(!cfg.hidden)
        .git_ignore(cfg.gitignore_for(root))
        .git_global(cfg.gitignore_for(root))
        .git_exclude(cfg.gitignore_for(root))
        .ignore(cfg.gitignore_for(root))
        .parents(cfg.gitignore_for(root))
        .follow_links(false);
    let root_owned = root.to_path_buf();
    wb.filter_entry(move |e| {
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        e.path() == root_owned || (is_dir && !excl.matched_ignore(e.path(), true))
    });
    let mut out: Vec<String> = wb
        .build()
        .flatten()
        .filter(|e| e.depth() == 1 && e.file_type().is_some_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// FNV-1a over the listing: changes when any path, size or mtime changes.
pub fn fingerprint(files: &[FileEntry]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mut feed = |b: &[u8]| {
        for x in b {
            h ^= *x as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    };
    for f in files {
        feed(f.rel.as_bytes());
        feed(&[0]);
        feed(&f.size.to_le_bytes());
        feed(&f.mtime_ns.to_le_bytes());
    }
    h
}

/// Names of the entries directly inside `dir` (a directory under `unit`) that
/// belong to the corpus: files that `list` would return, and directories it
/// would descend into. Used to decide whether a filesystem event matters
/// without re-walking the unit.
pub fn corpus_entries(cfg: &Config, unit: &Path, dir: &Path) -> std::collections::HashSet<String> {
    let excl = exclude_matcher(cfg, unit);
    let mut wb = WalkBuilder::new(dir);
    wb.hidden(!cfg.hidden)
        .git_ignore(cfg.gitignore_for(dir))
        .git_global(cfg.gitignore_for(dir))
        .git_exclude(cfg.gitignore_for(dir))
        .ignore(cfg.gitignore_for(dir))
        .parents(cfg.gitignore_for(dir))
        .follow_links(false)
        .max_filesize(Some(cfg.max_file_size))
        .max_depth(Some(1));
    let dir_owned = dir.to_path_buf();
    let unit_owned = unit.to_path_buf();
    let filter_excl = excl.clone();
    wb.filter_entry(move |e| {
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        e.path() == dir_owned || !is_excluded(&filter_excl, &unit_owned, e.path(), is_dir)
    });
    let mut out = std::collections::HashSet::new();
    for e in wb.build().flatten() {
        // Check the excludes again on every entry: `filter_entry` alone let
        // excluded files at `max_depth` through, and this listing decides
        // which changed files are searched before the next rebuild (secrets
        // must never be among them).
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if e.depth() == 1 && !is_excluded(&excl, unit, e.path(), is_dir) {
            out.insert(e.file_name().to_string_lossy().into_owned());
        }
    }
    out
}
