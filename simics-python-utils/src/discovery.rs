// Copyright (C) 2024 Intel Corporation
// SPDX-License-Identifier: Apache-2.0

use crate::{environment::PackageSource, PythonEnvironment, PythonVersion};
use anyhow::{anyhow, Result};
use std::{
    env,
    fs::read_dir,
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(not(windows))]
/// The name of the binary/library/object subdirectory on linux systems
pub const HOST_DIRNAME: &str = "linux64";

#[cfg(windows)]
/// The name of the binary/library/object subdirectory on Windows systems
pub const HOST_DIRNAME: &str = "win64";

/// Environment variable name for Python include path override
pub const PYTHON3_INCLUDE_ENV: &str = "PYTHON3_INCLUDE";
/// Environment variable name for Python library path override
pub const PYTHON3_LDFLAGS_ENV: &str = "PYTHON3_LDFLAGS";

// ============================================================================
// Platform Configuration - All platform differences centralized here
// ============================================================================

/// Platform-specific configuration for Python library discovery
#[derive(Debug, Clone)]
struct PlatformConfig {
    /// Subdirectory components from base_path to library directory
    /// Unix: ["sys", "lib"], Windows: ["lib"]
    lib_subdir: &'static [&'static str],
    /// Whether the lib directory contains a python3.X version subdirectory
    /// Unix: false (libs directly in sys/lib/), Windows: true (libs in lib/python3.X/)
    lib_has_version_subdir: bool,
    /// Prefix for Python library files (e.g., "libpython" or "python3")
    lib_prefix: &'static str,
    /// Extension for Python library files (e.g., ".so" or ".dll")
    lib_extension: &'static str,
    /// Generic library name to filter out in favor of versioned one
    generic_lib_name: &'static str,
}

#[cfg(unix)]
const PLATFORM_CONFIG: PlatformConfig = PlatformConfig {
    lib_subdir: &["sys", "lib"],
    lib_has_version_subdir: false,
    lib_prefix: "libpython",
    lib_extension: ".so",
    generic_lib_name: "libpython3.so",
};

#[cfg(windows)]
const PLATFORM_CONFIG: PlatformConfig = PlatformConfig {
    lib_subdir: &["lib"],
    lib_has_version_subdir: true,
    lib_prefix: "python3",
    lib_extension: ".dll",
    generic_lib_name: "python3.dll",
};

// ============================================================================
// Core Discovery Logic - Platform agnostic, testable
// ============================================================================

/// Check if a filename matches the Python library pattern for a given config
fn is_python_library_name(name: &str, config: &PlatformConfig) -> bool {
    name.starts_with(config.lib_prefix) && name.contains(config.lib_extension)
}

/// Filter library files to prefer versioned ones over generic
fn filter_python_libraries_with_config(files: &mut Vec<PathBuf>, config: &PlatformConfig) {
    // Remove generic library in favor of versioned one
    if files.len() > 1 {
        files.retain(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name != config.generic_lib_name)
                .unwrap_or(false)
        });
    }

    // On Unix, also prefer .so.X.Y over plain .so (e.g., libpython3.9.so.1.0 over libpython3.9.so)
    if config.lib_extension == ".so" && files.len() > 1 {
        files.retain(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| !name.ends_with(".so"))
                .unwrap_or(false)
        });
    }
}

/// Build library directory path from base path and config
fn get_lib_dir(base_path: &Path, config: &PlatformConfig) -> Result<PathBuf> {
    let base = config
        .lib_subdir
        .iter()
        .fold(base_path.to_path_buf(), |p, component| p.join(component));
    if config.lib_has_version_subdir {
        find_python_subdir(&base)
    } else {
        Ok(base)
    }
}

/// Find Python library in a directory using the given config
fn find_libpython_in_dir_with_config(
    lib_dir: &Path,
    config: &PlatformConfig,
) -> Result<(PathBuf, PathBuf)> {
    if !lib_dir.exists() {
        return Err(anyhow!(
            "Library directory does not exist: {}",
            lib_dir.display()
        ));
    }

    let entries = read_dir(lib_dir).map_err(|e| {
        anyhow!(
            "Failed to read library directory {}: {}",
            lib_dir.display(),
            e
        )
    })?;

    let mut libpython_files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| is_python_library_name(name, config))
                .unwrap_or(false)
        })
        .collect();

    filter_python_libraries_with_config(&mut libpython_files, config);

    match libpython_files.len() {
        0 => Err(anyhow!(
            "No Python library file found in {}",
            lib_dir.display()
        )),
        1 => {
            let lib_path = libpython_files
                .into_iter()
                .next()
                .expect("exactly one element guaranteed by match arm");
            Ok((lib_dir.to_path_buf(), lib_path))
        }
        _ => Err(anyhow!(
            "Multiple Python library files found in {}, expected exactly one",
            lib_dir.display()
        )),
    }
}

// ============================================================================
// Public API
// ============================================================================

