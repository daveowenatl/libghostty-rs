use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Pinned ghostty commit. Update this to pull a newer version.
const GHOSTTY_REPO: &str = "https://github.com/ghostty-org/ghostty.git";
const GHOSTTY_COMMIT: &str = "bebca84668947bfc92b9a30ed58712e1c34eee1d";

/// uucode v0.2.0 source URL, as referenced by ghostty's build.zig.zon.
/// We need to patch the cached copy before zig runs the build, so we
/// fetch it here explicitly to guarantee the package is present in the
/// zig global cache with this exact hash-name.
const UUCODE_URL: &str =
    "https://deps.files.ghostty.org/uucode-0.2.0-ZZjBPqZVVABQepOqZHR7vV_NcaN-wats0IB6o-Exj6m9.tar.gz";
const UUCODE_CACHE_DIRNAME: &str =
    "uucode-0.2.0-ZZjBPqZVVABQepOqZHR7vV_NcaN-wats0IB6o-Exj6m9";

fn main() {
    // docs.rs has no Zig toolchain. The checked-in bindings in src/bindings.rs
    // are enough for generating documentation, so skip the entire native
    // build when running under docs.rs.
    if env::var("DOCS_RS").is_ok() {
        return;
    }

    println!("cargo:rerun-if-env-changed=LIBGHOSTTY_VT_SYS_NO_VENDOR");
    println!("cargo:rerun-if-env-changed=GHOSTTY_SOURCE_DIR");
    println!("cargo:rerun-if-env-changed=TARGET");
    println!("cargo:rerun-if-env-changed=HOST");
    println!("cargo:rerun-if-changed=crates/libghostty-vt-sys/build.rs");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let target = env::var("TARGET").expect("TARGET must be set");
    let host = env::var("HOST").expect("HOST must be set");

    // Locate ghostty source: env override > fetch into OUT_DIR.
    let ghostty_dir = match env::var("GHOSTTY_SOURCE_DIR") {
        Ok(dir) => {
            let p = PathBuf::from(dir);
            assert!(
                p.join("build.zig").exists(),
                "GHOSTTY_SOURCE_DIR does not contain build.zig: {}",
                p.display()
            );
            p
        }
        Err(_) => fetch_ghostty(&out_dir),
    };

    // Patch uucode v0.2.0 in zig's global cache to work around a
    // `b.path("")`-based `setCwd` bug that breaks the build on ARM64
    // Windows (and possibly any non-native-x86_64 host). See the
    // `patch_uucode_cache` function below for the full explanation.
    patch_uucode_cache();

    // Build libghostty-vt via zig.
    let install_prefix = out_dir.join("ghostty-install");

    let mut build = Command::new("zig");
    build
        .arg("build")
        .arg("-Demit-lib-vt")
        .arg("--prefix")
        .arg(&install_prefix)
        .current_dir(&ghostty_dir);

    // Only pass -Dtarget when cross-compiling. For native builds, let zig
    // auto-detect the host (matches how ghostty's own CMakeLists.txt works).
    if target != host {
        let zig_target = zig_target(&target);
        build.arg(format!("-Dtarget={zig_target}"));
    }

    run(build, "zig build");

    let include_dir = install_prefix.join("include");
    let search_dirs = library_search_dirs(&target, &install_prefix);
    let candidates = library_artifact_candidates(&target);

    let found = search_dirs
        .iter()
        .any(|dir| candidates.iter().any(|name| dir.join(name).exists()));
    assert!(
        found,
        "no library artifact found; searched {:?} for {:?}",
        search_dirs, candidates
    );
    assert!(
        include_dir.join("ghostty").join("vt.h").exists(),
        "expected header at {}",
        include_dir.join("ghostty").join("vt.h").display()
    );

    for dir in &search_dirs {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
    println!("cargo:rustc-link-lib=dylib=ghostty-vt");
    println!("cargo:include={}", include_dir.display());
}

/// Clone ghostty at the pinned commit into OUT_DIR/ghostty-src.
/// Reuses an existing clone if the commit matches.
fn fetch_ghostty(out_dir: &Path) -> PathBuf {
    let src_dir = out_dir.join("ghostty-src");
    let stamp = src_dir.join(".ghostty-commit");

    // Skip fetch if we already have the right commit.
    if stamp.exists()
        && let Ok(existing) = std::fs::read_to_string(&stamp)
            && existing.trim() == GHOSTTY_COMMIT {
                return src_dir;
            }

    // Clean and clone fresh.
    if src_dir.exists() {
        std::fs::remove_dir_all(&src_dir)
            .unwrap_or_else(|e| panic!("failed to remove {}: {e}", src_dir.display()));
    }

    eprintln!("Fetching ghostty {GHOSTTY_COMMIT} ...");

    let mut clone = Command::new("git");
    clone
        .arg("clone")
        .arg("--filter=blob:none")
        .arg("--no-checkout")
        .arg(GHOSTTY_REPO)
        .arg(&src_dir);
    run(clone, "git clone ghostty");

    let mut checkout = Command::new("git");
    checkout
        .arg("checkout")
        .arg(GHOSTTY_COMMIT)
        .current_dir(&src_dir);
    run(checkout, "git checkout ghostty commit");

    std::fs::write(&stamp, GHOSTTY_COMMIT).unwrap_or_else(|e| panic!("failed to write stamp: {e}"));

    src_dir
}

fn run(mut command: Command, context: &str) {
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("failed to execute {context}: {error}"));
    assert!(status.success(), "{context} failed with status {status}");
}

