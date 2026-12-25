use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub struct PchBundle {
    pub dir: PathBuf,
    pub has_stl_basic: bool,
    pub has_stl_gator: bool,
    pub has_stl_full: bool,
}

#[derive(Debug, Clone)]
pub struct PchSet {
    pub gnu17: Option<PchBundle>,
    pub cpp17: Option<PchBundle>,
    pub cpp20: Option<PchBundle>,
    pub fingerprint: String,
}

pub enum PchSelection {
    None,
    IncludeDir(PathBuf),
    ForcedBundle(PathBuf),
}

impl PchSet {
    pub fn load(base_dir: &Path) -> Self {
        // Verify all PCH directories in parallel so cold boot stays under 100 ms.
        let (gnu17, cpp17, cpp20) = std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                verify_pch_dir(&base_dir.join("gnu17")).or_else(|| verify_pch_dir(base_dir))
            });
            let h2 = s.spawn(|| verify_pch_dir(&base_dir.join("cpp17")));
            let h3 = s.spawn(|| verify_pch_dir(&base_dir.join("cpp20")));
            (
                h1.join().ok().flatten(),
                h2.join().ok().flatten(),
                h3.join().ok().flatten(),
            )
        });

        let mut hasher = Sha256::new();
        for (tag, item) in [("gnu17", &gnu17), ("cpp17", &cpp17), ("cpp20", &cpp20)] {
            hasher.update(tag.as_bytes());
            if let Some((bundle, fp)) = item {
                hasher.update(bundle.dir.to_string_lossy().as_bytes());
                hasher.update(fp.as_bytes());
            } else {
                hasher.update(b"none");
            }
        }
        let fingerprint = format!("pch:{}", hex::encode(hasher.finalize()));

        eprintln!(
            "[pch] gnu17={} cpp17={} cpp20={}",
            gnu17.is_some(),
            cpp17.is_some(),
            cpp20.is_some()
        );

        Self {
            gnu17: gnu17.map(|(b, _)| b),
            cpp17: cpp17.map(|(b, _)| b),
            cpp20: cpp20.map(|(b, _)| b),
            fingerprint,
        }
    }

    pub fn select_for_submission(&self, opts: &[String], source_code: &[u8]) -> PchSelection {
        let mut std_mode = "gnu17";
        let mut has_extra_sources = false;
        for opt in opts {
            if let Some(level) = opt.strip_prefix("-O") {
                if level != "0" {
                    return PchSelection::None;
                }
            } else if let Some(std_val) = opt.strip_prefix("-std=") {
                std_mode = match std_val {
                    "c++17" | "c++1z" => "cpp17",
                    "gnu++17" | "gnu++1z" => "gnu17",
                    "c++20" | "c++2a" => "cpp20",
                    _ => return PchSelection::None,
                };
            } else if matches!(opt.as_str(), "-pipe" | "-g0" | "-fno-ident") {
                // Fully compatible with prebuilt fast PCHs.
            } else if opt.starts_with('-') {
                // Any custom -D/-U/-I/-g/-f*/-W* flag can mismatch PCH build flags.
                return PchSelection::None;
            } else {
                // Extra source files (e.g., Snack.cpp in multi-file labs): never
                // force-include an umbrella bundle into auxiliary translation units
                // (which would mask missing #includes), though IncludeDir is safe.
                has_extra_sources = true;
            }
        }
        let bundle = match std_mode {
            "cpp17" => self.cpp17.as_ref(),
            "cpp20" => self.cpp20.as_ref(),
            _ => self.gnu17.as_ref(),
        };
        let Some(bundle) = bundle else {
            return PchSelection::None;
        };

        // Check leading system #includes before any #define or local #include "..."
        // so we ONLY force-include an umbrella PCH when every header in that bundle
        // is already explicitly included by the student's code (zero leaked symbols).
        if !has_extra_sources {
            if let Some(includes) = leading_system_includes(source_code) {
                if bundle.has_stl_full
                    && ["iostream", "vector", "string", "algorithm", "numeric", "map"]
                        .iter()
                        .all(|h| includes.iter().any(|x| x == h))
                {
                    return PchSelection::ForcedBundle(bundle.dir.join("stl_full.hpp"));
                }
                if bundle.has_stl_gator
                    && ["iostream", "vector", "string", "sstream", "algorithm", "deque"]
                        .iter()
                        .all(|h| includes.iter().any(|x| x == h))
                {
                    return PchSelection::ForcedBundle(bundle.dir.join("stl_gator.hpp"));
                }
                if bundle.has_stl_basic
                    && ["iostream", "vector", "string"]
                        .iter()
                        .all(|h| includes.iter().any(|x| x == h))
                {
                    return PchSelection::ForcedBundle(bundle.dir.join("stl_basic.hpp"));
                }
            }
        }

        PchSelection::IncludeDir(bundle.dir.clone())
    }
}