/// Auto-discover Python environment from SIMICS_BASE environment variable
pub fn discover_python_environment() -> Result<PythonEnvironment> {
    let simics_base =
        env::var("SIMICS_BASE").map_err(|_| anyhow!("SIMICS_BASE environment variable not set"))?;

    discover_python_environment_from_base(simics_base)
}

/// Discover the Python environment Simics will run for a specific Simics base path.
///
/// Order: `PYTHON3_INCLUDE`/`PYTHON3_LDFLAGS` overrides, the legacy bundled layout, then
/// Simics' own resolver (`<base>/bin/mini-python`, which honors `SIMICS_PYTHON` and
/// `SIMICS_PYTHON_PACKAGE`).
pub fn discover_python_environment_from_base<P: AsRef<Path>>(
    simics_base: P,
) -> Result<PythonEnvironment> {
    discover_with_overrides(
        simics_base.as_ref(),
        env::var(PYTHON3_INCLUDE_ENV).ok(),
        env::var(PYTHON3_LDFLAGS_ENV).ok(),
    )
}

fn discover_with_overrides(
    simics_base: &Path,
    include_override: Option<String>,
    ldflags_override: Option<String>,
) -> Result<PythonEnvironment> {
    let bundled = try_bundled_paths(simics_base);

    // Stale, empty or flag-style values are ignored, as before, so discovery falls through
    let usable = |inc: &str, lib: &str| {
        Path::new(inc.strip_prefix("-I").unwrap_or(inc)).is_dir() && Path::new(lib).is_file()
    };
    if let (Some(include), Some(ldflags)) = (include_override, ldflags_override) {
        if usable(&include, &ldflags) {
            let mini_python = match &bundled {
                Ok(env) => env.mini_python.clone(),
                Err(_) => resolver_wrapper(simics_base),
            };
            return from_overrides(mini_python, &include, &ldflags);
        }
    }

    let bundled_err = match bundled {
        Ok(env) => return Ok(env),
        Err(err) => err,
    };

    try_resolver(simics_base).map_err(|resolver_err| {
        anyhow!(
            "No usable Python found for Simics at {}. To fix this, do one of: \
             install Simics package 1033 (Python), set SIMICS_PYTHON to a Python 3.10+ \
             interpreter with its headers, or put Python 3.10+ with its headers on PATH.\n\
             Bundled error: {:#}\nResolver error: {:#}",
            simics_base.display(),
            bundled_err,
            resolver_err
        )
    })
}

fn from_overrides(mini_python: PathBuf, include: &str, ldflags: &str) -> Result<PythonEnvironment> {
    let include_dir = PathBuf::from(include.strip_prefix("-I").unwrap_or(include));
    let lib_path = PathBuf::from(ldflags);
    let lib_dir = lib_path
        .parent()
        .ok_or_else(|| anyhow!("Library path has no parent directory"))?
        .to_path_buf();
    // The version comes from the include directory name, e.g. include/python3.10
    let version = PythonVersion::parse_from_include_dir(&include_dir)?;
    let env = PythonEnvironment::new(
        mini_python,
        include_dir,
        lib_dir.clone(),
        lib_path,
        lib_dir,
        version,
        PackageSource::Override,
    );
    env.validate()?;
    Ok(env)
}

/// Legacy layout: `<base>/linux64/bin/mini-python` is a real executable with Python beside it
fn try_bundled_paths(simics_base: &Path) -> Result<PythonEnvironment> {
    let base_path = simics_base.join(HOST_DIRNAME);
    let mini_python = find_mini_python(&base_path)?;
    // With package 1033 the Base mini-python is a wrapper script, not the interpreter
    #[cfg(unix)]
    if !is_elf(&mini_python) {
        return Err(anyhow!(
            "{} is not an ELF executable",
            mini_python.display()
        ));
    }
    let include_dir = find_python_subdir(&base_path.join("include"))?;
    let (lib_dir, lib_path) = find_python_library(&base_path)?;
    let import_lib_dir = find_import_lib_dir(&base_path);
    let version = PythonVersion::parse_from_include_dir(&include_dir)?;

    let env = PythonEnvironment::new(
        mini_python,
        include_dir,
        lib_dir,
        lib_path,
        import_lib_dir,
        version,
        PackageSource::Bundled,
    );
    env.validate()?;
    Ok(env)
}

#[cfg(unix)]
fn is_elf(path: &Path) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"\x7fELF"
}

// ============================================================================
// Simics resolver (scripts/python-path.sh via <base>/bin/mini-python)
// ============================================================================

#[cfg(not(windows))]
const RESOLVER_NAME: &str = "mini-python";
#[cfg(windows)]
const RESOLVER_NAME: &str = "mini-python.bat";

const RESOLVER_SCRIPT: &str = "import sys, sysconfig as s\n\
g = s.get_config_var\n\
for k, v in (('include', s.get_path('include')), ('libdir', g('LIBDIR')), \
('ldlibrary', g('LDLIBRARY')), ('instsoname', g('INSTSONAME')), \
('version', '%d.%d.%d' % sys.version_info[:3]), ('executable', sys.executable), \
('base_prefix', sys.base_prefix)):\n    print('%s=%s' % (k, v or ''))\n";

