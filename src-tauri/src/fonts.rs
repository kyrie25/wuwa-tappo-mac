use std::{
    collections::HashSet,
    ffi::{c_void, OsString},
    fs::{self, File},
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};
use tauri::{AppHandle, Manager};

const K_CT_FONT_MANAGER_SCOPE_SESSION: u32 = 3;
const K_CT_FONT_MANAGER_ERROR_ALREADY_REGISTERED: isize = 105;
const K_CT_FONT_MANAGER_ERROR_NOT_REGISTERED: isize = 201;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[link(name = "CoreText", kind = "framework")]
extern "C" {
    fn CTFontManagerRegisterFontsForURL(
        font_url: *const c_void,
        scope: u32,
        error: *mut *const c_void,
    ) -> bool;
    fn CTFontManagerUnregisterFontsForURL(
        font_url: *const c_void,
        scope: u32,
        error: *mut *const c_void,
    ) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: *const c_void,
        buffer: *const u8,
        buf_len: isize,
        is_directory: u8,
    ) -> *const c_void;
    fn CFErrorGetCode(err: *const c_void) -> isize;
    fn CFRelease(value: *mut c_void);
}

struct CfRef(*const c_void);

impl Drop for CfRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0.cast_mut()) };
        }
    }
}

fn file_url(path: &Path) -> Result<CfRef, String> {
    let bytes = path.as_os_str().as_bytes();
    let len = isize::try_from(bytes.len()).map_err(|_| "font path length overflow")?;
    let raw = unsafe {
        CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), len, 0)
    };
    if raw.is_null() {
        return Err(format!("could not create CFURL for {}", path.display()));
    }
    Ok(CfRef(raw))
}

fn register_font_url(path: &Path) -> Result<(), String> {
    let url = file_url(path)?;
    let mut error: *const c_void = std::ptr::null();
    let ok = unsafe {
        CTFontManagerRegisterFontsForURL(url.0, K_CT_FONT_MANAGER_SCOPE_SESSION, &mut error)
    };
    let error_guard = CfRef(error);
    if ok {
        return Ok(());
    }
    if !error_guard.0.is_null() {
        let code = unsafe { CFErrorGetCode(error_guard.0) };
        if code == K_CT_FONT_MANAGER_ERROR_ALREADY_REGISTERED {
            return Ok(());
        }
        return Err(format!(
            "CTFontManagerRegisterFontsForURL failed for {} (code {code})",
            path.display()
        ));
    }
    Err(format!(
        "CTFontManagerRegisterFontsForURL failed for {}",
        path.display()
    ))
}

fn unregister_font_url(path: &Path) -> Result<(), String> {
    let url = file_url(path)?;
    let mut error: *const c_void = std::ptr::null();
    let ok = unsafe {
        CTFontManagerUnregisterFontsForURL(url.0, K_CT_FONT_MANAGER_SCOPE_SESSION, &mut error)
    };
    let error_guard = CfRef(error);
    if ok {
        return Ok(());
    }
    if !error_guard.0.is_null() {
        let code = unsafe { CFErrorGetCode(error_guard.0) };
        if code == K_CT_FONT_MANAGER_ERROR_NOT_REGISTERED {
            return Ok(());
        }
        return Err(format!(
            "CTFontManagerUnregisterFontsForURL failed for {} (code {code})",
            path.display()
        ));
    }
    Err(format!(
        "CTFontManagerUnregisterFontsForURL failed for {}",
        path.display()
    ))
}

fn is_valid_sfnt_magic(header: &[u8]) -> bool {
    header.len() >= 4
        && matches!(
            &header[0..4],
            b"\x00\x01\x00\x00" | b"OTTO" | b"true" | b"typ1"
        )
}

fn is_valid_sfnt_file(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if metadata.len() < 12 {
        return false;
    }
    let mut header = [0u8; 4];
    file.read_exact(&mut header).is_ok() && is_valid_sfnt_magic(&header)
}

