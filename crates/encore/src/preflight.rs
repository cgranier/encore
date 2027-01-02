//! Deterministic, zero-execution launch preflight checks.
//!
//! Before dispatching a window launch through Hyprland `exec`, Encore can
//! check whether the resolved executable exists, is executable, and — for
//! dynamically linked ELF binaries — whether the dynamic linker can resolve
//! all required shared libraries under the launch environment.
//!
//! Invoking the binary's `PT_INTERP` dynamic linker in `--list` mode never
//! executes a single instruction of the target binary, spawns no long-lived
//! wrapper shell, and preserves Hyprland's native exec-rule PID tracking.

use crate::desktop::DesktopLaunch;
use crate::model::{LaunchStrategy, WindowEntry};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Result of resolving an executable name or path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveResult {
    Found(PathBuf),
    NotFound,
    PermissionDenied(PathBuf),
}

/// Definite, pre-dispatch launch failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightError {
    ExecutableNotFound {
        program: String,
    },
    PermissionDenied {
        program: String,
    },
    LibraryLoadError {
        program: String,
        missing_libs: Vec<String>,
    },
}

impl PreflightError {
    pub fn category(&self) -> &'static str {
        match self {
            Self::ExecutableNotFound { .. } => "executable_not_found",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::LibraryLoadError { .. } => "library_load_error",
        }
    }

    pub fn missing_libs(&self) -> &[String] {
        match self {
            Self::LibraryLoadError { missing_libs, .. } => missing_libs,
            _ => &[],
        }
    }

    /// Sanitized single-line diagnostic (no captured environment values,
    /// full argv with secrets, or user document paths).
    pub fn sanitized_detail(&self) -> String {
        match self {
            Self::ExecutableNotFound { program } => {
                format!("executable not found: {}", program_basename(program))
            }
            Self::PermissionDenied { program } => {
                format!("executable is not runnable (permission denied): {}", program_basename(program))
            }
            Self::LibraryLoadError {
                program,
                missing_libs,
            } => format!(
                "{} is missing shared library: {}",
                program_basename(program),
                missing_libs.join(", ")
            ),
        }
    }
}

fn program_basename(program: &str) -> &str {
    Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(program)
}

fn is_executable_file(path: &Path) -> Option<bool> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return Some(false);
    }
    Some((meta.permissions().mode() & 0o111) != 0)
}

/// Resolve `program` either directly (if it contains `/`) or along `PATH`
/// (preferring `PATH` from `env_override` when present).
pub fn resolve_executable(
    program: &str,
    env_override: Option<&BTreeMap<String, String>>,
) -> ResolveResult {
    if program.is_empty() {
        return ResolveResult::NotFound;
    }
    if program.contains('/') {
        let p = PathBuf::from(program);
        return match is_executable_file(&p) {
            Some(true) => ResolveResult::Found(p),
            Some(false) => ResolveResult::PermissionDenied(p),
            None => ResolveResult::NotFound,
        };
    }
    let path_var = env_override
        .and_then(|e| e.get("PATH").cloned())
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    let mut denied: Option<PathBuf> = None;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(program);
        match is_executable_file(&candidate) {
            Some(true) => return ResolveResult::Found(candidate),
            Some(false) if denied.is_none() => denied = Some(candidate),
            _ => {}
        }
    }
    match denied {
        Some(p) => ResolveResult::PermissionDenied(p),
        None => ResolveResult::NotFound,
    }
}

/// A relative program path (`build/bin/app`) names a file under the window's
/// working directory, because the launch command `cd`s there before `exec`.
/// Bare names are left for the `PATH` search.
fn anchor_program<'a>(program: &'a str, cwd: Option<&str>) -> Cow<'a, str> {
    match cwd {
        Some(cwd) if program.contains('/') && Path::new(program).is_relative() => {
            Cow::Owned(Path::new(cwd).join(program).to_string_lossy().into_owned())
        }
        _ => Cow::Borrowed(program),
    }
}