/// Select `(std_id, pch_id, use_gator_stl)` for the persistent GCC 13 `cc1plus` fork-zygote.
/// Only returns `Some(...)` when `opts` contains purely standard `-O0` / `-std=*` flags
/// and every header in the chosen PCH bundle is explicitly `#include`d in `source_code`.
pub fn select_gcc_zygote_plan(opts: &[String], source_code: &[u8]) -> Option<(u8, u8, bool)> {
    let mut std_id: u8 = 0; // 0 = gnu++17, 1 = c++17, 2 = c++20
    for opt in opts {
        match opt.as_str() {
            "-O0" | "-pipe" | "-g0" | "-fno-ident" => {}
            "-std=gnu++17" | "-std=gnu++1z" => std_id = 0,
            "-std=c++17" | "-std=c++1z" => std_id = 1,
            "-std=c++20" | "-std=c++2a" => std_id = 2,
            _ => return None,
        }
    }

    let includes = leading_system_includes(source_code)?;
    let has_all = |req: &[&str]| req.iter().all(|h| includes.iter().any(|x| x == h));

    if std_id == 2 {
        return if has_all(&["iostream"]) {
            Some((std_id, 1, false))
        } else {
            None
        };
    }

    if has_all(&["iostream", "vector", "string", "algorithm", "numeric", "map"]) {
        return Some((std_id, 6, true)); // stl_full.hpp.gch
    }
    if has_all(&[
        "iostream", "vector", "string", "sstream", "algorithm", "deque", "cstdio", "cstdlib",
        "cstring",
    ]) {
        return Some((std_id, 5, true)); // gator_full.hpp.gch
    }
    if has_all(&["iostream", "vector", "string", "sstream", "algorithm", "deque"]) {
        return Some((std_id, 4, true)); // stl_gator.hpp.gch
    }
    if has_all(&["iostream", "vector", "string"]) {
        return Some((std_id, 3, true)); // stl_basic.hpp.gch
    }
    if has_all(&["iostream", "cstdio", "cstdlib", "cstring"]) {
        return Some((std_id, 2, false)); // gator_c.hpp.gch
    }
    if has_all(&["iostream"]) {
        return Some((std_id, 1, false)); // gator_ios.hpp.gch
    }
    None
}

fn leading_system_includes(source: &[u8]) -> Option<Vec<String>> {
    let text = std::str::from_utf8(source).ok()?;
    let mut includes = Vec::new();
    let mut in_block_comment = false;

    for raw_line in text.lines() {
        let mut line = raw_line.trim();
        if in_block_comment {
            if let Some(end) = line.find("*/") {
                in_block_comment = false;
                line = line[end + 2..].trim();
            } else {
                continue;
            }
        }
        while line.starts_with("/*") {
            if let Some(end) = line[2..].find("*/") {
                line = line[end + 4..].trim();
            } else {
                in_block_comment = true;
                line = "";
                break;
            }
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            let rest = rest.trim_start();
            if let Some(after_inc) = rest.strip_prefix("include") {
                let after_inc = after_inc.trim_start();
                if let Some(inner) = after_inc.strip_prefix('<') {
                    if let Some(end) = inner.find('>') {
                        let hdr = inner[..end].trim();
                        let mut trailing = inner[end + 1..].trim();
                        let mut valid_trailing = true;
                        while !trailing.is_empty() {
                            if trailing.starts_with("//") {
                                break;
                            }
                            if trailing.starts_with("/*") {
                                if let Some(cend) = trailing[2..].find("*/") {
                                    trailing = trailing[cend + 4..].trim();
                                } else {
                                    in_block_comment = true;
                                    break;
                                }
                            } else {
                                valid_trailing = false;
                                break;
                            }
                        }
                        if valid_trailing && !hdr.is_empty() {
                            includes.push(hdr.to_string());
                            continue;
                        }
                    }
                }
            }
            // Any other preprocessor directive (#define, #pragma, #if, local #include)
            // stops safe prefix scan immediately.
            break;
        }
        break;
    }

    if includes.is_empty() {
        None
    } else {
        Some(includes)
    }
}

