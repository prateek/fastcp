use std::collections::{HashSet, VecDeque};
use std::env;
use std::ffi::{c_char, c_int, CString};
use std::fmt;
use std::fs;
use std::fs::{File, OpenOptions};
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

#[cfg(target_os = "linux")]
use std::ffi::c_ulong;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
struct Config {
    recursive: bool,
    preserve: bool,
    follow_symlinks: bool,
    workers: usize,
    buffer_size: usize,
    verbose: bool,
    dry_run: bool,
}

#[derive(Clone, Copy)]
enum TaskKind {
    File,
    Symlink,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[derive(Clone)]
struct CopyTask {
    kind: TaskKind,
    src: PathBuf,
    dst: PathBuf,
    mode: u32,
    atime: Timespec,
    mtime: Timespec,
    #[allow(dead_code)]
    size: u64,
}

#[derive(Clone)]
struct DirMeta {
    path: PathBuf,
    mode: u32,
    atime: Timespec,
    mtime: Timespec,
}

static PRINT_LOCK: Mutex<()> = Mutex::new(());
static ERR_LOCK: Mutex<()> = Mutex::new(());

struct ErrorState {
    had_error: AtomicBool,
}

impl ErrorState {
    fn new() -> Self {
        Self {
            had_error: AtomicBool::new(false),
        }
    }

    fn report(&self, msg: impl fmt::Display) {
        let _lock = ERR_LOCK.lock().unwrap();
        self.had_error.store(true, Ordering::SeqCst);
        eprintln!("fastcp: {msg}");
    }

    fn has_error(&self) -> bool {
        self.had_error.load(Ordering::SeqCst)
    }
}

struct TaskQueue {
    cap: usize,
    inner: Mutex<QueueInner>,
    not_empty: Condvar,
    not_full: Condvar,
}

struct QueueInner {
    buf: VecDeque<CopyTask>,
    closed: bool,
}

impl TaskQueue {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            inner: Mutex::new(QueueInner {
                buf: VecDeque::with_capacity(cap),
                closed: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
        }
    }

    fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.closed = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }

    fn put(&self, task: CopyTask) {
        let mut inner = self.inner.lock().unwrap();
        while inner.buf.len() >= self.cap && !inner.closed {
            inner = self.not_full.wait(inner).unwrap();
        }
        if inner.closed {
            return;
        }
        inner.buf.push_back(task);
        self.not_empty.notify_one();
    }

    fn get(&self) -> Option<CopyTask> {
        let mut inner = self.inner.lock().unwrap();
        while inner.buf.is_empty() && !inner.closed {
            inner = self.not_empty.wait(inner).unwrap();
        }
        if inner.buf.is_empty() && inner.closed {
            return None;
        }
        let task = inner.buf.pop_front();
        self.not_full.notify_one();
        task
    }
}

fn stdout_log(cfg: &Config, msg: &str) {
    if !(cfg.verbose || cfg.dry_run) {
        return;
    }
    let _lock = PRINT_LOCK.lock().unwrap();
    let _ = io::stdout().write_all(msg.as_bytes());
}

fn usage() {
    let default_workers = default_worker_count();
    eprintln!("Usage: fastcp [options] <source>... <dest>\n");
    eprintln!("Options:");
    eprintln!("  -r, -R   copy directories recursively");
    eprintln!("  -j N     number of parallel workers (default {default_workers})");
    eprintln!("  -b SIZE  buffer size per worker (default 4MiB)");
    eprintln!("  -p       preserve mode and timestamps");
    eprintln!("  -L       follow symlinks (copy targets)");
    eprintln!("  -v       verbose output");
    eprintln!("  -n       dry run (show actions)");
    eprintln!("  -version print version");
    eprintln!("  -h, -help show this help");
}

#[derive(Debug)]
enum ParseError {
    HelpRequested,
    VersionRequested,
    InvalidUsage,
}

fn main() {
    let argv: Vec<String> = env::args().skip(1).collect();
    let (cfg, args) = match parse_flags(&argv) {
        Ok(v) => v,
        Err(ParseError::HelpRequested) => std::process::exit(0),
        Err(ParseError::VersionRequested) => std::process::exit(0),
        Err(ParseError::InvalidUsage) => std::process::exit(2),
    };

    if args.len() < 2 {
        usage();
        std::process::exit(2);
    }

    let sources = &args[..args.len() - 1];
    let dest = &args[args.len() - 1];
    let ok = execute(cfg, sources, dest);
    std::process::exit(if ok { 0 } else { 1 });
}