/// Whether `desktop`'s executable resolves to a distinct file from `argv0`
/// (e.g., `/usr/bin/ebook-viewer` wrapper vs `/opt/calibre/bin/ebook-viewer`).
pub fn desktop_launcher_distinct(
    argv0: Option<&str>,
    cwd: Option<&str>,
    desktop: Option<&DesktopLaunch>,
    env_override: Option<&BTreeMap<String, String>>,
) -> bool {
    let (Some(a0), Some(d)) = (argv0, desktop) else {
        return false;
    };
    let Some(d0) = d.argv.first().map(String::as_str) else {
        return false;
    };
    let a0 = anchor_program(a0, cwd);
    let ResolveResult::Found(pa) = resolve_executable(&a0, env_override) else {
        return false;
    };
    let ResolveResult::Found(pd) = resolve_executable(d0, None) else {
        return false;
    };
    let ca = fs::canonicalize(&pa).unwrap_or(pa);
    let cd = fs::canonicalize(&pd).unwrap_or(pd);
    ca != cd
}

/// Whether `argv` carries positional (non-flag) arguments beyond what
/// `desktop.argv` already specifies — used so a desktop-entry fallback never
/// silently drops a specific document or project path.
pub fn has_unpreserved_positional_args(argv: &[String], desktop: &DesktopLaunch) -> bool {
    if argv.len() <= 1 {
        return false;
    }
    let desktop_tail = if desktop.argv.len() > 1 {
        &desktop.argv[1..]
    } else {
        &[]
    };
    let mut skip_next = false;
    for arg in &argv[1..] {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            return true;
        }
        if arg.starts_with('-') {
            // Common single-value options like `--profile foo` or `-p foo`
            // are not positional documents, though `--flag=val` is self-contained.
            if !arg.contains('=') && matches!(arg.as_str(), "-p" | "--profile" | "--class") {
                skip_next = true;
            }
            continue;
        }
        if !desktop_tail.iter().any(|da| da == arg) {
            return true;
        }
    }
    false
}

/// Extract the ELF `PT_INTERP` path from a dynamically linked Linux binary,
/// returning `None` for scripts, static binaries, or non-ELF files.
pub fn elf_interp(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    parse_elf_interp(&buf)
}

fn parse_elf_interp(buf: &[u8]) -> Option<String> {
    if buf.len() < 52 || &buf[0..4] != b"\x7fELF" {
        return None;
    }
    let class = buf[4]; // 1 = ELF32, 2 = ELF64
    let endian = buf[5]; // 1 = little, 2 = big
    let le = match endian {
        1 => true,
        2 => false,
        _ => return None,
    };

    let read_u16 = |off: usize| -> Option<u16> {
        let bytes: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    };
    let read_u64 = |off: usize| -> Option<u64> {
        let bytes: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
        Some(if le {
            u64::from_le_bytes(bytes)
        } else {
            u64::from_be_bytes(bytes)
        })
    };

    const PT_INTERP: u32 = 3;
    let (phoff, phentsize, phnum) = match class {
        2 => {
            if buf.len() < 64 {
                return None;
            }
            (
                usize::try_from(read_u64(32)?).ok()?,
                usize::from(read_u16(54)?),
                usize::from(read_u16(56)?),
            )
        }
        1 => (
            usize::try_from(read_u32(28)?).ok()?,
            usize::from(read_u16(42)?),
            usize::from(read_u16(44)?),
        ),
        _ => return None,
    };

    if phentsize == 0 || phnum > 256 {
        return None;
    }

    for i in 0..phnum {
        let off = phoff.checked_add(i.checked_mul(phentsize)?)?;
        let p_type = read_u32(off)?;
        if p_type != PT_INTERP {
            continue;
        }
        let (p_offset, p_filesz) = match class {
            2 => (
                usize::try_from(read_u64(off + 8)?).ok()?,
                usize::try_from(read_u64(off + 32)?).ok()?,
            ),
            1 => (
                usize::try_from(read_u32(off + 4)?).ok()?,
                usize::try_from(read_u32(off + 16)?).ok()?,
            ),
            _ => return None,
        };
        if p_filesz == 0 || p_filesz > 4096 {
            return None;
        }
        let end = p_offset.checked_add(p_filesz)?;
        let raw = buf.get(p_offset..end)?;
        let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let interp = std::str::from_utf8(&raw[..nul]).ok()?.trim().to_string();
        if interp.starts_with('/') && looks_like_dynamic_linker(&interp) {
            return Some(interp);
        }
        return None;
    }
    None
}

fn looks_like_dynamic_linker(interp: &str) -> bool {
    let Some(base) = Path::new(interp).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    base.starts_with("ld-linux")
        || base.starts_with("ld-musl")
        || base.starts_with("ld64.so")
        || base.starts_with("ld.so")
}