fn resolver_wrapper(simics_base: &Path) -> PathBuf {
    simics_base.join("bin").join(RESOLVER_NAME)
}

/// What the resolver reported about the Python Simics will run
#[derive(Debug, Default, PartialEq, Eq)]
struct ResolverAnswer {
    include: String,
    libdir: String,
    ldlibrary: String,
    instsoname: String,
    version: String,
    executable: String,
    base_prefix: String,
}

fn parse_resolver_output(output: &str) -> Result<ResolverAnswer> {
    let mut a = ResolverAnswer::default();
    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().to_string();
        match key {
            "include" => a.include = value,
            "libdir" => a.libdir = value,
            "ldlibrary" => a.ldlibrary = value,
            "instsoname" => a.instsoname = value,
            "version" => a.version = value,
            "executable" => a.executable = value,
            "base_prefix" => a.base_prefix = value,
            _ => {}
        }
    }
    if a.include.is_empty() || a.version.is_empty() {
        return Err(anyhow!(
            "Resolver output is missing include or version:\n{output}"
        ));
    }
    Ok(a)
}

/// A Python shipped as package 1033 lives under a `simics-python-*` directory
fn classify_source(executable: &str) -> PackageSource {
    if executable
        .split(['/', '\\'])
        .any(|part| part.starts_with("simics-python-"))
    {
        PackageSource::SeparatePackage
    } else {
        PackageSource::Host
    }
}

fn parse_version(version: &str) -> Result<PythonVersion> {
    let parts = version
        .split('.')
        .map(|p| {
            p.parse::<u32>()
                .map_err(|e| anyhow!("Bad version '{version}': {e}"))
        })
        .collect::<Result<Vec<_>>>()?;
    match parts[..] {
        [major, minor] => Ok(PythonVersion::new(major, minor, 0)),
        [major, minor, patch, ..] => Ok(PythonVersion::new(major, minor, patch)),
        _ => Err(anyhow!("Bad version '{version}'")),
    }
}

/// `base_prefix`, the interpreter's directory, and their parents (at most 4 levels up each)
fn prefix_roots(a: &ResolverAnswer) -> Vec<PathBuf> {
    let from = |p: &Path| {
        p.ancestors()
            .take(5)
            .map(Path::to_path_buf)
            .collect::<Vec<_>>()
    };
    let mut roots = from(Path::new(&a.base_prefix));
    if let Some(dir) = Path::new(&a.executable).parent() {
        roots.extend(from(dir));
    }
    roots.dedup();
    roots
}

/// sysconfig's include path is not always where the package keeps the headers (on Windows the
/// 1033 package reports `<prefix>\Include` but ships them in `win64/include/python3.X`)
fn locate_include(a: &ResolverAnswer, v: &PythonVersion) -> PathBuf {
    let reported = PathBuf::from(&a.include);
    if reported.join("Python.h").is_file() {
        return reported;
    }
    prefix_roots(a)
        .iter()
        .flat_map(|r| {
            [
                r.join("include")
                    .join(format!("python{}.{}", v.major, v.minor)),
                r.join("include"),
            ]
        })
        .find(|d| d.join("Python.h").is_file())
        .unwrap_or(reported)
}

/// Pick the library to link: (lib dir, lib file, import lib dir)
fn locate_library(
    a: &ResolverAnswer,
    v: &PythonVersion,
    windows: bool,
) -> Result<(PathBuf, PathBuf, PathBuf)> {
    if windows {
        let dll_name = format!("python{}{}.dll", v.major, v.minor);
        let roots = prefix_roots(a);
        // The 1033 package keeps the DLL in lib/python3.X and python3.lib in bin/py3; a python.org
        // install keeps both under the prefix (libs/).
        let dll_dir = roots
            .iter()
            .flat_map(|r| {
                [
                    r.clone(),
                    r.join("lib").join(format!("python{}.{}", v.major, v.minor)),
                ]
            })
            .find(|d| d.join(&dll_name).is_file())
            .unwrap_or_else(|| PathBuf::from(&a.base_prefix));
        let import_dir = roots
            .iter()
            .flat_map(|r| [r.join("libs"), r.join("bin").join("py3"), r.join("lib")])
            .find(|d| d.join("python3.lib").is_file())
            .unwrap_or_else(|| PathBuf::from(&a.base_prefix).join("libs"));
        return Ok((dll_dir.clone(), dll_dir.join(dll_name), import_dir));
    }
    // 1033's conda-built sysconfig records a placeholder LIBDIR, so also look relative to the
    // interpreter: its prefix's lib/ and sys/lib/ (where the package keeps libpython).
    let exe_prefix = Path::new(&a.executable).parent().and_then(Path::parent);
    let dirs: Vec<PathBuf> = std::iter::once(PathBuf::from(&a.libdir))
        .chain(
            [
                Some(PathBuf::from(&a.base_prefix)),
                exe_prefix.map(Path::to_path_buf),
            ]
            .into_iter()
            .flatten()
            .flat_map(|p| [p.join("lib"), p.join("sys").join("lib")]),
        )
        .collect();
    // LDLIBRARY can be a static libpythonX.Y.a (Debian/Ubuntu); the shared one sits next to it
    let derived = [
        format!("libpython{}.{}.so.1.0", v.major, v.minor),
        format!("libpython{}.{}.so", v.major, v.minor),
    ];
    for dir in &dirs {
        let found = [&a.instsoname, &a.ldlibrary]
            .into_iter()
            .chain(derived.iter())
            .filter(|n| n.contains(".so"))
            .find(|n| dir.join(n).is_file());
        if let Some(name) = found {
            return Ok((dir.clone(), dir.join(name), dir.clone()));
        }
    }
    Err(anyhow!(
        "No shared libpython found in {} (LDLIBRARY={}); install the Python development package",
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        a.ldlibrary
    ))
}

