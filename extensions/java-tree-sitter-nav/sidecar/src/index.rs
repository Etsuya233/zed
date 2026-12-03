use crate::java::{self, Type};
use notify::Watcher;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};
use walkdir::WalkDir;

const SCHEMA: u32 = 2;
pub const MAX_SOURCE: u64 = 512 * 1024;
const MAX_CACHE: u64 = 48 * 1024 * 1024;
const MAX_ENTRIES: usize = 200_000;
const MAX_FILES: usize = 25_000;
const MAX_SYMBOLS: usize = 200_000;
const MAX_WATCHES: usize = 8192;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Stamp {
    bytes: u64,
    modified: u128,
    changed: Option<(i64, i64)>,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SOURCE {
        return None;
    }
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        Some((metadata.ctime(), metadata.ctime_nsec()))
    };
    #[cfg(not(unix))]
    let changed = None;
    Some(Stamp {
        bytes: metadata.len(),
        modified: metadata
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
        changed,
    })
}

pub fn read_source(path: &Path) -> Option<String> {
    let metadata = stamp(path)?;
    let mut source = String::with_capacity(metadata.bytes as usize);
    fs::File::open(path)
        .ok()?
        .take(MAX_SOURCE + 1)
        .read_to_string(&mut source)
        .ok()?;
    (source.len() as u64 <= MAX_SOURCE).then_some(source)
}

#[derive(Serialize, Deserialize)]
pub struct Entry {
    stamp: Stamp,
    pub types: Vec<Type>,
}

#[derive(Serialize, Deserialize)]
struct Cache {
    schema: u32,
    root: PathBuf,
    files: BTreeMap<PathBuf, Arc<Entry>>,
}

#[derive(Default)]
pub struct Snapshot {
    files: BTreeMap<PathBuf, Arc<Entry>>,
    pub names: HashMap<String, Vec<PathBuf>>,
    pub ready: bool,
}

impl Snapshot {
    pub fn types(&self, root: &Path, path: &Path) -> Option<&[Type]> {
        let entry = self.files.get(path)?;
        (stamp(&root.join(path))? == entry.stamp).then_some(&entry.types)
    }
}

pub struct Index {
    pub root: PathBuf,
    pub view: Arc<RwLock<Arc<Snapshot>>>,
    dirty: Arc<Mutex<Dirty>>,
    scanning: Arc<AtomicBool>,
    wake: mpsc::SyncSender<()>,
}

#[derive(Default)]
struct Dirty {
    paths: HashSet<PathBuf>,
    all: bool,
}

impl Index {
    pub fn start(root: PathBuf, excluded: Vec<PathBuf>) -> Self {
        let view = Arc::new(RwLock::new(Arc::new(Snapshot::default())));
        let dirty = Arc::new(Mutex::new(Dirty::default()));
        let (wake, requests) = mpsc::sync_channel(1);
        let worker_root = root.clone();
        let worker_view = view.clone();
        let worker_dirty = dirty.clone();
        let scanning = Arc::new(AtomicBool::new(true));
        let worker_scanning = scanning.clone();
        let _thread = thread::spawn(move || {
            worker(
                worker_root,
                excluded,
                worker_view,
                worker_dirty,
                worker_scanning,
                requests,
            )
        });
        Self {
            root,
            view,
            dirty,
            scanning,
            wake,
        }
    }

    pub fn refresh(&self, path: PathBuf) {
        mark(&self.dirty, [path]);
        match self.wake.try_send(()) {
            Ok(())
            | Err(mpsc::TrySendError::Full(()))
            | Err(mpsc::TrySendError::Disconnected(())) => {}
        }
    }

    pub fn pending(&self) -> bool {
        let dirty = self.dirty.lock().expect("dirty index lock");
        self.scanning.load(Ordering::Acquire) || dirty.all || !dirty.paths.is_empty()
    }
}

fn mark(dirty: &Mutex<Dirty>, paths: impl IntoIterator<Item = PathBuf>) {
    let mut dirty = dirty.lock().expect("dirty index lock");
    for path in paths {
        if dirty.paths.len() >= 2048 {
            dirty.all = true;
            dirty.paths.clear();
            break;
        }
        dirty.paths.insert(path);
    }
}

fn cache_path(root: &Path) -> Option<PathBuf> {
    let dir = std::env::var_os("JAVA_TREE_NAV_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(dirs::cache_dir)?
        .join("java-tree-sitter-nav");
    if !dir.is_absolute() {
        return None;
    }
    let existing = dir.ancestors().find(|part| part.exists())?;
    let real = existing
        .canonicalize()
        .ok()?
        .join(dir.strip_prefix(existing).ok()?);
    let path = real.join(format!(
        "{:x}.json",
        Sha256::digest(root.as_os_str().as_encoded_bytes())
    ));
    (!path.starts_with(root)).then_some(path)
}

fn cached(path: &Path, root: &Path) -> Option<BTreeMap<PathBuf, Arc<Entry>>> {
    let file = fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_CACHE {
        return None;
    }
    let cache: Cache = serde_json::from_reader(BufReader::new(file)).ok()?;
    if cache.schema != SCHEMA
        || cache.root != root
        || cache.files.len() > MAX_FILES
        || cache.files.keys().any(|path| {
            path.components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        })
    {
        return None;
    }
    Some(cache.files)
}

fn persist(path: &Path, root: &Path, files: &BTreeMap<PathBuf, Arc<Entry>>) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::create_dir_all(path.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    let mut writer = BufWriter::new(fs::File::create(&temp)?);
    #[derive(Serialize)]
    struct Borrowed<'a> {
        schema: u32,
        root: &'a Path,
        files: &'a BTreeMap<PathBuf, Arc<Entry>>,
    }
    serde_json::to_writer(
        &mut writer,
        &Borrowed {
            schema: SCHEMA,
            root,
            files,
        },
    )?;
    writer.flush()?;
    drop(writer);
    if fs::metadata(&temp)?.len() > MAX_CACHE {
        return fs::remove_file(temp);
    }
    fs::rename(temp, path)
}