fn parse_flags(argv: &[String]) -> Result<(Config, Vec<PathBuf>), ParseError> {
    let mut cfg = Config {
        recursive: false,
        preserve: false,
        follow_symlinks: false,
        workers: default_worker_count(),
        buffer_size: 4 * 1024 * 1024,
        verbose: false,
        dry_run: false,
    };

    let mut args: Vec<PathBuf> = Vec::new();
    let mut i = 0usize;
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;

        if arg == "--" {
            while i < argv.len() {
                args.push(PathBuf::from(&argv[i]));
                i += 1;
            }
            break;
        }

        if !arg.starts_with('-') || arg == "-" {
            args.push(PathBuf::from(arg));
            continue;
        }

        if arg == "-h" || arg == "-help" || arg == "--help" {
            usage();
            return Err(ParseError::HelpRequested);
        }

        if matches_bool_flag(arg, &["-r", "-R"], &mut cfg.recursive)? {
            continue;
        }
        if matches_bool_flag(arg, &["-p"], &mut cfg.preserve)? {
            continue;
        }
        if matches_bool_flag(arg, &["-L"], &mut cfg.follow_symlinks)? {
            continue;
        }
        if matches_bool_flag(arg, &["-v"], &mut cfg.verbose)? {
            continue;
        }
        if matches_bool_flag(arg, &["-n"], &mut cfg.dry_run)? {
            continue;
        }

        if arg == "-version" || arg == "--version" {
            println!("{VERSION}");
            return Err(ParseError::VersionRequested);
        }
        if let Some(val) = arg.strip_prefix("-version=") {
            if parse_bool(val, "-version")? {
                println!("{VERSION}");
                return Err(ParseError::VersionRequested);
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("--version=") {
            if parse_bool(val, "--version")? {
                println!("{VERSION}");
                return Err(ParseError::VersionRequested);
            }
            continue;
        }

        if let Some(val) = parse_value_flag(arg, "-j", argv, &mut i) {
            cfg.workers = parse_usize(&val, "-j")?;
            continue;
        }
        if let Some(val) = parse_value_flag(arg, "-b", argv, &mut i) {
            cfg.buffer_size = parse_bytes(&val).map_err(|_| {
                eprintln!("fastcp: invalid buffer size: {val}");
                ParseError::InvalidUsage
            })?;
            continue;
        }

        eprintln!("fastcp: unknown flag: {arg}");
        return Err(ParseError::InvalidUsage);
    }

    if cfg.workers == 0 {
        eprintln!("fastcp: workers must be > 0");
        return Err(ParseError::InvalidUsage);
    }
    if cfg.buffer_size == 0 {
        eprintln!("fastcp: buffer size must be > 0");
        return Err(ParseError::InvalidUsage);
    }
    Ok((cfg, args))
}

fn matches_bool_flag(arg: &str, names: &[&str], dst: &mut bool) -> Result<bool, ParseError> {
    for name in names {
        if arg == *name {
            *dst = true;
            return Ok(true);
        }
        if let Some(rest) = arg.strip_prefix(name) {
            if let Some(val) = rest.strip_prefix('=') {
                if val.is_empty() {
                    eprintln!("fastcp: missing value for {name}");
                    return Err(ParseError::InvalidUsage);
                }
                *dst = parse_bool(val, name)?;
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn parse_bool(value: &str, name: &str) -> Result<bool, ParseError> {
    let v = value.trim();
    if matches!(
        v.to_ascii_lowercase().as_str(),
        "1" | "t" | "true" | "y" | "yes" | "on"
    ) {
        return Ok(true);
    }
    if matches!(
        v.to_ascii_lowercase().as_str(),
        "0" | "f" | "false" | "n" | "no" | "off"
    ) {
        return Ok(false);
    }
    eprintln!("fastcp: invalid value for {name}: {value}");
    Err(ParseError::InvalidUsage)
}

fn parse_value_flag(arg: &str, name: &str, argv: &[String], i: &mut usize) -> Option<String> {
    if arg == name {
        if *i >= argv.len() {
            eprintln!("fastcp: missing value for {name}");
            std::process::exit(2);
        }
        let v = argv[*i].clone();
        *i += 1;
        return Some(v);
    }
    if let Some(rest) = arg.strip_prefix(name) {
        if let Some(val) = rest.strip_prefix('=') {
            if val.is_empty() {
                eprintln!("fastcp: missing value for {name}");
                std::process::exit(2);
            }
            return Some(val.to_string());
        }
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    None
}

fn parse_usize(value: &str, name: &str) -> Result<usize, ParseError> {
    match value.trim().parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => {
            eprintln!("fastcp: invalid value for {name}: {value}");
            Err(ParseError::InvalidUsage)
        }
    }
}

fn parse_bytes(input: &str) -> Result<usize, ()> {
    let mut s = input.trim().to_string();
    if s.is_empty() {
        return Err(());
    }

    let mut multiplier: usize = 1;
    let upper = s.to_ascii_uppercase();
    let suffixes: &[(&str, usize)] = &[
        ("KIB", 1024),
        ("KB", 1024),
        ("K", 1024),
        ("MIB", 1024 * 1024),
        ("MB", 1024 * 1024),
        ("M", 1024 * 1024),
        ("GIB", 1024 * 1024 * 1024),
        ("GB", 1024 * 1024 * 1024),
        ("G", 1024 * 1024 * 1024),
    ];
    for (suf, mul) in suffixes {
        if upper.ends_with(suf) {
            multiplier = *mul;
            s = s[..s.len() - suf.len()].trim().to_string();
            break;
        }
    }
    if s.is_empty() {
        return Err(());
    }

    let n: usize = s.parse().map_err(|_| ())?;
    if n == 0 {
        return Err(());
    }
    n.checked_mul(multiplier).ok_or(())
}

fn default_worker_count() -> usize {
    let ncpu = thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let workers = ncpu * 2;
    workers.clamp(4, 32)
}

fn execute(cfg: Config, sources: &[PathBuf], dest: &Path) -> bool {
    let err = Arc::new(ErrorState::new());

    let (dest_exists, dest_is_dir) = match fs::metadata(dest) {
        Ok(m) => (true, m.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (false, false),
        Err(e) => {
            err.report(format!("stat {}: {e}", dest.display()));
            return false;
        }
    };

    if sources.len() > 1 && (!dest_exists || !dest_is_dir) {
        err.report("destination must be an existing directory when copying multiple sources");
        return false;
    }

    if let Some(ok) = try_simple_copy(&cfg, sources, dest, dest_exists, dest_is_dir, &err) {
        return ok;
    }

    let tasks = Arc::new(TaskQueue::new(1024));

    let mut handles = Vec::with_capacity(cfg.workers);
    for _ in 0..cfg.workers {
        let cfg2 = cfg.clone();
        let q = tasks.clone();
        let e = err.clone();
        handles.push(thread::spawn(move || worker_main(cfg2, q, e)));
    }

    let mut walker = Walker::new(cfg.clone(), tasks.clone(), err.clone());

    for src in sources {
        let lmeta = match fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(e) => {
                walker.err.report(format!("{}: {e}", src.display()));
                continue;
            }
        };

        let dst_owned = dest_is_dir || sources.len() > 1;
        let dst = if dst_owned {
            match src.file_name() {
                Some(name) => dest.join(name),
                None => {
                    walker
                        .err
                        .report(format!("failed to build destination path for {}", src.display()));
                    continue;
                }
            }
        } else {
            dest.to_path_buf()
        };

        let is_src_dir = lmeta.is_dir();
        if is_src_dir {
            if !ensure_no_subdir_cycle(src, &dst, &walker.err) {
                continue;
            }
        } else if !lmeta.file_type().is_symlink() {
            if dest_exists && !dest_is_dir && sources.len() == 1 {
                if same_file(src, &dst).unwrap_or(false) {
                    walker
                        .err
                        .report(format!("{} and {} are the same file", src.display(), dst.display()));
                    continue;
                }
            }
        } else if cfg.follow_symlinks {
            if let Ok(tmeta) = fs::metadata(src) {
                if tmeta.is_dir() {
                    if !ensure_no_subdir_cycle(src, &dst, &walker.err) {
                        continue;
                    }
                }
            }
        }

        walker.copy_entry(src, &dst, lmeta);
    }

    tasks.close();
    for h in handles {
        let _ = h.join();
    }

    if cfg.preserve {
        apply_dir_meta(&cfg, &walker.dir_meta, &walker.err);
    }

    !err.has_error()
}

fn try_simple_copy(
    cfg: &Config,
    sources: &[PathBuf],
    dest: &Path,
    dest_exists: bool,
    dest_is_dir: bool,
    err: &Arc<ErrorState>,
) -> Option<bool> {
    let mut src_meta: Vec<(PathBuf, fs::Metadata, Option<fs::Metadata>)> = Vec::new();
    for src in sources {
        let lmeta = match fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(e) => {
                err.report(format!("{}: {e}", src.display()));
                return Some(false);
            }
        };

        if lmeta.is_dir() {
            if !cfg.recursive {
                err.report(format!("omitting directory {} (use -r)", src.display()));
                return Some(false);
            }
            return None;
        }

        if lmeta.file_type().is_symlink() && cfg.follow_symlinks {
            let meta = match fs::metadata(src) {
                Ok(m) => m,
                Err(e) => {
                    err.report(format!("stat {}: {e}", src.display()));
                    return Some(false);
                }
            };
            if meta.is_dir() {
                if !cfg.recursive {
                    err.report(format!("omitting directory {} (use -r)", src.display()));
                    return Some(false);
                }
                return None;
            }
            src_meta.push((src.clone(), lmeta, Some(meta)));
            continue;
        }

        src_meta.push((src.clone(), lmeta, None));
    }

    let mut buf = vec![0u8; cfg.buffer_size];
    for (src, lmeta, follow_meta) in src_meta {
        let dst_owned = dest_is_dir || sources.len() > 1;
        let dst = if dst_owned {
            match src.file_name() {
                Some(name) => dest.join(name),
                None => {
                    err.report(format!("failed to build destination path for {}", src.display()));
                    continue;
                }
            }
        } else {
            dest.to_path_buf()
        };

        if !lmeta.file_type().is_symlink() {
            if dest_exists && !dest_is_dir && sources.len() == 1 {
                if same_file(&src, &dst).unwrap_or(false) {
                    err.report(format!(
                        "{} and {} are the same file",
                        src.display(),
                        dst.display()
                    ));
                    continue;
                }
            }
        }

        if lmeta.file_type().is_symlink() && !cfg.follow_symlinks {
            copy_symlink_task(
                cfg,
                &CopyTask {
                    kind: TaskKind::Symlink,
                    src,
                    dst,
                    mode: 0,
                    atime: Timespec { tv_sec: 0, tv_nsec: 0 },
                    mtime: Timespec { tv_sec: 0, tv_nsec: 0 },
                    size: 0,
                },
                err,
            );
            continue;
        }

        let meta = follow_meta.unwrap_or(lmeta);
        if !meta.is_file() {
            err.report(format!("unsupported file type: {}", src.display()));
            continue;
        }
        let (atime, mtime) = times_from_meta(&meta);
        copy_file_task(
            cfg,
            &CopyTask {
                kind: TaskKind::File,
                src,
                dst,
                mode: copy_mode(meta.mode()),
                atime,
                mtime,
                size: meta.size(),
            },
            &mut buf,
            err,
        );
    }

    Some(!err.has_error())
}

struct Walker {
    cfg: Config,
    tasks: Arc<TaskQueue>,
    err: Arc<ErrorState>,
    dir_meta: Vec<DirMeta>,
    seen: HashSet<(u64, u64)>,
}

impl Walker {
    fn new(cfg: Config, tasks: Arc<TaskQueue>, err: Arc<ErrorState>) -> Self {
        Self {
            cfg: cfg.clone(),
            tasks,
            err,
            dir_meta: Vec::new(),
            seen: HashSet::new(),
        }
    }

    fn copy_entry(&mut self, src: &Path, dst: &Path, lmeta: fs::Metadata) {
        if lmeta.file_type().is_symlink() {
            if self.cfg.follow_symlinks {
                let meta = match fs::metadata(src) {
                    Ok(m) => m,
                    Err(e) => {
                        self.err.report(format!("stat {}: {e}", src.display()));
                        return;
                    }
                };
                if meta.is_dir() {
                    self.copy_dir(src, dst, meta);
                    return;
                }
                if meta.is_file() {
                    self.send_file_task(src, dst, &meta);
                    return;
                }
                self.err.report(format!("unsupported file type: {}", src.display()));
                return;
            }
            self.send_symlink_task(src, dst);
            return;
        }

        if lmeta.is_dir() {
            self.copy_dir(src, dst, lmeta);
            return;
        }
        if lmeta.is_file() {
            self.send_file_task(src, dst, &lmeta);
            return;
        }
        self.err.report(format!("unsupported file type: {}", src.display()));
    }

    fn copy_dir(&mut self, src: &Path, dst: &Path, meta: fs::Metadata) {
        if !self.cfg.recursive {
            self.err
                .report(format!("omitting directory {} (use -r)", src.display()));
            return;
        }

        if self.cfg.follow_symlinks {
            let key = (meta.dev(), meta.ino());
            if !self.seen.insert(key) {
                self.err.report(format!(
                    "skipping {}: symlink cycle detected",
                    src.display()
                ));
                return;
            }
        }

        stdout_log(
            &self.cfg,
            &format!("mkdir {}\n", dst.to_string_lossy()),
        );
        if !self.cfg.dry_run {
            match fs::create_dir(dst) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !dst.is_dir() {
                        self.err.report(format!("cannot overwrite file {}", dst.display()));
                        return;
                    }
                }
                Err(e) => {
                    self.err.report(format!("mkdir {}: {e}", dst.display()));
                    return;
                }
            }
        }

        if self.cfg.preserve {
            let (atime, mtime) = times_from_meta(&meta);
            self.dir_meta.push(DirMeta {
                path: dst.to_path_buf(),
                mode: copy_mode(meta.mode()),
                atime,
                mtime,
            });
        }

        let rd = match fs::read_dir(src) {
            Ok(r) => r,
            Err(e) => {
                self.err.report(format!("readdir {}: {e}", src.display()));
                return;
            }
        };
        for entry in rd {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    self.err.report(format!("readdir {}: {e}", src.display()));
                    continue;
                }
            };
            let name = entry.file_name();
            let mut child_src = src.to_path_buf();
            child_src.push(&name);
            let mut child_dst = dst.to_path_buf();
            child_dst.push(&name);
            let child_lmeta = match fs::symlink_metadata(&child_src) {
                Ok(m) => m,
                Err(e) => {
                    self.err.report(format!("lstat {}: {e}", child_src.display()));
                    continue;
                }
            };
            self.copy_entry(&child_src, &child_dst, child_lmeta);
        }
    }

    fn send_file_task(&mut self, src: &Path, dst: &Path, meta: &fs::Metadata) {
        let (atime, mtime) = times_from_meta(meta);
        self.tasks.put(CopyTask {
            kind: TaskKind::File,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            mode: copy_mode(meta.mode()),
            atime,
            mtime,
            size: meta.size(),
        });
    }

    fn send_symlink_task(&mut self, src: &Path, dst: &Path) {
        self.tasks.put(CopyTask {
            kind: TaskKind::Symlink,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            mode: 0,
            atime: Timespec { tv_sec: 0, tv_nsec: 0 },
            mtime: Timespec { tv_sec: 0, tv_nsec: 0 },
            size: 0,
        });
    }
}