fn try_resolver(simics_base: &Path) -> Result<PythonEnvironment> {
    let wrapper = resolver_wrapper(simics_base);
    // Run a script file, not `-c <script>`: Rust rejects newlines and quotes in arguments to a
    // Windows .bat wrapper ("batch file arguments are invalid"). The file lives in a private
    // directory because Python puts the script's directory first on sys.path, so a shared temp
    // dir would let another user shadow `sysconfig`.
    let dir = tempfile::TempDir::new()
        .map_err(|e| anyhow!("Failed to create a temporary directory: {}", e))?;
    let script = dir.path().join("resolve.py");
    std::fs::write(&script, RESOLVER_SCRIPT)
        .map_err(|e| anyhow!("Failed to write {}: {}", script.display(), e))?;
    let output = Command::new(&wrapper).arg(&script).output();
    let output = output.map_err(|e| anyhow!("Failed to run {}: {}", wrapper.display(), e))?;
    if !output.status.success() {
        return Err(anyhow!(
            "{} failed: {}",
            wrapper.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let answer = parse_resolver_output(&String::from_utf8_lossy(&output.stdout))?;
    let version = parse_version(&answer.version)?;
    let (lib_dir, lib_path, import_lib_dir) = locate_library(&answer, &version, cfg!(windows))?;
    let env = PythonEnvironment::new(
        wrapper,
        locate_include(&answer, &version),
        lib_dir,
        lib_path,
        import_lib_dir,
        version,
        classify_source(&answer.executable),
    );
    env.validate()?;
    Ok(env)
}

/// Find mini-python executable in the given base path
fn find_mini_python(base_path: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    let executable_name = "mini-python";

    #[cfg(windows)]
    let executable_name = "mini-python.exe";

    let mini_python_path = base_path.join("bin").join(executable_name);

    if mini_python_path.exists() {
        Ok(mini_python_path)
    } else {
        Err(anyhow!(
            "Mini-python executable not found at {}",
            mini_python_path.display()
        ))
    }
}

/// Find the python3.X subdirectory in the include directory
fn find_python_subdir(include_dir: &Path) -> Result<PathBuf> {
    if !include_dir.exists() {
        return Err(anyhow!(
            "Include directory does not exist: {}",
            include_dir.display()
        ));
    }

    let entries = read_dir(include_dir).map_err(|e| {
        anyhow!(
            "Failed to read include directory {}: {}",
            include_dir.display(),
            e
        )
    })?;

    let python_dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("python3."))
                .unwrap_or(false)
        })
        .collect();

    match python_dirs.len() {
        0 => Err(anyhow!(
            "No python3.* subdirectory found in {}",
            include_dir.display()
        )),
        1 => Ok(python_dirs
            .into_iter()
            .next()
            .expect("exactly one element guaranteed by match arm")),
        _ => Err(anyhow!(
            "Multiple python3.* subdirectories found in {}, expected exactly one",
            include_dir.display()
        )),
    }
}

/// Find the directory containing the python3.lib import library (Windows).
/// Tries `bin/py3/` first (separate package layout in Simics 7.28.0+),
/// then falls back to `bin/` (bundled layout).
/// On Unix this returns `lib_dir` equivalent.
fn find_import_lib_dir(base_path: &Path) -> PathBuf {
    let py3_dir = base_path.join("bin").join("py3");
    if py3_dir.join("python3.lib").exists() {
        return py3_dir;
    }
    // Fall back to bundled bin/ location
    base_path.join("bin")
}