fn allowed(entry: &walkdir::DirEntry) -> bool {
    entry.depth() == 0
        || !entry.file_type().is_dir()
        || !matches!(
            entry.file_name().to_str(),
            Some(
                ".git"
                    | ".gradle"
                    | ".idea"
                    | ".mvn"
                    | "node_modules"
                    | "target"
                    | "build"
                    | "out"
                    | "vendor"
            )
        )
}

fn worker(
    root: PathBuf,
    excluded: Vec<PathBuf>,
    view: Arc<RwLock<Arc<Snapshot>>>,
    dirty: Arc<Mutex<Dirty>>,
    scanning: Arc<AtomicBool>,
    requests: mpsc::Receiver<()>,
) {
    let cache = cache_path(&root);
    let loaded = cache.as_ref().and_then(|path| cached(path, &root));
    eprintln!(
        "Java Tree-sitter index cache: {}",
        if loaded.is_some() { "hit" } else { "miss" }
    );
    let mut files = loaded.unwrap_or_default();
    let watcher_dirty = dirty.clone();
    let mut watcher =
        notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event) if !matches!(event.kind, notify::EventKind::Access(_)) => mark(
                &watcher_dirty,
                event.paths.into_iter().filter(|path| {
                    path.is_dir() || path.extension().is_none_or(|ext| ext == "java")
                }),
            ),
            Err(_) => watcher_dirty.lock().expect("dirty index lock").all = true,
            _ => {}
        })
        .ok();
    let mut watched = HashSet::new();
    let mut parser = java::parser();
    let mut first = true;
    loop {
        let changes = {
            let mut changes = dirty.lock().expect("dirty index lock");
            scanning.store(
                first || changes.all || !changes.paths.is_empty(),
                Ordering::Release,
            );
            std::mem::take(&mut *changes)
        };
        let mut directories = HashSet::new();
        let mut next = Snapshot {
            ready: true,
            ..Snapshot::default()
        };
        let mut count = 0usize;
        let mut symbols = 0usize;
        let mut changed = false;
        for entry in WalkDir::new(&root)
            .max_depth(40)
            .max_open(16)
            .into_iter()
            .filter_entry(|entry| {
                allowed(entry) && !excluded.iter().any(|other| other == entry.path())
            })
            .take(MAX_ENTRIES)
            .filter_map(Result::ok)
        {
            let path = entry.path();
            if entry.file_type().is_dir() && directories.len() < MAX_WATCHES {
                directories.insert(path.to_owned());
            }

            if !entry.file_type().is_file() || path.extension().is_none_or(|ext| ext != "java") {
                continue;
            }
            count += 1;
            if count > MAX_FILES {
                break;
            }
            let Some(stamp) = stamp(path) else { continue };
            let Ok(relative) = path.strip_prefix(&root) else {
                continue;
            };
            let touched = changes.all
                || path
                    .ancestors()
                    .any(|ancestor| changes.paths.contains(ancestor));
            let item = if let Some(existing) = files
                .get(relative)
                .filter(|entry| !touched && entry.stamp == stamp)
            {
                existing.clone()
            } else {
                let Some(source) = read_source(path) else {
                    continue;
                };
                let Some(tree) = java::parse(&mut parser, &source) else {
                    continue;
                };
                let node = tree.root_node();
                changed = true;
                Arc::new(Entry {
                    stamp,
                    types: java::types(&source, node, &java::header(&source, node)),
                })
            };
            symbols += item
                .types
                .iter()
                .map(|ty| 1 + ty.methods.len())
                .sum::<usize>();
            if symbols > MAX_SYMBOLS {
                break;
            }
            for ty in &item.types {
                next.names
                    .entry(ty.qualified.clone())
                    .or_default()
                    .push(relative.to_owned());
            }
            next.files.insert(relative.to_owned(), item);
        }
        changed |= next.files.len() != files.len() || next.files.keys().ne(files.keys());
        files = next.files.clone();
        if let Some(watcher) = watcher.as_mut() {
            for dir in watched.difference(&directories) {
                if let Err(error) = watcher.unwatch(dir) {
                    eprintln!("File watch removal failed: {error}");
                }
            }
            let mut usable = watched
                .intersection(&directories)
                .cloned()
                .collect::<HashSet<_>>();
            for dir in directories.difference(&watched) {
                match watcher.watch(dir, notify::RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        usable.insert(dir.clone());
                    }
                    Err(error) => {
                        eprintln!("File watcher capacity reached, using periodic refresh: {error}");
                        break;
                    }
                }
            }
            watched = usable;
        }
        if first || changed {
            if first {
                eprintln!("Java Tree-sitter index ready: {} files", files.len());
            }
            *view.write().expect("snapshot lock") = Arc::new(next);
        }
        first = false;
        scanning.store(false, Ordering::Release);
        if changed {
            if let Some(path) = &cache {
                if let Err(error) = persist(path, &root, &files) {
                    eprintln!("Cache write failed: {error}");
                }
            }
        }
        for _ in 0..60 {
            match requests.recv_timeout(Duration::from_millis(500)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let changes = dirty.lock().expect("dirty index lock");
                    if changes.all || !changes.paths.is_empty() {
                        break;
                    }
                }
            }
        }
    }
}
