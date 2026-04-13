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

    // Patch uucode v0.2.0 in zig's global cache to bypass
    // `uucode_build_tables` entirely on hosts where zig can't spawn it
    // with the correct CWD (notably ARM64 Windows, both native and
    // x86_64-under-emulation). See `patch_uucode_cache` below.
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

    // Force baseline CPU when building for distribution. Without this,
    // zig auto-detects the build machine's CPU features (e.g., AVX-512
    // on GitHub Actions runners) and emits instructions that crash with
    // STATUS_ILLEGAL_INSTRUCTION (0xc000001d) on machines that lack
    // those features — even recent hardware like Intel Core Ultra 9.
    //
    // Set LIBGHOSTTY_CPU=native to optimize for the local CPU instead
    // (useful for development builds where the build and run machine
    // are the same).
    let cpu = env::var("LIBGHOSTTY_CPU").unwrap_or_else(|_| "baseline".to_string());
    build.arg(format!("-Dcpu={cpu}"));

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

/// Pre-generated `tables.zig` content for uucode v0.2.0 under ghostty's
/// pinned uucode config. Captured from a successful Mac build and
/// committed to this crate under `resources/`. Used by
/// `patch_uucode_cache` to bypass the `uucode_build_tables` run step
/// entirely — see that function's docs for why.
///
/// Regenerate this file when bumping `GHOSTTY_COMMIT` (since ghostty
/// controls the uucode config that determines the tables) by:
///
/// 1. Reverting `patch_uucode_cache` to a no-op temporarily
/// 2. `rm -rf ~/.cache/zig/p/uucode-0.2.0-*`
/// 3. `cargo build -p <something that depends on libghostty-vt-sys>`
///    on a platform where the uucode build works (any x86_64 Mac /
///    Linux / native x86_64 Windows)
/// 4. `find target -name tables.zig -path '*libghostty-vt-sys*'`
/// 5. Copy the first hit over `resources/uucode-v0.2.0-tables.zig`
/// 6. Re-enable `patch_uucode_cache`
const UUCODE_TABLES_ZIG: &[u8] =
    include_bytes!("resources/uucode-v0.2.0-tables.zig");