/// Parse `ld.so --list` stdout and stderr for missing shared library SONAMEs.
///
/// Covers both glibc/musl `libfoo.so => not found` list output and glibc's
/// `error while loading shared libraries: libfoo.so: cannot open shared object file`
/// stderr diagnostic when `--list` aborts with exit 127.
pub fn parse_ld_list_missing(stdout: &str, stderr: &str) -> Vec<String> {
    let mut missing = Vec::new();
    let mut push_unique = |raw: &str| {
        let soname = program_basename(raw.trim());
        if !soname.is_empty() && !missing.iter().any(|m| m == soname) {
            missing.push(soname.to_string());
        }
    };
    for line in stdout.lines().chain(stderr.lines()) {
        if let Some((lhs, rhs)) = line.split_once("=>") {
            if rhs.trim() == "not found" {
                push_unique(lhs);
                continue;
            }
        }
        if let Some((_, rest)) = line.split_once("error while loading shared libraries:") {
            let soname = rest.split(':').next().unwrap_or("").trim();
            if !soname.is_empty() {
                push_unique(soname);
            }
        }
    }
    missing
}

/// Use the ELF's own dynamic linker in `--list` mode to detect missing shared
/// libraries under `launch_env`, without executing the target binary.
pub fn check_elf_libraries(exe: &Path, launch_env: &BTreeMap<String, String>) -> Vec<String> {
    let Some(interp) = elf_interp(exe) else {
        return Vec::new();
    };
    if !Path::new(&interp).exists() {
        return Vec::new();
    }
    let Ok(out) = Command::new(&interp)
        .arg("--list")
        .arg(exe)
        .envs(launch_env)
        .output()
    else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_ld_list_missing(&stdout, &stderr)
}

/// Preflight check for a [`DesktopLaunch`] entry.
pub fn check_desktop_launch(desktop: &DesktopLaunch) -> Result<(), PreflightError> {
    let program = if desktop.terminal {
        "xdg-terminal-exec"
    } else {
        match desktop.argv.first().map(String::as_str) {
            Some(p) if !p.is_empty() => p,
            _ => return Ok(()),
        }
    };
    let empty_env = BTreeMap::new();
    check_program_with_env(program, &empty_env)
}

fn check_program_with_env(
    program: &str,
    launch_env: &BTreeMap<String, String>,
) -> Result<(), PreflightError> {
    match resolve_executable(program, Some(launch_env)) {
        ResolveResult::NotFound => Err(PreflightError::ExecutableNotFound {
            program: program.to_string(),
        }),
        ResolveResult::PermissionDenied(_) => Err(PreflightError::PermissionDenied {
            program: program.to_string(),
        }),
        ResolveResult::Found(path) => {
            let missing = check_elf_libraries(&path, launch_env);
            if missing.is_empty() {
                Ok(())
            } else {
                Err(PreflightError::LibraryLoadError {
                    program: program.to_string(),
                    missing_libs: missing,
                })
            }
        }
    }
}