/// Patch uucode v0.2.0 in zig's global cache to fix a `setCwd` bug that
/// breaks the build on ARM64 Windows (and likely any non-native-x86_64
/// host targeting Windows).
///
/// # The bug
///
/// `uucode/build.zig:464` has:
///
/// ```zig
/// const run_build_tables_exe = b.addRunArtifact(build_tables_exe);
/// run_build_tables_exe.setCwd(b.path(""));
/// ```
///
/// `b.path("")` is meant to be "the uucode package's build root" — the
/// directory that contains `ucd/UnicodeData.txt` which the spawned
/// `uucode_build_tables` process reads via `std.fs.cwd().openFile`.
///
/// On native x86_64 Windows (GitHub CI runners), this works: zig
/// resolves `b.path("")` to an absolute path and the child process sees
/// the uucode package dir as its CWD. On ARM64 Windows — both with
/// native aarch64 zig and x86_64 zig under WoW emulation — the empty
/// LazyPath resolves to an empty string, which zig's Run step treats as
/// "don't change cwd", and the child inherits the parent zig process's
/// CWD (which is the ghostty build root, not the uucode package root).
/// `ucd/UnicodeData.txt` isn't in ghostty's build root, so
/// `parseUnicodeData` panics with `error.FileNotFound` and the build
/// fails before ghostty's `build_tables.zig` ever runs.
///
/// # The fix
///
/// Rewrite that one line to use `.{ .cwd_relative = b.build_root.path.? }`,
/// which is an explicit absolute-path CWD based on zig's build_root
/// directory. `build_root.path` is always an absolute filesystem path
/// when it's non-null, and for a dependency build it points at the
/// dependency's cached package dir — which is exactly where
/// `ucd/UnicodeData.txt` lives.
///
/// # Why patch the cache instead of forking uucode
///
/// Because ghostty pins uucode v0.2.0 by hash in its `build.zig.zon`,
/// and we'd have to fork both uucode (to apply the fix) AND ghostty (to
/// update the hash to point at our fork) AND maintain both forks until
/// upstream catches up. Patching the cached copy is a much smaller
/// surface area: one file, applied idempotently on every build, easy
/// to remove in one diff when ghostty moves past uucode 0.2.0 or
/// upstream fixes the `b.path("")` resolution bug.
///
/// # Idempotency
///
/// The patch checks for a sentinel string before rewriting, so
/// re-running `cargo build` is a no-op after the first patch applies.
/// If the zig cache is purged or the uucode package is re-fetched, the
/// patch runs again on the next build.
fn patch_uucode_cache() {
    let uucode_dir = match zig_global_cache_dir() {
        Some(cache) => cache.join("p").join(UUCODE_CACHE_DIRNAME),
        None => {
            eprintln!(
                "patch_uucode_cache: could not determine zig global cache dir; \
                 skipping uucode patch. If this is ARM64 Windows or a similar \
                 non-native-x86_64 host, the build may fail in uucode's \
                 parseUnicodeData step with error.FileNotFound."
            );
            return;
        }
    };

    // Ensure uucode is present in the cache. `zig fetch <url>` is
    // idempotent: if the hash-named dir already exists, zig just
    // confirms it and exits. If it doesn't, zig downloads the tarball
    // and extracts it.
    if !uucode_dir.exists() {
        eprintln!(
            "patch_uucode_cache: fetching uucode into zig global cache ({})",
            uucode_dir.display()
        );
        let mut fetch = Command::new("zig");
        fetch.arg("fetch").arg(UUCODE_URL);
        // Fetch failures are non-fatal here — the subsequent `zig build`
        // will trigger the fetch again and fail loudly if something is
        // genuinely wrong. We just want to give ourselves a chance to
        // patch before the main build runs.
        let _ = fetch.status();
    }

    let build_zig = uucode_dir.join("build.zig");
    if !build_zig.exists() {
        eprintln!(
            "patch_uucode_cache: {} does not exist; skipping patch",
            build_zig.display()
        );
        return;
    }

    let content = match std::fs::read_to_string(&build_zig) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "patch_uucode_cache: failed to read {}: {e}",
                build_zig.display()
            );
            return;
        }
    };

    // Sentinel comment we inject alongside the patch — if present, the
    // file has already been patched and we can short-circuit.
    const PATCH_SENTINEL: &str = "// patched by libghostty-vt-sys build.rs";

    if content.contains(PATCH_SENTINEL) {
        return;
    }

    // The exact string we replace. If this substring doesn't match —
    // because upstream uucode changed the line, or we got the wrong
    // cached version — we bail out without modifying anything and let
    // the zig build either succeed (on hosts where `b.path("")` works)
    // or fail loudly (on hosts where it doesn't).
    const OLD: &str = "run_build_tables_exe.setCwd(b.path(\"\"));";
    const NEW: &str = "run_build_tables_exe.setCwd(.{ .cwd_relative = b.build_root.path.? }); // patched by libghostty-vt-sys build.rs";

    if !content.contains(OLD) {
        eprintln!(
            "patch_uucode_cache: expected string not found in {} — \
             skipping patch. Uucode may have been updated upstream; \
             re-verify the fix before bumping.",
            build_zig.display()
        );
        return;
    }

    let patched = content.replace(OLD, NEW);

    match std::fs::write(&build_zig, patched) {
        Ok(()) => eprintln!("patch_uucode_cache: patched {}", build_zig.display()),
        Err(e) => eprintln!(
            "patch_uucode_cache: failed to write {}: {e}",
            build_zig.display()
        ),
    }
}