/// Patch uucode v0.2.0 in zig's global cache to bypass the
/// `uucode_build_tables` build step that breaks on ARM64 Windows.
///
/// # The bug we're working around
///
/// `uucode/src/build/Ucd.zig` reads ~15 UCD data files via
/// `std.fs.cwd().openFile("ucd/...", .{})`. That relies on the spawned
/// `uucode_build_tables` process having its CWD set to the uucode
/// package root — which uucode's `build.zig` tries to arrange via
/// `run_build_tables_exe.setCwd(b.path(""))`.
///
/// On native x86_64 Windows (GitHub CI runners), this works. On ARM64
/// Windows — both with native aarch64 zig and x86_64 zig under WoW
/// emulation — the Run step's cwd ends up pointing somewhere that
/// doesn't contain `ucd/UnicodeData.txt`, and `parseUnicodeData`
/// panics with `error.FileNotFound`. Two earlier workarounds both
/// failed:
///
/// - **Rewriting `setCwd` to `.{ .cwd_relative = b.build_root.path.? }`**:
///   the patch wrote correctly but the resulting cwd still wasn't the
///   uucode package dir, so parseUnicodeData still panicked.
/// - **Rewriting the file opens to use `@embedFile`**: zig's module
///   sandboxing rejected `@embedFile("../../ucd/UnicodeData.txt")`
///   with "embed of file outside package path" because the build
///   tables module's root is `src/build/tables.zig` and zig doesn't
///   let that module reach into `ucd/`.
///
/// # This fix: bypass the run step entirely
///
/// `uucode_build_tables` exists to generate `tables.zig` (a zig source
/// file containing the UCD data baked into lookup tables). The output
/// is a pure function of the uucode config, which ghostty controls via
/// its pinned uucode options. Since we pin ghostty at a fixed commit
/// (`GHOSTTY_COMMIT`), the config is fixed, so the generated
/// `tables.zig` is also fixed.
///
/// So: we pre-generate `tables.zig` on a working host (any platform
/// where the uucode build isn't broken), commit it to this crate as
/// `resources/uucode-v0.2.0-tables.zig`, and at build time we:
///
/// 1. Write the committed bytes to `<uucode_pkg>/tables.zig`
/// 2. Rewrite `uucode/build.zig` so `tables_path` points at
///    `b.path("tables.zig")` instead of the run step's output
///
/// The `run_build_tables_exe` declaration is silenced as unused. The
/// build graph never references the run step, so zig never tries to
/// spawn `uucode_build_tables.exe` at all, and the cwd problem is
/// moot.
///
/// # Idempotency and invalidation
///
/// The patch writes `tables.zig` to the uucode package dir and
/// rewrites `build.zig`. A versioned sentinel (`@bypass v3`) short-
/// circuits the second invocation. If ghostty's pin changes and the
/// committed `tables.zig` is regenerated, bump the sentinel version
/// so existing patched copies get re-patched.
///
/// If the cached uucode is purged (`rm -rf ~/.cache/zig/p/uucode-*`),
/// zig re-fetches fresh files and the patch re-applies on the next
/// build.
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

    // Versioned sentinel — bump the version suffix if the patch logic
    // changes in a way that requires re-applying on top of older
    // patched files.
    const PATCH_SENTINEL: &str =
        "// patched by libghostty-vt-sys build.rs @bypass v3";

    // Step 1: write the committed tables.zig to the uucode package dir
    // so that `b.path("tables.zig")` (from the patched build.zig) can
    // find it. This also acts as an idempotency signal: if the file
    // already exists and matches, we can short-circuit.
    let tables_path = uucode_dir.join("tables.zig");
    let mut need_write_tables = true;
    if let Ok(existing) = std::fs::read(&tables_path) {
        if existing == UUCODE_TABLES_ZIG {
            need_write_tables = false;
        }
    }
    if need_write_tables {
        // Clear read-only if zig marked it so.
        if let Ok(metadata) = std::fs::metadata(&tables_path) {
            let mut perms = metadata.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(&tables_path, perms);
            }
        }
        if let Err(e) = std::fs::write(&tables_path, UUCODE_TABLES_ZIG) {
            panic!(
                "patch_uucode_cache: failed to write {}: {e}\n\
                 This is fatal because the unpatched uucode will fail to \
                 build on ARM64 Windows.",
                tables_path.display()
            );
        }
        eprintln!(
            "patch_uucode_cache: wrote committed tables.zig to {}",
            tables_path.display()
        );
    }

    // Step 2: patch build.zig so tables_path points at our committed
    // file instead of the uucode_build_tables run step's output. Read
    // the file first so we can detect whether it already has the
    // current-version sentinel.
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

    if content.contains(PATCH_SENTINEL) {
        return;
    }

    // The three relevant lines we rewrite. The original shape:
    //
    //   const run_build_tables_exe = b.addRunArtifact(build_tables_exe);
    //   run_build_tables_exe.setCwd(b.path(""));
    //   const tables_path = run_build_tables_exe.addOutputFileArg("tables.zig");
    //
    // After: the run step is declared but explicitly marked unused
    // (via `_ = run_build_tables_exe;`), and `tables_path` is set to
    // the committed file via `b.path("tables.zig")`. The setCwd line
    // is removed because it operates on the unused run step.
    //
    // We tolerate an older v1 patch that rewrote the setCwd line to
    // `.cwd_relative`; that older form is also matched here.

    const OLD_V1_PATCHED: &str =
        "    const run_build_tables_exe = b.addRunArtifact(build_tables_exe);\n    \
         run_build_tables_exe.setCwd(.{ .cwd_relative = b.build_root.path.? }); // patched by libghostty-vt-sys build.rs\n    \
         const tables_path = run_build_tables_exe.addOutputFileArg(\"tables.zig\");";
    const OLD_ORIGINAL: &str =
        "    const run_build_tables_exe = b.addRunArtifact(build_tables_exe);\n    \
         run_build_tables_exe.setCwd(b.path(\"\"));\n    \
         const tables_path = run_build_tables_exe.addOutputFileArg(\"tables.zig\");";
    const NEW: &str =
        "    const run_build_tables_exe = b.addRunArtifact(build_tables_exe);\n    \
         _ = run_build_tables_exe; // patched by libghostty-vt-sys build.rs @bypass v3\n    \
         const tables_path = b.path(\"tables.zig\");";

    let patched = if content.contains(OLD_ORIGINAL) {
        content.replace(OLD_ORIGINAL, NEW)
    } else if content.contains(OLD_V1_PATCHED) {
        content.replace(OLD_V1_PATCHED, NEW)
    } else {
        eprintln!(
            "patch_uucode_cache: neither original nor v1-patched \
             setCwd/addOutputFileArg block found in {} — uucode may \
             have been updated upstream; re-verify the fix before \
             bumping.",
            build_zig.display()
        );
        return;
    };

    // Clear read-only attribute before writing, same as above.
    if let Ok(metadata) = std::fs::metadata(&build_zig) {
        let mut perms = metadata.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&build_zig, perms);
        }
    }

    match std::fs::write(&build_zig, &patched) {
        Ok(()) => eprintln!(
            "patch_uucode_cache: patched {} to bypass uucode_build_tables",
            build_zig.display()
        ),
        Err(e) => {
            panic!(
                "patch_uucode_cache: failed to write {}: {e}\n\
                 This is fatal because the unpatched uucode will fail to \
                 build on ARM64 Windows.",
                build_zig.display()
            );
        }
    }
}

/// OLD PATCH APPROACH — previously tried, kept here as a historical
/// comment. The @embedFile patch-up of runtime file opens ran into
/// zig's module sandbox which rejects `@embedFile` paths outside the
/// current module's source tree. Left this comment here so future-us
/// doesn't re-try the same approach without remembering why it
/// failed.
///
/// The previous iteration before that rewrote
/// `run_build_tables_exe.setCwd(b.path(""))` to
/// `setCwd(.{ .cwd_relative = b.build_root.path.? })`, which also
/// didn't work: even with the rewritten cwd, zig's Run step ended up
/// spawning the child with the wrong cwd anyway, so parseUnicodeData
/// still panicked with FileNotFound.
///
/// The current approach (above, `@bypass v3`) sidesteps the Run step
/// entirely by substituting a pre-generated tables.zig.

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