fn verify_pch_dir(dir: &Path) -> Option<(PchBundle, String)> {
    let manifest_path = dir.join("pch.sha256");
    let content = fs::read_to_string(&manifest_path).ok()?;
    let mut entries: Vec<(String, String)> = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let digest = parts.next()?.to_string();
        let name = parts.next()?.trim_start_matches(['*', '\\']).to_string();
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if name.is_empty() || name.contains('/') {
            return None;
        }
        entries.push((digest, name));
    }
    if entries.is_empty() {
        return None;
    }

    // Verify all PCH files in this directory in parallel with 64 KB streaming buffers
    // so startup stays fast and never allocates multi-megabyte heap buffers.
    let ok = std::thread::scope(|s| {
        let handles: Vec<_> = entries
            .iter()
            .map(|(digest, name)| {
                let path = dir.join(name);
                s.spawn(move || {
                    let mut file = fs::File::open(&path).ok()?;
                    let mut hasher = Sha256::new();
                    let mut buf = [0u8; 65536];
                    loop {
                        let n = std::io::Read::read(&mut file, &mut buf).ok()?;
                        if n == 0 {
                            break;
                        }
                        hasher.update(&buf[..n]);
                    }
                    let actual = hex::encode(hasher.finalize());
                    if actual.eq_ignore_ascii_case(digest) {
                        Some(())
                    } else {
                        None
                    }
                })
            })
            .collect();
        handles.into_iter().all(|h| h.join().ok().flatten().is_some())
    });
    if !ok {
        return None;
    }

    let has_stl_basic = entries.iter().any(|(_, n)| n == "stl_basic.hpp.gch");
    let has_stl_gator = entries.iter().any(|(_, n)| n == "stl_gator.hpp.gch");
    let has_stl_full = entries.iter().any(|(_, n)| n == "stl_full.hpp.gch");
    let manifest_hash = hex::encode(Sha256::digest(content.as_bytes()));
    Some((
        PchBundle {
            dir: dir.to_path_buf(),
            has_stl_basic,
            has_stl_gator,
            has_stl_full,
        },
        manifest_hash,
    ))
}

#[derive(Debug, Clone)]
pub enum CacheEntry {
    Binary {
        path: PathBuf,
        binary_name: String,
        compile_output: Option<Vec<u8>>,
        size: u64,
    },
    CompileError {
        compile_output: Vec<u8>,
        size: u64,
    },
}

struct CacheState {
    entries: HashMap<String, CacheEntry>,
    order: VecDeque<String>,
    total_bytes: u64,
    in_flight: HashMap<String, watch::Sender<bool>>,
}

pub struct CompilationCache {
    cache_dir: PathBuf,
    max_bytes: u64,
    state: Mutex<CacheState>,
}

pub enum LookupResult {
    Hit(CacheEntry),
    Wait(watch::Receiver<bool>),
    Miss,
}