fn copy_mode(mode: u32) -> u32 {
    mode & 0o7777
}

fn times_from_meta(meta: &fs::Metadata) -> (Timespec, Timespec) {
    let atime = Timespec {
        tv_sec: meta.atime(),
        tv_nsec: meta.atime_nsec(),
    };
    let mtime = Timespec {
        tv_sec: meta.mtime(),
        tv_nsec: meta.mtime_nsec(),
    };
    (atime, mtime)
}

fn ensure_no_subdir_cycle(src: &Path, dst: &Path, err: &Arc<ErrorState>) -> bool {
    let cwd = match env::current_dir() {
        Ok(c) => c,
        Err(_) => {
            err.report("failed to get cwd");
            return false;
        }
    };

    let src_abs = normalize_path(if src.is_absolute() {
        src.to_path_buf()
    } else {
        cwd.join(src)
    });
    let dst_abs = normalize_path(if dst.is_absolute() {
        dst.to_path_buf()
    } else {
        cwd.join(dst)
    });

    if is_subpath(&dst_abs, &src_abs) {
        err.report(format!(
            "destination {} is within source {}",
            dst.display(),
            src.display()
        ));
        return false;
    }
    true
}

fn normalize_path(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(p) => out.push(p),
            Component::Prefix(p) => out.push(p.as_os_str()),
        }
    }
    out
}