fn expected_sfnt_extension(source: &Path) -> Result<&'static str, String> {
    let mut file = File::open(source)
        .map_err(|e| format!("could not open font {}: {e}", source.display()))?;
    let mut header = [0u8; 8];
    file.read_exact(&mut header)
        .map_err(|e| format!("could not read WOFF2 header {}: {e}", source.display()))?;
    if &header[0..4] != b"wOF2" {
        return Err(format!("invalid WOFF2 signature in {}", source.display()));
    }
    if &header[4..8] == b"OTTO" {
        Ok("otf")
    } else {
        Ok("ttf")
    }
}

fn decode_woff2_to_cache(source: &Path, dest: &Path) -> Result<(), String> {
    let raw =
        fs::read(source).map_err(|e| format!("could not read font {}: {e}", source.display()))?;
    let decoded = wuff::decompress_woff2(&raw)
        .map_err(|e| format!("could not decode WOFF2 {}: {e:?}", source.display()))?;
    if decoded.len() < 12 || !is_valid_sfnt_magic(&decoded) {
        return Err(format!(
            "decoded font {} did not produce a valid SFNT header",
            source.display()
        ));
    }
    let parent = dest.parent().ok_or("font cache directory missing")?;
    let tmp = parent.join(format!(
        ".font-{}-{}.tmp",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let write_result = (|| -> Result<(), String> {
        let mut file = File::create(&tmp)
            .map_err(|e| format!("could not create cached font temp file: {e}"))?;
        file.write_all(&decoded)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("could not write cached font: {e}"))?;
        fs::rename(&tmp, dest).map_err(|e| format!("could not commit cached font: {e}"))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

fn list_woff2_files(source_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(source_dir)
        .map_err(|e| format!("could not read fonts directory {}: {e}", source_dir.display()))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("could not inspect font entry: {e}"))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("woff2") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn prepare_font_files(source_dir: &Path, cache_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let sources = list_woff2_files(source_dir)?;
    if sources.is_empty() {
        return Err(format!(
            "no bundled .woff2 fonts found in {}",
            source_dir.display()
        ));
    }
    fs::create_dir_all(cache_dir)
        .map_err(|e| format!("could not create font cache {}: {e}", cache_dir.display()))?;

    let mut expected_names = HashSet::with_capacity(sources.len());
    let mut plan = Vec::with_capacity(sources.len());
    for source in sources {
        let stem = source
            .file_stem()
            .ok_or_else(|| format!("invalid font filename {}", source.display()))?;
        let ext = expected_sfnt_extension(&source)?;
        let mut filename = OsString::from(stem);
        filename.push(".");
        filename.push(ext);
        let dest = cache_dir.join(&filename);
        expected_names.insert(filename);
        let cached = is_valid_sfnt_file(&dest);
        plan.push((source, dest, cached));
    }

    let decoded_paths: Vec<PathBuf> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(plan.len());
        for (source, dest, cached) in &plan {
            if *cached {
                handles.push((dest.clone(), None));
            } else {
                let src = source.clone();
                let dst = dest.clone();
                let handle = scope.spawn(move || decode_woff2_to_cache(&src, &dst));
                handles.push((dest.clone(), Some((source.clone(), handle))));
            }
        }
        let mut resolved = Vec::with_capacity(handles.len());
        for (dest, pending) in handles {
            match pending {
                None => resolved.push(dest),
                Some((source, handle)) => match handle.join() {
                    Ok(Ok(())) => resolved.push(dest),
                    Ok(Err(error)) => {
                        eprintln!("Font cache decode warning ({error}); falling back to bundled font");
                        resolved.push(source);
                    }
                    Err(_) => {
                        eprintln!(
                            "Font cache decode worker panicked for {}; falling back to bundled font",
                            source.display()
                        );
                        resolved.push(source);
                    }
                },
            }
        }
        resolved
    });

    if let Ok(entries) = fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str());
            if matches!(ext, Some("ttf" | "otf"))
                && !expected_names.contains(&entry.file_name())
            {
                let _ = fs::remove_file(&path);
            }
        }
    }

    Ok(decoded_paths)
}

pub struct FontRegistry {
    registered: Mutex<Vec<PathBuf>>,
}