impl CompilationCache {
    pub fn new(cache_dir: PathBuf, max_bytes: u64) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("create cache dir {}: {e}", cache_dir.display()))?;
        let _ = fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700));
        // Clear stale entries from previous container runs to start clean and keep tmpfs bounded.
        if let Ok(rd) = fs::read_dir(&cache_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        Ok(Arc::new(Self {
            cache_dir,
            max_bytes,
            state: Mutex::new(CacheState {
                entries: HashMap::new(),
                order: VecDeque::new(),
                total_bytes: 0,
                in_flight: HashMap::new(),
            }),
        }))
    }

    pub fn lookup_or_claim(&self, key: &str) -> LookupResult {
        let mut state = self.state.lock().unwrap();
        if let Some(entry) = state.entries.get(key).cloned() {
            return LookupResult::Hit(entry);
        }
        if let Some(tx) = state.in_flight.get(key) {
            return LookupResult::Wait(tx.subscribe());
        }
        let (tx, _rx) = watch::channel(false);
        state.in_flight.insert(key.to_string(), tx);
        LookupResult::Miss
    }

    pub fn lookup_only(&self, key: &str) -> Option<CacheEntry> {
        let state = self.state.lock().unwrap();
        state.entries.get(key).cloned()
    }

    pub fn release_claim(&self, key: &str) {
        let tx = {
            let mut state = self.state.lock().unwrap();
            state.in_flight.remove(key)
        };
        if let Some(tx) = tx {
            let _ = tx.send(true);
        }
    }

    pub fn store_binary(
        &self,
        key: &str,
        src_binary: &Path,
        binary_name: &str,
        compile_output: Option<Vec<u8>>,
    ) {
        // Never follow symlinks from untrusted sandbox directories as root (uid 0).
        let Ok(meta) = fs::symlink_metadata(src_binary) else {
            self.release_claim(key);
            return;
        };
        if !meta.file_type().is_file() {
            self.release_claim(key);
            return;
        }
        let size = meta.len();
        if size == 0 || size > self.max_bytes {
            self.release_claim(key);
            return;
        }

        let dest_path = self.cache_dir.join(format!("{key}.bin"));
        let tmp_path = self
            .cache_dir
            .join(format!("{key}.{}.tmp", uuid::Uuid::new_v4()));

        // Open with O_NOFOLLOW so a symlink swap cannot escape the sandbox,
        // and copy bounded bytes to a fresh root-owned file.
        let copy_ok = (|| -> std::io::Result<u64> {
            let src = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(src_binary)?;
            let fmeta = src.metadata()?;
            if !fmeta.file_type().is_file() || fmeta.len() > self.max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "not a regular bounded binary",
                ));
            }
            let mut dst = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o555)
                .open(&tmp_path)?;
            let mut limited = src.take(self.max_bytes + 1);
            let copied = std::io::copy(&mut limited, &mut dst)?;
            if copied == 0 || copied > self.max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "binary exceeded cache limit",
                ));
            }
            Ok(copied)
        })();

        let actual_size = match copy_ok {
            Ok(sz) => sz,
            Err(_) => {
                let _ = fs::remove_file(&tmp_path);
                self.release_claim(key);
                return;
            }
        };
        if fs::rename(&tmp_path, &dest_path).is_err() {
            let _ = fs::remove_file(&tmp_path);
            self.release_claim(key);
            return;
        }

        let entry = CacheEntry::Binary {
            path: dest_path,
            binary_name: binary_name.to_string(),
            compile_output,
            size: actual_size,
        };
        self.insert_entry(key, entry, actual_size);
    }

    pub fn store_failure(&self, key: &str, compile_output: Vec<u8>) {
        let size = compile_output.len() as u64;
        if size > self.max_bytes {
            self.release_claim(key);
            return;
        }
        let entry = CacheEntry::CompileError {
            compile_output,
            size,
        };
        self.insert_entry(key, entry, size);
    }

    fn insert_entry(&self, key: &str, entry: CacheEntry, size: u64) {
        let tx = {
            let mut state = self.state.lock().unwrap();
            if let Some(old) = state.entries.remove(key) {
                let old_sz = match &old {
                    CacheEntry::Binary { size, .. } | CacheEntry::CompileError { size, .. } => *size,
                };
                state.total_bytes = state.total_bytes.saturating_sub(old_sz);
            }
            state.entries.insert(key.to_string(), entry);
            state.order.push_back(key.to_string());
            state.total_bytes = state.total_bytes.saturating_add(size);

            let target = (self.max_bytes * 4) / 5;
            while state.total_bytes > self.max_bytes {
                let Some(evict_key) = state.order.pop_front() else {
                    break;
                };
                if evict_key == key {
                    state.order.push_back(evict_key);
                    break;
                }
                if let Some(removed) = state.entries.remove(&evict_key) {
                    match removed {
                        CacheEntry::Binary { path, size, .. } => {
                            let _ = fs::remove_file(path);
                            state.total_bytes = state.total_bytes.saturating_sub(size);
                        }
                        CacheEntry::CompileError { size, .. } => {
                            state.total_bytes = state.total_bytes.saturating_sub(size);
                        }
                    }
                }
                if state.total_bytes <= target {
                    break;
                }
            }
            state.in_flight.remove(key)
        };
        if let Some(tx) = tx {
            let _ = tx.send(true);
        }
    }
}

pub fn toolchain_fingerprint(compiler_path: &str) -> String {
    match fs::metadata(compiler_path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}:{}:{}", compiler_path, meta.len(), mtime)
        }
        Err(_) => format!("unknown:{compiler_path}"),
    }
}