/// Run deterministic pre-dispatch checks for a window entry.
///
/// Explicit shell `command` overrides are skipped because they may be
/// arbitrary shell pipelines or assignments (`FOO=1 bar && baz`).
pub fn check_launch(w: &WindowEntry) -> Result<(), PreflightError> {
    match w.launch.strategy() {
        LaunchStrategy::Override | LaunchStrategy::None => Ok(()),
        LaunchStrategy::Desktop => {
            if let Some(d) = w.launch.desktop.as_ref().filter(|d| d.relaunch) {
                check_desktop_launch(d)
            } else {
                Ok(())
            }
        }
        LaunchStrategy::NewWindow
        | LaunchStrategy::Terminal
        | LaunchStrategy::Browser
        | LaunchStrategy::Argv => {
            let argv = w.launch.effective_argv();
            let Some(program) = argv.first().map(String::as_str) else {
                return Ok(());
            };
            let program = anchor_program(program, w.launch.effective_cwd());
            check_program_with_env(&program, &w.launch.env)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::DesktopKind;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "encore-preflight-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_ld_list_extracts_sanitized_sonames() {
        let sample = "\
\tlinux-vdso.so.1 (0x00007fff00000000)
\tlibcalibre-launcher.so => not found
\tlibc.so.6 => /usr/lib/libc.so.6 (0x00007f0000000000)
\t/opt/private/libcustom.so.1 => not found
\tlibcalibre-launcher.so => not found
";
        assert_eq!(
            parse_ld_list_missing(
                sample,
                "/opt/app/bin/viewer: error while loading shared libraries: libcalibre-launcher.so: cannot open shared object file: No such file or directory\n"
            ),
            vec!["libcalibre-launcher.so", "libcustom.so.1"]
        );
        assert_eq!(
            parse_ld_list_missing(
                "",
                "/opt/private/app: error while loading shared libraries: libonly-stderr.so.2: cannot open shared object file\n"
            ),
            vec!["libonly-stderr.so.2"]
        );
    }

    #[test]
    fn resolve_detects_missing_and_non_executable_files() {
        let dir = tmp_dir("resolve");
        let missing = dir.join("nope");
        assert_eq!(
            resolve_executable(missing.to_str().unwrap(), None),
            ResolveResult::NotFound
        );

        let noexec = dir.join("noexec");
        fs::write(&noexec, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&noexec, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            resolve_executable(noexec.to_str().unwrap(), None),
            ResolveResult::PermissionDenied(noexec.clone())
        );

        fs::set_permissions(&noexec, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_executable(noexec.to_str().unwrap(), None),
            ResolveResult::Found(noexec)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn elf_interp_ignores_scripts_and_parses_real_elf() {
        let dir = tmp_dir("interp");
        let script = dir.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        assert_eq!(elf_interp(&script), None);

        // /usr/bin/true (or /bin/true) is a real dynamically linked ELF on Linux.
        let probe = if Path::new("/usr/bin/true").exists() {
            Path::new("/usr/bin/true")
        } else {
            Path::new("/bin/true")
        };
        if let Some(interp) = elf_interp(probe) {
            assert!(looks_like_dynamic_linker(&interp));
            assert!(check_elf_libraries(probe, &BTreeMap::new()).is_empty());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_program_resolves_against_launch_cwd() {
        let dir = tmp_dir("relative");
        fs::create_dir_all(dir.join("build/bin")).unwrap();
        let app = dir.join("build/bin/app");
        fs::write(&app, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();

        let mut w: WindowEntry = serde_json::from_value(serde_json::json!({
            "class": "app", "initial_class": "app", "title": "App",
            "workspace_id": 1, "workspace_name": "1", "monitor": "DP-1",
            "floating": false, "pinned": false, "fullscreen": 0,
            "at": [0, 0], "size": [800, 600], "pid": 1,
            "launch": { "argv": ["build/bin/app"], "cwd": dir.to_str().unwrap() }
        }))
        .unwrap();
        assert_eq!(check_launch(&w), Ok(()));
        let desktop = DesktopLaunch {
            kind: DesktopKind::Class,
            id: Some("app".into()),
            file: None,
            argv: vec!["/bin/sh".into()],
            cwd: None,
            terminal: false,
            relaunch: false,
        };
        assert!(desktop_launcher_distinct(
            Some("build/bin/app"),
            w.launch.effective_cwd(),
            Some(&desktop),
            None,
        ));

        w.launch.cwd = Some(dir.join("elsewhere").to_string_lossy().into_owned());
        assert_eq!(
            check_launch(&w).unwrap_err().category(),
            "executable_not_found"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn distinct_desktop_launcher_compares_resolved_paths() {
        let dir = tmp_dir("distinct");
        let wrapper = dir.join("wrapper-viewer");
        let inner = dir.join("inner-viewer");
        fs::write(&wrapper, "#!/bin/sh\n").unwrap();
        fs::write(&inner, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o755)).unwrap();

        let desktop = DesktopLaunch {
            kind: DesktopKind::Class,
            id: Some("example-viewer".into()),
            file: None,
            argv: vec![wrapper.to_string_lossy().into_owned(), "--detach".into()],
            cwd: None,
            terminal: false,
            relaunch: false,
        };
        assert!(desktop_launcher_distinct(
            Some(inner.to_str().unwrap()),
            None,
            Some(&desktop),
            None
        ));
        assert!(!desktop_launcher_distinct(
            Some(wrapper.to_str().unwrap()),
            None,
            Some(&desktop),
            None
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn positional_document_args_guard_prevents_dropping_files() {
        let desktop = DesktopLaunch {
            kind: DesktopKind::Class,
            id: Some("example-viewer".into()),
            file: None,
            argv: vec!["/usr/bin/ebook-viewer".into(), "--detach".into()],
            cwd: None,
            terminal: false,
            relaunch: false,
        };
        assert!(!has_unpreserved_positional_args(
            &["/opt/calibre/bin/ebook-viewer".into(), "--detach".into()],
            &desktop
        ));
        assert!(has_unpreserved_positional_args(
            &[
                "/opt/calibre/bin/ebook-viewer".into(),
                "--detach".into(),
                "/home/user/book.epub".into()
            ],
            &desktop
        ));
    }

    #[test]
    fn elf_missing_shared_library_detected_and_resolved_by_launch_env_or_wrapper() {
        // Requires a C compiler to build a tiny disposable shared library + ELF
        // without RPATH/RUNPATH. Skip cleanly if no compiler is present.
        let cc = if Command::new("cc").arg("--version").output().is_ok() {
            "cc"
        } else if Command::new("gcc").arg("--version").output().is_ok() {
            "gcc"
        } else {
            return;
        };
        let dir = tmp_dir("elf-missing-so");
        let lib_dir = dir.join("private_lib");
        fs::create_dir_all(&lib_dir).unwrap();
        let lib_c = dir.join("helper.c");
        let main_c = dir.join("app.c");
        let lib_so = lib_dir.join("libencore_fixture_missing.so");
        let app_bin = dir.join("fixture_app");
        let wrapper = dir.join("fixture_wrapper");

        fs::write(&lib_c, "int encore_fixture_fn(void) { return 42; }\n").unwrap();
        fs::write(
            &main_c,
            "extern int encore_fixture_fn(void);\nint main(void) { return encore_fixture_fn() == 42 ? 0 : 1; }\n",
        )
        .unwrap();

        let st_lib = Command::new(cc)
            .args(["-shared", "-fPIC", "-Wl,-soname,libencore_fixture_missing.so"])
            .arg(&lib_c)
            .arg("-o")
            .arg(&lib_so)
            .status()
            .unwrap();
        assert!(st_lib.success());

        // Link without RPATH/RUNPATH so raw execution fails without LD_LIBRARY_PATH.
        let st_bin = Command::new(cc)
            .arg(&main_c)
            .arg(format!("-L{}", lib_dir.display()))
            .arg("-lencore_fixture_missing")
            .arg("-o")
            .arg(&app_bin)
            .status()
            .unwrap();
        assert!(st_bin.success());

        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexport LD_LIBRARY_PATH='{}'\nexec '{}'\n",
                lib_dir.display(),
                app_bin.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

        let mut w = WindowEntry {
            class: "fixture-app".into(),
            initial_class: "fixture-app".into(),
            title: "Secret Book Title".into(),
            workspace_id: 1,
            workspace_name: "1".into(),
            monitor: "DP-1".into(),
            floating: false,
            pinned: false,
            fullscreen: 0,
            at: [0, 0],
            size: [800, 600],
            pid: 1,
            launch: crate::model::Launch {
                argv: vec![app_bin.to_string_lossy().into_owned()],
                desktop: Some(DesktopLaunch {
                    kind: DesktopKind::Class,
                    id: Some("fixture-app".into()),
                    file: None,
                    argv: vec![wrapper.to_string_lossy().into_owned()],
                    cwd: None,
                    terminal: false,
                    relaunch: false,
                }),
                ..Default::default()
            },
            secondary: false,
            disabled: false,
            tiled_layout: None,
            group: None,
            group_index: None,
        };

        // 1. Raw replay without LD_LIBRARY_PATH -> deterministic library_load_error!
        let err = check_launch(&w).unwrap_err();
        assert_eq!(err.category(), "library_load_error");
        assert_eq!(err.missing_libs(), &["libencore_fixture_missing.so"]);
        assert!(desktop_launcher_distinct(
            w.launch.argv.first().map(String::as_str),
            None,
            w.launch.desktop.as_ref(),
            Some(&w.launch.env),
        ));

        // 2. Preserving LD_LIBRARY_PATH via launch.env -> passes preflight!
        w.launch.env.insert(
            "LD_LIBRARY_PATH".into(),
            lib_dir.to_string_lossy().into_owned(),
        );
        assert_eq!(check_launch(&w), Ok(()));

        // 3. Opting into distinct desktop wrapper (without LD_LIBRARY_PATH) -> passes preflight!
        w.launch.env.clear();
        w.launch.desktop.as_mut().unwrap().relaunch = true;
        assert_eq!(check_launch(&w), Ok(()));

        let _ = fs::remove_dir_all(&dir);
    }
}