impl FontRegistry {
    pub fn register_from_dirs(source_dir: &Path, cache_dir: &Path) -> Result<Self, String> {
        let files = prepare_font_files(source_dir, cache_dir)?;
        let mut registered = Vec::with_capacity(files.len());
        let mut errors = Vec::new();
        for path in files {
            match register_font_url(&path) {
                Ok(()) => registered.push(path),
                Err(error) => errors.push(error),
            }
        }
        if !errors.is_empty() {
            for path in &registered {
                let _ = unregister_font_url(path);
            }
            return Err(errors.join("; "));
        }
        Ok(Self {
            registered: Mutex::new(registered),
        })
    }

    pub fn unregister(&self) {
        let paths = match self.registered.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };
        for path in paths {
            if let Err(error) = unregister_font_url(&path) {
                eprintln!("{error}");
            }
        }
    }
}

impl Drop for FontRegistry {
    fn drop(&mut self) {
        self.unregister();
    }
}

fn resolve_source_dir(app: &AppHandle) -> Result<PathBuf, String> {
    if let Ok(resource_dir) = app.path().resource_dir() {
        let candidate = resource_dir.join("fonts");
        if candidate.is_dir() && list_woff2_files(&candidate).is_ok_and(|f| !f.is_empty()) {
            return Ok(candidate);
        }
    }
    #[cfg(debug_assertions)]
    {
        let dev_candidate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../build/fonts");
        if dev_candidate.is_dir() && list_woff2_files(&dev_candidate).is_ok_and(|f| !f.is_empty()) {
            return Ok(dev_candidate);
        }
    }
    Err("bundled fonts directory is unavailable".into())
}

fn cleanup_legacy_cache_dir(legacy_dir: &Path) {
    if !legacy_dir.is_dir() {
        return;
    }
    if let Ok(entries) = fs::read_dir(legacy_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("ttf" | "otf" | "woff2")
                )
            {
                let _ = unregister_font_url(&path);
            }
        }
    }
    let _ = fs::remove_dir_all(legacy_dir);
}

fn sandbox_readable_font_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let home = app.path().home_dir().map_err(|e| e.to_string())?;
    Ok(home
        .join("Library/Fonts")
        .join(format!(".{}", app.config().identifier)))
}

pub fn setup(app: &AppHandle) -> Result<(), String> {
    if app.try_state::<FontRegistry>().is_some() {
        return Ok(());
    }
    if let Ok(app_cache) = app.path().app_cache_dir() {
        cleanup_legacy_cache_dir(&app_cache.join("fonts"));
    }
    let source_dir = resolve_source_dir(app)?;
    // WebKit's WebContent Seatbelt sandbox blocks reading font files from
    // ~/Library/Caches, ~/Library/Application Support, and /tmp, while
    // allowing ~/Library/Fonts. Storing decoded SFNTs in a hidden dot-directory
    // under ~/Library/Fonts lets WebKit read them without Font Book or fontd
    // auto-activating them outside this app's session registration.
    let cache_dir = sandbox_readable_font_dir(app)?;
    let registry = FontRegistry::register_from_dirs(&source_dir, &cache_dir)?;
    let count = registry
        .registered
        .lock()
        .map(|paths| paths.len())
        .unwrap_or(0);
    let _ = crate::system::write_message(
        app,
        "info",
        &format!("[FONTS] registered count={count} scope=session"),
    );
    if !app.manage(registry) {
        // Another concurrent startup already registered fonts.
        return Ok(());
    }
    Ok(())
}