#[inline]
fn is_cpp_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

#[inline]
fn is_cpp_safe_delim(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'[' | b']' | b'{' | b'}' | b';' | b',')
}

#[inline]
fn is_cpp_op(b: u8) -> bool {
    b.is_ascii_punctuation() && !is_cpp_safe_delim(b) && b != b'"' && b != b'\'' && b != b'_' && b != b'$'
}

#[inline]
fn needs_cpp_space(prev: u8, next: u8) -> bool {
    if is_cpp_word(prev) && (is_cpp_word(next) || next == b'"' || next == b'\'') {
        return true;
    }
    if is_cpp_op(prev) && is_cpp_op(next) {
        return true;
    }
    if (prev == b'"' || prev == b'\'') && (next == b'"' || next == b'\'' || is_cpp_word(next)) {
        return true;
    }
    false
}

/// Canonicalize C/C++ source code for compilation-binary cache keys by stripping
/// comments and redundant horizontal whitespace while keeping string/char/raw-string
/// literals and preprocessor directives intact.
///
/// Automatically preserves exact `\n` line numbers whenever `__LINE__` or
/// `__builtin_LINE` appears in the source (so replay/trace line numbers stay
/// byte-for-byte identical). Otherwise also drops empty lines.
pub fn canonicalize_cpp_source(src: &[u8]) -> Vec<u8> {
    let preserve_lines = src
        .windows(8)
        .any(|w| w == b"__LINE__")
        || src.windows(14).any(|w| w == b"__builtin_LINE");
    canonicalize_cpp_with_mode(src, preserve_lines)
}

fn canonicalize_cpp_with_mode(src: &[u8], preserve_lines: bool) -> Vec<u8> {
    let n = src.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut pending_space = false;
    let mut last_emitted: Option<u8> = None;

    while i < n {
        let b = src[i];

        // Newline handling
        if b == b'\n' {
            if preserve_lines || !at_line_start {
                out.push(b'\n');
                last_emitted = None;
            }
            at_line_start = true;
            pending_space = false;
            i += 1;
            continue;
        }

        // Horizontal whitespace
        if b == b' ' || b == b'\t' || b == b'\r' || b == 0x0b || b == 0x0c {
            if !at_line_start {
                pending_space = true;
            }
            i += 1;
            continue;
        }

        // Preprocessor directive line (first non-blank token on line is '#')
        if at_line_start && b == b'#' {
            at_line_start = false;
            pending_space = false;
            let mut in_str: u8 = 0;
            while i < n {
                let c = src[i];
                if in_str != 0 {
                    out.push(c);
                    if c == b'\\' && i + 1 < n {
                        i += 1;
                        out.push(src[i]);
                    } else if c == in_str {
                        in_str = 0;
                    }
                    i += 1;
                    continue;
                }
                if c == b'"' || c == b'\'' {
                    in_str = c;
                    out.push(c);
                    i += 1;
                    continue;
                }
                if c == b'\\' && i + 1 < n && src[i + 1] == b'\n' {
                    out.push(b'\\');
                    out.push(b'\n');
                    i += 2;
                    continue;
                }
                if c == b'\\' && i + 2 < n && src[i + 1] == b'\r' && src[i + 2] == b'\n' {
                    out.push(b'\\');
                    out.push(b'\n');
                    i += 3;
                    continue;
                }
                if c == b'/' && i + 1 < n && src[i + 1] == b'/' {
                    i += 2;
                    while i < n && src[i] != b'\n' {
                        i += 1;
                    }
                    break;
                }
                if c == b'\n' {
                    break;
                }
                if c != b'\r' {
                    out.push(c);
                }
                i += 1;
            }
            while matches!(out.last(), Some(b' ' | b'\t')) {
                out.pop();
            }
            last_emitted = out.last().copied();
            continue;
        }

        // Line comment //
        if b == b'/' && i + 1 < n && src[i + 1] == b'/' {
            i += 2;
            while i < n && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment /* ... */
        if b == b'/' && i + 1 < n && src[i + 1] == b'*' {
            i += 2;
            let mut newlines = 0usize;
            while i + 1 < n && !(src[i] == b'*' && src[i + 1] == b'/') {
                if src[i] == b'\n' {
                    newlines += 1;
                }
                i += 1;
            }
            if i + 1 < n {
                i += 2;
            } else {
                i = n;
            }
            if preserve_lines && newlines > 0 {
                for _ in 0..newlines {
                    out.push(b'\n');
                }
                at_line_start = true;
                pending_space = false;
                last_emitted = None;
            } else if !at_line_start {
                pending_space = true;
            }
            continue;
        }

        // Raw string literal R"delim(...)delim"
        if b == b'R' && i + 1 < n && src[i + 1] == b'"' && !last_emitted.map(is_cpp_word).unwrap_or(false) {
            if let Some(open_paren_rel) = src[i + 2..].iter().position(|&c| c == b'(') {
                let delim = &src[i + 2..i + 2 + open_paren_rel];
                if delim.len() <= 16 && !delim.iter().any(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\\' | b')')) {
                    if pending_space {
                        if let Some(prev) = last_emitted {
                            if needs_cpp_space(prev, b) {
                                out.push(b' ');
                            }
                        }
                        pending_space = false;
                    }
                    let mut end_seq = Vec::with_capacity(delim.len() + 2);
                    end_seq.push(b')');
                    end_seq.extend_from_slice(delim);
                    end_seq.push(b'"');
                    let body_start = i + 2 + open_paren_rel + 1;
                    let end_pos = src[body_start..]
                        .windows(end_seq.len())
                        .position(|w| w == end_seq.as_slice())
                        .map(|rel| body_start + rel + end_seq.len())
                        .unwrap_or(n);
                    out.extend_from_slice(&src[i..end_pos]);
                    at_line_start = false;
                    last_emitted = Some(b'"');
                    i = end_pos;
                    continue;
                }
            }
        }

        // Normal string or character literal
        if b == b'"' || b == b'\'' {
            if pending_space {
                if let Some(prev) = last_emitted {
                    if needs_cpp_space(prev, b) {
                        out.push(b' ');
                    }
                }
                pending_space = false;
            }
            let quote = b;
            out.push(quote);
            i += 1;
            while i < n {
                let c = src[i];
                out.push(c);
                i += 1;
                if c == b'\\' && i < n {
                    out.push(src[i]);
                    i += 1;
                } else if c == quote {
                    break;
                }
            }
            at_line_start = false;
            last_emitted = Some(quote);
            continue;
        }

        // Ordinary code byte
        if pending_space {
            if let Some(prev) = last_emitted {
                if needs_cpp_space(prev, b) {
                    out.push(b' ');
                }
            }
            pending_space = false;
        }
        out.push(b);
        at_line_start = false;
        last_emitted = Some(b);
        i += 1;
    }

    out
}