/// Determine zig's global cache directory, using the same lookup order
/// zig itself uses at runtime: `ZIG_GLOBAL_CACHE_DIR` env var, then the
/// platform default (`$XDG_CACHE_HOME/zig` or `~/.cache/zig` on Unix,
/// `%LOCALAPPDATA%\zig` on Windows).
fn zig_global_cache_dir() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("ZIG_GLOBAL_CACHE_DIR") {
        return Some(PathBuf::from(explicit));
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local_appdata) = env::var("LOCALAPPDATA") {
            return Some(PathBuf::from(local_appdata).join("zig"));
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(xdg) = env::var("XDG_CACHE_HOME") {
            return Some(PathBuf::from(xdg).join("zig"));
        }
        if let Ok(home) = env::var("HOME") {
            return Some(PathBuf::from(home).join(".cache").join("zig"));
        }
    }

    None
}

/// Returns directories to search for the built library artifact.
/// On Windows, Zig may place the DLL in `bin/` and the import lib in `lib/`,
/// so both are included.
fn library_search_dirs(target: &str, install_prefix: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![install_prefix.join("lib")];
    if target.contains("windows") {
        dirs.push(install_prefix.join("bin"));
    }
    dirs
}

/// Returns candidate filenames for the shared library artifact, ordered by
/// preference.  The build assertion succeeds if any one of these exists in
/// any of the search directories.
fn library_artifact_candidates(target: &str) -> &'static [&'static str] {
    if target.contains("darwin") {
        &["libghostty-vt.0.1.0.dylib", "libghostty-vt.dylib"]
    } else if target.contains("windows-gnu") {
        &["libghostty-vt.dll.a", "ghostty-vt.dll", "ghostty-vt.lib"]
    } else if target.contains("windows-msvc") {
        &["ghostty-vt.lib", "ghostty-vt.dll", "libghostty-vt.dll.lib"]
    } else {
        &["libghostty-vt.so.0.1.0", "libghostty-vt.so"]
    }
}

fn zig_target(target: &str) -> String {
    let value = match target {
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl",
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl",
        "aarch64-apple-darwin" => "aarch64-macos-none",
        "x86_64-apple-darwin" => "x86_64-macos-none",
        "x86_64-pc-windows-gnu" => "x86_64-windows-gnu",
        "aarch64-pc-windows-gnullvm" => "aarch64-windows-gnu",
        "x86_64-pc-windows-msvc" => "x86_64-windows-msvc",
        "aarch64-pc-windows-msvc" => "aarch64-windows-msvc",
        other => panic!("unsupported Rust target for vendored build: {other}"),
    };
    value.to_owned()
}