pub fn shutdown(app: &AppHandle) {
    if let Some(registry) = app.try_state::<FontRegistry>() {
        registry.unregister();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[link(name = "CoreText", kind = "framework")]
    extern "C" {
        fn CTFontCreateWithName(
            name: *const c_void,
            size: f64,
            matrix: *const c_void,
        ) -> *const c_void;
        fn CTFontCopyPostScriptName(font: *const c_void) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut u8,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
    }

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    static CORETEXT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn resolved_postscript_name(requested: &str) -> String {
        unsafe {
            let cf_name = CfRef(CFStringCreateWithBytes(
                std::ptr::null(),
                requested.as_ptr(),
                requested.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            ));
            assert!(!cf_name.0.is_null());
            let font = CfRef(CTFontCreateWithName(cf_name.0, 16.0, std::ptr::null()));
            assert!(!font.0.is_null());
            let ps = CfRef(CTFontCopyPostScriptName(font.0));
            assert!(!ps.0.is_null());
            let mut buf = [0u8; 256];
            assert_ne!(
                CFStringGetCString(
                    ps.0,
                    buf.as_mut_ptr(),
                    buf.len() as isize,
                    K_CF_STRING_ENCODING_UTF8
                ),
                0
            );
            let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..nul]).into_owned()
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "wuwatappo-fonts-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn decodes_caches_prunes_and_registers_all_bundled_fonts_with_coretext() {
        let _guard = CORETEXT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../build/fonts");
        assert!(
            source_dir.is_dir(),
            "Run npm run prepare:frontend before running Rust font tests"
        );
        let cache = TempDir::new("cache");
        let stale = cache.0.join("stale-obsolete-font.ttf");
        fs::write(&stale, b"stale").unwrap();

        let registry = FontRegistry::register_from_dirs(&source_dir, &cache.0).unwrap();
        assert!(!stale.exists(), "stale cached font should be pruned");

        let cached_files: Vec<_> = fs::read_dir(&cache.0)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(cached_files.len(), 12);
        for file in &cached_files {
            assert!(
                is_valid_sfnt_file(file),
                "expected valid SFNT file at {}",
                file.display()
            );
        }

        // Verify CoreText resolves every expected PostScript name used by CSS local().
        for ps_name in [
            "975MaruSC-Medium",
            "975MaruSC-Bold",
            "SourceHanSansCN-Medium",
            "SourceHanSansCN-Bold",
            "GenSenRoundedTW-M",
            "GenSenRoundedTW-B",
            "GenSenRounded2JP-M",
            "GenSenRounded2JP-B",
            "Prompt-Medium",
            "Prompt-Bold",
            "NanumGothicBold",
            "NanumGothicExtraBold",
        ] {
            assert_eq!(
                resolved_postscript_name(ps_name),
                ps_name,
                "CoreText did not resolve registered session font {ps_name}"
            );
        }

        // Warm re-registration (e.g. crash recovery on same cache URLs) succeeds cleanly
        // without rewriting cached files.
        let mtimes_before: Vec<_> = cached_files
            .iter()
            .map(|p| fs::metadata(p).unwrap().modified().unwrap())
            .collect();
        let duplicate = FontRegistry::register_from_dirs(&source_dir, &cache.0).unwrap();
        let mtimes_after: Vec<_> = cached_files
            .iter()
            .map(|p| fs::metadata(p).unwrap().modified().unwrap())
            .collect();
        assert_eq!(mtimes_before, mtimes_after);

        // Clean unregistration handles both the active registry and an already-unregistered one.
        registry.unregister();
        duplicate.unregister();
    }

    #[test]
    fn empty_source_directory_fails_explicitly() {
        let empty = TempDir::new("empty");
        let cache = TempDir::new("empty-cache");
        let err = FontRegistry::register_from_dirs(&empty.0, &cache.0)
            .err()
            .expect("empty font directory must return an error");
        assert!(err.contains("no bundled .woff2 fonts"));
    }

    #[test]
    fn legacy_cache_cleanup_unregisters_and_removes_directory() {
        let _guard = CORETEXT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../build/fonts");
        let legacy = TempDir::new("legacy-cache");
        let legacy_fonts = legacy.0.join("fonts");
        let registry = FontRegistry::register_from_dirs(&source_dir, &legacy_fonts).unwrap();
        assert_eq!(resolved_postscript_name("Prompt-Bold"), "Prompt-Bold");
        // Forget the registry without unregistering so we simulate an orphaned legacy registration.
        std::mem::forget(registry);
        cleanup_legacy_cache_dir(&legacy_fonts);
        assert!(!legacy_fonts.exists(), "legacy font cache directory should be removed");
        assert_ne!(
            resolved_postscript_name("Prompt-Bold"),
            "Prompt-Bold",
            "legacy session font registration should be unregistered"
        );
    }
}