fn is_subpath(child: &Path, parent: &Path) -> bool {
    if child == parent {
        return true;
    }
    let mut child_it = child.components();
    for p in parent.components() {
        match child_it.next() {
            Some(c) if c == p => continue,
            _ => return false,
        }
    }
    true
}

fn same_file(src: &Path, dst: &Path) -> io::Result<bool> {
    let a = fs::metadata(src)?;
    let b = fs::metadata(dst)?;
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

fn worker_main(cfg: Config, tasks: Arc<TaskQueue>, err: Arc<ErrorState>) {
    let mut buf = vec![0u8; cfg.buffer_size];
    while let Some(task) = tasks.get() {
        match task.kind {
            TaskKind::File => copy_file_task(&cfg, &task, &mut buf, &err),
            TaskKind::Symlink => copy_symlink_task(&cfg, &task, &err),
        }
    }
}

#[derive(Debug)]
enum RemoveNonDirIfExistsError {
    CannotOverwriteDirectory,
    Io(io::Error),
}

impl fmt::Display for RemoveNonDirIfExistsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RemoveNonDirIfExistsError::CannotOverwriteDirectory => {
                write!(f, "cannot overwrite directory")
            }
            RemoveNonDirIfExistsError::Io(e) => write!(f, "{e}"),
        }
    }
}