/// Find Python library directory and specific library file
fn find_python_library(base_path: &Path) -> Result<(PathBuf, PathBuf)> {
    let lib_dir = get_lib_dir(base_path, &PLATFORM_CONFIG)?;
    find_libpython_in_dir_with_config(&lib_dir, &PLATFORM_CONFIG)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // Test configs - can test BOTH platforms on ANY platform
    const UNIX_CONFIG: PlatformConfig = PlatformConfig {
        lib_subdir: &["sys", "lib"],
        lib_has_version_subdir: false,
        lib_prefix: "libpython",
        lib_extension: ".so",
        generic_lib_name: "libpython3.so",
    };

    const WINDOWS_CONFIG: PlatformConfig = PlatformConfig {
        lib_subdir: &["lib"],
        lib_has_version_subdir: true,
        lib_prefix: "python3",
        lib_extension: ".dll",
        generic_lib_name: "python3.dll",
    };

    // ========================================================================
    // Cross-platform unit tests for core logic
    // ========================================================================

    #[test]
    fn test_is_python_library_name_unix() {
        assert!(is_python_library_name("libpython3.9.so.1.0", &UNIX_CONFIG));
        assert!(is_python_library_name("libpython3.so", &UNIX_CONFIG));
        assert!(is_python_library_name("libpython3.9.so", &UNIX_CONFIG));
        assert!(!is_python_library_name("python3.9.dll", &UNIX_CONFIG));
        assert!(!is_python_library_name("libfoo.so", &UNIX_CONFIG));
    }

    #[test]
    fn test_is_python_library_name_windows() {
        assert!(is_python_library_name("python3.10.dll", &WINDOWS_CONFIG));
        assert!(is_python_library_name("python3.dll", &WINDOWS_CONFIG));
        assert!(!is_python_library_name("libpython3.9.so", &WINDOWS_CONFIG));
        assert!(!is_python_library_name("python3.10.lib", &WINDOWS_CONFIG));
        assert!(!is_python_library_name("python2.7.dll", &WINDOWS_CONFIG));
    }

    #[test]
    fn test_get_lib_dir_unix() -> Result<()> {
        let base = PathBuf::from("/opt/simics/linux64");
        let lib_dir = get_lib_dir(&base, &UNIX_CONFIG)?;
        assert_eq!(lib_dir, PathBuf::from("/opt/simics/linux64/sys/lib"));
        Ok(())
    }

    #[test]
    fn test_get_lib_dir_windows() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let lib_dir = temp_dir.path().join("lib").join("python3.10");
        fs::create_dir_all(&lib_dir)?;

        let result = get_lib_dir(temp_dir.path(), &WINDOWS_CONFIG)?;
        assert_eq!(result, lib_dir);
        Ok(())
    }

    #[test]
    fn test_filter_removes_generic_unix() {
        let mut files = vec![
            PathBuf::from("/lib/libpython3.so"),
            PathBuf::from("/lib/libpython3.9.so.1.0"),
        ];
        filter_python_libraries_with_config(&mut files, &UNIX_CONFIG);
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().contains("libpython3.9.so.1.0"));
    }

    #[test]
    fn test_filter_removes_generic_windows() {
        let mut files = vec![
            PathBuf::from("/bin/python3.dll"),
            PathBuf::from("/bin/python3.10.dll"),
        ];
        filter_python_libraries_with_config(&mut files, &WINDOWS_CONFIG);
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().contains("python3.10.dll"));
    }

    #[test]
    fn test_filter_prefers_versioned_so_unix() {
        let mut files = vec![
            PathBuf::from("/lib/libpython3.9.so"),
            PathBuf::from("/lib/libpython3.9.so.1.0"),
        ];
        filter_python_libraries_with_config(&mut files, &UNIX_CONFIG);
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().ends_with(".so.1.0"));
    }

    #[test]
    fn test_filter_keeps_single_file() {
        let mut files = vec![PathBuf::from("/lib/libpython3.9.so.1.0")];
        filter_python_libraries_with_config(&mut files, &UNIX_CONFIG);
        assert_eq!(files.len(), 1);
    }

    // ========================================================================
    // Integration tests with mock filesystem
    // ========================================================================

    #[test]
    fn test_find_libpython_unix_structure() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let lib_dir = temp_dir.path().join("sys").join("lib");
        fs::create_dir_all(&lib_dir)?;
        fs::write(lib_dir.join("libpython3.9.so.1.0"), "")?;

        let base_path = temp_dir.path();
        let actual_lib_dir = get_lib_dir(base_path, &UNIX_CONFIG)?;
        let (found_dir, found_path) =
            find_libpython_in_dir_with_config(&actual_lib_dir, &UNIX_CONFIG)?;

        assert_eq!(found_dir, lib_dir);
        assert!(found_path.to_string_lossy().contains("libpython3.9.so.1.0"));
        Ok(())
    }

    #[test]
    fn test_find_libpython_windows_structure() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let bin_dir = temp_dir.path().join("lib").join("python3.10");
        fs::create_dir_all(&bin_dir)?;
        fs::write(bin_dir.join("python3.dll"), "")?;

        let base_path = temp_dir.path();
        let actual_lib_dir = get_lib_dir(base_path, &WINDOWS_CONFIG)?;
        let (found_dir, found_path) =
            find_libpython_in_dir_with_config(&actual_lib_dir, &WINDOWS_CONFIG)?;

        assert_eq!(found_dir, bin_dir);
        assert!(found_path.to_string_lossy().contains("python3.dll"));
        Ok(())
    }

    #[test]
    fn test_multiple_libraries_error_unix() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let lib_dir = temp_dir.path();
        fs::write(lib_dir.join("libpython3.9.so.1.0"), "")?;
        fs::write(lib_dir.join("libpython3.10.so.1.0"), "")?;

        let err = find_libpython_in_dir_with_config(lib_dir, &UNIX_CONFIG).unwrap_err();
        assert!(err.to_string().contains("Multiple Python library files"));
        Ok(())
    }

    #[test]
    fn test_multiple_libraries_error_windows() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let lib_dir = temp_dir.path();
        fs::write(lib_dir.join("python3.9.dll"), "")?;
        fs::write(lib_dir.join("python3.10.dll"), "")?;

        let err = find_libpython_in_dir_with_config(lib_dir, &WINDOWS_CONFIG).unwrap_err();
        assert!(err.to_string().contains("Multiple Python library files"));
        Ok(())
    }

    #[test]
    fn test_no_library_error() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let lib_dir = temp_dir.path();
        // Create an empty directory

        let err = find_libpython_in_dir_with_config(lib_dir, &UNIX_CONFIG).unwrap_err();
        assert!(err.to_string().contains("No Python library file found"));
        Ok(())
    }

    #[test]
    fn test_nonexistent_directory_error() {
        let lib_dir = PathBuf::from("/nonexistent/path");
        let err = find_libpython_in_dir_with_config(&lib_dir, &UNIX_CONFIG).unwrap_err();
        assert!(err.to_string().contains("does not exist"));
    }

    // ========================================================================
    // Full discovery tests (platform-specific due to PLATFORM_CONFIG)
    // ========================================================================

    fn create_mock_simics_structure(base_dir: &Path, python_version: &str) -> Result<()> {
        let host_dir = base_dir.join(HOST_DIRNAME);
        fs::create_dir_all(host_dir.join("bin"))?;
        fs::create_dir_all(
            host_dir
                .join("include")
                .join(format!("python{}", python_version)),
        )?;

        // Create mock mini-python
        let mini_python = if cfg!(windows) {
            "mini-python.exe"
        } else {
            "mini-python"
        };
        fs::write(host_dir.join("bin").join(mini_python), b"\x7fELF")?;

        // Create platform-specific library structure
        #[cfg(unix)]
        {
            fs::create_dir_all(host_dir.join("sys").join("lib"))?;
            fs::write(
                host_dir
                    .join("sys")
                    .join("lib")
                    .join(format!("libpython{}.so", python_version)),
                "",
            )?;
        }

        #[cfg(windows)]
        {
            fs::write(
                host_dir
                    .join("bin")
                    .join(format!("python{}.dll", python_version)),
                "",
            )?;
        }

        Ok(())
    }

    #[test]
    fn test_discover_traditional_structure() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let base_path = temp_dir.path();

        create_mock_simics_structure(base_path, "3.9")?;

        let env = discover_python_environment_from_base(base_path)?;

        assert_eq!(env.package_source, PackageSource::Bundled);
        assert_eq!(env.version.major, 3);
        assert_eq!(env.version.minor, 9);
        assert!(env.mini_python.exists());
        assert!(env.include_dir.exists());
        assert!(env.lib_path.exists());

        Ok(())
    }

    #[test]
    fn test_version_parsing() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let include_dir = temp_dir.path().join("python3.9.10");
        fs::create_dir_all(&include_dir)?;

        let version = PythonVersion::parse_from_include_dir(&include_dir)?;
        assert_eq!(version.major, 3);
        assert_eq!(version.minor, 9);
        assert_eq!(version.patch, 10);

        Ok(())
    }

    #[test]
    fn test_multiple_python_include_dirs_error() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let include_dir = temp_dir.path().join("include");
        fs::create_dir_all(include_dir.join("python3.9"))?;
        fs::create_dir_all(include_dir.join("python3.10"))?;

        let err = find_python_subdir(&include_dir).unwrap_err();
        assert!(err
            .to_string()
            .contains("Multiple python3.* subdirectories"));

        Ok(())
    }

    // ========================================================================
    // Resolver, overrides, precedence
    // ========================================================================

    const STUB_OUTPUT: &str = "include=/opt/py/include/python3.12\nlibdir=/opt/py/lib\nldlibrary=libpython3.12.a\ninstsoname=libpython3.12.so.1.0\nversion=3.12.3\nexecutable=/usr/bin/python3.12\nbase_prefix=/usr\n";

    /// Fake Base with a wrapper-script mini-python (the 1033/host layout) that prints `output`
    #[cfg(unix)]
    fn create_stub_resolver(base: &Path, output: &str, exit_code: i32) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(base.join("bin"))?;
        let stub = base.join("bin").join("mini-python");
        fs::write(
            &stub,
            format!("#!/bin/sh\ncat <<'STUB_END'\n{output}STUB_END\nexit {exit_code}\n"),
        )?;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[cfg(unix)]
    fn stub_output_with_real_lib(root: &Path, executable: &str) -> Result<String> {
        let lib = root.join("lib");
        fs::create_dir_all(&lib)?;
        fs::write(lib.join("libpython3.12.so.1.0"), "")?;
        let include = root.join("include").join("python3.12");
        fs::create_dir_all(&include)?;
        Ok(format!(
            "include={}\nlibdir={}\nldlibrary=libpython3.12.a\ninstsoname=libpython3.12.so.1.0\nversion=3.12.3\nexecutable={executable}\nbase_prefix=/usr\n",
            include.display(),
            lib.display()
        ))
    }

    #[test]
    fn test_parse_resolver_output_unix() -> Result<()> {
        let a = parse_resolver_output(&format!("noise\n{STUB_OUTPUT}"))?;
        assert_eq!(a.include, "/opt/py/include/python3.12");
        assert_eq!(a.libdir, "/opt/py/lib");
        assert_eq!(a.instsoname, "libpython3.12.so.1.0");
        assert_eq!(a.version, "3.12.3");
        assert_eq!(a.executable, "/usr/bin/python3.12");
        Ok(())
    }

    #[test]
    fn test_parse_resolver_output_windows_paths() -> Result<()> {
        let out = "include=C:\\Python310\\Include\nlibdir=\nldlibrary=\ninstsoname=\nversion=3.10.11\nexecutable=C:\\Python310\\python.exe\nbase_prefix=C:\\Python310\n";
        let a = parse_resolver_output(out)?;
        assert_eq!(a.include, "C:\\Python310\\Include");
        assert_eq!(a.base_prefix, "C:\\Python310");
        let v = parse_version(&a.version)?;
        let (lib_dir, dll, import_dir) = locate_library(&a, &v, true)?;
        assert_eq!(lib_dir, PathBuf::from("C:\\Python310"));
        assert_eq!(dll, PathBuf::from("C:\\Python310").join("python310.dll"));
        assert_eq!(import_dir, PathBuf::from("C:\\Python310").join("libs"));
        Ok(())
    }

    #[test]
    fn test_parse_resolver_output_incomplete_is_error() {
        assert!(parse_resolver_output("libdir=/x\n").is_err());
    }

    #[test]
    fn test_classify_source() {
        assert_eq!(
            classify_source("/ispm/simics-python-7.21.0/linux64/bin/python3"),
            PackageSource::SeparatePackage
        );
        assert_eq!(
            classify_source("C:\\ispm\\simics-python-7.21.0\\win64\\bin\\python.exe"),
            PackageSource::SeparatePackage
        );
        assert_eq!(classify_source("/usr/bin/python3.12"), PackageSource::Host);
    }

    #[test]
    fn test_package_source_display_words() {
        assert_eq!(PackageSource::Bundled.to_string(), "Bundled");
        assert_eq!(PackageSource::SeparatePackage.to_string(), "1033");
        assert_eq!(PackageSource::Host.to_string(), "Host");
        assert_eq!(PackageSource::Override.to_string(), "Override");
    }

    #[cfg(unix)]
    #[test]
    fn test_resolver_used_when_no_bundled_python() -> Result<()> {
        let temp = TempDir::new()?;
        let out = stub_output_with_real_lib(temp.path(), "/usr/bin/python3.12")?;
        create_stub_resolver(temp.path(), &out, 0)?;

        let env = discover_with_overrides(temp.path(), None, None)?;

        assert_eq!(env.package_source, PackageSource::Host);
        assert_eq!(env.version.minor, 12);
        assert_eq!(env.mini_python, temp.path().join("bin").join("mini-python"));
        // LDLIBRARY is static; the shared INSTSONAME is what must be linked
        assert_eq!(env.lib_filename()?, "libpython3.12.so.1.0");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_resolver_finds_library_when_libdir_is_a_placeholder() -> Result<()> {
        // 1033's conda-built sysconfig records a LIBDIR that does not exist on this machine
        let temp = TempDir::new()?;
        let linux64 = temp.path().join("pkg").join("linux64");
        let sys_lib = linux64.join("sys").join("lib");
        fs::create_dir_all(&sys_lib)?;
        fs::write(sys_lib.join("libpython3.12.so.1.0"), "")?;
        let include = linux64.join("include").join("python3.12");
        fs::create_dir_all(&include)?;
        let out = format!(
            "include={}\nlibdir=/home/conda/placeholder/lib\nldlibrary=libpython3.12.a\ninstsoname=\nversion=3.12.3\nexecutable={}\nbase_prefix=/home/conda/placeholder\n",
            include.display(),
            linux64.join("bin").join("python3").display()
        );
        create_stub_resolver(temp.path(), &out, 0)?;
        let env = discover_with_overrides(temp.path(), None, None)?;
        assert_eq!(env.lib_filename()?, "libpython3.12.so.1.0");
        Ok(())
    }

    #[test]
    fn test_windows_1033_layout_finds_include_dll_and_import_lib() -> Result<()> {
        let temp = TempDir::new()?;
        let win64 = temp.path().join("simics-python-7.14.0").join("win64");
        let prefix = win64.join("lib").join("python3.10");
        fs::create_dir_all(win64.join("include").join("python3.10"))?;
        fs::write(
            win64.join("include").join("python3.10").join("Python.h"),
            "",
        )?;
        fs::create_dir_all(win64.join("bin").join("py3"))?;
        fs::write(win64.join("bin").join("py3").join("python3.lib"), "")?;
        fs::create_dir_all(&prefix)?;
        fs::write(prefix.join("python310.dll"), "")?;
        let a = ResolverAnswer {
            include: prefix.join("Include").display().to_string(),
            base_prefix: prefix.display().to_string(),
            executable: prefix.join("python.exe").display().to_string(),
            ..ResolverAnswer::default()
        };
        let v = parse_version("3.10.11")?;
        assert_eq!(
            locate_include(&a, &v),
            win64.join("include").join("python3.10")
        );
        let (lib_dir, lib_path, import_dir) = locate_library(&a, &v, true)?;
        assert_eq!(lib_dir, prefix);
        assert_eq!(lib_path, prefix.join("python310.dll"));
        assert_eq!(import_dir, win64.join("bin").join("py3"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_resolver_reports_1033_source() -> Result<()> {
        let temp = TempDir::new()?;
        let out =
            stub_output_with_real_lib(temp.path(), "/x/simics-python-7.21.0/linux64/bin/python3")?;
        create_stub_resolver(temp.path(), &out, 0)?;
        let env = discover_with_overrides(temp.path(), None, None)?;
        assert_eq!(env.package_source, PackageSource::SeparatePackage);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_nothing_found_error_names_the_three_fixes() -> Result<()> {
        let temp = TempDir::new()?;
        create_stub_resolver(temp.path(), "", 1)?;
        let msg = discover_with_overrides(temp.path(), None, None)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("package 1033"), "{msg}");
        assert!(msg.contains("SIMICS_PYTHON"), "{msg}");
        assert!(msg.contains("PATH"), "{msg}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_bundled_elf_beats_resolver() -> Result<()> {
        let temp = TempDir::new()?;
        create_mock_simics_structure(temp.path(), "3.10")?;
        // A resolver is present too, but must not be consulted
        let out = stub_output_with_real_lib(temp.path(), "/usr/bin/python3.12")?;
        create_stub_resolver(temp.path(), &out, 0)?;

        let env = discover_with_overrides(temp.path(), None, None)?;
        assert_eq!(env.package_source, PackageSource::Bundled);
        assert_eq!(env.version.minor, 10);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_bundled_wrapper_script_falls_through_to_resolver() -> Result<()> {
        let temp = TempDir::new()?;
        create_mock_simics_structure(temp.path(), "3.10")?;
        // 1033 layout: linux64/bin/mini-python exists but is a script, not an ELF
        fs::write(
            temp.path()
                .join(HOST_DIRNAME)
                .join("bin")
                .join("mini-python"),
            "#!/bin/sh\n",
        )?;
        let out = stub_output_with_real_lib(temp.path(), "/usr/bin/python3.12")?;
        create_stub_resolver(temp.path(), &out, 0)?;

        let env = discover_with_overrides(temp.path(), None, None)?;
        assert_eq!(env.package_source, PackageSource::Host);
        assert_eq!(env.version.minor, 12);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_overrides_beat_bundled_and_resolver() -> Result<()> {
        let temp = TempDir::new()?;
        create_mock_simics_structure(temp.path(), "3.10")?;
        let over = TempDir::new()?;
        let include = over.path().join("include").join("python3.11");
        fs::create_dir_all(&include)?;
        let lib = over.path().join("libpython3.11.so.1.0");
        fs::write(&lib, "")?;

        let env = discover_with_overrides(
            temp.path(),
            Some(format!("-I{}", include.display())),
            Some(lib.display().to_string()),
        )?;
        assert_eq!(env.package_source, PackageSource::Override);
        assert_eq!(env.version.minor, 11);
        assert_eq!(env.lib_path, lib);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_overrides_beat_resolver() -> Result<()> {
        let temp = TempDir::new()?;
        let out = stub_output_with_real_lib(temp.path(), "/usr/bin/python3.12")?;
        create_stub_resolver(temp.path(), &out, 0)?;
        let over = TempDir::new()?;
        let include = over.path().join("python3.10");
        fs::create_dir_all(&include)?;
        let lib = over.path().join("libpython3.10.so.1.0");
        fs::write(&lib, "")?;

        let env = discover_with_overrides(
            temp.path(),
            Some(include.display().to_string()),
            Some(lib.display().to_string()),
        )?;
        assert_eq!(env.package_source, PackageSource::Override);
        assert_eq!(env.version.minor, 10);
        assert_eq!(env.mini_python, temp.path().join("bin").join("mini-python"));
        Ok(())
    }
}