/// Hash a ZIP of `additional_files` canonically by sorting entries by filename
/// and canonicalizing C/C++ source/header entries so zip timestamps, comments,
/// and formatting variations hit the binary compilation cache.
pub fn hash_additional_files_canonical(zip_bytes: &[u8]) -> [u8; 32] {
    let cursor = std::io::Cursor::new(zip_bytes);
    let Ok(mut archive) = zip::ZipArchive::new(cursor) else {
        return Sha256::digest(zip_bytes).into();
    };
    if archive.len() > 256 {
        return Sha256::digest(zip_bytes).into();
    }
    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let Ok(mut file) = archive.by_index(i) else {
            return Sha256::digest(zip_bytes).into();
        };
        if file.is_dir() {
            continue;
        }
        if file.size() > 2 * 1024 * 1024 {
            return Sha256::digest(zip_bytes).into();
        }
        let name = file.name().to_string();
        let mut buf = Vec::with_capacity(file.size() as usize);
        if file.read_to_end(&mut buf).is_err() {
            return Sha256::digest(zip_bytes).into();
        }
        let lower = name.to_ascii_lowercase();
        let is_cpp_file = lower.ends_with(".h")
            || lower.ends_with(".hpp")
            || lower.ends_with(".hh")
            || lower.ends_with(".hxx")
            || lower.ends_with(".c")
            || lower.ends_with(".cc")
            || lower.ends_with(".cpp")
            || lower.ends_with(".cxx");
        let data = if is_cpp_file {
            canonicalize_cpp_source(&buf)
        } else {
            buf
        };
        entries.push((name, data));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (name, data) in entries {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(&(data.len() as u64).to_le_bytes());
        hasher.update(&data);
    }
    hasher.finalize().into()
}