fn remove_non_dir_if_exists(path: &Path) -> Result<(), RemoveNonDirIfExistsError> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            if m.is_dir() {
                return Err(RemoveNonDirIfExistsError::CannotOverwriteDirectory);
            }
            fs::remove_file(path).map_err(RemoveNonDirIfExistsError::Io)?;
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(RemoveNonDirIfExistsError::Io(e)),
    }
}

fn copy_symlink_task(cfg: &Config, task: &CopyTask, err: &Arc<ErrorState>) {
    stdout_log(
        cfg,
        &format!(
            "symlink {} -> {}\n",
            task.src.to_string_lossy(),
            task.dst.to_string_lossy()
        ),
    );
    if cfg.dry_run {
        return;
    }

    let target = match fs::read_link(&task.src) {
        Ok(t) => t,
        Err(e) => {
            err.report(format!("readlink {}: {e}", task.src.display()));
            return;
        }
    };

    if let Err(e) = remove_non_dir_if_exists(&task.dst) {
        match e {
            RemoveNonDirIfExistsError::CannotOverwriteDirectory => {
                err.report(format!("cannot overwrite directory {}", task.dst.display()));
            }
            _ => err.report(format!("remove {}: {e}", task.dst.display())),
        }
        return;
    }

    if let Err(e) = std::os::unix::fs::symlink(&target, &task.dst) {
        err.report(format!(
            "symlink {} -> {}: {e}",
            task.src.display(),
            task.dst.display()
        ));
    }
}

fn copy_file_task(cfg: &Config, task: &CopyTask, buf: &mut [u8], err: &Arc<ErrorState>) {
    stdout_log(
        cfg,
        &format!(
            "copy {} -> {}\n",
            task.src.to_string_lossy(),
            task.dst.to_string_lossy()
        ),
    );
    if cfg.dry_run {
        return;
    }

    if let Err(e) = remove_non_dir_if_exists(&task.dst) {
        match e {
            RemoveNonDirIfExistsError::CannotOverwriteDirectory => {
                err.report(format!("cannot overwrite directory {}", task.dst.display()));
            }
            _ => err.report(format!("remove {}: {e}", task.dst.display())),
        }
        return;
    }

    #[cfg(target_os = "macos")]
    {
        if !disable_clone() {
            match try_clonefile(&task.src, &task.dst) {
                Ok(()) => {
                    preserve_path(cfg, &task.dst, task.mode, task.atime, task.mtime, err);
                    return;
                }
                Err(e) => {
                    if !should_fallback_clone(&e) {
                        err.report(format!(
                            "clone {} -> {}: {e}",
                            task.src.display(),
                            task.dst.display()
                        ));
                        return;
                    }
                }
            }
        }
    }

    let mut srcf = match File::open(&task.src) {
        Ok(f) => f,
        Err(e) => {
            err.report(format!("open {}: {e}", task.src.display()));
            return;
        }
    };

    let mut dstf = match open_dst_file(&task.dst) {
        Ok(f) => f,
        Err(e) => {
            err.report(format!("open {}: {e}", task.dst.display()));
            return;
        }
    };

    #[cfg(target_os = "linux")]
    {
        if !disable_clone() {
            match try_reflink(srcf.as_raw_fd(), dstf.as_raw_fd()) {
                Ok(()) => {
                    preserve_fd(cfg, dstf.as_raw_fd(), &task.dst, task.mode, task.atime, task.mtime, err);
                    return;
                }
                Err(e) => {
                    if !should_fallback_reflink(&e) {
                        err.report(format!(
                            "reflink {} -> {}: {e}",
                            task.src.display(),
                            task.dst.display()
                        ));
                        return;
                    }
                }
            }
        }
        match try_copy_file_range(srcf.as_raw_fd(), dstf.as_raw_fd(), task.size) {
            Ok(true) => {
                preserve_fd(cfg, dstf.as_raw_fd(), &task.dst, task.mode, task.atime, task.mtime, err);
                return;
            }
            Ok(false) => {}
            Err(e) => {
                if !should_fallback_copy_file_range(&e) {
                    err.report(format!(
                        "copy {} -> {}: {e}",
                        task.src.display(),
                        task.dst.display()
                    ));
                    return;
                }
                let _ = srcf.seek(SeekFrom::Start(0));
                let _ = dstf.set_len(0);
                let _ = dstf.seek(SeekFrom::Start(0));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if !disable_fcopyfile() {
            match try_fcopyfile(srcf.as_raw_fd(), dstf.as_raw_fd()) {
                Ok(()) => {
                    preserve_fd(cfg, dstf.as_raw_fd(), &task.dst, task.mode, task.atime, task.mtime, err);
                    return;
                }
                Err(e) => {
                    if !should_fallback_fcopyfile(&e) {
                        err.report(format!(
                            "copy {} -> {}: {e}",
                            task.src.display(),
                            task.dst.display()
                        ));
                        return;
                    }
                    let _ = srcf.seek(SeekFrom::Start(0));
                    let _ = dstf.set_len(0);
                    let _ = dstf.seek(SeekFrom::Start(0));
                }
            }
        }
    }

    if let Err(e) = copy_read_write(&mut srcf, &mut dstf, buf) {
        err.report(format!(
            "copy {} -> {}: {e}",
            task.src.display(),
            task.dst.display()
        ));
        return;
    }
    preserve_fd(
        cfg,
        dstf.as_raw_fd(),
        &task.dst,
        task.mode,
        task.atime,
        task.mtime,
        err,
    );
}

fn open_dst_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true).mode(0o666);
    opts.open(path)
}

fn copy_read_write(src: &mut File, dst: &mut File, buf: &mut [u8]) -> io::Result<()> {
    loop {
        let n = src.read(buf)?;
        if n == 0 {
            return Ok(());
        }
        dst.write_all(&buf[..n])?;
    }
}

fn preserve_path(cfg: &Config, path: &Path, mode: u32, atime: Timespec, mtime: Timespec, err: &Arc<ErrorState>) {
    if !cfg.preserve {
        return;
    }
    let f = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            err.report(format!("open {}: {e}", path.display()));
            return;
        }
    };
    preserve_fd(cfg, f.as_raw_fd(), path, mode, atime, mtime, err);
}

fn preserve_fd(
    cfg: &Config,
    fd: RawFd,
    path: &Path,
    mode: u32,
    atime: Timespec,
    mtime: Timespec,
    err: &Arc<ErrorState>,
) {
    if !cfg.preserve {
        return;
    }
    if unsafe { fchmod(fd as c_int, mode as u32) } != 0 {
        let e = io::Error::last_os_error();
        err.report(format!("chmod {}: {e}", path.display()));
        return;
    }
    let times = [atime, mtime];
    if unsafe { futimens(fd as c_int, times.as_ptr()) } != 0 {
        let e = io::Error::last_os_error();
        err.report(format!("chtimes {}: {e}", path.display()));
        return;
    }
}

fn apply_dir_meta(cfg: &Config, list: &[DirMeta], err: &Arc<ErrorState>) {
    if cfg.dry_run {
        return;
    }
    for dm in list.iter().rev() {
        let f = match File::open(&dm.path) {
            Ok(f) => f,
            Err(e) => {
                err.report(format!("open {}: {e}", dm.path.display()));
                continue;
            }
        };
        let fd = f.as_raw_fd();
        if unsafe { fchmod(fd as c_int, dm.mode as u32) } != 0 {
            err.report(format!(
                "chmod {}: {}",
                dm.path.display(),
                io::Error::last_os_error()
            ));
        }
        let times = [dm.atime, dm.mtime];
        if unsafe { futimens(fd as c_int, times.as_ptr()) } != 0 {
            err.report(format!(
                "chtimes {}: {}",
                dm.path.display(),
                io::Error::last_os_error()
            ));
        }
    }
}

fn disable_clone() -> bool {
    env::var_os("FASTCP_DISABLE_CLONE").is_some() || env::var_os("FASTCP_NO_CLONE").is_some()
}

fn disable_fcopyfile() -> bool {
    env::var_os("FASTCP_DISABLE_FCOPYFILE").is_some()
        || env::var_os("FASTCP_NO_FCOPYFILE").is_some()
}

#[cfg(target_os = "macos")]
fn should_fallback_clone(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(EOPNOTSUPP_MACOS) | Some(EXDEV_UNIX) | Some(ENOSYS_MACOS)
    )
}

#[cfg(target_os = "linux")]
fn should_fallback_reflink(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(EOPNOTSUPP_LINUX) | Some(EXDEV_UNIX) | Some(ENOSYS_LINUX) | Some(EINVAL_UNIX)
    )
}

#[cfg(target_os = "linux")]
fn should_fallback_copy_file_range(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(ENOSYS_LINUX)
            | Some(EINVAL_UNIX)
            | Some(EXDEV_UNIX)
            | Some(EOPNOTSUPP_LINUX)
            | Some(EPERM_UNIX)
    )
}

#[cfg(target_os = "macos")]
fn should_fallback_fcopyfile(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(EOPNOTSUPP_MACOS) | Some(ENOSYS_MACOS) | Some(EINVAL_UNIX)
    )
}

const EXDEV_UNIX: i32 = 18;
const EINVAL_UNIX: i32 = 22;
#[cfg(target_os = "linux")]
const EPERM_UNIX: i32 = 1;

#[cfg(target_os = "linux")]
const ENOSYS_LINUX: i32 = 38;
#[cfg(target_os = "linux")]
const EOPNOTSUPP_LINUX: i32 = 95;

#[cfg(target_os = "macos")]
const ENOSYS_MACOS: i32 = 78;
#[cfg(target_os = "macos")]
const EOPNOTSUPP_MACOS: i32 = 45;

extern "C" {
    fn fchmod(fd: c_int, mode: u32) -> c_int;
    fn futimens(fd: c_int, times: *const Timespec) -> c_int;
}

#[cfg(target_os = "macos")]
extern "C" {
    fn clonefile(from: *const c_char, to: *const c_char, flags: c_int) -> c_int;
    fn fcopyfile(from_fd: c_int, to_fd: c_int, state: *mut core::ffi::c_void, flags: u32) -> c_int;
}

#[cfg(target_os = "linux")]
extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn copy_file_range(
        fd_in: c_int,
        off_in: *mut i64,
        fd_out: c_int,
        off_out: *mut i64,
        len: usize,
        flags: c_uint,
    ) -> isize;
}

#[cfg(target_os = "linux")]
type c_uint = u32;

#[cfg(target_os = "macos")]
fn try_clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let rc = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
const COPYFILE_DATA: u32 = 1 << 3;

#[cfg(target_os = "macos")]
fn try_fcopyfile(src_fd: RawFd, dst_fd: RawFd) -> io::Result<()> {
    let rc = unsafe { fcopyfile(src_fd as c_int, dst_fd as c_int, std::ptr::null_mut(), COPYFILE_DATA) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
const FICLONE: c_ulong = 0x4004_9409;

#[cfg(target_os = "linux")]
fn try_reflink(src_fd: RawFd, dst_fd: RawFd) -> io::Result<()> {
    let rc = unsafe { ioctl(dst_fd as c_int, FICLONE, src_fd as c_int) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn try_copy_file_range(src_fd: RawFd, dst_fd: RawFd, size: u64) -> io::Result<bool> {
    if size == 0 {
        return Ok(true);
    }
    let mut in_off: i64 = 0;
    let mut out_off: i64 = 0;
    let mut remaining = size;
    while remaining > 0 {
        let chunk = remaining.min(1 << 30) as usize;
        let n = unsafe { copy_file_range(src_fd as c_int, &mut in_off, dst_fd as c_int, &mut out_off, chunk, 0) };
        if n == 0 {
            break;
        }
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        remaining -= n as u64;
    }
    Ok(true)
}
